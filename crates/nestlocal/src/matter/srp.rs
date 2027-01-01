//! Matter DNS-SD through a dedicated OpenThread daemon on thread0: the border
//! router announces the unit's services, and finds it its controllers. The
//! radio, dataset, interface and IPv6 routes are managed by the launcher.

use std::cell::Cell;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use embassy_futures::select::{select, Either};
use rs_matter::{
    error::{Error, ErrorCode},
    transport::network::{
        mdns::{DottedName, MdnsRemoteService},
        Address, MatterLocalService, MatterRemoteService, NetworkSend,
    },
    Matter,
};

use super::resume::{sleep, until};
use super::timer::since_boot;
use super::{THREAD_PATIENCE, THREAD_ROUND_TRIP};
use crate::logf;

/// Whether the last look found the unit on Thread and its services registered, and for how many
/// seconds it has not, paired.
static REGISTERED: AtomicBool = AtomicBool::new(false);
static MISSING: AtomicU32 = AtomicU32::new(0);

/// Whether the unit's controllers find it over Thread.
pub fn registered() -> bool {
    REGISTERED.load(Ordering::SeqCst)
}

/// For how long the unit has been paired but not found over Thread.
pub fn missing() -> Duration {
    Duration::from_secs(MISSING.load(Ordering::SeqCst).into())
}

/// A number in the services' TXT records, which controllers ignore. A border router may drop a service as it hears the
/// unit announce that itself, and takes it up again only as it changes.
static SEQUENCE: AtomicU16 = AtomicU16::new(0);

/// The names a border router is being given, which the unit keeps quiet about on Wi-Fi, and until when at most.
static GIVING: Mutex<(Vec<String>, Duration)> = Mutex::new((Vec::new(), Duration::ZERO));
const GIVING_TIME: Duration = Duration::from_secs(15);

fn give(names: Vec<String>) {
    *GIVING.lock().unwrap() = (names, since_boot() + GIVING_TIME);
}

/// Whether the unit gave a border router services a moment ago, for which it stays awake.
pub fn giving() -> bool {
    since_boot() < GIVING.lock().unwrap().1
}

/// Has the border router announce the unit, which has stopped doing so itself.
pub fn hand_over() {
    SEQUENCE.fetch_add(1, Ordering::SeqCst);
    REGISTERED.store(false, Ordering::SeqCst);
    give(Vec::new());
}

/// The service a paired unit has for each of its controllers' fabrics, and the one it has while a window is open.
const OPERATIONAL: &str = "_matter._tcp";
const COMMISSIONABLE: &str = "_matterc._udp";

/// How often the radio is to ask for messages while a window is open, in milliseconds: every 4 s otherwise (rcp.c).
const WINDOW_POLL: u32 = 500;

/// A controller that is being added looks for the unit as soon as that is on Thread. For this long it has the unit's own
/// announcement on Wi-Fi alone: the border router's takes its place, with an address the controller may not reach.
const HEAD_START: Duration = Duration::from_secs(10);

/// How long the unit waits for a border router to let go of what it announces before it leaves the network.
const TAKING_BACK: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
struct Service {
    name: String,
    kind: String,
    add: String,
}

/// A controller's name for the unit.
fn instance(fabric: u64, node: u64) -> String {
    format!("{fabric:016X}-{node:016X}")
}

/// The name that a controller which is being added has for the unit.
fn adding(matter: &Matter<'_>) -> Option<String> {
    matter.with_state(|state| {
        let (index, _) = state.failsafe.pending_add_noc()?;
        let fabric = state.fabrics.get(index)?;
        Some(instance(fabric.compressed_fabric_id(), fabric.node_id()))
    })
}

/// The pairing window that is open, by rs-matter's number for it.
pub fn window(matter: &Matter<'_>) -> Option<u64> {
    matter.with_state(|state| match state.pase.comm_window()?.mdns_service() {
        MatterLocalService::Commissionable { id, .. } => Some(id),
        _ => None,
    })
}

/// All but the window `by_bluetooth`.
fn services(matter: &Matter<'_>, sequence: u16, by_bluetooth: Option<u64>) -> Result<Vec<Service>, Error> {
    let mut descriptors = Vec::new();
    matter.mdns_services(|service| {
        if matches!(service, MatterLocalService::Commissionable { id, .. } if Some(id) == by_bluetooth) {
            return Ok(());
        }
        descriptors.push(match service {
            // By a name of its own beside the unit's on Wi-Fi: a controller tries both, and leaves the one it cannot reach.
            MatterLocalService::Commissionable { id, discriminator, enhanced } => {
                MatterLocalService::Commissionable { id: !id, discriminator, enhanced }
            }
            operational => operational,
        });
        Ok(())
    })?;
    let mut result = Vec::new();
    for service in descriptors {
        let mut buffer = [0; 1024];
        let (service, _) = service.service(matter, &mut buffer)?;
        let mut kind = service.service_protocol.to_string();
        for subtype in service.service_subtypes {
            kind.push(',');
            kind.push_str(subtype);
        }
        let entries = service.txt_kvs.map(|(key, value)| match key {
            "SII" if service.service_protocol == COMMISSIONABLE => format!("{key}={THREAD_ROUND_TRIP}"),
            _ => format!("{key}={value}"),
        });
        let mut txt = String::new();
        for entry in entries.chain([format!("SEQ={sequence}")]) {
            if entry.len() > 255 {
                return Err(ErrorCode::NoSpace.into());
            }
            txt.push_str(&format!("{:02x}", entry.len()));
            for byte in entry.bytes() {
                txt.push_str(&format!("{byte:02x}"));
            }
        }
        result.push(Service {
            name: service.name.to_string(),
            kind: service.service_protocol.to_string(),
            add: format!("srp client service add {} {kind} {} 0 0 {txt}", service.name, service.port),
        });
    }
    Ok(result)
}

pub(super) async fn command(line: &str) -> std::io::Result<String> {
    command_to(std::path::Path::new("/run/openthread-thread0.sock"), line).await
}

#[cfg(unix)]
pub(super) async fn command_to(path: &std::path::Path, line: &str) -> std::io::Result<String> {
    use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
    use std::os::unix::net::UnixStream;
    static CLI: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = CLI.lock().await;
    let request = async {
        let mut socket = async_io::Async::<UnixStream>::connect(path).await?;
        socket.write_all(format!("{line}\n").as_bytes()).await?;
        let mut output = Vec::new();
        loop {
            let mut buffer = [0; 512];
            let n = socket.read(&mut buffer).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            output.extend_from_slice(&buffer[..n]);
            let text = String::from_utf8_lossy(&output);
            if text.contains("Done\r\n") {
                return Ok(text.into_owned());
            }
            let limit = if line == "nest-diag" { 32768 } else { 8192 };
            if text.contains("Error ") || output.len() > limit {
                return Err(std::io::Error::other(text.into_owned()));
            }
        }
    };
    let timeout = match line.split(' ').next() {
        Some("nest-discover") => 20,
        Some("dns") => 6,
        _ => 3,
    };
    match select(request, async_io::Timer::after(Duration::from_secs(timeout))).await {
        Either::First(result) => result,
        Either::Second(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

#[cfg(not(unix))]
pub(super) async fn command_to(_: &std::path::Path, _: &str) -> std::io::Result<String> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether Thread's daemon is there.
pub async fn daemon_answers() -> bool {
    command("state").await.is_ok()
}

/// The services to have the border router remove, one of a kind at a time: Apple's refuses an update that removes two,
/// with all else in it. One whose removal is under way goes first, even if it is wanted again.
fn obsolete_services<'a>(listing: &'a str, wanted: &[Service]) -> Vec<(&'a str, &'a str)> {
    let mut obsolete: Vec<_> = listing
        .lines()
        .filter_map(|line| {
            let line = line.trim_start_matches("> ").strip_prefix("instance:\"")?;
            let (name, line) = line.split_once("\", name:\"")?;
            let (kind, state) = line.split_once("\", state:")?;
            let kind = kind.split(',').next()?;
            let waiting = !state.starts_with("ToRemove") && !state.starts_with("Removing");
            let kept = waiting && wanted.iter().any(|s| s.name == name && s.kind == kind);
            (matches!(kind, OPERATIONAL | COMMISSIONABLE) && !kept).then_some((kind, waiting, name))
        })
        .collect();
    obsolete.sort_unstable();
    obsolete.dedup_by_key(|(kind, ..)| *kind);
    obsolete.into_iter().map(|(kind, _, name)| (name, kind)).collect()
}

/// The name that a controller which is being added has for the unit, and since when it can look for that.
#[derive(Default)]
struct HeadStart(Option<(String, Duration)>);

impl HeadStart {
    /// The name the border router is not to have `now`: that of the `new` controller, until the unit is on Thread
    /// (`attached`), and for its head start if the unit announces it on Wi-Fi (`on_wifi`).
    fn held(&mut self, new: Option<String>, attached: bool, on_wifi: bool, now: Duration) -> Option<String> {
        if !attached {
            self.0 = None;
            return new;
        }
        let before = self.0.take().filter(|(name, _)| new.as_ref() == Some(name));
        self.0 = before.or(new.map(|name| (name, now))).filter(|_| on_wifi);
        self.0.clone().filter(|(_, since)| now < *since + HEAD_START).map(|(name, _)| name)
    }
}

/// When the unit keeps quiet for a border router, which refuses the names the unit has on Wi-Fi itself: at once about a
/// new name, and at growing intervals about those it has not taken.
#[derive(Default)]
struct Offers {
    names: Vec<String>,
    next: Duration,
    tries: u32,
}

impl Offers {
    /// Whether the unit offers it the names it does not have (`open`) `now`. `served`: there is one.
    fn due(&mut self, open: &[String], served: bool, now: Duration) -> bool {
        if open.is_empty() || !served {
            let soon = now + THREAD_PATIENCE;
            self.next = if served { soon } else { self.next.min(soon) };
            self.tries = 0;
            return false;
        }
        if now < self.next && open.iter().all(|name| self.names.contains(name)) {
            return false;
        }
        self.names = open.to_vec();
        self.next = now + THREAD_PATIENCE * (1 << self.tries);
        self.tries = (self.tries + 1).min(4);
        true
    }
}

/// The names that `wanted` has for controllers and the border router has not taken.
fn untaken(listing: &str, wanted: &[Service]) -> Vec<String> {
    let taken = |service: &Service| {
        let start = format!("instance:\"{}\", name:\"{}", service.name, service.kind);
        listing.lines().any(|line| line.contains(&start) && line.contains("state:Registered"))
    };
    let operational = wanted.iter().filter(|service| service.kind == OPERATIONAL);
    operational.filter(|service| !taken(service)).map(|service| service.name.clone()).collect()
}

/// IPv6 addresses the Thread stack owns and can advertise through SRP.
fn thread_addresses(listing: &str) -> Vec<Ipv6Addr> {
    listing
        .lines()
        .filter_map(|line| line.trim().trim_start_matches("> ").parse::<Ipv6Addr>().ok())
        .filter(|address| !address.is_unspecified() && !address.is_multicast() && !address.is_unicast_link_local())
        .collect()
}

/// Whether the kernel's IPv6 routes, as in /proc/net/ipv6_route, have a default one over Thread.
fn routed(routes: &str) -> bool {
    let default = format!("{:032} 00 ", 0);
    routes.lines().any(|route| route.starts_with(&default) && route.ends_with(" thread0"))
}

fn ip(args: &[&str]) -> std::io::Result<()> {
    let status = std::process::Command::new("ip").arg("-6").args(args).args(["dev", "thread0"]).status()?;
    status.success().then_some(()).ok_or_else(|| std::io::Error::other(format!("ip -6 {args:?} failed")))
}

/// Gives Linux the Thread stack's addresses, and a default route after Wi-Fi's:
/// both go as the interface does (thread.rs's clear_dataset).
async fn sync_addresses() -> std::io::Result<()> {
    let addresses = thread_addresses(&command("ipaddr").await?);
    let local = if_addrs::get_if_addrs()?;
    for address in &addresses {
        if !local.iter().any(|iface| iface.name == "thread0" && iface.ip() == IpAddr::V6(*address)) {
            ip(&["addr", "add", &format!("{address}/128")])?;
        }
    }
    if !addresses.is_empty() && !routed(&std::fs::read_to_string("/proc/net/ipv6_route")?) {
        ip(&["route", "add", "default", "metric", "2048"])?;
    }
    Ok(())
}

/// What is not to be at a border router: it may go on announcing for two hours what a unit that has left gave it.
#[derive(Default)]
pub struct Names {
    /// The pairing window for Bluetooth alone.
    pub by_bluetooth: Cell<Option<u64>>,
    /// Any, as the unit is about to leave the network.
    pub leaving: Cell<bool>,
    /// The border router has let go of them all.
    gone: Cell<bool>,
}

impl Names {
    /// Has the border router let go of them all, until `leaving` ends. It may be gone, and is not waited for for long.
    pub async fn take_back(&self) {
        self.gone.set(false);
        self.leaving.set(true);
        select(until(|| self.gone.get()), sleep(TAKING_BACK)).await;
    }
}

/// Has the border router announce the unit's services. The unit does so itself too while it is `on_wifi`.
pub async fn run(matter: &Matter<'_>, serial: &str, on_wifi: &impl Fn() -> bool, names: &Names) -> Result<(), Error> {
    // DNS labels and CLI tokens share this deliberately restricted alphabet.
    if serial.is_empty() || serial.len() > 40 || !serial.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(ErrorCode::Invalid.into());
    }
    let hostname = format!("unfr0zen-thread-{serial}");
    // The daemon may have services from before, which the border router has dropped.
    SEQUENCE.store(rand::random(), Ordering::SeqCst);
    let mut given = Vec::<Service>::new();
    let mut head_start = HeadStart::default();
    let mut offers = Offers::default();
    let (mut polled, mut lost) = (None, None);
    loop {
        let attached = command("state").await.is_ok_and(|state| super::thread::attached(&state));
        let sequence = SEQUENCE.load(Ordering::SeqCst);
        let leaving = names.leaving.get();
        let mut wanted = if leaving { Vec::new() } else { services(matter, sequence, names.by_bluetooth.get())? };
        let new = adding(matter).filter(|name| !given.iter().any(|service| service.name == *name));
        let held = head_start.held(new, attached, on_wifi(), since_boot());
        wanted.retain(|service| held.as_ref() != Some(&service.name));
        given.retain(|service| wanted.iter().any(|other| other.name == service.name));
        let paired = wanted.iter().any(|service| service.kind == OPERATIONAL);
        let update = async {
            let period = if window(matter).is_some() { WINDOW_POLL } else { 0 };
            if polled.replace(period) != Some(period) {
                command(&format!("pollperiod {period}")).await.inspect_err(|_| polled = None)?;
            }
            sync_addresses().await?;
            let host = command("srp client host").await?;
            // The name last: once it is there, so is the rest.
            if !host.contains(&format!("name:\"{hostname}\"")) {
                command("srp client host address auto").await?;
                command("srp client autostart enable").await?;
                command(&format!("srp client host name {hostname}")).await?;
                given.clear();
                polled = None;
            }
            let listing = command("srp client service").await?;
            let untaken = untaken(&listing, &wanted);
            let registered = host.contains("state:Registered") && untaken.is_empty();
            if on_wifi() {
                let served = attached && (registered || command("srp client state").await?.contains("Enabled"));
                if offers.due(&untaken, served, since_boot()) {
                    given.retain(|service| !untaken.contains(&service.name));
                    give(untaken);
                }
            }
            let mut changed = false;
            let obsolete = obsolete_services(&listing, &wanted);
            if leaving && obsolete.is_empty() {
                names.gone.set(true);
            }
            for (name, kind) in obsolete {
                // One that is wanted again is added anew below.
                given.retain(|service| service.name != name);
                command(&format!("srp client service remove {name} {kind}")).await?;
            }
            for service in &wanted {
                let present = listing.contains(&format!("instance:\"{}\"", service.name));
                if !present || !given.contains(service) {
                    if present {
                        command(&format!("srp client service clear {} {}", service.name, service.kind)).await?;
                    }
                    command(&service.add).await?;
                    given.retain(|before| before.name != service.name);
                    given.push(service.clone());
                    changed = true;
                    logf!("matter: Thread SRP service {} {}", service.name, service.kind);
                }
            }
            // The client keeps these states while the unit is off the network.
            let attached = super::thread::attached(&command("state").await?);
            let current = !changed && sequence == SEQUENCE.load(Ordering::SeqCst);
            Ok::<_, std::io::Error>(attached && registered && current)
        }
        .await;
        let found = update.unwrap_or_else(|error| {
            logf!("matter: Thread SRP: {error}; retrying");
            false
        });
        if found {
            GIVING.lock().unwrap().0.clear();
        }
        REGISTERED.store(found, Ordering::SeqCst);
        lost = (paired && !found).then(|| lost.unwrap_or_else(since_boot));
        let before = missing();
        MISSING.store(lost.map_or(0, |since| (since_boot() - since).as_secs().max(1) as u32), Ordering::SeqCst);
        if before <= THREAD_PATIENCE && missing() > THREAD_PATIENCE {
            logf!("matter: not found over Thread for {} s; Wi-Fi serves meanwhile", THREAD_PATIENCE.as_secs());
        }
        async_io::Timer::after(Duration::from_secs(2)).await;
    }
}

/// The unit's own mDNS on Wi-Fi, which says nothing of the names a border router is being given (`GIVING`): that leaves
/// a name to who has it on the network already (RFC 6762 section 8.1).
pub struct Mdns<S>(pub S);

impl<S: NetworkSend> NetworkSend for Mdns<S> {
    async fn send_to(&mut self, message: &[u8], to: Address) -> Result<(), Error> {
        if giving() && answers_for(&GIVING.lock().unwrap().0, message) {
            return Ok(());
        }
        self.0.send_to(message, to).await
    }
}

/// Whether an mDNS message, of which rs-matter sends one for each service, is an answer about one of the `names`.
fn answers_for(names: &[String], message: &[u8]) -> bool {
    let answer = message.get(2).is_some_and(|flags| flags & 0x80 != 0);
    answer && names.iter().any(|name| message.windows(name.len()).any(|label| label == name.as_bytes()))
}

/// Finds rs-matter the controllers it has to call, as the builtin mDNS does on Wi-Fi, until that takes over (`on_wifi`).
pub async fn look_up(matter: &Matter<'_>, on_wifi: &impl Fn() -> bool) {
    until(|| registered() || on_wifi()).await;
    let responder = matter.transport().mdns_responder();
    loop {
        // Not while a command runs: the daemon takes no other one until it has its answer or has given up.
        let service = match select(responder.wait_resolve_request(), until(on_wifi)).await {
            Either::First(service) => service,
            Either::Second(()) => return,
        };
        let MatterRemoteService::Operational { compressed_fabric_id, node_id } = service else {
            continue;
        };
        let instance = instance(compressed_fabric_id, node_id);
        // Two tries of 1.2 s each, for the service (its SRV record alone) and for its host's address.
        let options = "def def 1200 2 def srv";
        match command(&format!("dns servicehost {instance} {OPERATIONAL}.default.service.arpa {options}")).await {
            Ok(answer) => {
                let (port, address) = host(&answer);
                let service = MdnsRemoteService {
                    instance_name: DottedName(&format!("{instance}._matter._tcp.local")),
                    port,
                    addrs: address.into_iter(),
                    txt: std::iter::empty(),
                    scope_id: 0,
                };
                matter.transport().try_deposit_mdns_resolve(&service, &[]);
            }
            Err(error) => logf!("matter: looking up {instance} over Thread: {error}"),
        }
    }
}

/// The port and the address in the daemon's answer to `dns servicehost`.
fn host(answer: &str) -> (Option<u16>, Option<IpAddr>) {
    let field = |name: &str, end: char| {
        answer.lines().find_map(|line| line.trim_start_matches("> ").strip_prefix(name)?.split(end).next())
    };
    let address: Option<Ipv6Addr> = field("HostAddress:", ' ').and_then(|address| address.parse().ok());
    (
        field("Port:", ',').and_then(|port| port.parse().ok()),
        address.filter(|address| !address.is_unspecified()).map(IpAddr::V6),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_matter::crypto::default_crypto;
    use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_COMM};
    use rs_matter::dm::{clusters::basic_info::BasicInfoConfig, AttrChangeNotifier};
    use rs_matter::sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef};
    use rs_matter::transport::network::mdns::builtin::Host;
    use rs_matter::transport::network::Ipv4Addr;
    use rs_matter::BasicCommData;

    struct Notify;
    impl AttrChangeNotifier for Notify {
        fn notify_attr_changed(&self, _: u16, _: u32, _: u32) {}
        fn notify_cluster_changed(&self, _: u16, _: u32) {}
        fn notify_endpoint_changed(&self, _: u16) {}
        fn notify_all_changed(&self) {}
    }

    #[test]
    fn srp_addresses_exclude_cli_text_link_local_and_multicast() {
        assert_eq!(
            thread_addresses("> fd00::1234\r\nfe80::1\r\nff03::1\r\n::\r\nDone\r\n"),
            vec!["fd00::1234".parse::<std::net::Ipv6Addr>().unwrap()]
        );
    }

    #[test]
    fn a_controller_the_border_router_found_has_its_port_and_address() {
        let answer = "DNS service resolution response for 00C0-01B6 for service _matter._tcp.default.service.arpa.\r\n\
                      Port:35457, Priority:0, Weight:0, TTL:10\r\nHost:0060.default.service.arpa.\r\n\
                      HostAddress:fd00:0:0:0:0:0:0:1234 TTL:10\r\nTXT:[T=36] TTL:10\r\n\r\nDone\r\n";
        assert_eq!(host(answer), (Some(35457), Some("fd00::1234".parse().unwrap())));
        assert_eq!(host(&answer.replace("fd00:0:0:0:0:0:0:1234", "0:0:0:0:0:0:0:0")), (Some(35457), None));
        assert_eq!(host("Done\r\n"), (None, None));
    }

    #[test]
    fn only_a_default_route_over_thread_counts() {
        let zero = "0".repeat(32);
        let route = |destination: &str, prefix: &str, iface: &str| {
            format!("{destination} {prefix} {zero} 00 {zero} 00000800 00000000 00000000 00000001 {iface:>8}\n")
        };
        let others = route(&zero, "00", "wlan0") + &route("fd000000000000000000000000000001", "80", "thread0");
        assert!(!routed(&others));
        assert!(routed(&(others + &route(&zero, "00", "thread0"))));
    }

    #[test]
    fn removes_stale_pairing_records_but_keeps_active_fabrics_and_other_services() {
        let listing = "> instance:\"A\", name:\"_matterc._udp,_L3840\", state:Registered\r\n\
                       instance:\"B\", name:\"_matter._tcp,_IFABRIC\", state:Registered\r\n\
                       instance:\"C\", name:\"_http._tcp\", state:Registered\r\nDone\r\n";
        let wanted = vec![Service { name: "B".into(), kind: "_matter._tcp".into(), add: String::new() }];
        assert_eq!(obsolete_services(listing, &wanted), vec![("A", "_matterc._udp")]);
        assert!(obsolete_services("Done\r\n", &wanted).is_empty());
    }

    #[test]
    fn services_are_removed_one_of_a_kind_at_a_time() {
        let listing = |third: &str| {
            format!(
                "> instance:\"A\", name:\"_matter._tcp,_IFABRIC\", state:Registered, port:5540\r\n\
                 instance:\"B\", name:\"_matterc._udp,_L3840\", state:ToAdd, port:5540\r\n\
                 instance:\"C\", name:\"_matter._tcp,_IFABRIC\", state:{third}, port:5540\r\nDone\r\n"
            )
        };
        assert_eq!(obsolete_services(&listing("Registered"), &[]), [("A", "_matter._tcp"), ("B", "_matterc._udp")]);
        let again = Service { name: "C".into(), kind: "_matter._tcp".into(), add: String::new() };
        for state in ["ToRemove", "Removing"] {
            let going = [("C", "_matter._tcp"), ("B", "_matterc._udp")];
            assert_eq!(obsolete_services(&listing(state), &[]), going);
            assert_eq!(obsolete_services(&listing(state), std::slice::from_ref(&again)), going, "A waits for C");
        }
    }

    #[test]
    fn a_unit_is_found_over_thread_once_the_border_router_has_each_fabrics_service() {
        let service = |name: &str, kind: &str| Service { name: name.into(), kind: kind.into(), add: String::new() };
        let listing = "> instance:\"A\", name:\"_matter._tcp,_IFABRIC\", state:Registered, port:5540\r\n\
                       instance:\"B\", name:\"_matter._tcp,_IFABRIC\", state:Adding, port:5540\r\nDone\r\n";
        let (first, second) = (service("A", "_matter._tcp"), service("B", "_matter._tcp"));
        assert!(untaken(listing, std::slice::from_ref(&first)).is_empty());
        assert_eq!(untaken(listing, &[first.clone(), second]), ["B"]);
        assert_eq!(untaken("Done\r\n", std::slice::from_ref(&first)), ["A"]);
        let window = service("C", "_matterc._udp");
        assert!(untaken(listing, &[first, window]).is_empty(), "a pairing window's is for no controller yet");
    }

    #[test]
    fn a_controller_being_added_finds_the_unit_on_wifi_before_the_border_router_announces_it() {
        let at = Duration::from_secs;
        let new = |name: &str| Some(name.to_string());
        let mut start = HeadStart::default();
        for (on_wifi, now) in [(false, 0), (true, 60)] {
            assert_eq!(start.held(new("A"), false, on_wifi, at(now)), new("A"), "not on Thread yet");
        }
        for (now, held) in [(80, new("A")), (89, new("A")), (90, None), (110, None)] {
            assert_eq!(start.held(new("A"), true, true, at(now)), held, "{now} s");
        }
        assert_eq!(start.held(new("B"), true, true, at(111)), new("B"), "another one has its own");
        assert_eq!(start.held(new("B"), true, false, at(112)), None, "no Wi-Fi");
        assert_eq!(start.held(new("B"), true, true, at(113)), new("B"));
        assert_eq!(start.held(None, true, true, at(114)), None, "it is there");
        assert_eq!(start.held(new("B"), true, true, at(124)), new("B"), "and is added again");
    }

    #[test]
    fn the_unit_keeps_quiet_for_a_border_router_at_growing_intervals_until_it_takes_the_names() {
        let mut offers = Offers::default();
        let mut due = |open: &[&str], served, now| {
            let open: Vec<_> = open.iter().map(|name| name.to_string()).collect();
            offers.due(&open, served, Duration::from_secs(now))
        };
        let mut now = 100;
        for pause in [60, 120, 240, 480, 960, 960] {
            assert!(due(&["A"], true, now), "{now} s");
            assert!(!due(&["A"], true, now + pause - 1), "{now} s");
            now += pause;
        }
        assert!(due(&["A", "B"], true, now - 1), "a new one");
        assert!(!due(&["B"], true, now));
        assert!(!due(&[], true, now + 2), "it has them");
        assert!(!due(&["A"], true, now + 4), "and renews one");
        assert!(due(&["A"], true, now + 62));
        for at in (now + 64..now + 122).step_by(10) {
            assert!(!due(&["A"], false, at) && !due(&["A"], true, at + 5), "one that comes and goes");
        }
        assert!(due(&["A"], true, now + 124));
        assert!(!due(&["A"], false, now + 200), "no border router");
        assert!(due(&["A"], true, now + 300), "there again");
    }

    #[test]
    fn the_unit_keeps_quiet_on_wifi_about_the_names_a_border_router_is_given() {
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
        let host = Host { hostname: "UNIT", ip: Ipv4Addr::new(192, 0, 2, 1), ipv6: &[] };
        let message = |node| {
            let mut buffer = [0; 1500];
            let service = MatterLocalService::Commissioned { compressed_fabric_id: 1, node_id: node };
            let (service, rest) = service.service(&matter, &mut buffer).unwrap();
            let length = host.broadcast(&service, &mut *rest, 120, 120).unwrap();
            rest[..length].to_vec()
        };
        let given = [instance(1, 2), instance(1, 3)];
        for (node, quiet) in [(2, true), (3, true), (4, false)] {
            assert_eq!(answers_for(&given, &message(node)), quiet, "node {node}");
        }
        let mut question = message(2);
        question[2] &= 0x7F;
        assert!(!answers_for(&given, &question));
    }

    #[test]
    fn commissioning_service_tracks_window_and_encodes_txt_for_cli() {
        let info = BasicInfoConfig { device_name: "Nest Thermostat", sii: Some(6000), ..BasicInfoConfig::new() };
        let comm = BasicCommData {
            password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
                &20202021u32.to_le_bytes(),
            )),
            discriminator: 3840,
        };
        let matter = Matter::new(&info, comm.into(), &TEST_DEV_ATT, 5540);
        assert!(services(&matter, 7, None).unwrap().is_empty());
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        assert_eq!(adding(&matter), None, "no controller yet");
        let announced = services(&matter, 7, None).unwrap();
        assert_eq!(announced.len(), 1);
        assert_eq!(announced[0].kind, "_matterc._udp");
        let by_bluetooth = window(&matter);
        assert!(services(&matter, 7, by_bluetooth).unwrap().is_empty(), "one for Bluetooth alone");
        let command = &announced[0].add;
        assert!(command.len() < 512);
        let hex = command.split_whitespace().last().unwrap();
        let txt: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        assert!(txt.windows(19).any(|bytes| bytes == b"\x12DN=Nest Thermostat"));
        assert!(txt.windows(9).any(|bytes| bytes == b"\x08SII=1000"), "the radio asks for messages more often");
        assert!(txt.ends_with(b"\x05SEQ=7"), "has a border router announce it again");
        let mut on_wifi = None;
        let keep = |service| {
            on_wifi = Some(service);
            Ok(())
        };
        matter.mdns_services(keep).unwrap();
        let Some(MatterLocalService::Commissionable { id, .. }) = on_wifi else { panic!("{on_wifi:?}") };
        assert_ne!(announced[0].name, format!("{id:016X}"), "one does not take the other's place");
        matter.close_comm_window(&Notify).unwrap();
        assert!(services(&matter, 7, None).unwrap().is_empty());
        matter.open_basic_comm_window(900, default_crypto(rand::rng(), DAC_PRIVKEY), &Notify).unwrap();
        assert_eq!(services(&matter, 7, by_bluetooth).unwrap().len(), 1, "a controller's, after one by Bluetooth");
    }
}
