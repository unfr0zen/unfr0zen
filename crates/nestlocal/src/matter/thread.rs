//! Matter's Thread network controller, backed by the dedicated OpenThread CLI socket.
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Mutex};
use std::time::Duration;

use embassy_futures::select::{select, Either};
use rs_matter::dm::clusters::net_comm::{
    NetCtl, NetCtlError, NetCtlStatus, NetworkCommissioningStatusEnum, NetworkCommissioningStatusMap as _,
    NetworkScanInfo, NetworkType, ThreadCapabilitiesBitmap, WirelessCreds,
};
use rs_matter::dm::clusters::wifi_diag::WirelessDiag;
use rs_matter::dm::networks::NetChangeNotif;
use rs_matter::error::{Error, ErrorCode};

use rs_matter::dm::networks::wireless::{Thread, WirelessNetwork, WirelessNetworks};
use rs_matter::tlv::{FromTLV, ToTLV};
use rs_matter::utils::init::{init, Init, IntoFallibleInit};

use crate::zigbee::role::Role;

#[path = "thread_diag.rs"]
mod diagnostics;

pub type ThreadNetworks = WirelessNetworks<1, Network>;

/// Validates credentials before they enter Matter's staged network store.
#[derive(Clone, Debug, FromTLV, ToTLV)]
pub struct Network {
    inner: Thread,
}

impl WirelessNetwork for Network {
    const NET_TYPE: NetworkType = NetworkType::Thread;

    fn id(&self) -> &[u8] {
        self.inner.ext_pan_id()
    }
    fn display_id(id: &[u8]) -> impl std::fmt::Display {
        Thread::display_id(id)
    }
    fn init_from<'a>(creds: &'a WirelessCreds<'a>) -> impl Init<Self, Error> + 'a {
        init!(Self { inner <- Thread::init() }).into_fallible().chain(move |network| network.update(creds))
    }
    fn update(&mut self, creds: &WirelessCreds<'_>) -> Result<(), Error> {
        let WirelessCreds::Thread { dataset_tlv } = creds else {
            return Err(ErrorCode::InvalidData.into());
        };
        dataset_id(dataset_tlv)?;
        self.inner.update(creds)
    }
    fn creds(&self) -> WirelessCreds<'_> {
        self.inner.creds()
    }
}

#[derive(Default)]
struct Status {
    connected: bool,
    id: Option<[u8; 8]>,
    status: Option<NetworkCommissioningStatusEnum>,
    diagnostics: Option<diagnostics::Snapshot>,
}

pub struct Controller {
    status: Mutex<Status>,
    socket: PathBuf,
    role: Role,
    /// Holds the dataset the daemon was last given by Matter.
    given: PathBuf,
    /// Whether a commissioner may be waiting for the network.
    awaited: fn() -> bool,
}
impl Controller {
    pub fn new(role: Role, storage: &Path) -> Self {
        Self {
            status: Mutex::default(),
            socket: "/run/openthread-thread0.sock".into(),
            role,
            given: storage.join("thread-dataset"),
            awaited: || super::SLEEP_BLOCKED.load(Ordering::SeqCst),
        }
    }
    async fn command(&self, line: &str) -> std::io::Result<String> {
        super::srp::command_to(&self.socket, line).await
    }
    async fn attached(&self) -> Result<bool, Error> {
        self.command("state").await.map(|state| attached(&state)).map_err(io_error)
    }
    /// Whether to leave Thread as it runs: on its network, or looking for it with nobody waiting. It looks at growing
    /// intervals; started again, it has the receiver on for most of the time.
    async fn runs(&self, awaited: bool) -> Result<bool, Error> {
        let state = self.command("state").await.map_err(io_error)?;
        Ok(attached(&state) || !awaited && response_value(&state) == Some("detached"))
    }
}

/// Whether the daemon's `state` is that of a unit on a network.
pub fn attached(state: &str) -> bool {
    matches!(response_value(state), Some("child" | "router" | "leader"))
}

/// The daemon's link mode for a role, and what else a sleepy end device needs:
/// its radio polls the parent by itself (platform/common/radio/thread/rcp.c),
/// so the daemon, which each poll of its own wakes the unit for, polls once an
/// hour. It asks the parent whether it still has the unit after half an hour
/// without a word, in place of the parent telling it every two minutes.
fn link(role: Role) -> (&'static str, &'static [&'static str]) {
    match role {
        Role::Router => ("rdn", &[]),
        Role::SleepyEndDevice => {
            ("-", &["childtimeout 3600", "childsupervision interval 0", "childsupervision checktimeout 1800"])
        }
    }
}

fn io_error(_: std::io::Error) -> Error {
    ErrorCode::StdIoError.into()
}

/// Validate the complete active dataset before handing any credential to OpenThread.
fn dataset_id(mut tlvs: &[u8]) -> Result<[u8; 8], Error> {
    if tlvs.len() > 254 {
        return Err(ErrorCode::InvalidData.into());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut id = None;
    while !tlvs.is_empty() {
        if tlvs.len() < 2 {
            return Err(ErrorCode::InvalidData.into());
        }
        let (kind, size) = (tlvs[0], usize::from(tlvs[1]));
        if tlvs.len() < size + 2 || !seen.insert(kind) {
            return Err(ErrorCode::InvalidData.into());
        }
        let value = &tlvs[2..size + 2];
        let valid = match kind {
            0 => size == 3 && value[0] == 0 && (11..=26).contains(&u16::from_be_bytes([value[1], value[2]])),
            1 => size == 2,
            2 => {
                id = value.try_into().ok();
                size == 8
            }
            3 => (1..=16).contains(&size) && std::str::from_utf8(value).is_ok(),
            4 | 5 => size == 16,
            7 | 14 => size == 8,
            12 => matches!(size, 3 | 4),
            _ => true,
        };
        if !valid {
            return Err(ErrorCode::InvalidData.into());
        }
        tlvs = &tlvs[size + 2..];
    }
    if ![0, 1, 2, 3, 5, 7, 12, 14].iter().all(|kind| seen.contains(kind)) {
        return Err(ErrorCode::InvalidData.into());
    }
    id.ok_or_else(|| ErrorCode::InvalidData.into())
}

/// Whether a dataset is a later one of the network `given` is for.
fn later(dataset: &[u8], given: &[u8]) -> bool {
    fn value(mut tlvs: &[u8], kind: u8) -> Option<&[u8]> {
        while let [found, size, rest @ ..] = tlvs {
            let value = rest.get(..usize::from(*size))?;
            if *found == kind {
                return Some(value);
            }
            tlvs = &rest[value.len()..];
        }
        None
    }
    const EXTENDED_PAN_ID: u8 = 2;
    const ACTIVE_TIMESTAMP: u8 = 14;
    value(dataset, EXTENDED_PAN_ID) == value(given, EXTENDED_PAN_ID)
        && value(dataset, ACTIVE_TIMESTAMP) > value(given, ACTIVE_TIMESTAMP)
}

fn response_value(response: &str) -> Option<&str> {
    response.lines().map(|line| line.trim().trim_start_matches("> ")).find(|line| !line.is_empty() && *line != "Done")
}

impl NetCtl for Controller {
    fn net_type(&self) -> NetworkType {
        NetworkType::Thread
    }

    fn supported_thread_features(&self) -> ThreadCapabilitiesBitmap {
        match self.role {
            Role::Router => {
                ThreadCapabilitiesBitmap::IS_FULL_THREAD_DEVICE | ThreadCapabilitiesBitmap::IS_ROUTER_CAPABLE
            }
            Role::SleepyEndDevice => ThreadCapabilitiesBitmap::IS_SLEEPY_END_DEVICE_CAPABLE,
        }
    }

    async fn scan<F>(&self, network: Option<&[u8]>, mut f: F) -> Result<(), NetCtlError>
    where
        F: FnMut(&NetworkScanInfo) -> Result<(), Error>,
    {
        let listing = self.command("nest-discover").await.map_err(io_error)?;
        for line in listing.lines() {
            let Some(scan) = Scan::parse(line) else {
                continue;
            };
            if network.is_some_and(|id| id != scan.ext_pan_id.to_be_bytes()) {
                continue;
            }
            f(&NetworkScanInfo::Thread {
                pan_id: scan.pan_id,
                ext_pan_id: scan.ext_pan_id,
                network_name: &scan.name,
                channel: scan.channel,
                version: scan.version,
                ext_addr: &scan.addr,
                rssi: scan.rssi,
                lqi: scan.lqi,
            })?;
        }
        Ok(())
    }

    async fn connect(&self, creds: &WirelessCreds<'_>) -> Result<(), NetCtlError> {
        let WirelessCreds::Thread { dataset_tlv } = creds else {
            return Err(Error::from(ErrorCode::InvalidData).into());
        };
        let id = dataset_id(dataset_tlv)?;
        let given: String = dataset_tlv.iter().map(|byte| format!("{byte:02x}")).collect();
        let (mode, rest) = link(self.role);
        let awaited = (self.awaited)();
        let join = async {
            let own = match self.command("dataset active -x").await {
                Ok(answer) => response_value(&answer).map(str::to_string),
                Err(e) if e.to_string().contains("NotFound") => None,
                Err(e) => return Err(io_error(e).into()),
            };
            let current_mode = self.command("mode").await.map_err(io_error)?;
            // A later one is what the network has changed since, its channel or its key, unless the daemon has it from
            // Matter: then its controller did not complete the change.
            let later = own.as_ref().filter(|own| decode_hex(own).is_some_and(|own| later(&own, dataset_tlv)));
            let changed = later.filter(|own| std::fs::read_to_string(&self.given).ok().as_ref() != Some(own));
            let hex = changed.unwrap_or(&given);
            if own.as_ref() != Some(hex) || response_value(&current_mode) != Some(mode) || !self.runs(awaited).await? {
                // One that goes back stays written down: the daemon may start again with it.
                if later.is_none() {
                    let _ = std::fs::write(&self.given, hex);
                }
                self.command("thread stop").await.map_err(io_error)?;
                self.command(&format!("dataset set active {hex}")).await.map_err(io_error)?;
                self.command(&format!("mode {mode}")).await.map_err(io_error)?;
                for line in rest {
                    self.command(line).await.map_err(io_error)?;
                }
                self.command("ifconfig up").await.map_err(io_error)?;
                self.command("thread start").await.map_err(io_error)?;
            }
            // Each look wakes the radio.
            let look = Duration::from_millis(if awaited { 250 } else { 2000 });
            while !self.attached().await? {
                async_io::Timer::after(look).await;
            }
            Ok(())
        };
        // The cluster gives a connection 30 s.
        let result = match select(join, async_io::Timer::after(Duration::from_secs(25))).await {
            Either::First(result) => result,
            Either::Second(_) => Err(NetCtlError::NetworkNotFound),
        };
        let mut status = self.status.lock().unwrap();
        status.connected = result.is_ok();
        status.id = Some(id);
        status.status = Some(
            NetworkCommissioningStatusEnum::map_ctl_status(&result)
                .map_or(NetworkCommissioningStatusEnum::OtherConnectionFailure, |(status, _)| status),
        );
        result
    }
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || !hex.is_ascii() {
        return None;
    }
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect()
}

struct Scan {
    name: String,
    ext_pan_id: u64,
    pan_id: u16,
    addr: [u8; 8],
    channel: u16,
    rssi: i8,
    lqi: u8,
    version: u8,
}
impl Scan {
    fn parse(line: &str) -> Option<Self> {
        let fields: Vec<_> = line.trim().trim_start_matches("> ").split_whitespace().collect();
        if fields.len() != 9 || fields[0] != "NET" {
            return None;
        }
        Some(Self {
            name: String::from_utf8(decode_hex(fields[1])?).ok()?,
            ext_pan_id: u64::from_str_radix(fields[2], 16).ok()?,
            pan_id: u16::from_str_radix(fields[3], 16).ok()?,
            addr: decode_hex(fields[4])?.try_into().ok()?,
            channel: fields[5].parse().ok()?,
            rssi: fields[6].parse().ok()?,
            lqi: fields[7].parse().ok()?,
            version: fields[8].parse().ok()?,
        })
    }
}

impl NetCtlStatus for Controller {
    fn last_networking_status(&self) -> Result<Option<NetworkCommissioningStatusEnum>, Error> {
        Ok(self.status.lock().unwrap().status)
    }
    fn last_network_id<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&[u8]>) -> Result<R, Error>,
    {
        f(self.status.lock().unwrap().id.as_ref().map(|id| id.as_slice()))
    }
    fn last_connect_error_value(&self) -> Result<Option<i32>, Error> {
        Ok(None)
    }
}
impl WirelessDiag for Controller {
    fn connected(&self) -> Result<bool, Error> {
        Ok(self.status.lock().unwrap().connected)
    }
}
impl super::NetworkController for Controller {
    type Store = ThreadNetworks;

    fn sleepy(&self) -> bool {
        self.role == Role::SleepyEndDevice
    }

    /// The credentials of a change the network had under way go too. While the interface is up, the radio's receiver
    /// is on.
    async fn clear_dataset(&self) -> Result<(), Error> {
        // A controller giving the unit this network again has it join only if it does not read as connected.
        *self.status.lock().unwrap() = Status::default();
        let _ = std::fs::remove_file(&self.given);
        for line in ["thread stop", "ifconfig down", "dataset clear", "dataset commit pending", "dataset commit active"]
        {
            self.command(line).await.map_err(io_error)?;
        }
        Ok(())
    }

    fn root<'a>(
        &'a self,
        matter: &'a rs_matter::Matter<'a>,
        networks: super::netstore::Shared<'a, Self::Store>,
        rand: impl rand::Rng,
    ) -> impl rs_matter::dm::AsyncHandler + 'a {
        rs_matter::dm::endpoints::ThreadSysHandlerBuilder::new(networks, self, self)
            .netif_diag(&super::netifs::Netifs)
            .build(matter, rand)
    }
}
impl NetChangeNotif for Controller {
    async fn wait_changed(&self) {
        async_io::Timer::after(Duration::from_secs(2)).await;
        self.refresh_diagnostics().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dataset() -> Vec<u8> {
        decode_hex("00030000140102abcd020801020304050607080304746573740510000102030405060708090a0b0c0d0e0f0708fd000000000000000c0302a0f70e080000000000010000").unwrap()
    }
    #[test]
    fn staged_networks_validate_before_mutation_and_restore_committed_credentials() {
        use rs_matter::dm::clusters::net_comm::Networks;
        let mut store = ThreadNetworks::new();
        let networks: &mut dyn Networks = &mut store;
        let original = dataset();
        networks.add_or_update(&WirelessCreds::Thread { dataset_tlv: &original }).unwrap();
        networks.set_managed(true).unwrap();
        let mut saved = [0; 1024];
        let n = networks.save(&mut saved).unwrap().unwrap();
        let mut replacement = original.clone();
        replacement[11] = 42;
        networks.remove(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        networks.add_or_update(&WirelessCreds::Thread { dataset_tlv: &replacement }).unwrap();
        assert!(networks.add_or_update(&WirelessCreds::Thread { dataset_tlv: &replacement[..15] }).is_err());
        networks.load(&saved[..n]).unwrap();
        networks
            .creds(&[1, 2, 3, 4, 5, 6, 7, 8], &mut |creds| {
                let WirelessCreds::Thread { dataset_tlv } = creds else { panic!() };
                assert_eq!(*dataset_tlv, original);
                Ok(())
            })
            .unwrap();
        assert!(networks.managed().unwrap());
    }

    #[cfg(unix)]
    pub(super) fn mock_cli(script: Vec<(String, String)>) -> (Controller, std::thread::JoinHandle<()>) {
        mock_cli_as(Role::Router, script)
    }

    #[cfg(unix)]
    fn mock_cli_as(role: Role, script: Vec<(String, String)>) -> (Controller, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        let path = std::env::temp_dir().join(format!("thread-cli-{:x}.sock", rand::random::<u64>()));
        let listener = UnixListener::bind(&path).unwrap();
        let given = path.with_extension("dataset");
        let (given_to, status) = (given.clone(), Mutex::default());
        let controller = Controller { socket: path.clone(), role, given: given_to, awaited: || false, status };
        let server = std::thread::spawn(move || {
            for (request, response) in script {
                let (mut socket, _) = listener.accept().unwrap();
                let mut line = String::new();
                std::io::BufReader::new(&socket).read_line(&mut line).unwrap();
                assert_eq!(line.trim(), request);
                socket.write_all(response.as_bytes()).unwrap();
            }
            std::fs::remove_file(path).unwrap();
            let _ = std::fs::remove_file(given);
        });
        (controller, server)
    }

    #[cfg(unix)]
    #[test]
    fn commissioner_credentials_reach_openthread_and_connection_status_is_reported() {
        let dataset = dataset();
        let hex: String = dataset.iter().map(|byte| format!("{byte:02x}")).collect();
        let script = vec![
            ("dataset active -x".into(), "Error 23: NotFound\r\n".into()),
            ("mode".into(), "rdn\r\nDone\r\n".into()),
            ("thread stop".into(), "Done\r\n".into()),
            (format!("dataset set active {hex}"), "Done\r\n".into()),
            ("mode rdn".into(), "Done\r\n".into()),
            ("ifconfig up".into(), "Done\r\n".into()),
            ("thread start".into(), "Done\r\n".into()),
            ("state".into(), "router\r\nDone\r\n".into()),
        ];
        let (controller, server) = mock_cli(script);
        futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &dataset })).unwrap();
        assert!(controller.connected().unwrap());
        assert_eq!(controller.last_networking_status().unwrap(), Some(NetworkCommissioningStatusEnum::Success));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn connected_network_is_reused_without_restarting_thread() {
        let dataset = dataset();
        let hex: String = dataset.iter().map(|byte| format!("{byte:02x}")).collect();
        let (controller, server) = mock_cli(vec![
            ("dataset active -x".into(), format!("{hex}\r\nDone\r\n")),
            ("mode".into(), "rdn\r\nDone\r\n".into()),
            ("state".into(), "child\r\nDone\r\n".into()),
            ("state".into(), "child\r\nDone\r\n".into()),
        ]);
        futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &dataset })).unwrap();
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_unit_off_its_network_is_left_looking_for_it() {
        let dataset = dataset();
        let hex: String = dataset.iter().map(|byte| format!("{byte:02x}")).collect();
        let set = format!("dataset set active {hex}");
        let start = ["thread stop", &set, "mode rdn", "ifconfig up", "thread start"];
        // Unless a commissioner waits for it.
        for (awaited, started) in [(false, &[][..]), (true, &start)] {
            let mut script = vec![("dataset active -x", hex.as_str()), ("mode", "rdn"), ("state", "detached")];
            script.extend(started.iter().map(|line| (*line, "")));
            script.push(("state", "child"));
            let answers = script.iter().map(|(line, answer)| (line.to_string(), format!("{answer}\r\nDone\r\n")));
            let (mut controller, server) = mock_cli(answers.collect());
            controller.awaited = if awaited { || true } else { || false };
            futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &dataset }))
                .unwrap();
            server.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_unit_without_a_c_wire_joins_again_as_a_sleepy_end_device() {
        let dataset = dataset();
        let hex: String = dataset.iter().map(|byte| format!("{byte:02x}")).collect();
        let done = |line: &str| (line.to_string(), "Done\r\n".to_string());
        let (controller, server) = mock_cli_as(
            Role::SleepyEndDevice,
            vec![
                ("dataset active -x".into(), format!("{hex}\r\nDone\r\n")),
                ("mode".into(), "rdn\r\nDone\r\n".into()),
                done("thread stop"),
                done(&format!("dataset set active {hex}")),
                done("mode -"),
                done("childtimeout 3600"),
                done("childsupervision interval 0"),
                done("childsupervision checktimeout 1800"),
                done("ifconfig up"),
                done("thread start"),
                ("state".into(), "child\r\nDone\r\n".into()),
                // Again, as it is: nothing to do.
                ("dataset active -x".into(), format!("{hex}\r\nDone\r\n")),
                ("mode".into(), "> -\r\nDone\r\n".into()),
                ("state".into(), "child\r\nDone\r\n".into()),
                ("state".into(), "child\r\nDone\r\n".into()),
            ],
        );
        for _ in 0..2 {
            futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &dataset }))
                .unwrap();
        }
        assert_eq!(controller.supported_thread_features(), ThreadCapabilitiesBitmap::IS_SLEEPY_END_DEVICE_CAPABLE);
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn what_a_network_has_changed_since_it_was_given_stays() {
        let given = dataset();
        let hex = |dataset: &[u8]| dataset.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let mut changed = given.clone();
        // The channel, and the timestamp, which ends the dataset.
        changed[4] = 25;
        *changed.last_mut().unwrap() = 2;
        let mut other = changed.clone();
        other[11] = 42;
        let answers = |line: &str, answer: &str| (line.to_string(), format!("{answer}\r\nDone\r\n"));
        // The daemon's own, the one Matter gave it, the daemon's state if it is asked, and the one it starts with.
        for (own, by_matter, state, started) in [
            (&changed, &given, Some("child"), None),
            (&changed, &given, Some("disabled"), Some(&changed)),
            (&changed, &changed, None, Some(&given)),
            (&other, &given, None, Some(&given)),
        ] {
            let mut script = vec![answers("dataset active -x", &hex(own)), answers("mode", "rdn")];
            script.extend(state.map(|state| answers("state", state)));
            if let Some(dataset) = started {
                let set = format!("dataset set active {}", hex(dataset));
                let start = ["thread stop", &set, "mode rdn", "ifconfig up", "thread start"];
                script.extend(start.map(|line| answers(line, "")));
            }
            script.push(answers("state", "child"));
            let (mut controller, server) = mock_cli(script);
            let storage = tempfile::tempdir().unwrap();
            controller.given = storage.path().join("given");
            std::fs::write(&controller.given, hex(by_matter)).unwrap();
            futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &given })).unwrap();
            server.join().unwrap();
            assert_eq!(std::fs::read_to_string(&controller.given).unwrap(), hex(by_matter));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_network_the_unit_was_made_to_leave_is_not_connected() {
        let dataset = dataset();
        let hex: String = dataset.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut script = vec![
            ("dataset active -x".into(), format!("{hex}\r\nDone\r\n")),
            ("mode".into(), "rdn\r\nDone\r\n".into()),
            ("state".into(), "router\r\nDone\r\n".into()),
            ("state".into(), "router\r\nDone\r\n".into()),
        ];
        for line in ["thread stop", "ifconfig down", "dataset clear", "dataset commit pending", "dataset commit active"]
        {
            script.push((line.into(), "Done\r\n".into()));
        }
        let (mut controller, server) = mock_cli(script);
        let storage = tempfile::tempdir().unwrap();
        controller.given = storage.path().join("given");
        std::fs::write(&controller.given, &hex).unwrap();
        futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &dataset })).unwrap();
        assert!(controller.connected().unwrap());
        futures_lite::future::block_on(super::super::NetworkController::clear_dataset(&controller)).unwrap();
        assert!(!controller.connected().unwrap() && !controller.given.exists());
        assert!(controller.last_network_id(|id| Ok(id.is_none())).unwrap());
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn daemon_errors_fail_connection_without_disclosing_credentials() {
        let dataset = dataset();
        let hex: String = dataset.iter().map(|byte| format!("{byte:02x}")).collect();
        let (controller, server) = mock_cli(vec![
            ("dataset active -x".into(), "Error 23: NotFound\r\n".into()),
            ("mode".into(), "rdn\r\nDone\r\n".into()),
            ("thread stop".into(), "Done\r\n".into()),
            (format!("dataset set active {hex}"), "Error 7: InvalidArgs\r\n".into()),
        ]);
        let error =
            futures_lite::future::block_on(controller.connect(&WirelessCreds::Thread { dataset_tlv: &dataset }))
                .unwrap_err();
        assert!(!format!("{error:?}").contains(&hex));
        assert!(!controller.connected().unwrap());
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scan_reports_radio_fields_and_filters_extended_pan_id() {
        let (controller, server) = mock_cli(vec![(
            "nest-discover".into(),
            "NET 74657374 0102030405060708 abcd 0011223344556677 20 -45 200 4\r\nDone\r\n".into(),
        )]);
        let mut found = false;
        futures_lite::future::block_on(controller.scan(Some(&[1, 2, 3, 4, 5, 6, 7, 8]), |scan| {
            let NetworkScanInfo::Thread { network_name, version, rssi, .. } = scan else { panic!() };
            assert_eq!(*network_name, "test");
            assert_eq!((*version, *rssi), (4, -45));
            found = true;
            Ok(())
        }))
        .unwrap();
        assert!(found);
        assert!(Scan::parse("NET malformed").is_none());
        server.join().unwrap();
    }

    #[test]
    fn validates_credentials_without_exposing_them() {
        let data = dataset();
        assert_eq!(dataset_id(&data).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        for n in 0..data.len() {
            assert!(dataset_id(&data[..n]).is_err());
        }
        let mut duplicate = data.clone();
        duplicate.extend_from_slice(&[2, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(dataset_id(&duplicate).is_err());
        let mut bad_channel = data;
        bad_channel[4] = 27;
        assert!(dataset_id(&bad_channel).is_err());
    }
}
