//! Zigbee (-zigbee): the thermostat on a Zigbee network (Zigbee2MQTT's, or
//! any Zigbee 3.0 coordinator's), through the unit's own 802.15.4 radio, an
//! EM3581 running EmberZNet's network coprocessor firmware
//! (platform/common/radio/ in the repository) in place of Nest's: nestlocal
//! carries it, installs it as needed, and keeps wpantund away. It joins as a
//! router, or, on power stealing, as a sleepy end device (role.rs) that polls
//! its parent (polling.rs).
//!
//! Like matter/, it reads the same buckets and runs the same commands as the
//! MQTT side. The network it joined is kept in the radio and on the unit
//! (network.rs), so the unit stays paired across restarts and radio updates;
//! with none, nestlocal joins the strongest network that permits joining, so
//! pairing is permitting joins on the coordinator. Enable pairing in the
//! settings menu leaves the previous network and forgets its credentials.
//! Changes go to the coordinator as attribute reports, whatever reporting it
//! configured; the unit's clock is set from the coordinator's Time cluster,
//! which Zigbee2MQTT and ZHA serve (system/clock.rs has the other sources). The
//! coordinator's OTA server installs unfr0zen's updates (ota.rs).

mod beeper;
mod clusters;
mod ezsp;
mod network;
mod ota;
mod polling;
mod radio;
pub mod role;
pub use ezsp::messages;
use nestlocal::radio::spi;
pub use nestlocal::radio::wakeup;
pub use ota::busy as updating;
pub use polling::polling_fast;
mod zcl;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::matter::timer::since_boot;
use crate::thermostat::bridge::Bridge;
use crate::thermostat::schedule_control::clock_ready;
use crate::{logf, system::clock};

use clusters::{Nest, THERMOSTAT, THERMOSTAT_ENDPOINT, TIME};
use ezsp::{id, status, Aps, Callback, Ezsp, Incoming, Neighbor, Network, Reader, Sent};
use polling::{Orphan, Polling};
use role::Role;
use zcl::Value;

/// Home Automation, and where reports go: the coordinator's first endpoint.
const PROFILE_HA: u16 = 0x0104;
const COORDINATOR: u16 = 0x0000;
const COORDINATOR_ENDPOINT: u8 = 1;

/// As Nest's own radio set-up has it (wpantund.conf: TXPower -15); the mode
/// is the device's.
const TX_POWER_DBM: i8 = -15;

/// The Zigbee 3.0 global trust centre link key, "ZigBeeAlliance09".
const GLOBAL_LINK_KEY: &[u8; 16] = b"ZigBeeAlliance09";

/// How long after an install that left the radio silent to try another.
const INSTALL_RETRY: Duration = Duration::from_secs(3600);

/// How often a full report goes out, the first a little after joining (once
/// the coordinator has asked what the thermostat is), and how often joining
/// is tried without a network.
const FULL_REPORT: Duration = Duration::from_secs(600);
/// The Thermostat cluster's command to the client with a day's transitions.
const GET_WEEKLY_SCHEDULE_RESPONSE: u8 = 0x00;
const FIRST_REPORT: Duration = Duration::from_secs(10);
const JOIN_RETRY: Duration = Duration::from_secs(30);
/// How long after joining the coordinator's messages, and the delivery of
/// the answers, are logged: its interview of the unit.
const INTERVIEW: Duration = Duration::from_secs(5 * 60);
/// How long a unit on no network looks for one by itself, from when Zigbee
/// starts or the unit leaves its network: after that only a pairing request
/// from the settings menu looks again, so a unit left unpaired neither
/// scans for good nor joins whatever network next permits joining.
const JOIN_WINDOW: Duration = Duration::from_secs(15 * 60);
/// The coordinator can learn of a leave seconds after it (Zigbee2MQTT reports
/// it about 5 s later) and removes the device then, a rejoin included.
const REJOIN_AFTER_LEAVE: Duration = Duration::from_secs(10);
/// How long an answer waits for the radio to free a packet buffer.
const ANSWER_RETRY: Duration = Duration::from_secs(2);
/// How many report frames may await their delivery at once: a full report
/// sent all at once stalls the link to the coordinator, both ways, until
/// the stack gives up on it.
const REPORTS_IN_FLIGHT: usize = 2;
/// How long a report frame counts as awaiting its delivery without a
/// result: longer than the stack's retries take.
const REPORT_EXPIRY: Duration = Duration::from_secs(30);
/// sendUnicast's tag for report frames, which messageSentHandler returns.
const REPORT_TAG: u8 = 1;
/// networkInit's options (EmberNetworkInitBitmask): an end device keeps its
/// parent in a token, and resumes with it without a word on the air.
const NETWORK_INIT_PARENT_INFO_IN_TOKEN: u16 = 0x0001;
/// EmberNetworkStatus values: joining (a rejoin under way), and joined but
/// with no parent answering.
const JOINING_NETWORK: u8 = 1;
const JOINED_NETWORK: u8 = 2;
const JOINED_NETWORK_NO_PARENT: u8 = 3;
/// How long after the radio starts a router's wiring is first looked at:
/// nlclient has saved what it found by then.
const WIRING_SAVED: Duration = Duration::from_secs(120);
/// Whether nestlocal has asked a router to rejoin as an end device since it
/// started: a unit no parent takes as one goes back to routing.
static DEMOTED: AtomicBool = AtomicBool::new(false);
/// UTCTime's zero, 2000-01-01 UTC, in seconds since 1970.
const ZIGBEE_EPOCH: u64 = 946_684_800;
const NO_TIME: u32 = 0xFFFF_FFFF;
/// The Time cluster's Time (UTCTime) and LocalTime (uint32, seconds since
/// 2000 in local time) attributes.
const TIME_ATTRIBUTE: u16 = 0x0000;
const LOCAL_TIME: u16 = 0x0007;

#[derive(Default)]
struct PairingAttempt {
    /// A menu request's end.
    deadline: Option<Instant>,
    /// The end of looking for a network unasked (JOIN_WINDOW).
    unasked: Option<Instant>,
    stopped: bool,
}
impl PairingAttempt {
    fn begin(&mut self, now: Instant, request_age: Duration) {
        self.deadline = Some(now + Duration::from_secs(30).saturating_sub(request_age));
        self.unasked = None;
        self.stopped = false;
    }
    /// Looks for a network unasked, for JOIN_WINDOW from `now`.
    fn look(&mut self, now: Instant) {
        self.unasked = Some(now + JOIN_WINDOW);
        self.stopped = false;
    }
    fn expired(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|end| now >= end)
    }
    /// The window for looking unasked has passed, with no request since.
    fn looked_long_enough(&self, now: Instant) -> bool {
        self.deadline.is_none() && self.unasked.is_some_and(|end| now >= end)
    }
    fn timeout(&mut self) {
        self.deadline = None;
        self.unasked = None;
        self.stopped = true;
    }
}

/// Whether an attribute moved enough from its last report to report again:
/// the unit's own readings by thermostat/report.rs's steps (0.1 °C, 1 %),
/// in ZCL's hundredths, and the light by a tenth (10000 log10 1.1); the
/// battery is reported in whole percents already.
fn moved(cluster: u16, attribute: u16, before: &Value, after: &Value) -> bool {
    let step = match (cluster, attribute) {
        (THERMOSTAT, 0x0000) | (clusters::TEMPERATURE, 0x0000) => 10,
        (clusters::HUMIDITY, 0x0000) => 100,
        // About a tenth of the light, as occupancy.rs tells of it.
        (clusters::ILLUMINANCE, 0x0000) => 414,
        _ => return before != after,
    };
    match (before, after) {
        (Value::I16(b), Value::I16(a)) if *b != i16::MIN && *a != i16::MIN => {
            (i32::from(*a) - i32::from(*b)).abs() >= step
        }
        (Value::U16(b), Value::U16(a)) if *b != u16::MAX && *a != u16::MAX => {
            (i32::from(*a) - i32::from(*b)).abs() >= step
        }
        _ => before != after,
    }
}

/// Runs the unit on Zigbee, on a thread of its own, once it has reported
/// (its equipment decides what it offers); again after the radio fails, or
/// when equipment it reports later adds endpoints. `settings` is nlclient's
/// settings file, whose saved wiring decides the role a join takes.
pub fn start(bridge: Arc<Bridge>, store: PathBuf, settings: PathBuf) {
    // OTA downloads over Wi-Fi run on the caller's runtime.
    let runtime = tokio::runtime::Handle::try_current().ok();
    let spawned = std::thread::Builder::new().name("zigbee".into()).spawn(move || {
        // The radio starts once nlclient has said what the unit is; until then the
        // settings screen says what Zigbee waits for (liveness logs a long wait).
        if !reported(&bridge) {
            crate::nlclient::settings_ui::status("zigbee", "Waiting for the thermostat to report.");
        }
        while !reported(&bridge) {
            std::thread::sleep(Duration::from_secs(5));
        }
        let mut ota = ota::Ota::new(bridge.updates().cloned(), runtime);
        let mut nest = Nest::new(bridge);
        let changed = Arc::new(AtomicBool::new(true));
        let flag = changed.clone();
        nest.bridge.store.watch(move |_| flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.readings.on_change(move || flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.occupancy.on_change(move || flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.brightness.on_change(move || flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.band.on_change(move || flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.calibration.on_change(move || flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.power.on_change(move || flag.store(true, Ordering::Relaxed));
        let flag = changed.clone();
        nest.bridge.rounding.on_change(move || flag.store(true, Ordering::Relaxed));
        if let Some(sensor) = nest.bridge.sensor.get() {
            let flag = changed.clone();
            sensor.on_change(move || flag.store(true, Ordering::Relaxed));
        }
        if let Some(themes) = nest.bridge.themes() {
            let flag = changed.clone();
            themes.on_change(move || flag.store(true, Ordering::Relaxed));
        }
        let mut failed_install = None;
        let mut attempt = PairingAttempt::default();
        attempt.look(Instant::now());
        loop {
            match run(&nest, &mut ota, &store, &settings, &changed, &mut failed_install, &mut attempt) {
                // The radio takes endpoints only after a reset: start it again with them.
                Ok(()) => {
                    if let Some(endpoints) = nest.grown() {
                        nest.endpoints = endpoints;
                        logf!("zigbee: the unit's equipment changed; serving its new endpoints");
                    }
                    continue;
                }
                Err(e) => {
                    ota.offline();
                    logf!("zigbee: {e}");
                    crate::nlclient::settings_ui::status("zigbee", "Radio unavailable. Try again.");
                }
            }
            std::thread::sleep(JOIN_RETRY);
        }
    });
    if let Err(e) = spawned {
        logf!("zigbee: {e}");
    }
}

fn reported(bridge: &Bridge) -> bool {
    let buckets = bridge.buckets();
    buckets.contains_key("device") && buckets.contains_key("shared")
}

/// Runs the radio until it fails (an error), or until it needs a reset (Ok):
/// to take the endpoints of equipment the unit reports, or to route again.
fn run(
    nest: &Nest,
    ota: &mut ota::Ota,
    store: &Path,
    settings: &Path,
    changed: &AtomicBool,
    failed_install: &mut Option<Instant>,
    attempt: &mut PairingAttempt,
) -> Result<(), String> {
    let (mut ezsp, stack) = open(failed_install)?;
    logf!("zigbee: radio up, EmberZNet {}.{}.{}.{}", stack >> 12, (stack >> 8) & 0xF, (stack >> 4) & 0xF, stack & 0xF);
    configure(&mut ezsp, nest)?;
    let mut up = match ezsp.command(id::NETWORK_INIT, &NETWORK_INIT_PARENT_INFO_IN_TOKEN.to_le_bytes())?.first() {
        Some(&status::SUCCESS) => {
            wait_for_network(&mut ezsp)? || {
                logf!("zigbee: leaving the network the radio could not resume");
                leave(&mut ezsp)?
            }
        }
        Some(&status::NOT_JOINED) => false,
        other => return Err(format!("networkInit: {other:02x?}")),
    };
    if !up {
        up = resume(&mut ezsp, store)?;
    }
    let mut polling = Polling::default();
    // The role on the network, and the network's channel, while on one.
    let mut joined = None;
    // While the unit's parent does not answer: finding one again.
    let mut orphan: Option<Orphan> = None;
    // When a router's wiring is next looked at, since boot.
    let mut next_wiring = since_boot() + WIRING_SAVED;
    if up {
        joined = Some(on_network(&mut ezsp, settings, &mut polling)?);
        keep(&mut ezsp, store);
    }
    let mut server = Server {
        sequence: 0,
        reported: BTreeMap::new(),
        next_full: Instant::now() + FIRST_REPORT,
        pending: false,
        week: Vec::new(),
        week_sending: Vec::new(),
        week_next: 0,
        boost_step: None,
        time_asked: None,
        next_time: since_boot() + FIRST_REPORT,
        time_retry: clock::RETRY,
        interview_until: None,
        in_flight: VecDeque::new(),
    };
    let mut asked = false;
    crate::nlclient::settings_ui::status(
        "zigbee",
        if up { "Paired" } else { "Not paired. Permit joining, then enable pairing." },
    );
    loop {
        if !up || orphan.is_some() {
            ota.offline();
        }
        let request_age = crate::nlclient::settings_ui::take_request_age("zigbee");
        if let Some(age) = request_age {
            let now = Instant::now();
            // Include time queued behind an existing scan or radio operation.
            attempt.begin(now, age);
            crate::nlclient::settings_ui::status("zigbee", "Pairing... permit joining on coordinator");
            logf!("zigbee: pairing requested from settings");
            beeper::beep();
            if up {
                off_network(&mut ezsp, &mut polling, &mut joined, &mut orphan)?;
                up = leave(&mut ezsp)?;
                let rejoin = Instant::now() + REJOIN_AFTER_LEAVE;
                while Instant::now() < rejoin {
                    pairing_progress(attempt.deadline);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            network::forget(store);
            asked = false;
        }
        if !up && attempt.stopped {
            // On no network and looking for none: the radio sleeps, once its
            // last callbacks are read.
            ezsp.sleep_between_exchanges(true);
            ezsp.rest()?;
            if ezsp.wait(Duration::from_millis(200)) {
                while ezsp.callback()?.is_some() {}
            }
            continue;
        }
        if !up {
            if attempt.looked_long_enough(Instant::now()) {
                attempt.timeout();
                logf!("zigbee: no network found; pairing from the settings menu looks again");
                crate::nlclient::settings_ui::status("zigbee", "Not paired. Permit joining, then enable pairing.");
                continue;
            }
            if attempt.expired(Instant::now()) {
                // End the actual radio attempt, not just its loading screen.
                leave(&mut ezsp)?;
                attempt.timeout();
                crate::nlclient::settings_ui::status("zigbee", "Pairing timed out. Permit joining and retry.");
                continue;
            }
            if !asked {
                logf!("zigbee: on no network: permit joining on the coordinator to pair");
                asked = true;
            }
            ezsp.sleep_between_exchanges(false);
            up = join(&mut ezsp, attempt.deadline, role::wanted(settings), &mut polling)?;
            if !up {
                let retry = attempt
                    .deadline
                    .map_or(Instant::now() + JOIN_RETRY, |end| end.min(Instant::now() + Duration::from_secs(1)));
                while Instant::now() < retry {
                    if std::path::Path::new(crate::nlclient::settings_ui::DIR).join("zigbee.request").exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                continue;
            }
            attempt.deadline = None;
            crate::nlclient::settings_ui::status("zigbee", "Paired successfully");
            server.interview_until = Some(Instant::now() + INTERVIEW);
            server.next_full = Instant::now() + FIRST_REPORT;
            server.next_time = since_boot() + FIRST_REPORT;
            server.time_retry = clock::RETRY;
            joined = Some(on_network(&mut ezsp, settings, &mut polling)?);
            keep(&mut ezsp, store);
        }
        if let (Some((Role::SleepyEndDevice, _)), None) = (joined, &orphan) {
            let now = Instant::now();
            let busy = ota::busy()
                || ezsp.awaiting_delivery(now, polling::DELIVERY)
                || ezsp.heard().is_some_and(|at| now.duration_since(at) < polling::FOLLOW_UP);
            polling.pace(&mut ezsp, busy)?;
        }
        // Asleep between fast polls, the radio would lose a command sent as one
        // ends; and the unit stays awake for them: they end on time.
        if !polling_fast() {
            ezsp.rest()?;
        }
        if ezsp.wait(Duration::from_millis(if polling_fast() { 100 } else { 1000 })) {
            while let Some(callback) = ezsp.callback()? {
                match callback.id {
                    id::STACK_STATUS_HANDLER if callback.params.first() == Some(&status::NETWORK_DOWN) => {
                        let state = Reader(&ezsp.command(id::NETWORK_STATE, &[])?).u8()?;
                        if let (Some((Role::SleepyEndDevice, channel)), true) = (joined, parentless(state)) {
                            if orphan.is_none() {
                                logf!("zigbee: lost the parent (network state {state}); looking for one");
                                orphan = Some(orphaned(&mut ezsp, &mut polling, channel)?);
                            }
                            continue;
                        }
                        // A rejoin's, read once it is over: its result follows.
                        if state == JOINED_NETWORK {
                            continue;
                        }
                        logf!("zigbee: left the network (network state {state})");
                        off_network(&mut ezsp, &mut polling, &mut joined, &mut orphan)?;
                        network::forget(store);
                        up = false;
                        asked = false;
                        attempt.look(Instant::now());
                        crate::nlclient::settings_ui::status("zigbee", "Network disconnected");
                    }
                    id::STACK_STATUS_HANDLER
                        if callback.params.first() == Some(&status::NETWORK_UP) && orphan.is_some() =>
                    {
                        orphan = None;
                        let node = Reader(&ezsp.command(id::GET_NODE_ID, &[])?).u16()?;
                        logf!("zigbee: rejoined as {node:#06x}");
                        server.returned();
                        joined = Some(on_network(&mut ezsp, settings, &mut polling)?);
                        keep(&mut ezsp, store);
                    }
                    id::STACK_STATUS_HANDLER if orphan.is_some() => {
                        let state = Reader(&ezsp.command(id::NETWORK_STATE, &[])?).u8()?;
                        logf!(
                            "zigbee: rejoining: stack status {:#04x}, network state {state}",
                            callback.params.first().copied().unwrap_or(0xFF)
                        );
                        // A rejoin that ended without a parent: the NCP may
                        // sleep until the next.
                        ezsp.sleep_between_exchanges(state != JOINING_NETWORK);
                    }
                    id::POLL_COMPLETE_HANDLER => {
                        let s = callback.params.first().copied().unwrap_or(0xFF);
                        if let (Some((Role::SleepyEndDevice, channel)), None, true) =
                            (joined, &orphan, polling.parent_lost(s, since_boot()))
                        {
                            logf!("zigbee: polls of the parent failing (status {s:#04x}); looking for a parent");
                            // The stack counts itself joined for hours more:
                            // only a rejoin finds another.
                            let mut lost = orphaned(&mut ezsp, &mut polling, channel)?;
                            lost.tick(&mut ezsp, since_boot())?;
                            orphan = Some(lost);
                        }
                    }
                    _ => server.callback(&mut ezsp, nest, ota, callback)?,
                }
            }
        }
        if orphan.as_ref().is_some_and(|o| o.due(since_boot())) {
            // The stack may have its parent back by itself, or be finding
            // one, which a rejoin may not interrupt.
            match Reader(&ezsp.command(id::NETWORK_STATE, &[])?).u8()? {
                JOINED_NETWORK => {
                    orphan = None;
                    logf!("zigbee: the parent answers again");
                    server.returned();
                    joined = Some(on_network(&mut ezsp, settings, &mut polling)?);
                }
                JOINING_NETWORK => {
                    ezsp.sleep_between_exchanges(false);
                }
                state => {
                    if let Some(orphan) = &mut orphan {
                        if orphan.routes_again() {
                            logf!("zigbee: no parent took the unit as an end device: a router again");
                            return Ok(());
                        }
                        logf!("zigbee: network state {state}");
                        ezsp.sleep_between_exchanges(false);
                        orphan.tick(&mut ezsp, since_boot())?;
                    }
                }
            }
        }
        let look = since_boot() >= next_wiring && !ota::busy();
        if let (Some((Role::Router, channel)), None, true) = (joined, &orphan, look) {
            next_wiring = since_boot() + FULL_REPORT;
            if role::wanted(settings) == Role::SleepyEndDevice && !DEMOTED.swap(true, Ordering::Relaxed) {
                logf!("zigbee: a router with no C wire to power it: rejoining as a sleepy end device");
                orphan = Some(Orphan::demoted(&mut ezsp, channel, since_boot())?);
                joined = Some((Role::SleepyEndDevice, channel));
                // Whatever was on its way is lost.
                server.next_full = Instant::now();
            }
        }
        // On the network, with a parent where it needs one.
        let on = up && orphan.is_none();
        let reported = changed.swap(false, Ordering::Relaxed);
        if reported && nest.grown().is_some() {
            return Ok(());
        }
        let stepped = server.boost_step.is_some_and(|at| SystemTime::now() >= at);
        if on && (reported || stepped || server.pending) {
            server.report(&mut ezsp, nest, false)?;
        }
        if on && Instant::now() >= server.next_full {
            server.report(&mut ezsp, nest, true)?;
            keep(&mut ezsp, store);
            log_links(&mut ezsp, joined.map(|(role, _)| role));
        }
        if on && since_boot() >= server.next_time {
            server.ask_time(&mut ezsp)?;
        }
        if on {
            ota.poll(&mut ezsp)?;
        }
    }
}

/// Takes up the unit's role on the network it is on: a sleepy end device
/// polls its parent, and its NCP sleeps between exchanges; a router does
/// neither. Its role and the network's channel.
fn on_network(ezsp: &mut Ezsp, settings: &Path, polling: &mut Polling) -> Result<(Role, u8), String> {
    let (role, channel) = network::joined(ezsp)?;
    if (role, role::wanted(settings)) == (Role::SleepyEndDevice, Role::Router) {
        logf!("zigbee: on the network as a {role}, where the wiring can power a router: pairing again joins as one");
    }
    match role {
        Role::SleepyEndDevice => {
            logf!("zigbee: a sleepy end device: no C wire, so the radio sleeps between polls of its parent");
            ezsp.sleep_between_exchanges(true);
        }
        Role::Router => {
            polling.stop(ezsp)?;
            ezsp.sleep_between_exchanges(false);
        }
    }
    Ok((role, channel))
}

/// A sleepy end device that lost its parent: it stops polling, and its NCP
/// stays awake while the stack rejoins, since a deep-sleeping NCP wakes for
/// its own timers (its polls) and not for the stack's, which a rejoin runs
/// on; between rejoins it sleeps again.
fn orphaned(ezsp: &mut Ezsp, polling: &mut Polling, channel: u8) -> Result<Orphan, String> {
    polling.stop(ezsp)?;
    ezsp.sleep_between_exchanges(false);
    Ok(Orphan::new(channel, since_boot()))
}

/// Leaves the role the unit had on its network, before it leaves it or once
/// it has.
fn off_network(
    ezsp: &mut Ezsp,
    polling: &mut Polling,
    joined: &mut Option<(Role, u8)>,
    orphan: &mut Option<Orphan>,
) -> Result<(), String> {
    *joined = None;
    *orphan = None;
    polling.stop(ezsp)?;
    ezsp.sleep_between_exchanges(false);
    Ok(())
}

/// Whether a network state (EmberNetworkStatus) has the unit joined but with
/// no parent, or rejoining one: a network down that is not a leave.
fn parentless(state: u8) -> bool {
    matches!(state, JOINING_NETWORK | JOINED_NETWORK_NO_PARENT)
}

/// Puts back the network kept on the unit, if it is this radio's.
fn resume(ezsp: &mut Ezsp, store: &Path) -> Result<bool, String> {
    let Some(saved) = network::load(store) else {
        return Ok(false);
    };
    if saved.eui64 != network::eui64(ezsp)? {
        logf!("zigbee: {} holds another radio's network: not resumed", store.display());
        return Ok(false);
    }
    logf!("zigbee: resuming the network kept on the unit (PAN {:#06x}, channel {})", saved.pan_id, saved.channel);
    if let Err(e) = network::restore(ezsp, &saved, TX_POWER_DBM) {
        logf!("zigbee: resuming: {e}");
        return Ok(false);
    }
    wait_for_network(ezsp)
}

/// Keeps the network on the unit, as it is now.
fn keep(ezsp: &mut Ezsp, store: &Path) {
    let kept = network::take(ezsp).and_then(|saved| match network::load(store) {
        Some(old) if old == saved => Ok(()),
        _ => network::save(store, &saved),
    });
    if let Err(e) = kept {
        logf!("zigbee: keeping the network: {e}");
    }
}

/// Logs the unit's neighbours on one line: each one's short ID, the average
/// LQI of what the unit hears from it, and the link costs of hearing it and
/// of it hearing the unit (1 best, 7 worst; out cost 0: it has not said). An
/// end device has only its parent.
fn log_links(ezsp: &mut Ezsp, role: Option<Role>) {
    if role == Some(Role::SleepyEndDevice) {
        // getParentChildParameters: the child count, the parent's EUI64 and
        // short ID.
        let parent = ezsp.command(id::GET_PARENT_CHILD_PARAMETERS, &[]).and_then(|answer| {
            let mut r = Reader(&answer);
            r.bytes(9)?;
            r.u16()
        });
        match parent {
            Ok(node) => logf!("zigbee: parent {node:#06x}; the host has woken the radio {} times", ezsp.wakes()),
            Err(e) => logf!("zigbee: reading the parent: {e}"),
        }
        return;
    }
    let links = (|| {
        let count = Reader(&ezsp.command(id::NEIGHBOR_COUNT, &[])?).u8()?;
        let mut links = Vec::new();
        for index in 0..count {
            let answer = ezsp.command(id::GET_NEIGHBOR, &[index])?;
            let mut r = Reader(&answer);
            if r.u8()? == status::SUCCESS {
                let n = Neighbor::read(&mut r)?;
                links.push(format!("{:#06x} LQI {} cost {}/{}", n.node, n.lqi, n.in_cost, n.out_cost));
            }
        }
        Ok::<_, String>(links)
    })();
    match links {
        Ok(links) if links.is_empty() => logf!("zigbee: links: no neighbours"),
        Ok(links) => logf!("zigbee: links (in/out cost): {}", links.join(", ")),
        Err(e) => logf!("zigbee: reading the neighbours: {e}"),
    }
}

/// The radio, running nestlocal's firmware: installed first if it runs
/// another, unless an install was just tried and the radio stayed silent.
fn open(failed_install: &mut Option<Instant>) -> Result<(Ezsp, u16), String> {
    radio::stop_wpantund();
    let e = match ours() {
        Ok(radio) => return Ok(radio),
        Err(e) => e,
    };
    if failed_install.is_some_and(|t| t.elapsed() < INSTALL_RETRY) {
        return Err(e);
    }
    logf!("zigbee: {e}");
    radio::install()
        .and_then(|()| ours())
        .inspect(|_| *failed_install = None)
        .inspect_err(|_| *failed_install = Some(Instant::now()))
}

/// The radio, if it runs this nestlocal's firmware (or any, when it carries none).
fn ours() -> Result<(Ezsp, u16), String> {
    let (mut ezsp, stack) = Ezsp::start()?;
    let Some(wanted) = radio::version() else {
        return Ok((ezsp, stack));
    };
    let info = ezsp.command(id::GET_XNCP_INFO, &[])?;
    let running = match info.as_slice() {
        [status::SUCCESS, _, _, low, high] => Some(u16::from_le_bytes([*low, *high])),
        _ => None,
    };
    match running {
        Some(version) if version == wanted => Ok((ezsp, stack)),
        Some(version) => Err(format!("the radio runs firmware version {version}, not {wanted}")),
        None => Err("the radio runs a firmware without a version".into()),
    }
}

/// The stack's sizes and the radio's power, then the endpoint and the
/// policies: configuration comes before anything else.
fn configure(ezsp: &mut Ezsp, nest: &Nest) -> Result<(), String> {
    ezsp.command(id::SET_MANUFACTURER_CODE, &zcl::MANUFACTURER_CODE.to_le_bytes())?;
    const STACK_PROFILE: u8 = 0x0C;
    const SECURITY_LEVEL: u8 = 0x0D;
    const TX_POWER_MODE: u8 = 0x17;
    const BINDING_TABLE_SIZE: u8 = 0x04;
    const APS_UNICAST_MESSAGE_COUNT: u8 = 0x03;
    // The coordinator binds each of the unit's clusters to itself, and a full
    // report is a message for each.
    let tx_power_mode = crate::device::radio()?.tx_power_mode;
    let configuration = [
        (STACK_PROFILE, 2),
        (SECURITY_LEVEL, 5),
        (TX_POWER_MODE, tx_power_mode),
        (BINDING_TABLE_SIZE, 16),
        (APS_UNICAST_MESSAGE_COUNT, 20),
    ];
    for (config, value) in configuration {
        let mut params = vec![config];
        params.extend(value.to_le_bytes());
        ezsp.expect(id::SET_CONFIGURATION_VALUE, &params).map_err(|e| format!("configuration {config:#04x}: {e}"))?;
    }
    for e in &nest.endpoints {
        // The thermostat's endpoint is the Time client that asks for the time,
        // and the OTA Upgrade client that takes updates.
        let clients: &[u16] = if e.id == THERMOSTAT_ENDPOINT { &[TIME, ota::CLUSTER] } else { &[] };
        let mut endpoint = vec![e.id];
        endpoint.extend(PROFILE_HA.to_le_bytes());
        endpoint.extend(e.device.to_le_bytes());
        endpoint.extend([1, e.clusters.len() as u8, clients.len() as u8]); // device version, server and client cluster counts
        e.clusters.iter().chain(clients).for_each(|c| endpoint.extend(c.to_le_bytes()));
        ezsp.expect(id::ADD_ENDPOINT, &endpoint)?;
    }
    const BINDING_MODIFICATION: u8 = 0x01;
    const ALLOW_BINDING_MODIFICATION: u8 = 0x11;
    ezsp.expect(id::SET_POLICY, &[BINDING_MODIFICATION, ALLOW_BINDING_MODIFICATION])
}

/// Joins the strongest network that permits joining, as `role`, the way a
/// Zigbee 3.0 device does: the global link key, then the network key from
/// the trust centre, encrypted, then a trust-centre link key of the unit's
/// own (update_trust_center_link_key). False when none permits joining, or
/// when the unit left again.
fn join(ezsp: &mut Ezsp, ui_deadline: Option<Instant>, role: Role, polling: &mut Polling) -> Result<bool, String> {
    const HAVE_PRECONFIGURED_KEY: u16 = 0x0100;
    const REQUIRE_ENCRYPTED_KEY: u16 = 0x0800;
    const TRUST_CENTER_GLOBAL_LINK_KEY: u16 = 0x0004;
    let mut security =
        (HAVE_PRECONFIGURED_KEY | REQUIRE_ENCRYPTED_KEY | TRUST_CENTER_GLOBAL_LINK_KEY).to_le_bytes().to_vec();
    security.extend(GLOBAL_LINK_KEY);
    security.extend([0; 16]); // no network key yet
    security.push(0); // its sequence number
    security.extend([0; 8]); // the trust centre's EUI64: whichever
    ezsp.expect(id::SET_INITIAL_SECURITY_STATE, &security)?;
    const EXTENDED_SECURITY_BITMASK: u8 = 0x0A;
    const JOINER_GLOBAL_LINK_KEY: u16 = 0x0010;
    let mut value = vec![EXTENDED_SECURITY_BITMASK, 2];
    value.extend(JOINER_GLOBAL_LINK_KEY.to_le_bytes());
    ezsp.expect(id::SET_VALUE, &value)?;

    // An active scan of channels 11-26.
    const ACTIVE_SCAN: u8 = 0x01;
    let mut scan = vec![ACTIVE_SCAN];
    scan.extend(0x07FF_F800u32.to_le_bytes());
    scan.push(3); // about 120 ms a channel
    ezsp.expect(id::START_SCAN, &scan)?;
    let mut found: Option<(Network, u8)> = None;
    // By PAN and channel: its stack profile, the beacons heard, those
    // permitting joins, and the strongest signal (dBm).
    let mut heard: BTreeMap<(u16, u8), (u8, u32, u32, i8)> = BTreeMap::new();
    let deadline = ui_deadline
        .map_or(Instant::now() + Duration::from_secs(15), |end| end.min(Instant::now() + Duration::from_secs(15)));
    'scan: while Instant::now() < deadline {
        pairing_progress(ui_deadline);
        if !ezsp.wait(Duration::from_secs(1)) {
            continue;
        }
        while let Some(callback) = ezsp.callback()? {
            match callback.id {
                id::NETWORK_FOUND_HANDLER => {
                    let mut r = Reader(&callback.params);
                    let network = Network::read(&mut r)?;
                    let (lqi, rssi) = (r.u8()?, r.u8()? as i8);
                    let pan = heard.entry((network.pan_id, network.channel)).or_insert((
                        network.stack_profile,
                        0,
                        0,
                        i8::MIN,
                    ));
                    pan.1 += 1;
                    pan.2 += u32::from(network.allowing_join);
                    pan.3 = pan.3.max(rssi);
                    if network.allowing_join
                        && network.stack_profile == 2
                        && found.as_ref().is_none_or(|(_, best)| lqi > *best)
                    {
                        found = Some((network, lqi));
                    }
                }
                // Per-channel errors come this way too; success is the end.
                id::SCAN_COMPLETE_HANDLER if callback.params.get(1) == Some(&status::SUCCESS) => break 'scan,
                _ => {}
            }
        }
    }
    for ((pan_id, channel), (profile, beacons, permitting, rssi)) in heard {
        logf!(
            "zigbee: found PAN {pan_id:#06x} on channel {channel} (stack profile {profile}): {beacons} beacons, \
             {permitting} permitting joins, strongest {rssi} dBm"
        );
    }
    let Some((network, lqi)) = found else {
        return Ok(false);
    };
    logf!("zigbee: joining PAN {:#06x} on channel {} (LQI {lqi}) as a {role}", network.pan_id, network.channel);
    let mut params = vec![role.node_type()];
    params.extend(network.extended_pan_id);
    params.extend(network.pan_id.to_le_bytes());
    params.push(TX_POWER_DBM as u8);
    params.push(network.channel);
    params.push(0); // join method: MAC association
    params.extend(0u16.to_le_bytes()); // network manager
    params.push(network.update_id);
    params.extend(0u32.to_le_bytes()); // channels: the stack's
    ezsp.expect(id::JOIN_NETWORK, &params)?;
    if !wait_for_network_until(ezsp, ui_deadline)? {
        return Ok(false);
    }
    // An end device hears the trust centre's answers through its parent:
    // it polls for them.
    if role == Role::SleepyEndDevice {
        polling.pace(ezsp, true)?;
    }
    update_trust_center_link_key(ezsp)
}

/// What a zigbeeKeyEstablishmentHandler status means for the exchange of
/// the global link key for the unit's own (EmberKeyStatus).
#[derive(Debug, PartialEq)]
enum KeyExchange {
    /// Not the end of the exchange: the trust centre sent a key, which is
    /// still to be verified (0x03), or a status before that. Every exchange
    /// ends with one of the others.
    Pending,
    /// The trust centre verified the key: the unit's own from now on.
    Verified,
    /// The trust centre predates Zigbee 3.0 (R21) and has no key to give:
    /// the global key stays.
    PreR21,
    Failed,
}

fn key_exchange(status: u8) -> KeyExchange {
    const TRUST_CENTER_LINK_KEY_ESTABLISHED: u8 = 0x03;
    const TRUST_CENTER_IS_PRE_R21: u8 = 0x1E;
    const VERIFY_LINK_KEY_SUCCESS: u8 = 0x65;
    match status {
        ..=TRUST_CENTER_LINK_KEY_ESTABLISHED => KeyExchange::Pending,
        VERIFY_LINK_KEY_SUCCESS => KeyExchange::Verified,
        TRUST_CENTER_IS_PRE_R21 => KeyExchange::PreR21,
        _ => KeyExchange::Failed,
    }
}

/// Exchanges the global link key for one of the unit's own, as a Zigbee 3.0
/// device does once joined (Base Device Behavior, and Silabs' network
/// steering): the stack reads the trust centre's stack revision from its
/// node descriptor, and only from an R21 or later one asks for a key and
/// verifies it. With a trust centre older than R21, or one that refuses or
/// never finishes the exchange, the unit stays on the network with the
/// global key: leaving would have it join again and fail alike, each time
/// the join is retried. Callbacks for others, such as the coordinator's
/// first questions, are put back for the server. False when the network
/// went down during the exchange.
fn update_trust_center_link_key(ezsp: &mut Ezsp) -> Result<bool, String> {
    /// bdbcTCLinkKeyExchangeAttemptsMax: for each of the node descriptor,
    /// key request and key verification.
    const ATTEMPTS: u8 = 3;
    /// How long the whole exchange may take: longer than the stack's
    /// attempts at each step, which end in a final status.
    const EXCHANGE: Duration = Duration::from_secs(30);
    if let Err(e) = ezsp.expect(id::UPDATE_TC_LINK_KEY, &[ATTEMPTS]) {
        logf!("zigbee: asking the trust centre for a link key: {e}; keeping the global link key");
        return Ok(true);
    }
    let deadline = Instant::now() + EXCHANGE;
    let mut others = Vec::new();
    let outcome = 'exchange: loop {
        if Instant::now() >= deadline {
            break None;
        }
        if !ezsp.wait(Duration::from_secs(1)) {
            continue;
        }
        while let Some(callback) = ezsp.callback()? {
            match callback.id {
                id::ZIGBEE_KEY_ESTABLISHMENT_HANDLER => {
                    let mut r = Reader(&callback.params);
                    let (_partner, status) = (r.bytes(8)?, r.u8()?);
                    match key_exchange(status) {
                        KeyExchange::Pending => logf!("zigbee: link key exchange: status {status:#04x}"),
                        done => break 'exchange Some((done, status)),
                    }
                }
                id::STACK_STATUS_HANDLER if callback.params.first() == Some(&status::NETWORK_DOWN) => {
                    logf!("zigbee: left the network during the link key exchange");
                    return Ok(false);
                }
                _ => others.push(callback),
            }
        }
    };
    match outcome {
        Some((KeyExchange::Verified, _)) => logf!("zigbee: the trust centre gave the unit a link key of its own"),
        Some((KeyExchange::PreR21, _)) => {
            logf!("zigbee: the trust centre predates Zigbee 3.0: keeping the global link key")
        }
        Some((_, status)) => {
            logf!(
                "zigbee: the trust centre link key exchange failed (status {status:#04x}); keeping the global link key"
            )
        }
        None => logf!("zigbee: the trust centre did not finish the link key exchange; keeping the global link key"),
    }
    ezsp.hold(others);
    Ok(true)
}

/// Leaves the network the radio is on, or forgets one it kept but cannot
/// resume (or what Nest's own firmware left in its storage), to join afresh.
/// False: not on a network.
fn leave(ezsp: &mut Ezsp) -> Result<bool, String> {
    ezsp.command(id::LEAVE_NETWORK, &[])?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ezsp.wait(Duration::from_secs(1)) {
            while let Some(callback) = ezsp.callback()? {
                if callback.id == id::STACK_STATUS_HANDLER && callback.params.first() == Some(&status::NETWORK_DOWN) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(false)
}

/// Waits for the stack to say the network is up, or that it is not.
fn pairing_progress(deadline: Option<Instant>) {
    if let Some(end) = deadline {
        let seconds = end.saturating_duration_since(Instant::now()).as_secs();
        crate::nlclient::settings_ui::status("zigbee", &format!("Pairing... {seconds}s remaining"));
    }
}
fn wait_for_network(ezsp: &mut Ezsp) -> Result<bool, String> {
    wait_for_network_until(ezsp, None)
}
fn wait_for_network_until(ezsp: &mut Ezsp, ui_deadline: Option<Instant>) -> Result<bool, String> {
    let deadline = ui_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
    while Instant::now() < deadline {
        pairing_progress(ui_deadline);
        if !ezsp.wait(Duration::from_secs(1)) {
            continue;
        }
        while let Some(callback) = ezsp.callback()? {
            if callback.id == id::STACK_STATUS_HANDLER {
                match callback.params.first().copied() {
                    Some(status::NETWORK_UP) => {
                        let node = Reader(&ezsp.command(id::GET_NODE_ID, &[])?).u16()?;
                        logf!("zigbee: on the network as {node:#06x}");
                        return Ok(true);
                    }
                    Some(s) if s != status::NETWORK_DOWN => {
                        logf!("zigbee: joining failed (status {s:#04x})");
                        return Ok(false);
                    }
                    _ => {}
                }
            }
        }
    }
    logf!("zigbee: the network did not come up");
    Ok(false)
}

/// The thermostat's ZCL server side: answers, and reports. And its client
/// sides: the time, and OTA (ota.rs).
struct Server {
    sequence: u8,
    /// What was last reported, by endpoint, cluster and attribute.
    reported: BTreeMap<(u8, u16, u16), Value>,
    next_full: Instant,
    /// Reports the radio had no room for yet.
    pending: bool,
    /// The weekly schedule last sent, as its Get Weekly Schedule Responses.
    week: Vec<Vec<u8>>,
    /// The week being sent, and how many of its responses went out: a full
    /// REPORTS_IN_FLIGHT stops it partway, and the next round goes on from
    /// there.
    week_sending: Vec<Vec<u8>>,
    week_next: usize,
    /// When a running hot water boost's length next changes, stepping down
    /// or ending with no bucket changing: a report is due then. On the wall
    /// clock, as the boost's end is: it counts the time the unit sleeps.
    boost_step: Option<SystemTime>,
    /// The time read on its way: when it was sent (wall clock) and its sequence.
    time_asked: Option<(SystemTime, u8)>,
    /// When to ask for the time, since boot, and how long after a read that
    /// gets none: twice as long each time, as every such read costs a wake.
    next_time: Duration,
    time_retry: Duration,
    /// Until when the coordinator's interview after joining is logged.
    interview_until: Option<Instant>,
    /// When each report frame awaiting its delivery went out, oldest first.
    in_flight: VecDeque<Instant>,
}

impl Server {
    fn callback(&mut self, ezsp: &mut Ezsp, nest: &Nest, ota: &mut ota::Ota, callback: Callback) -> Result<(), String> {
        let interview = self.interview_until.is_some_and(|end| Instant::now() < end);
        match callback.id {
            id::INCOMING_MESSAGE_HANDLER => {}
            // Every message that did not arrive (no route, or no
            // acknowledgement from its destination), and during the
            // interview every one that did.
            id::MESSAGE_SENT_HANDLER => {
                let sent = Sent::read(&callback.params)?;
                if sent.tag == REPORT_TAG {
                    self.in_flight.pop_front();
                }
                if sent.status != status::SUCCESS {
                    logf!(
                        "zigbee: not delivered to {:#06x}, cluster {:#06x}: status {:#04x}",
                        sent.destination,
                        sent.aps.cluster,
                        sent.status
                    );
                } else if interview {
                    logf!(
                        "zigbee: interview: delivered to {:#06x}, cluster {:#06x}",
                        sent.destination,
                        sent.aps.cluster
                    );
                }
                return Ok(());
            }
            _ => return Ok(()),
        }
        let message = Incoming::read(&callback.params)?;
        if interview {
            logf!(
                "zigbee: interview: from {:#06x} (LQI {}, RSSI {} dBm), cluster {:#06x} to endpoint {} ({} bytes)",
                message.sender,
                message.lqi,
                message.rssi,
                message.aps.cluster,
                message.aps.destination_endpoint,
                message.payload.len()
            );
        }
        if message.aps.cluster == TIME && message.aps.destination_endpoint == THERMOSTAT_ENDPOINT {
            self.time_answer(nest, &message.payload);
        }
        let (endpoint, mut answers) = answer(nest, &message);
        if message.aps.cluster == ota::CLUSTER && message.aps.destination_endpoint == THERMOSTAT_ENDPOINT {
            ota.message(ezsp, (message.sender, message.aps.source_endpoint), &message.payload)?;
            answers.extend(ota.read(&message.payload));
        }
        let to = (message.sender, message.aps.source_endpoint);
        for answer in answers {
            // A read unanswered now is a failed read: wait briefly for room.
            let until = Instant::now() + ANSWER_RETRY;
            while !send(ezsp, to, endpoint, message.aps.cluster, &answer)? && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(())
    }

    /// Reports to the coordinator what changed, or everything; what the
    /// radio has no room for goes on the next round. The weekly schedule has
    /// no attributes: a change sends the week as Get Weekly Schedule
    /// Responses, which Zigbee2MQTT's converter takes as answers.
    fn report(&mut self, ezsp: &mut Ezsp, nest: &Nest, everything: bool) -> Result<(), String> {
        use zcl::Clusters as _;
        if everything {
            self.reported.clear();
            self.week.clear();
            self.week_sending.clear();
            self.week_next = 0;
            self.next_full = Instant::now() + FULL_REPORT;
        }
        self.pending = false;
        // A second past the step, so the length read is the new one.
        self.boost_step =
            nest.hot_water_boost_step().map(|left| SystemTime::now() + Duration::from_secs_f64(left + 1.0));
        for (endpoint, cluster, attributes) in nest.reported() {
            let changed: Vec<(u16, Value)> = attributes
                .iter()
                .filter_map(|&a| nest.read(endpoint, cluster, a).map(|v| (a, v)))
                .filter(|(a, v)| {
                    self.reported.get(&(endpoint, cluster, *a)).is_none_or(|last| moved(cluster, *a, last, v))
                })
                .collect();
            // As many attributes a frame as fit in it.
            let mut rest = changed.as_slice();
            while !rest.is_empty() {
                let fit = (1..=rest.len())
                    .take_while(|&n| zcl::report(0, cluster, &rest[..n]).len() <= zcl::MAX_FRAME)
                    .last()
                    .unwrap_or(1);
                if !self.room() {
                    self.pending = true;
                    return Ok(());
                }
                self.sequence = self.sequence.wrapping_add(1);
                let report = zcl::report(self.sequence, cluster, &rest[..fit]);
                if !send_tagged(ezsp, (COORDINATOR, COORDINATOR_ENDPOINT), endpoint, cluster, &report, REPORT_TAG)? {
                    self.pending = true;
                    return Ok(());
                }
                self.in_flight.push_back(Instant::now());
                for (a, v) in &rest[..fit] {
                    self.reported.insert((endpoint, cluster, *a), v.clone());
                }
                rest = &rest[fit..];
            }
        }
        for response in self.week_left(nest.week()) {
            if !self.room() {
                self.pending = true;
                return Ok(());
            }
            self.sequence = self.sequence.wrapping_add(1);
            let frame = zcl::server_command_out(self.sequence, GET_WEEKLY_SCHEDULE_RESPONSE, &response);
            let to = (COORDINATOR, COORDINATOR_ENDPOINT);
            if !send_tagged(ezsp, to, THERMOSTAT_ENDPOINT, THERMOSTAT, &frame, REPORT_TAG)? {
                self.pending = true;
                return Ok(());
            }
            self.in_flight.push_back(Instant::now());
            self.week_response_sent();
        }
        Ok(())
    }

    /// The responses of `week` still to send: all of a week not sent yet,
    /// the rest of one a round stopped partway, none of the week last sent.
    fn week_left(&mut self, week: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        if week == self.week {
            return Vec::new();
        }
        if week != self.week_sending {
            self.week_sending = week;
            self.week_next = 0;
            // Its responses replace days of the one last sent.
            self.week.clear();
        }
        if self.week_next >= self.week_sending.len() {
            self.week = self.week_sending.clone();
            return Vec::new();
        }
        self.week_sending[self.week_next..].to_vec()
    }

    /// One more response of the week week_left gave went out.
    fn week_response_sent(&mut self) {
        self.week_next += 1;
        if self.week_next == self.week_sending.len() {
            self.week = self.week_sending.clone();
        }
    }

    /// Whether another report frame may go out now (REPORTS_IN_FLIGHT); one
    /// whose delivery result never came stops counting after REPORT_EXPIRY.
    fn room(&mut self) -> bool {
        let now = Instant::now();
        while self.in_flight.front().is_some_and(|sent| now.duration_since(*sent) >= REPORT_EXPIRY) {
            self.in_flight.pop_front();
        }
        self.in_flight.len() < REPORTS_IN_FLIGHT
    }

    /// Reads the coordinator's Time and LocalTime attributes.
    fn ask_time(&mut self, ezsp: &mut Ezsp) -> Result<(), String> {
        self.sequence = self.sequence.wrapping_add(1);
        let request = zcl::read_request(self.sequence, &[TIME_ATTRIBUTE, LOCAL_TIME]);
        if !send(ezsp, (COORDINATOR, COORDINATOR_ENDPOINT), THERMOSTAT_ENDPOINT, TIME, &request)? {
            self.next_time = since_boot() + clock::RETRY;
            return Ok(());
        }
        self.time_asked = Some((SystemTime::now(), self.sequence));
        self.next_time = since_boot() + self.time_retry;
        self.time_retry = (2 * self.time_retry).min(clock::RECHECK);
        Ok(())
    }

    /// The unit is back on the network: a coordinator that gave no time is
    /// asked within a minute, and no more often however the parent comes and
    /// goes.
    fn returned(&mut self) {
        if self.time_retry > clock::RETRY {
            self.next_time = self.next_time.min(since_boot() + clock::RETRY);
            self.time_retry = clock::RETRY;
        }
    }

    /// Takes the coordinator's answer to ask_time, if `payload` is one:
    /// the time zone of LocalTime's offset from Time, and the time if it
    /// came promptly. True when it set the clock.
    fn time_answer(&mut self, nest: &Nest, payload: &[u8]) -> bool {
        let Some((sequence, values)) = zcl::read_response(payload) else {
            return false;
        };
        let Some((asked, _)) = self.time_asked.take_if(|(_, s)| *s == sequence) else {
            return false;
        };
        let Some(Value::Utc(t)) = values.iter().find(|(id, _)| *id == TIME_ATTRIBUTE).map(|(_, v)| v) else {
            return false;
        };
        // NO_TIME, or the time of a coordinator whose own clock is not set.
        let time = ZIGBEE_EPOCH + u64::from(*t);
        if !clock_ready(time as i64) {
            return false;
        }
        if let Some(Value::U32(local)) = values.iter().find(|(id, _)| *id == LOCAL_TIME).map(|(_, v)| v) {
            self.take_zone(nest, *t, *local);
        }
        if !clock::answer(asked, UNIX_EPOCH + Duration::from_secs(time), "the Zigbee coordinator") {
            return false;
        }
        self.next_time = since_boot() + clock::RECHECK;
        self.time_retry = clock::RETRY;
        true
    }

    /// Sets the unit's time zone to one at local's offset from t, both as
    /// the coordinator read them, unless a zone came by name over MQTT.
    fn take_zone(&self, nest: &Nest, t: u32, local: u32) {
        if local == NO_TIME || nest.bridge.outdoor.has_named_zone() {
            return;
        }
        let offset = i64::from(local) - i64::from(t);
        let Some(zone) = clock::offset_zone(Path::new(clock::ZONEINFO), offset) else {
            return logf!("zigbee: no time zone keeps the coordinator's offset, {offset} s");
        };
        match nest.bridge.outdoor.set_offset_zone(&zone) {
            Ok(true) => logf!("zigbee: time zone {zone}"),
            Ok(false) => {}
            Err(e) => logf!("zigbee: time zone {zone}: {e}"),
        }
    }
}

/// The answers due to a message, and the endpoint they are from: a
/// broadcast or multicast gets no default response.
fn answer(nest: &Nest, message: &Incoming) -> (u8, Vec<Vec<u8>>) {
    // EmberIncomingMessageType: unicast, unicast reply; multicast, broadcast
    // and their loopbacks above.
    const UNICAST_REPLY: u8 = 0x01;
    let endpoint = match message.aps.destination_endpoint {
        0xFF => THERMOSTAT_ENDPOINT, // broadcast: the thermostat answers
        e => e,
    };
    if message.aps.profile != PROFILE_HA || !nest.endpoints.iter().any(|e| e.id == endpoint) {
        return (endpoint, Vec::new());
    }
    if message.aps.cluster == clusters::THEME_INSTALL
        && (message.kind > UNICAST_REPLY
            || message.sender != COORDINATOR
            || message.aps.destination_endpoint != THERMOSTAT_ENDPOINT
            || !zcl::is_manufacturer_specific(&message.payload))
    {
        return (endpoint, Vec::new());
    }
    let mut answers = zcl::serve_all(nest, endpoint, message.aps.cluster, &message.payload);
    answers.retain(|answer| message.kind <= UNICAST_REPLY || !zcl::is_default_response(answer));
    (endpoint, answers)
}

/// A ZCL frame from one of the unit's endpoints to a node's endpoint,
/// acknowledged and routed. False when the radio has no room for it yet.
fn send(ezsp: &mut Ezsp, to: (u16, u8), from: u8, cluster: u16, frame: &[u8]) -> Result<bool, String> {
    send_tagged(ezsp, to, from, cluster, frame, 0)
}

/// send, with a tag that messageSentHandler returns with the result.
fn send_tagged(
    ezsp: &mut Ezsp,
    (node, to): (u16, u8),
    from: u8,
    cluster: u16,
    frame: &[u8],
    tag: u8,
) -> Result<bool, String> {
    const DIRECT: u8 = 0x00;
    const RETRY: u16 = 0x0040;
    const ENABLE_ROUTE_DISCOVERY: u16 = 0x0100;
    let aps = Aps {
        profile: PROFILE_HA,
        cluster,
        source_endpoint: from,
        destination_endpoint: to,
        options: RETRY | ENABLE_ROUTE_DISCOVERY,
        ..Aps::default()
    };
    let mut params = vec![DIRECT];
    params.extend(node.to_le_bytes());
    aps.write(&mut params);
    params.push(tag);
    params.push(frame.len() as u8);
    params.extend_from_slice(frame);
    match ezsp.command(id::SEND_UNICAST, &params)?.first() {
        Some(&status::SUCCESS) => Ok(true),
        Some(&status::MAX_MESSAGE_LIMIT_REACHED | &status::NO_BUFFERS) => Ok(false),
        // Not delivered now (no route yet, say): the next report brings it.
        Some(s) => {
            logf!("zigbee: sending to {node:#06x}: status {s:#04x}");
            Ok(true)
        }
        None => Err("sendUnicast: empty answer".into()),
    }
}

#[cfg(test)]
mod pairing_tests {
    use super::*;
    #[test]
    fn menu_pairing_expires_and_stays_stopped_until_another_request() {
        let now = Instant::now();
        let mut attempt = PairingAttempt::default();
        attempt.begin(now, Duration::ZERO);
        assert!(!attempt.expired(now + Duration::from_secs(29)));
        assert!(attempt.expired(now + Duration::from_secs(30)));
        attempt.timeout();
        assert!(attempt.stopped);
        assert!(attempt.deadline.is_none());
        attempt.begin(now + Duration::from_secs(60), Duration::ZERO);
        assert!(!attempt.stopped);
        assert!(!attempt.expired(now + Duration::from_secs(89)));
        assert!(attempt.expired(now + Duration::from_secs(90)));
    }

    #[test]
    fn unasked_a_unit_looks_for_a_network_for_its_window_only() {
        let now = Instant::now();
        let mut attempt = PairingAttempt::default();
        attempt.look(now);
        assert!(!attempt.expired(now + Duration::from_secs(3600)), "no menu deadline");
        assert!(!attempt.looked_long_enough(now + JOIN_WINDOW - Duration::from_secs(1)));
        assert!(attempt.looked_long_enough(now + JOIN_WINDOW));
        attempt.timeout();
        assert!(attempt.stopped && !attempt.looked_long_enough(now + JOIN_WINDOW * 2));
        // A menu request looks again, on its own deadline.
        attempt.begin(now + JOIN_WINDOW * 2, Duration::ZERO);
        assert!(!attempt.stopped && !attempt.looked_long_enough(now + JOIN_WINDOW * 3));
    }

    #[test]
    fn time_queued_before_menu_request_is_handled_counts_towards_timeout() {
        let now = Instant::now();
        let mut attempt = PairingAttempt::default();
        attempt.begin(now, Duration::from_secs(20));
        assert!(!attempt.expired(now + Duration::from_secs(9)));
        assert!(attempt.expired(now + Duration::from_secs(10)));
        for age in [30, 45] {
            attempt.begin(now, Duration::from_secs(age));
            assert!(attempt.expired(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_exchange_ends_verified_or_with_a_pre_r21_trust_centre_and_fails_otherwise() {
        assert_eq!(key_exchange(0x03), KeyExchange::Pending);
        assert_eq!(key_exchange(0x01), KeyExchange::Pending);
        assert_eq!(key_exchange(0x65), KeyExchange::Verified);
        assert_eq!(key_exchange(0x1E), KeyExchange::PreR21);
        // Timeout, verification failures, no key from the trust centre.
        for status in [0x04, 0x64, 0x33, 0x08] {
            assert_eq!(key_exchange(status), KeyExchange::Failed, "{status:#04x}");
        }
    }

    #[test]
    fn readings_are_reported_again_only_past_their_step() {
        let temp = |a: u16, b: i16, c: i16| moved(clusters::TEMPERATURE, a, &Value::I16(b), &Value::I16(c));
        assert!(!temp(0x0000, 2213, 2222));
        assert!(temp(0x0000, 2213, 2223));
        assert!(temp(0x0000, i16::MIN, 2213), "a first reading");
        assert!(temp(0x0001, -2000, -1999), "not a reading");
        assert!(!moved(THERMOSTAT, 0x0000, &Value::I16(1820), &Value::I16(1811)));
        assert!(moved(THERMOSTAT, 0x0012, &Value::I16(1820), &Value::I16(1821)), "a setpoint");
        assert!(!moved(clusters::HUMIDITY, 0x0000, &Value::U16(4100), &Value::U16(4199)));
        assert!(moved(clusters::HUMIDITY, 0x0000, &Value::U16(4100), &Value::U16(4200)));
        assert!(moved(clusters::HUMIDITY, 0x0000, &Value::U16(u16::MAX), &Value::U16(4100)));
    }

    #[test]
    fn report_frames_in_flight_are_capped_and_stop_counting_without_a_result() {
        let mut server = Server {
            sequence: 0,
            reported: BTreeMap::new(),
            next_full: Instant::now(),
            pending: false,
            week: Vec::new(),
            week_sending: Vec::new(),
            week_next: 0,
            boost_step: None,
            time_asked: None,
            next_time: Duration::ZERO,
            time_retry: clock::RETRY,
            interview_until: None,
            in_flight: VecDeque::new(),
        };
        assert!(server.room());
        server.in_flight.extend([Instant::now(); REPORTS_IN_FLIGHT]);
        assert!(!server.room());
        server.in_flight.pop_front(); // a delivery result
        assert!(server.room());
        server.in_flight.push_back(Instant::now());
        assert!(!server.room());
        server.in_flight = [Instant::now() - REPORT_EXPIRY; REPORTS_IN_FLIGHT].into();
        assert!(server.room());
        assert!(server.in_flight.is_empty());
    }

    #[test]
    fn a_week_stopped_partway_goes_on_where_it_stopped() {
        let mut server = Server {
            sequence: 0,
            reported: BTreeMap::new(),
            next_full: Instant::now(),
            pending: false,
            week: Vec::new(),
            week_sending: Vec::new(),
            week_next: 0,
            boost_step: None,
            time_asked: None,
            next_time: Duration::ZERO,
            time_retry: clock::RETRY,
            interview_until: None,
            in_flight: VecDeque::new(),
        };
        let week: Vec<Vec<u8>> = (1..=5).map(|day| vec![day]).collect();
        // A round sends what REPORTS_IN_FLIGHT lets out, then stops.
        let round = |server: &mut Server, week: &[Vec<u8>]| {
            let left = server.week_left(week.to_vec());
            for _ in left.iter().take(REPORTS_IN_FLIGHT) {
                server.week_response_sent();
            }
            left
        };
        assert_eq!(round(&mut server, &week), week);
        assert_eq!(round(&mut server, &week), week[2..], "not from the start again");
        assert_eq!(round(&mut server, &week), week[4..]);
        assert!(round(&mut server, &week).is_empty(), "sent: nothing more");
        assert_eq!(server.week, week);
        // A changed week starts over, even one stopped partway.
        let changed: Vec<Vec<u8>> = (6..=9).map(|day| vec![day]).collect();
        assert_eq!(round(&mut server, &changed), changed);
        assert_eq!(round(&mut server, &week), week, "back to the week sent before it changed");
        // An empty week counts as sent.
        assert!(round(&mut server, &[]).is_empty());
        assert!(server.week.is_empty());
    }

    #[test]
    fn the_coordinators_time_sets_the_clock_when_it_is_the_answer_to_the_last_ask() {
        let nest = Nest::new(crate::thermostat::bridge::tests::test_bridge());
        let mut server = Server {
            sequence: 0,
            reported: BTreeMap::new(),
            next_full: Instant::now(),
            pending: false,
            week: Vec::new(),
            week_sending: Vec::new(),
            week_next: 0,
            boost_step: None,
            time_asked: Some((SystemTime::now(), 9)),
            next_time: Duration::ZERO,
            time_retry: clock::RETRY,
            interview_until: None,
            in_flight: VecDeque::new(),
        };
        // Now, as the coordinator would have it: the clock is not off, and
        // the answer counts.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let answer = |sequence: u8, t: u32| {
            let mut frame = vec![0x18, sequence, 0x01, 0x00, 0x00, 0x00, 0xE2];
            frame.extend(t.to_le_bytes());
            frame
        };
        assert!(!server.time_answer(&nest, &answer(8, (now - ZIGBEE_EPOCH) as u32)), "another sequence");
        assert!(server.time_asked.is_some());
        assert!(server.time_answer(&nest, &answer(9, (now - ZIGBEE_EPOCH) as u32)));
        assert!(server.time_asked.is_none());
        assert!(server.next_time > since_boot() + clock::RECHECK - Duration::from_secs(5));
        // No time in the answer, or asked nothing.
        server.time_asked = Some((SystemTime::now(), 10));
        assert!(!server.time_answer(&nest, &answer(10, NO_TIME)));
        server.time_asked = Some((SystemTime::now(), 11));
        assert!(!server.time_answer(&nest, &[0x18, 11, 0x01, 0x00, 0x00, 0x86]));
        assert!(!server.time_answer(&nest, &answer(12, 0)));
        // A coordinator whose clock starts in 2000, or in 1970.
        for (sequence, t) in [(14, 0), (15, 0u32.wrapping_sub(ZIGBEE_EPOCH as u32))] {
            server.time_asked = Some((SystemTime::now(), sequence));
            assert!(!server.time_answer(&nest, &answer(sequence, t)));
        }
        // One that waited too long is not trusted.
        server.time_asked = Some((SystemTime::now() - clock::ANSWER - Duration::from_secs(1), 13));
        assert!(!server.time_answer(&nest, &answer(13, (now - ZIGBEE_EPOCH) as u32)));
    }

    #[test]
    fn theme_transport_is_bounded_and_only_accepts_coordinator_manufacturer_unicast() {
        let mut nest = Nest::new(crate::thermostat::bridge::tests::test_bridge());
        // No themes enabled: the descriptor and capability read are absent.
        assert!(!nest.endpoints[0].clusters.contains(&clusters::THEME_INSTALL));
        let mut message = Incoming {
            kind: 0,
            aps: Aps {
                profile: PROFILE_HA,
                cluster: clusters::THEME_INSTALL,
                source_endpoint: COORDINATOR_ENDPOINT,
                destination_endpoint: THERMOSTAT_ENDPOINT,
                ..Aps::default()
            },
            lqi: 0xff,
            rssi: -40,
            sender: COORDINATOR,
            payload: vec![0x04, 0xd6, 0x10, 1, 0x00, 0, 0],
        };
        assert_eq!(answer(&nest, &message).1[0], [0x1c, 0xd6, 0x10, 1, 0x0b, 0, 0xc3]);

        // Exercise the wire and ZCL envelope without starting the on-device
        // installer (the common wire tests cover the worker).
        nest.endpoints[0].clusters.push(clusters::THEME_INSTALL);
        assert_eq!(answer(&nest, &message).1[0], [0x1c, 0xd6, 0x10, 1, 1, 0, 0, 0, 0x20, 1]);

        // Largest legal non-final PUSH: 8 protocol header + 65 data bytes.
        let mut request = vec![1, 7, 0, 0, 0, 0, 0, 0];
        request.extend_from_slice(&[0xab; 65]);
        let mut frame = vec![0x04, 0xd6, 0x10, 2, 0x02, 1, 0, 0x41, request.len() as u8];
        frame.extend_from_slice(&request);
        assert_eq!(frame.len(), zcl::MAX_FRAME);
        message.payload = frame;
        assert_eq!(answer(&nest, &message).1[0], [0x1c, 0xd6, 0x10, 2, 4, 0]);
        // A retransmitted write has the same acknowledgement.
        assert_eq!(answer(&nest, &message).1[0], [0x1c, 0xd6, 0x10, 2, 4, 0]);
        message.payload = vec![0x04, 0xd6, 0x10, 3, 0, 2, 0];
        let response = answer(&nest, &message).1.remove(0);
        assert_eq!(response, [0x1c, 0xd6, 0x10, 3, 1, 2, 0, 0, 0x41, 7, 1, 7, 0, 0, 0, 65, 0]);
        assert!(response.len() <= zcl::MAX_FRAME);

        message.sender = 0x1234;
        assert!(answer(&nest, &message).1.is_empty());
        message.sender = COORDINATOR;
        message.kind = 2;
        assert!(answer(&nest, &message).1.is_empty());
        message.kind = 0;
        message.aps.destination_endpoint = 0xff;
        assert!(answer(&nest, &message).1.is_empty());
        message.aps.destination_endpoint = THERMOSTAT_ENDPOINT;
        message.payload = vec![0x00, 3, 0, 0, 0];
        assert!(answer(&nest, &message).1.is_empty());
        message.payload = vec![0x04, 0xcd, 0xab, 3, 0, 0, 0];
        assert_eq!(answer(&nest, &message).1[0].last(), Some(&zcl::status::UNSUP_MANUF_GENERAL_COMMAND));
    }

    #[test]
    fn broadcasts_and_multicasts_get_answers_but_no_default_responses() {
        let nest = Nest::new(crate::thermostat::bridge::tests::test_bridge());
        let message = |kind: u8, payload: &[u8]| Incoming {
            kind,
            aps: Aps {
                profile: PROFILE_HA,
                cluster: clusters::THERMOSTAT,
                source_endpoint: 1,
                destination_endpoint: 0xFF,
                ..Aps::default()
            },
            lqi: 0xff,
            rssi: -40,
            sender: COORDINATOR,
            payload: payload.to_vec(),
        };
        let unknown = [0x01, 7, 0x04]; // a command the Thermostat cluster does not have
        let read = [0x00, 8, 0x00, 0x03, 0x00]; // AbsMinHeatSetpointLimit
        for kind in [0x00, 0x01] {
            assert_eq!(answer(&nest, &message(kind, &unknown)), (1, vec![vec![0x18, 7, 0x0B, 0x04, 0x81]]), "{kind}");
        }
        for kind in 0x02..=0x05 {
            assert_eq!(answer(&nest, &message(kind, &unknown)), (1, vec![]), "{kind}");
            assert_eq!(
                answer(&nest, &message(kind, &read)),
                (1, vec![vec![0x18, 8, 0x01, 0x03, 0x00, 0x00, 0x29, 0x84, 0x03]]),
                "{kind}"
            );
        }
    }
}
