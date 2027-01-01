//! Matter (-matter): the thermostat served on the local network to Home
//! Assistant, or any other Matter controller, beside MQTT or instead of it.
//!
//! It reads the same buckets and runs the same commands as the MQTT side
//! (Bridge::state, Bridge::apply), so both show and do the same. The unit
//! is already on its network (joined from its own menu), so it is
//! commissioned over IP or supported Bluetooth hardware with its passcode;
//! until it has a controller, its commissioning window is kept open. It uses the Matter test vendor and its
//! test attestation: controllers accept it as an uncertified device.
//!
//! It takes unfr0zen's updates from a controller's OTA provider (ota.rs);
//! its software version is unfr0zen's.
//!
//! rs-matter runs on a thread of its own, on its own executor; the store's
//! watcher wakes it to report changes to subscribed controllers.

mod answers;
mod attempt;
mod attestation;
mod ble;
mod boiler;
mod changes;
mod extras;
mod groups;
mod netifs;
mod netstore;
mod ota;
mod pairing;
mod resume;
mod schedules;
mod sensors;
mod srp;
mod switch_scenes;
mod switches;
mod theme_deploy;
mod thermostat;
mod thread;
mod time_zone;
pub mod timer;
#[cfg(target_os = "linux")]
mod udp;
pub mod wake_patterns;
mod water_heater;
mod wifi;

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use embassy_futures::select::select4;
use rs_matter::crypto::{default_crypto, Crypto};
use rs_matter::dm::clusters::decl::thermostat as thermostat_cluster;
use rs_matter::dm::clusters::decl::water_heater_management::ClusterHandler as _;
use rs_matter::dm::clusters::decl::water_heater_mode::ClusterHandler as _;
use rs_matter::dm::clusters::decl::{
    fan_control, fixed_label, illuminance_measurement, mode_select, occupancy_sensing, on_off, power_source,
    relative_humidity_measurement, temperature_measurement, thermostat_user_interface_configuration as ui_config,
    water_heater_management, water_heater_mode,
};
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::clusters::groups::GroupsHandler;
use rs_matter::dm::clusters::identify::{self, IdentifyAction, IdentifyHandler, IdentifyHooks};
use rs_matter::dm::clusters::ota_req::{ClusterHandler as _, OtaRequestorHandler};
use rs_matter::dm::clusters::scenes::{self, ScenesHandler, ScenesState};
use rs_matter::dm::clusters::time_sync::{ClusterHandler as _, TimeSyncHandler};
// Every cluster's handler trait, for their CLUSTER constants.
use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
use rs_matter::dm::clusters::decl::bridged_device_basic_information::{self, ClusterHandler as _};
use rs_matter::dm::clusters::decl::fan_control::ClusterHandler as _;
use rs_matter::dm::clusters::decl::fixed_label::ClusterHandler as _;
use rs_matter::dm::clusters::decl::illuminance_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::mode_select::ClusterHandler as _;
use rs_matter::dm::clusters::decl::occupancy_sensing::ClusterHandler as _;
use rs_matter::dm::clusters::decl::power_source::ClusterHandler as _;
use rs_matter::dm::clusters::decl::relative_humidity_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::temperature_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::thermostat::ClusterHandler as _;
use rs_matter::dm::clusters::decl::thermostat_user_interface_configuration::ClusterHandler as _;
use rs_matter::dm::clusters::net_comm::{NetworkType, Networks};
use rs_matter::dm::devices::{
    DEV_TYPE_AGGREGATOR, DEV_TYPE_BRIDGED_NODE, DEV_TYPE_FAN, DEV_TYPE_LIGHT_SENSOR, DEV_TYPE_MODE_SELECT,
    DEV_TYPE_OCCUPANCY_SENSOR, DEV_TYPE_OTA_REQUESTOR, DEV_TYPE_POWER_SOURCE, DEV_TYPE_ROOT_NODE, DEV_TYPE_THERMOSTAT,
};
use rs_matter::dm::endpoints;
use rs_matter::dm::AttrChangeNotifier;
use rs_matter::dm::HandlerContext;
use rs_matter::dm::{Async, AsyncHandler, DataModel, Dataver, DeviceType, EmptyHandler, Endpoint, Node, SemanticTag};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::pairing::DiscoveryCapabilities;
use rs_matter::persist::DirKvBlobStore;
use rs_matter::respond::DefaultResponder;
use rs_matter::sc::pase::{CommWindowState, Spake2pVerifierPassword, Spake2pVerifierPasswordRef};
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::MATTER_SOCKET_BIND_ADDR;
use rs_matter::utils::futures::Coalesce;
use rs_matter::{clusters, devices, BasicCommData, Matter, MATTER_PORT};
use serde_json::Value;

use crate::cloud::json::{number, sprint, truthy, Fields};
use crate::logf;
use crate::thermostat::bridge::{self, Bridge};
use crate::units::centi;

use extras::{
    Approach, Backplate, Battery, Display, ExternalTemperature, Fan, FanSchedule, FanTimer, HeatPump, HeatPumpSettings,
    HoldDuration, HotWaterBoost, Humidity, Labels, Light, LockRange, Motion, RemoteStatus, Screen, Switch, Switches,
    TemperatureSource,
};
use thermostat::{Equipment, Thermostat};

/// The endpoint the thermostat is on.
pub const THERMOSTAT: u16 = 1;

pub struct Settings {
    pub passcode: u32,
    pub discriminator: u16,
    /// Where the commissioning (fabrics, keys) is kept.
    pub storage: PathBuf,
    /// Enables Thread network commissioning and SRP alongside Wi-Fi discovery.
    pub thread: bool,
    /// Wi-Fi stays on. Else it is Thread that controllers reach the unit over.
    pub wifi: bool,
    /// nlclient's settings file, whose wiring decides the unit's role on its Thread network.
    pub wiring: PathBuf,
}

/// A passcode Matter accepts: 1 to 99999998, none of the trivial ones.
pub fn check_passcode(passcode: u32) -> Result<(), String> {
    let trivial = [11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777, 88888888, 12345678, 87654321];
    if !(1..=99_999_998).contains(&passcode) || trivial.contains(&passcode) {
        return Err(format!("{passcode} is not a passcode Matter accepts"));
    }
    Ok(())
}

/// The unit as the cluster handlers see it.
pub struct Nest {
    bridge: Arc<Bridge>,
    /// The change each bucket a Matter write changed is at: until the unit
    /// has that change, Matter reads the bucket as written, as a write's
    /// success means. Otherwise Matter, like MQTT and Zigbee, reads what the
    /// unit holds (`Bridge::buckets`).
    written: std::sync::Mutex<std::collections::BTreeMap<String, i64>>,
    /// The view every read takes while the unit reads many attributes at once: it takes a few ms to make.
    still: std::sync::Mutex<Option<Arc<View>>>,
    /// When the atomic writes that hold something (schedules.rs) have timed out.
    lapse: std::sync::Mutex<Option<embassy_time::Instant>>,
}

impl Nest {
    pub fn new(bridge: Arc<Bridge>) -> Self {
        Self { bridge, written: Default::default(), still: Default::default(), lapse: Default::default() }
    }

    /// The stand-in sensor's reading while it is fresh.
    pub fn external_reading(&self) -> Option<f64> {
        self.bridge.external_temperature()
    }

    /// The number of the status of the thermostat this one stands in for.
    pub fn remote_status(&self) -> usize {
        self.bridge.remote.get().map_or(0, |remote| remote.status())
    }

    /// The sensor regulating, when the unit has the external one.
    pub fn temperature_source(&self) -> Option<&'static str> {
        self.bridge.temperature_source()
    }

    /// The screen brightness as MQTT reports it: the percentage, and
    /// whether it is automatic.
    pub fn brightness(&self) -> (Option<i64>, bool) {
        let dev = self.bridge.buckets().get("device").cloned().unwrap_or_default();
        crate::nlclient::brightness::reported(&dev, self.bridge.brightness.shown())
    }

    /// The buckets and the computed state, as of now.
    pub fn view(&self) -> Arc<View> {
        if let Some(view) = &*self.still.lock().unwrap() {
            return view.clone();
        }
        let buckets = self.bridge.buckets_written(&self.written.lock().unwrap());
        let dev = buckets.get("device").cloned().unwrap_or_default();
        let sh = buckets.get("shared").cloned().unwrap_or_default();
        let state = self.bridge.state(&dev, &sh);
        Arc::new(View { dev, sh, state })
    }

    /// Keeps the view as it is now until `view_moves`.
    fn hold_view(&self) {
        let now = self.view();
        *self.still.lock().unwrap() = Some(now);
    }

    fn view_moves(&self) {
        *self.still.lock().unwrap() = None;
    }

    /// An atomic write holds something until `at`.
    fn lapses(&self, at: embassy_time::Instant) {
        let mut lapse = self.lapse.lock().unwrap();
        *lapse = (*lapse).max(Some(at));
    }

    /// Whether one may have timed out since the last call.
    fn lapsed(&self) -> bool {
        self.lapse.lock().unwrap().take_if(|at| *at <= embassy_time::Instant::now()).is_some()
    }

    /// Runs a command, as MQTT's set/<name> would.
    pub fn apply(&self, name: &str, arg: &str) -> Result<(), String> {
        let written = self.bridge.apply_written("matter", name, arg)?;
        self.written.lock().unwrap().extend(written);
        Ok(())
    }

    /// The unit's hot water schedule bucket, once nlclient has synced it.
    pub fn hot_water(&self) -> Option<Fields> {
        self.bridge.hot_water_schedule().map(|o| o.shown().clone())
    }

    /// The unit's schedule bucket, once nlclient has synced it.
    pub fn schedule(&self) -> Option<Fields> {
        self.bridge.configured_schedule().map(|o| o.shown().clone())
    }

    pub fn outdoor_temperature(&self) -> Option<f64> {
        self.bridge.outdoor.temperature()
    }

    fn reported(&self) -> bool {
        let buckets = self.bridge.buckets();
        buckets.contains_key("device") && buckets.contains_key("shared")
    }
}

pub struct View {
    dev: Fields,
    sh: Fields,
    state: Fields,
}

impl View {
    /// off, heat, cool or heat_cool.
    pub fn mode(&self) -> &str {
        self.state_str("mode")
    }

    pub fn state_str(&self, key: &str) -> &str {
        self.state.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn state_flag(&self, key: &str) -> bool {
        truthy(self.state.get(key))
    }

    pub fn shared_flag(&self, key: &str) -> bool {
        truthy(self.sh.get(key))
    }

    /// A temperature as MQTT gives it: the computed state's `key`.
    pub fn shown_centi(&self, key: &str) -> Option<i16> {
        number(self.state.get(key)).map(centi)
    }

    pub fn device_centi(&self, key: &str) -> Option<i16> {
        number(self.dev.get(key)).map(centi)
    }

    pub fn device_str(&self, key: &str) -> String {
        sprint(self.dev.get(key))
    }

    pub fn device_flag(&self, key: &str) -> bool {
        truthy(self.dev.get(key))
    }

    /// Whether the switch with this key is on.
    pub fn switch_on(&self, key: &str) -> bool {
        match key {
            "schedule_enabled" | "hold" | "stock_temperature_rounding" => self.state_flag(key),
            _ => bridge::switch_on(&self.dev, key),
        }
    }

    pub fn device_number(&self, key: &str) -> Option<f64> {
        number(self.dev.get(key))
    }
}

/// A command the unit's buckets refused, as a Matter status.
pub fn failed(_reason: String) -> Error {
    ErrorCode::ConstraintError.into()
}

// Stay awake until the service is operational and its pairing window is closed.
static SLEEP_BLOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
// An open exchange (a request, a report and its retransmits) holds the unit
// up: asleep halfway through, it answers nothing.
static EXCHANGE_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// When the next keep-alive report is due, since boot.
static KEEP_ALIVE_DUE: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);
static THREAD_REQUIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Until when the unit is on Wi-Fi for a controller that did not answer it over Thread, in seconds since boot.
static UNANSWERED_UNTIL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Whether a controller has not reached the unit over Thread for a while, which leaves it Wi-Fi.
pub fn off_thread() -> bool {
    let until = UNANSWERED_UNTIL.load(std::sync::atomic::Ordering::SeqCst);
    srp::missing() > THREAD_PATIENCE || timer::since_boot() < Duration::from_secs(until.into())
}

pub fn sleep_blocked() -> bool {
    SLEEP_BLOCKED.load(std::sync::atomic::Ordering::SeqCst)
        || ble::sleep_blocked()
        || ota::busy()
        || srp::giving()
        || exchange_open()
        || (THREAD_REQUIRED.load(std::sync::atomic::Ordering::SeqCst) && !crate::system::thread_sleep::ready())
}

/// Whether a Matter exchange is open, or about to be for a keep-alive report,
/// which holds the unit awake.
pub fn exchange_open() -> bool {
    EXCHANGE_OPEN.load(std::sync::atomic::Ordering::SeqCst)
        || report_due(*KEEP_ALIVE_DUE.lock().unwrap(), timer::since_boot())
}

/// When a report due in `due_in` is due: one that is late, when it was.
fn report_time(before: Option<Duration>, due_in: Option<Duration>, now: Duration) -> Option<Duration> {
    match due_in {
        Some(Duration::ZERO) => before.or(Some(now)),
        due_in => due_in.map(|due_in| now + due_in),
    }
}

/// Whether a report due at `due` needs the unit awake: from before the wake
/// for it until its exchange is open, if it opens.
fn report_due(due: Option<Duration>, now: Duration) -> bool {
    due.is_some_and(|due| now + 2 * KEEP_ALIVE_LEAD >= due && now <= due + 2 * KEEP_ALIVE_LEAD)
}

/// The max interval granted to every subscription: the spec's publisher limit,
/// which a publisher may grant whatever the subscriber asks for.
const SUBSCRIPTION_MAX_INTERVAL: u16 = 60 * 60;
/// How long after a start the controllers with a subscription are waited for.
const RESUME_LIMIT: Duration = Duration::from_secs(SUBSCRIPTION_MAX_INTERVAL as u64 - 5 * 60);

/// How long the unit may be off Thread, or call a controller there, before it is on Wi-Fi for its controllers.
const THREAD_PATIENCE: Duration = Duration::from_secs(60);
/// How long no controller may get a report over Thread before it is: one that starts again is back before.
const UNREACHED: Duration = Duration::from_secs(10 * 60);
/// How long it then stays there for one that did not answer.
const UNANSWERED: Duration = Duration::from_secs(24 * 3600);
/// How long Wi-Fi stays on after a pairing: the new controller reads all of the unit.
const PAIRED: Duration = Duration::from_secs(2 * 60);

/// The longest message and its answer take about 0.6 s over Thread, in milliseconds here.
const THREAD_ROUND_TRIP: u32 = 1000;

/// The first wait before Matter starts again after stopping, doubled on
/// each stop in a row up to the last.
const RESTART_WAIT: Duration = Duration::from_secs(30);
const RESTART_WAIT_MAX: Duration = Duration::from_secs(10 * 60);

/// Serves the unit over Matter, on a thread of its own, once it has
/// reported (its equipment decides what it offers); again after it stops.
pub fn start(settings: Settings, bridge: Arc<Bridge>) {
    THREAD_REQUIRED.store(settings.thread, std::sync::atomic::Ordering::SeqCst);
    let _ = log::set_logger(&LOG).map(|()| log::set_max_level(log::LevelFilter::Info));
    let spawned = std::thread::Builder::new().name("matter".into()).stack_size(16 << 20).spawn(move || {
        let nest = Arc::new(Nest::new(bridge));
        while !nest.reported() {
            std::thread::sleep(Duration::from_secs(5));
        }
        let changes = watch_changes(&nest.bridge);
        // Wakes a sleeping unit for its next keep-alive report: the unit's
        // timers stop while it sleeps (timer.rs), and WakeUp resumes them.
        let alarm =
            crate::system::wake::Alarm::new().map_err(|e| logf!("matter: no wake for keep-alive reports: {e}")).ok();
        let mut wait = RESTART_WAIT;
        loop {
            let started = std::time::Instant::now();
            let result = run(&settings, nest.clone(), &changes, alarm.as_ref());
            block_on_transport(ble::stop(), crate::device::current().bluez());
            // Not operational again until the next run says so.
            SLEEP_BLOCKED.store(true, std::sync::atomic::Ordering::SeqCst);
            EXCHANGE_OPEN.store(false, std::sync::atomic::Ordering::SeqCst);
            if let Some(alarm) = &alarm {
                let _ = alarm.set(None);
            }
            if started.elapsed() >= RESTART_WAIT_MAX {
                wait = RESTART_WAIT;
            }
            match result {
                Ok(true) => {
                    logf!("matter: the unit's equipment changed; serving its new endpoints");
                    continue;
                }
                Err(e) => logf!("matter: stopped: {e:?}; again in {} s", wait.as_secs()),
                Ok(false) => logf!("matter: stopped; again in {} s", wait.as_secs()),
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(RESTART_WAIT_MAX);
        }
    });
    if let Err(e) = spawned {
        logf!("matter: {e}");
    }
}

/// What wakes the reporting loop: `all` for changes that may reach anything,
/// `values` for those changes.rs narrows to what they reach.
struct Changes {
    all: async_channel::Receiver<()>,
    values: async_channel::Receiver<()>,
}

/// Register once so endpoint changes reuse the same subscription to thermostat state.
fn watch_changes(bridge: &Bridge) -> Changes {
    let (changed, all) = async_channel::bounded::<()>(1);
    let (valued, values) = async_channel::bounded::<()>(1);
    let readings = changed.clone();
    bridge.opentherm.on_change("matter", move || {
        let _ = readings.try_send(());
    });
    let paired = valued.clone();
    bridge.readings.on_change(move || {
        let _ = paired.try_send(());
    });
    let occupancy = valued.clone();
    let reading = valued.clone();
    let powered = changed.clone();
    let brightness = changed.clone();
    bridge.brightness.on_change(move || {
        let _ = brightness.try_send(());
    });
    let band = changed.clone();
    bridge.band.on_change(move || {
        let _ = band.try_send(());
    });
    let outdoor = valued.clone();
    bridge.outdoor.on_change(move || {
        let _ = outdoor.try_send(());
    });
    let offset = valued.clone();
    bridge.calibration.on_change(move || {
        let _ = offset.try_send(());
    });
    if let Some(themes) = bridge.themes() {
        let themes_changed = changed.clone();
        themes.on_change(move || {
            let _ = themes_changed.try_send(());
        });
    }
    bridge.power.on_change(move || {
        let _ = powered.try_send(());
    });
    if let Some(remote) = bridge.remote.get() {
        let status = changed.clone();
        remote.on_change(move || {
            let _ = status.try_send(());
        });
    }
    let rounding = changed.clone();
    bridge.rounding.on_change(move || {
        let _ = rounding.try_send(());
    });
    bridge.store.watch(move |_| {
        let _ = valued.try_send(());
    });
    bridge.occupancy.on_change(move || {
        let _ = occupancy.try_send(());
    });
    if let Some(sensor) = bridge.sensor.get() {
        sensor.on_change(move || {
            let _ = reading.try_send(());
        });
    }
    Changes { all, values }
}

/// When the unit was made, as Matter's YYYYMMDD: its U-Boot environment's
/// build_date (the gen 3's), else the start of the week its serial gives
/// (characters 9 to 12, WWYY, week 1 the one with 1 January, from Sunday).
fn manufacturing_date(serial: &str) -> String {
    let built = std::process::Command::new("fw_printenv").args(["-n", "build_date"]).output();
    let built =
        built.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    built
        .and_then(|date| chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok())
        .or_else(|| serial_week(serial))
        .map_or_else(|| "20150101".to_string(), |date| date.format("%Y%m%d").to_string())
}

fn serial_week(serial: &str) -> Option<chrono::NaiveDate> {
    use chrono::Datelike;
    let week: i64 = serial.get(8..10)?.parse().ok().filter(|w| (1..=53).contains(w))?;
    let year: i32 = serial.get(10..12)?.parse().ok()?;
    let first = chrono::NaiveDate::from_ymd_opt(2000 + year, 1, 1)?;
    let sunday = first - chrono::Duration::days(first.weekday().num_days_from_sunday().into());
    Some(sunday + chrono::Duration::weeks(week - 1))
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Serves the unit until an error, or until its equipment changes the node
/// (true).
fn run(
    settings: &Settings,
    nest: Arc<Nest>,
    changes: &Changes,
    alarm: Option<&crate::system::wake::Alarm>,
) -> Result<bool, Error> {
    if settings.thread {
        let controller = thread::Controller::new(crate::zigbee::role::wanted(&settings.wiring), &settings.storage);
        run_network(settings, nest, changes, alarm, thread::ThreadNetworks::new(), controller)
    } else {
        run_network(settings, nest, changes, alarm, wifi::WifiNetworks::new(), wifi::Controller::default())
    }
}

/// Woken this long before rs-matter's keep-alive deadline, shortly before
/// the earliest subscription's max interval runs out.
const KEEP_ALIVE_LEAD: Duration = Duration::from_secs(2);

/// The wall-clock time to wake at, seconds since 1970, for a keep-alive due
/// in `due_in`.
fn keep_alive_wake(due_in: Option<Duration>, unix_now: f64) -> Option<f64> {
    due_in.map(|due_in| unix_now + due_in.saturating_sub(KEEP_ALIVE_LEAD).as_secs_f64())
}

/// Whether the alarm has to move from `armed` to `wake`: the same deadline
/// read a moment later leaves it.
fn alarm_moved(armed: Option<f64>, wake: Option<f64>) -> bool {
    match (armed, wake) {
        (Some(armed), Some(wake)) => (armed - wake).abs() > 1.0,
        (armed, wake) => armed.is_some() != wake.is_some(),
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Before the interaction model starts, nothing is subscribed.
struct Unsubscribed;

impl AttrChangeNotifier for Unsubscribed {
    fn notify_attr_changed(&self, _: u16, _: u32, _: u32) {}
    fn notify_cluster_changed(&self, _: u16, _: u32) {}
    fn notify_endpoint_changed(&self, _: u16) {}
    fn notify_all_changed(&self) {}
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct BoilerEndpoints {
    telemetry: bool,
    dhw_target: bool,
    radiant_duration: bool,
    live_supply: bool,
}

/// What the node's endpoints are built from, as the unit reports it.
#[derive(Debug, PartialEq)]
struct Shape {
    boiler: BoilerEndpoints,
    has_fan: bool,
    equipment: Equipment,
    hot_water: bool,
    switches: Vec<Switch>,
    themes: bool,
    remote: bool,
    paired: bool,
    heat_pump: HeatPump,
    /// The maintenance band's endpoints (extras::bands).
    bands: Vec<u16>,
    /// The backplate takes an offset.
    offset: bool,
    /// The paired sensors' bridged endpoints (sensors.rs).
    sensors: Vec<u16>,
}

impl Shape {
    /// The endpoints it builds.
    fn endpoints(&self, thread: bool, external: bool) -> Vec<u16> {
        let all = endpoints_for(self, thread, external);
        all.iter().map(|e| e.id).collect()
    }

    /// Keep served endpoints until restart so controllers retain the thermostat's entities.
    /// A remote's equipment is that of the thermostat it follows, which its modes have to be.
    fn grows_into(&self, now: &Shape, thread: bool, external: bool) -> bool {
        if self == now {
            return false;
        }
        if now.remote && self.equipment != now.equipment {
            return true;
        }
        let served = self.endpoints(thread, external);
        let next = now.endpoints(thread, external);
        served.iter().all(|e| next.contains(e))
    }

    fn retain_boiler(mut self, known: &[u16]) -> Self {
        self.boiler.telemetry |= known.contains(&extras::BOILER_TEMPERATURES[0].0);
        self.boiler.dhw_target |= known.contains(&extras::DHW_TARGET);
        self.boiler.radiant_duration |= known.contains(&extras::RADIANT_DURATION);
        self.boiler.live_supply |= known.contains(&extras::LIVE_SUPPLY_LIMIT);
        if known.contains(&extras::TRUE_RADIANT) && !self.switches.contains(&extras::RADIANT_SWITCH) {
            self.switches.push(extras::RADIANT_SWITCH);
        }
        self
    }

    fn of(nest: &Nest) -> Self {
        let view = nest.view();
        let boiler = nest.bridge.opentherm.snapshot();
        Self {
            boiler: BoilerEndpoints {
                dhw_target: boiler.hot_water_limits(&view.dev).is_some(),
                radiant_duration: boiler.true_radiant(&view.dev) && bridge::radiant_hours(&view.dev).is_some(),
                telemetry: boiler.compatible(),
                live_supply: boiler.live_supply.is_some(),
            },
            has_fan: view.device_flag("has_fan"),
            equipment: Equipment::of(nest),
            hot_water: view.device_flag("has_hot_water_control"),
            switches: extras::switches(nest),
            themes: nest.bridge.themes().is_some(),
            remote: nest.bridge.remote.get().is_some(),
            paired: nest.bridge.has_sensor_endpoint(),
            heat_pump: HeatPump::of(nest),
            bands: extras::bands(nest),
            offset: nest.bridge.calibration.offered(),
            sensors: sensors::endpoints(nest),
        }
    }
}

/// The shape last served, in the storage directory.
const SHAPE_FILE: &str = "node-shape";

/// Bumps ConfigurationVersion when the node's endpoints differ from those
/// served before, as Matter asks, so controllers read its structure again;
/// whether it did. `endpoints` are the shape's on this network, which the
/// settings change too (Thread, the external temperature).
fn note_shape<S: rs_matter::persist::KvBlobStoreAccess>(
    matter: &Matter,
    kv: S,
    storage: &Path,
    network: &str,
    shape: &Shape,
    endpoints: &[u16],
) -> bool {
    let path = storage.join(SHAPE_FILE);
    let mut now = format!("{network} {shape:?} {endpoints:?}");
    // The theme endpoint also advertises the deployment clusters (2: with the
    // Unit Testing mailbox). Whenever they change, a node already serving
    // theme selection needs controllers to inspect it again.
    if shape.themes {
        now.push_str(" theme-deployment:2");
    }
    // Endpoints sharing a device type now also advertise the Descriptor
    // TagList feature and attribute (2: tags with a namespace and a label):
    // a node already serving them, with its endpoints otherwise unchanged,
    // needs controllers to read its descriptors again.
    now.push_str(" tag-list:2");
    // The 1.6 data model's revisions, without ThermostatProgrammingOperationMode
    // and the Fan Control Step command.
    now.push_str(" conformance:1");
    // The switches' Groups, Scenes Management and On/Off Lighting feature,
    // and the fan's Groups.
    now.push_str(" groups-scenes:1");
    // Controllers need to reread PartsList even when the endpoint IDs stay the same.
    now.push_str(" composition:1");
    // The root endpoint's Time Synchronization cluster has the TimeZone
    // feature: SetTimeZone and its attributes.
    now.push_str(" time-zone:1");
    if std::fs::read_to_string(&path).is_ok_and(|before| before == now) {
        return false;
    }
    if let Err(e) = matter.bump_configuration_version(kv, &Unsubscribed) {
        logf!("matter: configuration version: {e:?}");
        return false;
    }
    if let Err(e) = std::fs::write(&path, now) {
        logf!("matter: {}: {e}", path.display());
    }
    true
}

/// Gives Matter's NodeLabel, the name controllers show, the name the
/// install gave, and whether it took it. Bumping ConfigurationVersion stores
/// the basic information, the label with it, and has controllers read it again.
fn label_node<S: rs_matter::persist::KvBlobStoreAccess>(matter: &Matter, kv: S, label: &str) -> bool {
    if label.len() > 32 {
        logf!("matter: device name {label:?} is longer than Matter's 32 bytes");
        return false;
    }
    matter.with_state(|state| {
        let node_label = &mut state.basic_info_settings.node_label;
        node_label.clear();
        let _ = node_label.push_str(label); // fits: checked above
    });
    match matter.bump_configuration_version(kv, &Unsubscribed) {
        Ok(_) => {
            logf!("matter: device name {label:?}");
            true
        }
        Err(e) => {
            logf!("matter: device name {label:?}: {e:?}");
            false
        }
    }
}

/// BlueZ's zbus connection needs a Tokio reactor on Matter's own thread, the
/// same for every run of the service, which the connection outlives.
fn block_on_transport<F: std::future::Future>(future: F, bluez: bool) -> F::Output {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    if bluez {
        let build = || tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a Tokio runtime");
        RUNTIME.get_or_init(build).block_on(future)
    } else {
        futures_lite::future::block_on(future)
    }
}

/// Matter's socket, sending from the addresses the unit announces.
fn matter_socket(address: std::net::SocketAddr) -> std::io::Result<async_io::Async<std::net::UdpSocket>> {
    let socket = async_io::Async::<std::net::UdpSocket>::bind(address)?;
    #[cfg(target_os = "linux")]
    if let Err(e) = prefer_lasting_source(socket.get_ref()) {
        logf!("matter: cannot prefer the announced IPv6 address: {e}");
    }
    Ok(socket)
}

/// Has the kernel send from a lasting IPv6 address over a temporary one, which
/// Nest's kernels prefer (use_tempaddr 2). The unit announces only its lasting
/// ones (link_local): an answer from another address belongs to no connection
/// a firewall or the controller knows.
#[cfg(target_os = "linux")]
fn prefer_lasting_source(socket: &std::net::UdpSocket) -> std::io::Result<()> {
    set_ipv6(socket, libc::IPV6_ADDR_PREFERENCES, libc::IPV6_PREFER_SRC_PUBLIC)
}

#[cfg(target_os = "linux")]
fn set_ipv6(socket: &std::net::UdpSocket, option: libc::c_int, value: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the option's value is an int, which `value` is.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            option,
            (&raw const value).cast(),
            std::mem::size_of_val(&value) as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn prepare_storage(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

trait NetworkController {
    type Store: Networks;

    /// Whether the unit is a sleepy end device on its network.
    fn sleepy(&self) -> bool {
        false
    }

    /// Removes the radio's credentials, when Matter has no configured Thread network.
    async fn clear_dataset(&self) -> Result<(), Error> {
        Ok(())
    }

    fn root<'a>(
        &'a self,
        matter: &'a Matter<'a>,
        networks: netstore::Shared<'a, Self::Store>,
        rand: impl rand::Rng,
    ) -> impl AsyncHandler + 'a;
}

fn run_network<C: NetworkController>(
    settings: &Settings,
    nest: Arc<Nest>,
    changes: &Changes,
    alarm: Option<&crate::system::wake::Alarm>,
    networks: C::Store,
    controller: C,
) -> Result<bool, Error> {
    let attestation = attestation::of(crate::device::current().name);
    let installed = nest.bridge.updates().and_then(|u| u.installed()).unwrap_or("").to_string();
    let info: &'static BasicInfoConfig = Box::leak(Box::new(BasicInfoConfig {
        vid: crate::update::package::VENDOR,
        pid: attestation.product,
        hw_ver: crate::device::current().generation.into(),
        hw_ver_str: leak(crate::device::current().generation.to_string()),
        sw_ver: crate::update::matter_version(&installed),
        sw_ver_str: leak(installed),
        serial_no: leak(nest.bridge.serial.clone()),
        manufacturing_date: leak(manufacturing_date(&nest.bridge.serial)),
        product_name: "Nest Learning Thermostat",
        vendor_name: "Google Nest",
        device_name: leak(nest.bridge.device_name()),
        // Changes are reported as they happen; a sleeping unit keeps alive no more than it must.
        min_subscription_max_interval_secs: SUBSCRIPTION_MAX_INTERVAL,
        max_subscription_max_interval_secs: SUBSCRIPTION_MAX_INTERVAL,
        // How long a controller waits for an answer before it sends again, the unit idle and active: a sleepy end
        // device's radio asks for what has come every 4 s or 250 ms (platform/common/radio/thread/rcp.c), and then
        // wakes the unit.
        sii: controller.sleepy().then_some(6000),
        sai: controller.sleepy().then_some(THREAD_ROUND_TRIP),
        ..BasicInfoConfig::new()
    }));
    let comm = BasicCommData {
        password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
            &settings.passcode.to_le_bytes(),
        )),
        discriminator: settings.discriminator,
    };
    let matter = Matter::new(info, comm.clone().into(), attestation, MATTER_PORT);
    if settings.thread {
        // Sent again before its answer can be there, a message would only hold the next one up.
        matter.transport().set_icd_fast_poll_interval(THREAD_ROUND_TRIP);
    }
    prepare_storage(&settings.storage).map_err(|_| ErrorCode::StdIoError)?;
    let kv = matter.kv(resume::Kept::new(DirKvBlobStore::new(settings.storage.clone())));
    matter.startup(&kv)?;
    if let Some(label) = nest.bridge.matter_label_due() {
        if label_node(&matter, &kv, &label) {
            nest.bridge.matter_labelled();
        }
    }
    if let Err(e) = crate::nlclient::settings_ui::matter_codes(&comm, info.pid, DiscoveryCapabilities::IP) {
        logf!("matter UI: {e}");
    }

    let buffers: MatterBuffers = MatterBuffers::new();
    let state: InteractionModelState = InteractionModelState::new();
    let networks = rs_matter::utils::sync::blocking::Mutex::new(rs_matter::utils::cell::RefCell::new(networks));
    let crypto =
        default_crypto(rand::rng(), rs_matter::dm::clusters::dev_att::DeviceAttestation::dac_priv_key(attestation));
    let rand = crypto.rand()?;
    let ota = ota::Ota::new();
    let zones = time_zone::Zones(nest.clone());
    // A controller can remove every entity when an endpoint disappears. Preserve a
    // configured boiler's previously served descriptors while fresh telemetry arrives.
    let previous = if !settings.thread && nest.bridge.opentherm.configured_for_opentherm() {
        std::fs::read_to_string(settings.storage.join(SHAPE_FILE))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<u16>>(s.rsplit_once("} ")?.1).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let current_shape = || Shape::of(&nest).retain_boiler(&previous);
    let shape = current_shape();
    let external = nest.bridge.sensor.get().is_some();
    let network = if settings.thread { "thread" } else { "wifi" };
    if note_shape(&matter, &kv, &settings.storage, network, &shape, &shape.endpoints(settings.thread, external)) {
        logf!("matter: the node's endpoints changed; configuration version bumped");
    }
    let endpoints = endpoints_for(&shape, settings.thread, external);
    let node = Node { endpoints: &endpoints };
    let scenes = ScenesState::<SCENES>::new();
    let switches = Arc::new(Switches { nest: nest.clone(), all: shape.switches.clone() });
    let recalled = switches::Recalled::new(&scenes);
    let switch_handlers = switches::Handlers::new(rand, switches, &recalled);
    switch_handlers.seed(&kv, switches::first_since_boot(&settings.storage))?;
    // One for every endpoint with the cluster, which Groups asks whether one identifies.
    let identify = IdentifyHandler::new_with(Dataver::new_rand(&mut rand.clone()), WakeScreen(nest.clone()));
    let im = InteractionModel::new(
        &matter,
        &crypto,
        &buffers,
        data_model(
            &matter,
            node,
            rand,
            nest.clone(),
            shape.equipment,
            shape.switches.clone(),
            &switch_handlers,
            &scenes,
            &identify,
            controller.root(&matter, netstore::Shared(&networks), rand),
            &ota,
            &zones,
        ),
        &kv,
        &state,
    );
    futures_lite::future::block_on(im.startup())?;
    // The handlers' startup restored their OnOff; the unit has its own.
    switch_handlers.refresh();

    let waiting = resume::Waiting::default();
    let subscribed = |fabric, node| rs_matter::dm::ImStats::has_subscription_for(&im, fabric, node);
    let held = resume::hold(&matter, &waiting, resume::resumed(&kv, subscribed));
    let responder = DefaultResponder::new(&im);
    let mut respond = pin!(responder.run::<4, 4>());
    let mut im_job = pin!(im.run());
    let socket = matter_socket(MATTER_SOCKET_BIND_ADDR)?;
    #[cfg(target_os = "linux")]
    let socket = udp::Socket::new(socket, settings.thread)?;
    let btp = rs_matter::transport::network::btp::Btp::new();
    let network = || {
        rs_matter::transport::network::ChainedNetwork::new(
            |addr: &rs_matter::transport::network::Address| addr.btp().is_some(),
            &btp,
            &socket,
        )
    };
    let mut transport = pin!(async {
        match embassy_futures::select::select(
            matter.run(&crypto, network(), network(), &socket),
            ble::run(&matter, &comm, &btp, info.serial_no),
        )
        .await
        {
            embassy_futures::select::Either::First(result) => result,
            embassy_futures::select::Either::Second(()) => unreachable!(),
        }
    });
    let (refresh_mdns, mdns_refreshes) = async_channel::bounded::<()>(1);
    // Where Wi-Fi goes off, only for a pairing and while the unit is not on Thread: a controller that found it on
    // Wi-Fi would lose it, and a border router may not announce what the unit announces itself.
    let pairing = std::cell::Cell::new(false);
    let has_network = || {
        networks.lock(|networks| {
            let mut any = false;
            networks.borrow().networks(&mut |_| {
                any = true;
                Ok(())
            })?;
            Ok::<_, Error>(any)
        })
    };
    // One the settings menu started, or is about to: over Bluetooth alone without a Thread network, which a
    // controller that finds the unit on Wi-Fi does not give it.
    let from_menu = std::cell::Cell::new(false);
    // As the settings menu asked for a pairing, Thread's daemon did not answer: it would take no network.
    let no_daemon = std::cell::Cell::new(false);
    let for_bluetooth = || {
        let to_thread = settings.thread && !no_daemon.get() && matches!(has_network(), Ok(false));
        to_thread && from_menu.get() && ble::usable()
    };
    let names = srp::Names::default();
    let on_wifi = || {
        let stays = || settings.wifi || pairing.get() || off_thread() || crate::system::wifi::ssh();
        !settings.thread || stays() && !for_bluetooth() && addresses().is_some()
    };
    // The unit announces itself on Wi-Fi, or did last.
    let announced = std::cell::Cell::new(false);
    let window_open = || !matches!(matter.comm_window_state(), CommWindowState::Closed);
    let mut mdns = pin!(async {
        if settings.thread {
            embassy_futures::select::select(
                srp::run(&matter, &nest.bridge.serial, &on_wifi, &names),
                mdns(&matter, &crypto, &nest.bridge.serial, &mdns_refreshes, &on_wifi, &announced),
            )
            .coalesce()
            .await
        } else {
            mdns(&matter, &crypto, &nest.bridge.serial, &mdns_refreshes, &on_wifi, &announced).await
        }
    });

    // The node is built once a start: equipment the unit reports later (a
    // Heat Link's hot water, a fan) stops it, to be served again at once.
    let reshaped = std::cell::Cell::new(false);
    // A running hot water boost also changes with time alone, stepping down
    // to a shorter length or ending: reported then too.
    let mut boosting = None;
    let next_step = || {
        let left = bridge::hot_water_boost_step(&nest.view().dev)?;
        // On the clock that counts the time the unit sleeps (timer.rs).
        Some(embassy_time::Instant::now() + embassy_time::Duration::from_millis((left * 1000.0) as u64 + 1000))
    };
    let mut step = next_step();
    // Before a controller reads anything.
    let mut told = futures_lite::future::block_on(answers::Told::new(&im, &nest));
    let mut report = pin!(async {
        loop {
            if shape.hot_water {
                if let Err(e) = water_heater::report_boost(&im, &nest, &mut boosting) {
                    logf!("matter: hot water boost event: {e:?}");
                }
            }
            let stepped = async {
                let boost = async {
                    match step {
                        Some(at) => embassy_time::Timer::at(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                // The writer of an atomic write that timed out has read what is not to come.
                embassy_futures::select::select(boost, resume::until(|| nest.lapsed())).await;
            };
            use embassy_futures::select::Either3;
            let valued =
                match embassy_futures::select::select3(changes.all.recv(), changes.values.recv(), stepped).await {
                    Either3::First(Err(_)) | Either3::Second(Err(_)) => break,
                    Either3::First(Ok(())) => Some(false),
                    Either3::Second(Ok(())) => Some(true),
                    Either3::Third(()) => None,
                };
            // Not during an update or a pairing, which end with this.
            let busy = pairing.get() || window_open() || nest.bridge.updates().is_some_and(|u| u.installing());
            if valued.is_some() && !busy && shape.grows_into(&current_shape(), settings.thread, external) {
                reshaped.set(true);
                break;
            }
            // A step that comes while the news are gathered is due right after.
            step = next_step();
            switch_handlers.refresh();
            let more = || !changes.all.is_empty() || !changes.values.is_empty();
            changes::notify(&im, &told.news(&im, &nest, valued == Some(true), more).await);
        }
        Ok::<(), Error>(())
    });
    let thread_alone = settings.thread && !settings.wifi;
    // The controllers are being called over Thread.
    let calling = std::cell::Cell::new(false);
    // A controller takes the address it is called from for the unit's, and the one on Wi-Fi goes with that. A firewall
    // may also let no call through from there.
    #[cfg(target_os = "linux")]
    let over_thread = |to| {
        let thread_too = thread_alone && addresses().is_some() && srp::registered() && !off_thread();
        thread_too.then(|| socket.over_thread(to)).flatten()
    };
    #[cfg(not(target_os = "linux"))]
    let over_thread = |_| None;
    let mut updates = pin!(async {
        let unanswered = async || {
            // On Wi-Fi, Thread may not be there yet: as Wi-Fi goes off, the controller is called there.
            if !thread_alone || addresses().is_some() {
                return;
            }
            logf!("matter: a controller does not answer over Thread; on Wi-Fi for it");
            let until = timer::since_boot() + UNANSWERED;
            UNANSWERED_UNTIL.store(until.as_secs() as u32, std::sync::atomic::Ordering::SeqCst);
            waiting.forget();
            // At once, and the unit awake meanwhile.
            let _on = crate::system::wifi::usable().then(crate::system::wifi::need);
            resume::sleep(crate::system::wifi::JOIN).await;
        };
        // The unit is still on Thread where its border router has lost the network its controllers are on.
        let unreached = async {
            loop {
                let long = async || {
                    resume::sleep(UNREACHED).await;
                    resume::until(|| addresses().is_none() || off_thread()).await;
                };
                resume::unreached(&im, &kv, long).await;
                unanswered().await;
            }
        };
        let resume = async {
            let mut held = held;
            loop {
                let patience = async {
                    if thread_alone {
                        resume::until(|| addresses().is_none() && srp::registered()).await;
                        calling.set(true);
                        resume::sleep(THREAD_PATIENCE).await;
                        calling.set(false);
                        unanswered().await;
                    }
                    std::future::pending::<()>().await
                };
                let back = async {
                    // Nothing finds the unit its controllers before.
                    let found = resume::until(|| on_wifi() || srp::registered());
                    embassy_futures::select::select(found, resume::sleep(2 * THREAD_PATIENCE)).await;
                    let limit = RESUME_LIMIT;
                    let release =
                        resume::release(&matter, &crypto, held, &waiting, subscribed, limit, &unanswered, &over_thread);
                    embassy_futures::select::select(release, patience).await;
                    calling.set(false);
                    loop {
                        resume::sleep(resume::REPORTS).await;
                        waiting.settle(&resume::controllers(&kv));
                    }
                };
                // Controllers may have the unit at its address there.
                let left_wifi = async {
                    if !thread_alone {
                        std::future::pending::<()>().await;
                    }
                    resume::until(|| addresses().is_some()).await;
                    resume::until(|| addresses().is_none()).await;
                };
                embassy_futures::select::select(back, left_wifi).await;
                calling.set(false);
                let left = resume::left_on_wifi(&matter, &waiting, &resume::controllers(&kv));
                if !left.is_empty() {
                    logf!("matter: Wi-Fi is off; calling the controllers that are not on Thread");
                }
                held = resume::hold(&matter, &waiting, left);
            }
        };
        let updates =
            ota::run(&matter, &crypto, &ota, &im, nest.bridge.updates().cloned(), &settings.storage, &waiting);
        embassy_futures::select::select3(updates, resume, unreached).coalesce().await
    });

    matter.print_standard_qr_text(DiscoveryCapabilities::IP)?;
    let mut replacement = pairing::Replacement::load(&settings.storage)?;
    let mut commissionable = pin!(async {
        let mut thread_cleared = false;
        let mut capabilities = DiscoveryCapabilities::IP;
        // The settings menu opens a window, for attempt::TIMEOUT, paired or
        // not; an open window keeps the unit awake. The attempt's outcome
        // stays on the menu's status line until the next one.
        let mut attempt: Option<attempt::Attempt> = None;
        let mut outcome: Option<attempt::Outcome> = None;
        // The settings menu asks before forgetting a controller only when there is one.
        let mut published_paired = None;
        // The keep-alive wake the alarm is set for, seconds since 1970.
        let mut armed = None;
        let (mut wifi, mut paired_at) = (None, None);
        let fabrics = || -> Vec<u8> { matter.with_state(|s| s.fabrics.iter().map(|f| f.fab_idx().get()).collect()) };
        let mut known = fabrics();
        loop {
            match replacement.finish(&matter, &kv) {
                Ok(removed) => {
                    if !removed.is_empty() {
                        im.notify_all_changed();
                        let _ = refresh_mdns.try_send(());
                    }
                    for index in removed {
                        im.notify_fabric_removed(index);
                        logf!("matter: replaced previous fabric {index}");
                    }
                }
                Err(e) => logf!("matter: pairing replacement cleanup will retry: {e:?}"),
            }
            let reset = crate::nlclient::settings_ui::take_request("matter-reset");
            if reset {
                pairing.set(true);
                SLEEP_BLOCKED.store(true, std::sync::atomic::Ordering::SeqCst);
                crate::nlclient::settings_ui::status("matter", "Removing controllers...");
                for index in replacement.forget(&matter, &kv, &im).await.inspect_err(|_| {
                    crate::nlclient::settings_ui::status("matter", "Unavailable. Could not forget controllers.");
                })? {
                    im.notify_fabric_removed(index);
                }
                im.notify_all_changed();
                let _ = refresh_mdns.try_send(());
            }
            if settings.thread {
                if has_network()? {
                    thread_cleared = false;
                }
                // Before a window opens, which would be announced there: one after a reset waits for a daemon that is
                // starting again.
                let since = std::time::Instant::now();
                // A controller may give the unit a network while the border router lets go of its names.
                while !thread_cleared && !has_network()? && (reset || !matter.is_icd_busy()) {
                    if srp::daemon_answers().await {
                        if !names.leaving.get() {
                            names.take_back().await;
                            continue;
                        }
                        thread_cleared = controller.clear_dataset().await.is_ok();
                    }
                    if !thread_cleared {
                        logf!("matter: cannot clear unconfigured Thread network; retrying");
                        if !reset || since.elapsed() > THREAD_PATIENCE {
                            break;
                        }
                        resume::sleep(resume::POLL).await;
                    }
                }
                names.leaving.set(false);
            }
            let requested = crate::nlclient::settings_ui::take_request("matter");
            let cancel = crate::nlclient::settings_ui::take_request("matter-cancel");
            if settings.thread && (reset || requested) {
                no_daemon.set(!srp::daemon_answers().await);
            }
            // The screen keeps the code it first showed: one for Bluetooth alone would not do once that fails.
            let now = if ble::usable() {
                DiscoveryCapabilities::IP | DiscoveryCapabilities::BLE
            } else {
                DiscoveryCapabilities::IP
            };
            if capabilities != now {
                capabilities = now;
                if let Err(e) = crate::nlclient::settings_ui::matter_codes(&comm, info.pid, capabilities) {
                    logf!("matter UI: {e}");
                }
            }
            if requested && !reset {
                SLEEP_BLOCKED.store(true, std::sync::atomic::Ordering::SeqCst);
                replacement.begin(&matter, &kv)?;
                if attempt.is_some() || window_open() {
                    pairing::revoke(&matter, &im)?;
                }
            }
            if (reset || requested) && !window_open() {
                from_menu.set(true);
                ble::let_go().await;
                if for_bluetooth() {
                    // mdns() stops announcing the unit first.
                    resume::sleep(2 * resume::POLL).await;
                }
                matter.open_basic_comm_window(attempt::TIMEOUT.as_secs() as u16, &crypto, &im)?;
                names.by_bluetooth.set(srp::window(&matter).filter(|_| for_bluetooth()));
                attempt =
                    Some(attempt::Attempt::new(std::time::Instant::now(), &pairing::committed_fabrics(&matter, &kv)?));
                outcome = None;
                logf!(
                    "matter: open for commissioning (passcode {}, discriminator {})",
                    settings.passcode,
                    settings.discriminator
                );
            }
            if let Some(current) = attempt.as_mut() {
                let committed = pairing::committed_fabrics(&matter, &kv)?;
                let pase = matter.with_state(|state| {
                    state.sessions.iter().any(|session| {
                        matches!(session.get_session_mode(), rs_matter::transport::session::SessionMode::Pase { .. })
                    })
                });
                let seen = attempt::Seen {
                    open: window_open(),
                    pase,
                    bluetooth: ble::sleep_blocked(),
                    busy: matter.is_icd_busy(),
                    armed: matter.with_state(|s| s.failsafe.is_armed()),
                    fabrics: &fabrics(),
                    committed: &committed,
                };
                if let Some(end) = current.step(std::time::Instant::now(), &seen, cancel) {
                    // The window of one that is over has closed: another would be the new controller's.
                    if end != attempt::Outcome::Paired {
                        pairing::revoke(&matter, &im)?;
                    }
                    logf!("matter: pairing ended: {}", end.status());
                    attempt = None;
                    outcome = Some(end);
                }
            }
            ble::want(attempt.is_some());
            from_menu.set(attempt.is_some());
            // A controller opens a window too, for another one.
            let open = attempt.is_some() || window_open();
            let adding = matter.with_state(|s| s.failsafe.is_armed());
            // A controller is there once nothing takes it back.
            if !adding {
                let now = fabrics();
                if now.iter().any(|index| !known.contains(index)) {
                    paired_at = Some(timer::since_boot());
                }
                known = now;
            }
            if known.is_empty() {
                // Nor is there one that did not answer.
                UNANSWERED_UNTIL.store(0, std::sync::atomic::Ordering::SeqCst);
                paired_at = None;
            }
            // A window may run out while a commissioner is at work.
            let going_on = open || pairing.get() && adding;
            pairing.set(going_on || paired_at.is_some_and(|at| timer::since_boot() < at + PAIRED));
            SLEEP_BLOCKED.store(open, std::sync::atomic::Ordering::SeqCst);
            // Off Thread, the unit stays awake until wifi.rs, which looks every 5 s, turns Wi-Fi on.
            let lost = thread_alone
                && crate::system::wifi::usable()
                && (1..THREAD_PATIENCE.as_secs() + 10).contains(&srp::missing().as_secs());
            // No longer to be on Wi-Fi, it has yet to have a border router announce it.
            let leaving = announced.get() && !on_wifi();
            let busy = matter.is_icd_busy() || calling.get() || lost || leaving;
            EXCHANGE_OPEN.store(busy, std::sync::atomic::Ordering::SeqCst);
            wifi = pairing.get().then(|| wifi.take().unwrap_or_else(crate::system::wifi::need));
            if let Some(alarm) = alarm {
                // A subscription waiting for its controller is due all along.
                let due = waiting.until().or_else(|| rs_matter::dm::ImStats::next_keep_alive_at(&im));
                let due_in: Option<Duration> =
                    due.map(|due| due.saturating_duration_since(rs_matter::utils::timers::Instant::now()).into());
                {
                    let mut due = KEEP_ALIVE_DUE.lock().unwrap();
                    *due = report_time(*due, due_in, timer::since_boot());
                }
                let wake = keep_alive_wake(due_in, unix_now());
                if alarm_moved(armed, wake) {
                    match alarm.set(wake) {
                        Ok(()) => armed = wake,
                        Err(e) => logf!("matter: cannot set the keep-alive wake: {e}"),
                    }
                }
            }
            let paired = pairing::has_committed_fabrics(&matter, &kv)?;
            if published_paired != Some(paired) {
                match crate::nlclient::settings_ui::publish("matter.paired", if paired { b"1" } else { b"0" }) {
                    Ok(()) => published_paired = Some(paired),
                    Err(e) => logf!("matter UI: {e}"),
                }
            }
            crate::nlclient::settings_ui::status(
                "matter",
                if let (None, Some(outcome)) = (&attempt, outcome) {
                    outcome.status()
                } else if !window_open() {
                    if paired {
                        "Paired. Enable pairing to replace the controller."
                    } else {
                        "Ready to pair."
                    }
                } else if paired {
                    "Pairing open. Already paired; scan to replace the controller."
                } else {
                    "Pairing open. Scan in your Matter app."
                },
            );
            async_io::Timer::after(Duration::from_secs(1)).await;
        }
        #[allow(unreachable_code)]
        Ok::<(), Error>(())
    });

    logf!("matter: serving on port {MATTER_PORT}{}", if matter.has_fabrics() { ", commissioned" } else { "" });
    let all = select4(
        &mut transport,
        &mut mdns,
        select4(&mut respond, &mut im_job, &mut report, &mut updates).coalesce(),
        &mut commissionable,
    );
    block_on_transport(all.coalesce(), crate::device::current().bluez())?;
    Ok(reshaped.get())
}

// Device types rs-matter does not name, at their 1.6 revisions.
const DEV_TYPE_TEMPERATURE_SENSOR: DeviceType = DeviceType { dtype: 0x0302, drev: 3 };
const DEV_TYPE_ON_OFF_PLUG_IN_UNIT: DeviceType = DeviceType { dtype: 0x010A, drev: 4 };

/// The Groups cluster, which the switches' and the fan's device types require.
const GROUPS: rs_matter::dm::Cluster<'static> =
    <GroupsHandler as rs_matter::dm::clusters::groups::ClusterHandler>::CLUSTER;

/// The scenes the switches' Scenes Management keeps, for every fabric:
/// rs-matter gives each fabric up to (SCENES - 1) / 2, the 16 a fabric
/// is owed.
const SCENES: usize = 33;

/// The OTA Software Update Provider cluster, which the requestor is a client of.
const OTA_PROVIDER: u32 = 0x0029;

/// The root endpoint, on the WiFi nlclient joined (wifi.rs); an OTA requestor,
/// and the node's power source: its battery.
const ROOT: Endpoint<'static> = Endpoint::new_with_clients(
    endpoints::ROOT_ENDPOINT_ID,
    devices!(DEV_TYPE_ROOT_NODE, DEV_TYPE_OTA_REQUESTOR, DEV_TYPE_POWER_SOURCE),
    clusters!(wifi, time_sync(time_zone); OtaRequestorHandler::CLUSTER, Battery::CLUSTER),
    &[OTA_PROVIDER],
);
const THREAD_ROOT: Endpoint<'static> = Endpoint::new_with_clients(
    endpoints::ROOT_ENDPOINT_ID,
    devices!(DEV_TYPE_ROOT_NODE, DEV_TYPE_OTA_REQUESTOR, DEV_TYPE_POWER_SOURCE),
    clusters!(sys, time_sync(time_zone);
        OtaRequestorHandler::CLUSTER,
        Battery::CLUSTER,
        rs_matter::dm::clusters::net_comm::cluster(NetworkType::Thread),
        rs_matter::dm::clusters::thread_diag::FULL_CLUSTER
            .with_features(rs_matter::dm::clusters::thread_diag::Feature::MAC_COUNTS.bits())
            .with_attrs(|attr, _, _| !attr.quality.contains(rs_matter::dm::Quality::OPTIONAL)
                || (22..=55).contains(&attr.id))
            .with_cmds(rs_matter::with!()),
    ),
    &[OTA_PROVIDER],
);

/// The thermostat endpoint, its cluster with the features of what the
/// equipment does and, where the backplate takes an `offset`, that.
fn thermostat_endpoint(equipment: Equipment, offset: bool) -> Endpoint<'static> {
    macro_rules! serving {
        ($cluster:expr) => {{
            const ENDPOINT: Endpoint<'static> = Endpoint::new(
                THERMOSTAT,
                devices!(DEV_TYPE_THERMOSTAT),
                clusters!(desc::DescHandler::CLUSTER, identify::CLUSTER, $cluster, Humidity::CLUSTER, Display::CLUSTER),
            );
            ENDPOINT
        }};
    }
    if offset {
        return match equipment {
            Equipment::Heat => serving!(Equipment::Heat.cluster_with_offset()),
            Equipment::Cool => serving!(Equipment::Cool.cluster_with_offset()),
            Equipment::Both => serving!(Equipment::Both.cluster_with_offset()),
        };
    }
    match equipment {
        Equipment::Heat => serving!(Equipment::Heat.cluster()),
        Equipment::Cool => serving!(Equipment::Cool.cluster()),
        Equipment::Both => serving!(Equipment::Both.cluster()),
    }
}

/// The namespace of the manufacturer-defined tags (`endpoint_tag`). Not 0:
/// the certification tests take a NamespaceID of 0 for none.
const TAG_NAMESPACE: u8 = 1;

/// This endpoint's `Descriptor::TagList` entry: a manufacturer-defined tag
/// derived from the endpoint's own id, which is already unique node-wide and
/// so, a fortiori, among whichever of the node's other endpoints share its
/// device type, as Matter Core spec 9.5 requires. Always non-empty: deriving
/// the tag, instead of looking it up in a table keyed by id, means no
/// endpoint can be missed and silently advertise an empty `TagList` (exactly
/// what `TC_DESC_2_2` fails) as new endpoints are added. Its label is the
/// endpoint's name in `names`, as the `Fixed Label` cluster reports it: a
/// manufacturer-defined tag carries one. Pair a call with
/// [`desc::CLUSTER_TAG_LIST`] in place of the default
/// `desc::DescHandler::CLUSTER`, or the tag is never reported.
fn endpoint_tag(id: u16, names: &[(u16, &'static str)]) -> &'static [SemanticTag<'static>] {
    type Tags = std::collections::BTreeMap<(u16, Option<&'static str>), &'static [SemanticTag<'static>]>;
    // One per endpoint and name, made once: the endpoints are built again
    // whenever the shape is checked.
    static TAGS: std::sync::Mutex<Tags> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let Ok(tag) = u8::try_from(id) else {
        return &[];
    };
    let label = names.iter().find(|(e, _)| *e == id).map(|(_, name)| *name);
    let mut tags = TAGS.lock().unwrap();
    if let Some(&made) = tags.get(&(id, label)) {
        return made;
    }
    let mfg_code = Some(crate::update::package::VENDOR);
    let made = Box::leak(Box::new([SemanticTag { mfg_code, namespace_id: TAG_NAMESPACE, tag, label }]));
    tags.insert((id, label), made);
    made
}

/// Each named endpoint's name: its Fixed Label, and its tag's label.
fn endpoint_names(switches: &[Switch]) -> Vec<(u16, &'static str)> {
    use extras::{BACKPLATE, EXTERNAL_TEMPERATURE, FAN, FAN_SCHEDULE, FAN_TIMER, TEMPERATURE_SOURCE};
    let mut names = vec![
        (BACKPLATE, "Backplate temperature"),
        (FAN, "Fan"),
        (FAN_TIMER, "Fan timer duration"),
        (EXTERNAL_TEMPERATURE, "External temperature"),
        (TEMPERATURE_SOURCE, "Temperature source"),
        (extras::PAIRED_SENSOR, "Temperature sensor"),
        (FAN_SCHEDULE, "Fan schedule run time"),
        (FAN_SCHEDULE + 1, "Fan schedule start"),
        (FAN_SCHEDULE + 2, "Fan schedule end"),
        (water_heater::WATER_HEATER, "Hot water"),
        (extras::HOT_WATER_BOOST, "Hot water boost"),
        (extras::HOLD_DURATION, "Hold duration"),
        (extras::SCREEN_TIMEOUT, "Screen timeout"),
        (extras::SCREEN_BRIGHTNESS, "Screen brightness"),
        (extras::THEME, "Home screen theme"),
        (extras::HEAT_PUMP_BALANCE, "Heat Pump Balance"),
        (extras::AUX_LOCKOUT, "Aux heat lockout"),
        (extras::COMPRESSOR_LOCKOUT, "Compressor lockout"),
        (extras::LOCK_LOW, "Temperature lock low"),
        (extras::LIVE_SUPPLY_LIMIT, "Maximum supply temperature"),
        (extras::DHW_TARGET, "DHW Target Temperature"),
        (extras::RADIANT_DURATION, "True Radiant Max Duration"),
        (extras::LOCK_HIGH, "Temperature lock high"),
        (extras::MOTION_SENSOR, "Motion"),
        (extras::APPROACH_SENSOR, "Approach"),
        (extras::LIGHT_SENSOR, "Illuminance"),
        (extras::HEAT_BAND, "Heating band"),
        (extras::COOL_BAND, "Cooling band"),
        (extras::REMOTE_STATUS, "Remote status"),
    ];
    names.extend(extras::BOILER_TEMPERATURES.iter().map(|&(id, _, name)| (id, name)));
    names.extend(switches.iter().map(|s| (s.endpoint, s.name)));
    names
}

/// Descriptor filters the served endpoints through this matcher. The root's
/// own handler lists every non-root endpoint, including these children.
#[derive(Debug)]
struct Parts;

impl desc::PartsMatcher for Parts {
    fn matches(&self, parent: u16, endpoint: u16) -> bool {
        use extras::*;
        match parent {
            THERMOSTAT => matches!(endpoint,
                BACKPLATE | FAN..=TEMPERATURE_SOURCE | PAIRED_SENSOR | SWITCHES..HOT_WATER_SWITCHES
                | FAN_SCHEDULE..=HOLD_DURATION | MOTION..=MOTION_SENSOR | HEAT_BAND | COOL_BAND | STOCK_TEMPERATURE_ROUNDING
                | TRUE_RADIANT | RADIANT_DURATION | LIVE_SUPPLY_LIMIT | REMOTE_STATUS
            ),
            water_heater::WATER_HEATER => matches!(endpoint, HOT_WATER_SWITCHES..=HOT_WATER_BOOST | DHW_TARGET),
            sensors::AGGREGATOR => (sensors::AGGREGATOR + 1..=sensors::LAST).contains(&endpoint),
            _ => false,
        }
    }
}

/// The node's endpoints, ascending.
fn endpoints_for(shape: &Shape, thread: bool, external: bool) -> Vec<Endpoint<'static>> {
    let Shape {
        has_fan,
        equipment,
        hot_water,
        switches,
        themes,
        remote,
        paired,
        heat_pump,
        bands,
        offset,
        boiler,
        sensors,
    } = shape;
    use extras::{BACKPLATE, EXTERNAL_TEMPERATURE, FAN, FAN_SCHEDULE, FAN_TIMER, TEMPERATURE_SOURCE};
    let names = endpoint_names(switches);
    let endpoint_tag = |id| endpoint_tag(id, &names);
    let mut endpoints = vec![
        if thread { THREAD_ROOT } else { ROOT },
        thermostat_endpoint(*equipment, *offset),
        Endpoint::new(
            BACKPLATE,
            devices!(DEV_TYPE_TEMPERATURE_SENSOR),
            clusters!(desc::CLUSTER_TAG_LIST, identify::CLUSTER, Backplate::CLUSTER, Labels::CLUSTER),
        )
        .with_tags(endpoint_tag(BACKPLATE)),
    ];
    if *has_fan {
        endpoints.push(Endpoint::new(
            FAN,
            devices!(DEV_TYPE_FAN),
            clusters!(desc::DescHandler::CLUSTER, identify::CLUSTER, GROUPS, Fan::CLUSTER, Labels::CLUSTER),
        ));
        endpoints.push(
            Endpoint::new(
                FAN_TIMER,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, FanTimer::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(FAN_TIMER)),
        );
    }
    if *paired {
        endpoints.push(
            Endpoint::new(
                extras::PAIRED_SENSOR,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, TemperatureSource::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(extras::PAIRED_SENSOR)),
        );
    }
    if external {
        endpoints.push(
            Endpoint::new(
                EXTERNAL_TEMPERATURE,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, ExternalTemperature::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(EXTERNAL_TEMPERATURE)),
        );
        endpoints.push(
            Endpoint::new(
                TEMPERATURE_SOURCE,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, TemperatureSource::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(TEMPERATURE_SOURCE)),
        );
    }
    if *hot_water {
        endpoints.push(Endpoint::new(
            water_heater::WATER_HEATER,
            devices!(water_heater::DEV_TYPE_WATER_HEATER),
            clusters!(
                desc::DescHandler::CLUSTER,
                identify::CLUSTER,
                water_heater::HotWater::CLUSTER,
                water_heater::Management::CLUSTER,
                water_heater::Mode::CLUSTER,
                Labels::CLUSTER
            ),
        ));
    }
    for switch in switches {
        endpoints.push(
            Endpoint::new(
                switch.endpoint,
                devices!(DEV_TYPE_ON_OFF_PLUG_IN_UNIT),
                clusters!(
                    desc::CLUSTER_TAG_LIST,
                    identify::CLUSTER,
                    GROUPS,
                    switches::CLUSTER,
                    scenes::FULL_CLUSTER,
                    Labels::CLUSTER
                ),
            )
            .with_tags(endpoint_tag(switch.endpoint)),
        );
    }
    if *hot_water {
        endpoints.push(
            Endpoint::new(
                extras::HOT_WATER_BOOST,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, HotWaterBoost::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(extras::HOT_WATER_BOOST)),
        );
    }
    if *has_fan {
        for id in FAN_SCHEDULE..FAN_SCHEDULE + 3 {
            endpoints.push(
                Endpoint::new(
                    id,
                    devices!(DEV_TYPE_MODE_SELECT),
                    clusters!(desc::CLUSTER_TAG_LIST, FanSchedule::CLUSTER, Labels::CLUSTER),
                )
                .with_tags(endpoint_tag(id)),
            );
        }
    }
    endpoints.push(
        Endpoint::new(
            extras::HOLD_DURATION,
            devices!(DEV_TYPE_MODE_SELECT),
            clusters!(desc::CLUSTER_TAG_LIST, HoldDuration::CLUSTER, Labels::CLUSTER),
        )
        .with_tags(endpoint_tag(extras::HOLD_DURATION)),
    );
    let screen = [extras::SCREEN_TIMEOUT, extras::SCREEN_BRIGHTNESS];
    for id in screen {
        endpoints.push(
            Endpoint::new(
                id,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, Screen::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(id)),
        );
    }
    if *themes {
        endpoints.push(
            Endpoint::new(
                extras::THEME,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(
                    desc::CLUSTER_TAG_LIST,
                    Screen::CLUSTER,
                    Labels::CLUSTER,
                    theme_deploy::CLUSTER,
                    theme_deploy::MAILBOX
                ),
            )
            .with_tags(endpoint_tag(extras::THEME)),
        );
    }
    if *remote {
        endpoints.push(
            Endpoint::new(
                extras::REMOTE_STATUS,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, RemoteStatus::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(extras::REMOTE_STATUS)),
        );
    }
    for id in heat_pump.endpoints() {
        endpoints.push(
            Endpoint::new(
                id,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, HeatPumpSettings::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(id)),
        );
    }
    for id in [extras::LOCK_LOW, extras::LOCK_HIGH] {
        endpoints.push(
            Endpoint::new(
                id,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, LockRange::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(id)),
        );
    }
    endpoints.push(
        Endpoint::new(
            extras::MOTION_SENSOR,
            devices!(DEV_TYPE_OCCUPANCY_SENSOR),
            clusters!(desc::CLUSTER_TAG_LIST, identify::CLUSTER, Motion::CLUSTER, Labels::CLUSTER),
        )
        .with_tags(endpoint_tag(extras::MOTION_SENSOR)),
    );
    if crate::device::current().proximity {
        endpoints.push(
            Endpoint::new(
                extras::APPROACH_SENSOR,
                devices!(DEV_TYPE_OCCUPANCY_SENSOR),
                clusters!(desc::CLUSTER_TAG_LIST, identify::CLUSTER, Approach::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(extras::APPROACH_SENSOR)),
        );
    }
    if crate::device::current().light {
        endpoints.push(Endpoint::new(
            extras::LIGHT_SENSOR,
            devices!(DEV_TYPE_LIGHT_SENSOR),
            clusters!(desc::DescHandler::CLUSTER, identify::CLUSTER, Light::CLUSTER, Labels::CLUSTER),
        ));
    }
    for &id in bands {
        endpoints.push(
            Endpoint::new(
                id,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, Screen::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(id)),
        );
    }
    let selects = [
        (extras::RADIANT_DURATION, boiler.radiant_duration),
        (extras::DHW_TARGET, boiler.dhw_target),
        (extras::LIVE_SUPPLY_LIMIT, boiler.live_supply),
    ];
    for (id, _) in selects.into_iter().filter(|&(_, offered)| offered) {
        endpoints.push(
            Endpoint::new(
                id,
                devices!(DEV_TYPE_MODE_SELECT),
                clusters!(desc::CLUSTER_TAG_LIST, FanSchedule::CLUSTER, Labels::CLUSTER),
            )
            .with_tags(endpoint_tag(id)),
        );
    }
    if boiler.telemetry {
        for &(id, _, _) in extras::BOILER_TEMPERATURES {
            let clusters: &'static [rs_matter::dm::Cluster<'static>] = if id == boiler::ENDPOINT {
                clusters!(
                    desc::CLUSTER_TAG_LIST,
                    identify::CLUSTER,
                    Backplate::CLUSTER,
                    Labels::CLUSTER,
                    boiler::CLUSTER
                )
            } else {
                clusters!(desc::CLUSTER_TAG_LIST, identify::CLUSTER, Backplate::CLUSTER, Labels::CLUSTER)
            };
            endpoints
                .push(Endpoint::new(id, devices!(DEV_TYPE_TEMPERATURE_SENSOR), clusters).with_tags(endpoint_tag(id)));
        }
    }
    if !sensors.is_empty() {
        endpoints.push(Endpoint::new(
            sensors::AGGREGATOR,
            devices!(DEV_TYPE_AGGREGATOR),
            clusters!(desc::DescHandler::CLUSTER),
        ));
    }
    for &id in sensors {
        endpoints.push(Endpoint::new(
            id,
            devices!(DEV_TYPE_TEMPERATURE_SENSOR, DEV_TYPE_BRIDGED_NODE, DEV_TYPE_POWER_SOURCE),
            clusters!(
                desc::DescHandler::CLUSTER,
                identify::CLUSTER,
                sensors::Info::CLUSTER,
                sensors::Temperature::CLUSTER,
                sensors::Battery::CLUSTER
            ),
        ));
    }
    endpoints.sort_by_key(|e| e.id);
    endpoints
}

/// Identify on any endpoint lights the display, as a press does; its end
/// leaves the display to its timeout.
struct WakeScreen(Arc<Nest>);

impl IdentifyHooks for WakeScreen {
    fn identify_type(&self) -> identify::IdentifyTypeEnum {
        identify::IdentifyTypeEnum::Display
    }

    fn identify(&self, action: IdentifyAction) {
        if !matches!(action, IdentifyAction::Cancel) {
            let _ = self.0.apply("wake_screen", "");
        }
    }
}

/// The cluster handlers, by cluster; each serves every endpoint it is on.
#[allow(clippy::too_many_arguments)]
fn data_model<'a>(
    matter: &'a Matter<'a>,
    node: Node<'a>,
    mut rand: impl rand::Rng + Copy + 'a,
    nest: Arc<Nest>,
    equipment: Equipment,
    switches: Vec<Switch>,
    switch_handlers: &'a switches::Handlers<'a>,
    scenes: &'a ScenesState<SCENES>,
    identify: &'a IdentifyHandler<WakeScreen>,
    root: impl AsyncHandler + 'a,
    ota: &'a ota::Ota,
    zones: &'a time_zone::Zones,
) -> impl DataModel + 'a {
    use extras::{BACKPLATE, EXTERNAL_TEMPERATURE, FAN, FAN_SCHEDULE, FAN_TIMER, TEMPERATURE_SOURCE};
    let names = endpoint_names(&switches);
    (
        node,
        EmptyHandler
            .chain(|e, _| e == 0, root)
            // Over the root handler's own, which has no TimeZone feature.
            .chain(
                |e, c| e == 0 && c == TimeSyncHandler::CLUSTER.id,
                Async(TimeSyncHandler::new(Dataver::new_rand(&mut rand), matter).with_time_zones(zones).adapt()),
            )
            .chain(
                |e, c| e == ota::ENDPOINT && c == OtaRequestorHandler::CLUSTER.id,
                Async(
                    OtaRequestorHandler::new(Dataver::new_rand(&mut rand), matter, &ota.providers, &ota.state).adapt(),
                ),
            )
            .chain(
                |e, c| e > sensors::AGGREGATOR && c == sensors::Info::CLUSTER.id,
                Async(bridged_device_basic_information::HandlerAdaptor(sensors::Info {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e > sensors::AGGREGATOR && c == sensors::Temperature::CLUSTER.id,
                Async(temperature_measurement::HandlerAdaptor(sensors::Temperature {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e > sensors::AGGREGATOR && c == sensors::Battery::CLUSTER.id,
                Async(power_source::HandlerAdaptor(sensors::Battery {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e != 0 && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new_matching(Dataver::new_rand(&mut rand), &Parts).adapt()),
            )
            .chain(|e, c| e != 0 && c == identify::CLUSTER.id, Async(identify::HandlerAdaptor(identify)))
            .chain(
                |e, c| e == THERMOSTAT && c == Thermostat::CLUSTER.id,
                Async(thermostat_cluster::HandlerAdaptor(Thermostat::new(
                    Dataver::new_rand(&mut rand),
                    matter,
                    nest.clone(),
                    equipment,
                ))),
            )
            .chain(
                |e, c| e == water_heater::WATER_HEATER && c == water_heater::HotWater::CLUSTER.id,
                Async(thermostat_cluster::HandlerAdaptor(water_heater::HotWater::new(
                    Dataver::new_rand(&mut rand),
                    matter,
                    nest.clone(),
                ))),
            )
            .chain(
                |e, c| e == water_heater::WATER_HEATER && c == water_heater::Management::CLUSTER.id,
                Async(water_heater_management::HandlerAdaptor(water_heater::Management {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == water_heater::WATER_HEATER && c == water_heater::Mode::CLUSTER.id,
                Async(water_heater_mode::HandlerAdaptor(water_heater::Mode {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == THERMOSTAT && c == Humidity::CLUSTER.id,
                Async(relative_humidity_measurement::HandlerAdaptor(Humidity {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == THERMOSTAT && c == Display::CLUSTER.id,
                Async(ui_config::HandlerAdaptor(Display { dataver: Dataver::new_rand(&mut rand), nest: nest.clone() })),
            )
            .chain(
                |e, c| {
                    (e == BACKPLATE || extras::BOILER_TEMPERATURES.iter().any(|x| x.0 == e))
                        && c == Backplate::CLUSTER.id
                },
                Async(temperature_measurement::HandlerAdaptor(Backplate {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == boiler::ENDPOINT && c == boiler::CLUSTER.id,
                Async(boiler::Boiler { dataver: Dataver::new_rand(&mut rand), watch: nest.bridge.opentherm.clone() }),
            )
            .chain(
                |e, c| e == endpoints::ROOT_ENDPOINT_ID && c == Battery::CLUSTER.id,
                Async(power_source::HandlerAdaptor(Battery {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == FAN && c == Fan::CLUSTER.id,
                Async(fan_control::HandlerAdaptor(Fan { dataver: Dataver::new_rand(&mut rand), nest: nest.clone() })),
            )
            .chain(
                |e, c| e == FAN_TIMER && c == FanTimer::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(FanTimer {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::HOLD_DURATION && c == HoldDuration::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(HoldDuration {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::HOT_WATER_BOOST && c == HotWaterBoost::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(HotWaterBoost {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == EXTERNAL_TEMPERATURE && c == ExternalTemperature::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(ExternalTemperature {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::REMOTE_STATUS && c == RemoteStatus::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(RemoteStatus {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| matches!(e, TEMPERATURE_SOURCE | extras::PAIRED_SENSOR) && c == TemperatureSource::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(TemperatureSource {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| {
                    ((FAN_SCHEDULE..FAN_SCHEDULE + 3).contains(&e)
                        || matches!(e, extras::RADIANT_DURATION | extras::DHW_TARGET | extras::LIVE_SUPPLY_LIMIT))
                        && c == FanSchedule::CLUSTER.id
                },
                Async(mode_select::HandlerAdaptor(FanSchedule {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| {
                    matches!(
                        e,
                        extras::SCREEN_TIMEOUT
                            | extras::SCREEN_BRIGHTNESS
                            | extras::THEME
                            | extras::HEAT_BAND
                            | extras::COOL_BAND
                    ) && c == Screen::CLUSTER.id
                },
                Async(mode_select::HandlerAdaptor(Screen {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::THEME && (c == theme_deploy::CLUSTER.id || c == theme_deploy::MAILBOX.id),
                Async(theme_deploy::Deploy::new(Dataver::new_rand(&mut rand), matter, nest.bridge.clone())),
            )
            .chain(
                |e, c| {
                    matches!(e, extras::HEAT_PUMP_BALANCE | extras::AUX_LOCKOUT | extras::COMPRESSOR_LOCKOUT)
                        && c == HeatPumpSettings::CLUSTER.id
                },
                Async(mode_select::HandlerAdaptor(HeatPumpSettings {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::MOTION_SENSOR && c == Motion::CLUSTER.id,
                Async(occupancy_sensing::HandlerAdaptor(Motion {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::APPROACH_SENSOR && c == Approach::CLUSTER.id,
                Async(occupancy_sensing::HandlerAdaptor(Approach {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e == extras::LIGHT_SENSOR && c == Light::CLUSTER.id,
                Async(illuminance_measurement::HandlerAdaptor(Light {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| matches!(e, extras::LOCK_LOW | extras::LOCK_HIGH) && c == LockRange::CLUSTER.id,
                Async(mode_select::HandlerAdaptor(LockRange {
                    dataver: Dataver::new_rand(&mut rand),
                    nest: nest.clone(),
                })),
            )
            .chain(
                |e, c| e >= extras::SWITCHES && c == switches::CLUSTER.id,
                Async(on_off::HandlerAdaptor(switch_handlers)),
            )
            .chain(
                |e, c| e != 0 && c == GROUPS.id,
                Async(rs_matter::dm::clusters::groups::HandlerAdaptor(groups::Groups(
                    GroupsHandler::new_with_identify(Dataver::new_rand(&mut rand), matter, identify),
                ))),
            )
            .chain(
                |e, c| e != 0 && c == scenes::FULL_CLUSTER.id,
                rs_matter::dm::clusters::decl::scenes_management::HandlerAsyncAdaptor(switch_scenes::Scenes(
                    ScenesHandler::new(Dataver::new_rand(&mut rand), matter, scenes, switch_handlers),
                )),
            )
            .chain(
                |e, c| e > THERMOSTAT && c == Labels::CLUSTER.id,
                Async(fixed_label::HandlerAdaptor(Labels { dataver: Dataver::new_rand(&mut rand), names })),
            ),
    )
}

/// Announces the unit on the network (DNS-SD over mDNS) from its interface
/// with an IPv6 link-local address: commissionable, then operational. Again
/// whenever its addresses change (the unit joins another network, the
/// router renumbers), or controllers would keep calling the old ones.
async fn mdns<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    serial: &str,
    refreshes: &async_channel::Receiver<()>,
    on_wifi: &impl Fn() -> bool,
    announced: &std::cell::Cell<bool>,
) -> Result<(), Error> {
    use embassy_futures::select::{select4, Either4};
    use rs_matter::transport::network::mdns::builtin::{BuiltinMdns, Host};
    use rs_matter::transport::network::mdns::{
        MDNS_IPV4_BROADCAST_ADDR, MDNS_IPV6_BROADCAST_ADDR, MDNS_SOCKET_DEFAULT_BIND_ADDR,
    };
    use rs_matter::transport::network::{Ipv4Addr, Ipv6Addr};
    use socket2::{Domain, Protocol, Socket, Type};

    let hostname = leak(serial.to_string());
    let mut waited = false;
    loop {
        if !on_wifi() {
            if announced.take() {
                srp::hand_over();
            }
            srp::look_up(matter, on_wifi).await;
            continue;
        }
        // The network may come up after nestlocal does.
        let Some(on) = addresses() else {
            if !waited {
                logf!("matter: waiting for an interface with an IPv6 link-local address");
                waited = true;
            }
            async_io::Timer::after(Duration::from_secs(5)).await;
            continue;
        };
        logf!("matter: announcing on {} ({}, {} IPv6 addresses)", on.name, on.ipv4, on.ipv6.len());

        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.set_only_v6(false)?;
        socket.bind(&MDNS_SOCKET_DEFAULT_BIND_ADDR.into())?;
        let socket = async_io::Async::<std::net::UdpSocket>::new_nonblocking(socket.into())?;
        socket.get_ref().join_multicast_v6(&MDNS_IPV6_BROADCAST_ADDR, on.index)?;
        if !on.ipv4.is_unspecified() {
            socket.get_ref().join_multicast_v4(&MDNS_IPV4_BROADCAST_ADDR, &on.ipv4)?;
        }
        let ipv4: Ipv4Addr = on.ipv4.octets().into();
        let ipv6: Vec<Ipv6Addr> = on.ipv6.iter().map(|a| a.octets().into()).collect();
        let host = Host { hostname, ip: ipv4, ipv6: &ipv6 };
        let mut responder = BuiltinMdns::new();
        let announce = responder.run(
            srp::Mdns(&socket),
            &socket,
            &host,
            (!on.ipv4.is_unspecified()).then_some(ipv4),
            Some(on.index),
            matter,
            crypto,
        );
        let changed = async {
            // Fabrics come and go without the addresses changing.
            let (mut listed, mut failing) = (None, false);
            loop {
                let budget =
                    wake_patterns::Budget::of(crate::device::current().generation).less(wake_patterns::fixed_listed());
                let list = wake_patterns::list(budget, mac(&on.name), &on.ipv6, &operational_instances(matter));
                if listed.as_ref() != Some(&list) {
                    // Again next time when it fails, logged once.
                    match wake_patterns::write(&list) {
                        Ok(()) => (listed, failing) = (Some(list), false),
                        Err(e) if !failing => {
                            logf!("matter: {}: {e}; controllers will not wake the unit", wake_patterns::LIST);
                            failing = true;
                        }
                        Err(_) => {}
                    }
                }
                async_io::Timer::after(Duration::from_secs(30)).await;
                if addresses().as_ref() != Some(&on) {
                    break;
                }
            }
        };
        announced.set(true);
        match select4(announce, changed, refreshes.recv(), resume::until(|| !on_wifi())).await {
            Either4::First(result) => return result,
            Either4::Second(()) => logf!("matter: the unit's addresses changed"),
            Either4::Third(_) => logf!("matter: refreshing announcements after pairing replacement"),
            Either4::Fourth(()) => logf!("matter: on Thread; Wi-Fi no longer needed"),
        }
    }
}

/// The names controllers look the unit up by: one for each fabric.
fn operational_instances(matter: &Matter<'_>) -> Vec<String> {
    let mut descriptors = Vec::new();
    let _ = matter.mdns_services(|service| {
        descriptors.push(service);
        Ok(())
    });
    descriptors
        .into_iter()
        .filter_map(|descriptor| {
            let mut buffer = [0; 1024];
            let (service, _) = descriptor.service(matter, &mut buffer).ok()?;
            (service.service_protocol == "_matter._tcp").then(|| service.name.to_string())
        })
        .collect()
}

/// The interface's Ethernet address, all zeros when it has none.
fn mac(interface: &str) -> [u8; 6] {
    let text = std::fs::read_to_string(format!("/sys/class/net/{interface}/address")).unwrap_or_default();
    let mut mac = [0; 6];
    for (byte, hex) in mac.iter_mut().zip(text.trim().split(':')) {
        *byte = u8::from_str_radix(hex, 16).unwrap_or(0);
    }
    mac
}

/// Where the unit is on its network.
#[derive(Debug, PartialEq)]
struct Addresses {
    name: String,
    index: u32,
    ipv4: std::net::Ipv4Addr,
    ipv6: Vec<std::net::Ipv6Addr>,
}

/// The interface to announce on (link_local), and its addresses.
fn addresses() -> Option<Addresses> {
    let (name, index, ipv6) = link_local()?;
    let ipv4 = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.name == name)
        .find_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) => Some(v4.ip),
            _ => None,
        })
        .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED);
    Some(Addresses { name, index, ipv4, ipv6 })
}

/// Whether Wi-Fi has an IPv6 address for more than its own link, which it gets a little after the IPv4 one.
fn reached_on_wifi() -> bool {
    addresses().is_some_and(|on| on.ipv6.iter().any(|address| !address.is_unicast_link_local()))
}

/// The interface with an IPv6 link-local address, one with IPv4 too first: its name, index and
/// lasting IPv6 addresses (not the temporary, deprecated or still tentative
/// ones). From the kernel's own list: if_addrs leaves link-local addresses
/// out, and on a home network they may be the only ones there are.
fn link_local() -> Option<(String, u32, Vec<std::net::Ipv6Addr>)> {
    const PASSING: u32 = 0x01 | 0x20 | 0x40; // IFA_F_TEMPORARY, _DEPRECATED, _TENTATIVE
    let table = std::fs::read_to_string("/proc/net/if_inet6").ok()?;
    // address, index, prefix length, scope, flags, name (all hex but the name)
    let rows: Vec<(std::net::Ipv6Addr, u32, u32, &str)> = table
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let address = u128::from_str_radix(f.first()?, 16).ok()?;
            let index = u32::from_str_radix(f.get(1)?, 16).ok()?;
            let scope = u32::from_str_radix(f.get(3)?, 16).ok()?;
            let flags = u32::from_str_radix(f.get(4)?, 16).ok()?;
            let name = *f.get(5)?;
            (flags & PASSING == 0).then_some((std::net::Ipv6Addr::from(address), index, scope, name))
        })
        .collect();
    // A Heat Link unit lists wpan0 (its 802.15.4 radio, link-local only)
    // before wlan0, and mDNS sent there never reaches a controller: prefer an
    // interface that also has an IPv4 address, as Wi-Fi does.
    let with_ipv4: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| matches!(i.addr, if_addrs::IfAddr::V4(_)))
        .map(|i| i.name)
        .collect();
    // On Thread it is the border router that announces the unit (srp.rs).
    let link_local = |(_, _, scope, name): &&(std::net::Ipv6Addr, u32, u32, &str)| {
        *scope == 0x20 && !matches!(*name, "lo" | "thread0")
    };
    let &(_, index, _, name) = rows
        .iter()
        .filter(link_local)
        .find(|r| with_ipv4.iter().any(|n| n == r.3))
        .or_else(|| rows.iter().find(link_local))?;
    let addresses = rows.iter().filter(|r| r.3 == name).map(|r| r.0).collect();
    Some((name.to_string(), index, addresses))
}

/// rs-matter's own log lines into nestlocal's log: warnings, and its pairing
/// code and QR text (logged at info by rs_matter_node's root). Not the interaction
/// model's per-request errors: a controller reading a cluster the unit does
/// not have is routine, and logs one line per attribute.
struct Log;

static LOG: Log = Log;

impl log::Log for Log {
    fn enabled(&self, m: &log::Metadata) -> bool {
        (m.level() <= log::Level::Warn && !m.target().starts_with("rs_matter_im"))
            || (m.level() == log::Level::Info && m.target() == "rs_matter_node")
    }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            logf!("matter: {}", r.args());
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keep_alive_wake_comes_a_little_before_the_deadline() {
        assert_eq!(keep_alive_wake(Some(Duration::from_secs(3597)), 1000.0), Some(1000.0 + 3595.0));
        assert_eq!(
            keep_alive_wake(Some(Duration::from_secs(1)), 1000.0),
            Some(1000.0),
            "due sooner than the lead: now"
        );
        assert_eq!(keep_alive_wake(None, 1000.0), None, "no subscription: no wake");
    }

    #[test]
    fn a_keep_alive_report_holds_the_unit_from_its_wake_until_it_is_late() {
        let due = Duration::from_secs(3600);
        let held = |now: u64| report_due(Some(due), Duration::from_secs(now));
        assert!(!held(3590), "asleep until the wake");
        assert!(held(3600 - KEEP_ALIVE_LEAD.as_secs()), "woken for it");
        assert!(held(3601));
        assert!(!held(3610), "it never went out");
        assert!(!report_due(None, due), "no subscription");
    }

    #[test]
    fn a_late_report_stays_due_when_it_was() {
        let s = Duration::from_secs;
        assert_eq!(report_time(None, Some(s(60)), s(100)), Some(s(160)));
        assert_eq!(report_time(Some(s(160)), Some(Duration::ZERO), s(200)), Some(s(160)), "late");
        assert_eq!(report_time(None, Some(Duration::ZERO), s(200)), Some(s(200)));
        assert_eq!(report_time(Some(s(160)), None, s(200)), None, "no subscription");
    }

    #[test]
    fn the_alarm_moves_only_when_the_wake_does() {
        assert!(!alarm_moved(Some(5000.0), Some(5000.4)), "the same deadline read a moment later");
        assert!(alarm_moved(Some(5000.0), Some(5030.0)), "a report went out: the next is later");
        assert!(alarm_moved(None, Some(5000.0)) && alarm_moved(Some(5000.0), None));
        assert!(!alarm_moved(None, None));
    }
    use crate::cloud::json::Fields;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::dm::{
        AttrDetails, AttrId, ClusterId, CmdDetails, DeviceLoad, EndptId, EventId, EventNumber, EventTLVWrite, ImStats,
        InvokeContext, LifecycleOp, MatchContext, Metadata, OperationContext, OwnAttrChangeNotifier, OwnEventEmitter,
        ReadContext, TransactionId, WriteContext,
    };
    use rs_matter::im::EventPriority;
    use rs_matter::tlv::TLVElement;
    use rs_matter::utils::epoch::UtcTime;
    use rs_matter::utils::storage::pooled::ByteBuffers;

    /// A node for the handlers that look up the session of an operation:
    /// it has none, as the contexts here have no peer.
    pub(super) fn test_matter() -> &'static Matter<'static> {
        Box::leak(Box::new(Matter::new(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 0)))
    }

    /// The kernel's own choice where the unit has a temporary address too.
    #[cfg(target_os = "linux")]
    #[test]
    fn matters_socket_sends_from_a_lasting_ipv6_address() {
        use std::os::fd::AsRawFd;
        let socket = matter_socket("[::]:0".parse().unwrap()).unwrap();
        let (mut preference, mut size) = (0, std::mem::size_of::<libc::c_int>() as libc::socklen_t);
        // SAFETY: `preference` has room for the option's int, as `size` says.
        let result = unsafe {
            libc::getsockopt(
                socket.get_ref().as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_ADDR_PREFERENCES,
                (&raw mut preference).cast(),
                &mut size,
            )
        };
        assert_eq!(result, 0);
        assert_eq!(preference & libc::IPV6_PREFER_SRC_PUBLIC, libc::IPV6_PREFER_SRC_PUBLIC);
    }

    #[test]
    fn bluez_transport_can_spawn_tokio_tasks() {
        let answer = block_on_transport(
            async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                tokio::task::spawn_blocking(|| 42).await.unwrap()
            },
            true,
        );
        assert_eq!(answer, 42);
    }

    #[test]
    fn a_bluez_connection_goes_on_in_the_next_run_of_the_service() {
        let (sender, receiver) = async_channel::bounded(1);
        block_on_transport(async { drop(tokio::spawn(async move { sender.send(42).await })) }, true);
        assert_eq!(block_on_transport(receiver.recv(), true), Ok(42));
    }

    /// The unit with these buckets, as the cluster handlers see it.
    pub(super) fn nest(dev: Fields, sh: Fields) -> Arc<Nest> {
        let bridge = crate::thermostat::bridge::tests::test_bridge();
        bridge.store.merge(&format!("device.{}", bridge.serial), &dev, 0, 0, true);
        bridge.store.merge(&format!("shared.{}", bridge.serial), &sh, 0, 0, true);
        Arc::new(Nest::new(bridge))
    }

    /// A bucket's field, as a command left it.
    pub(super) fn field(nest: &Nest, bucket: &str, key: &str) -> Value {
        nest.bridge.buckets().get(bucket).and_then(|b| b.get(key)).cloned().unwrap_or(Value::Null)
    }

    /// The interaction model's read, write and invoke contexts, for the one
    /// thing the handlers take from them: the endpoint of the operation.
    pub(super) struct Ctx {
        attr: AttrDetails,
        cmd: CmdDetails,
        /// The attributes the handlers told of.
        pub told: std::sync::Mutex<Vec<(EndptId, ClusterId, AttrId)>>,
    }

    /// A context for a peer on another fabric.
    pub(super) fn ctx_on(endpoint: u16, fabric: u8) -> Ctx {
        let mut c = ctx(endpoint);
        c.attr.fab_idx = fabric;
        c.cmd.fab_idx = fabric;
        c
    }

    pub(super) fn ctx(endpoint: u16) -> Ctx {
        Ctx {
            attr: AttrDetails {
                endpoint_id: endpoint,
                cluster_id: 0,
                attr_id: 0,
                list_index: None,
                list_chunked: false,
                fab_idx: 1,
                fab_filter: false,
                dataver: None,
                wildcard: false,
                array: false,
                cluster_status: rs_matter::utils::sync::blocking::Mutex::new(core::cell::Cell::new(None)),
            },
            cmd: CmdDetails::new(endpoint, 0, 0, 1, false, None),
            told: Default::default(),
        }
    }

    #[test]
    fn matter_storage_is_private_on_creation_and_upgrade() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("matter");
        prepare_storage(&storage).unwrap();
        let mode = || std::fs::metadata(&storage).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o700);
        std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_storage(&storage).unwrap();
        assert_eq!(mode(), 0o700);
    }

    struct NoStats;

    impl ImStats for NoStats {
        fn device_load(&self, _: Option<std::num::NonZeroU8>) -> DeviceLoad {
            unreachable!()
        }
        fn has_subscription_for(&self, _: std::num::NonZeroU8, _: u64) -> bool {
            unreachable!()
        }
        async fn wait_report_failed(&self) {
            unreachable!()
        }
        fn next_keep_alive_at(&self) -> Option<rs_matter::utils::timers::Instant> {
            unreachable!()
        }
    }

    struct NoBuffers;

    impl ByteBuffers for NoBuffers {
        type Buffer<'a> = &'a mut [u8];
        async fn get(&self, _: usize) -> Option<Self::Buffer<'_>> {
            unreachable!()
        }
        fn get_immediate(&self, _: usize) -> Option<Self::Buffer<'_>> {
            unreachable!()
        }
    }

    #[allow(unreachable_code)]
    impl HandlerContext for Ctx {
        fn utc_time(&self) -> UtcTime {
            unreachable!()
        }
        fn crypto(&self) -> impl Crypto + '_ {
            unreachable!() as rs_matter::crypto::backend::dummy::DummyCrypto
        }
        fn kv(&self) -> impl rs_matter::persist::KvBlobStoreAccess + '_ {
            unreachable!() as &rs_matter::persist::MatterKvBlobStoreAccess<'static, DirKvBlobStore>
        }
        fn metadata(&self) -> impl Metadata + '_ {
            Node { endpoints: &[] }
        }
        fn handler(&self) -> impl rs_matter::dm::AsyncHandler + '_ {
            EmptyHandler
        }
        fn buffers(&self) -> impl ByteBuffers + '_ {
            NoBuffers
        }
        fn im_stats(&self) -> impl ImStats + '_ {
            NoStats
        }
        fn notify_fabric_removed(&self, _: std::num::NonZeroU8) {}
        fn broadcast_lifecycle(&self, _: LifecycleOp) -> Result<(), Error> {
            unreachable!()
        }
    }

    impl AttrChangeNotifier for Ctx {
        fn notify_attr_changed(&self, endpoint: EndptId, cluster: ClusterId, attr: AttrId) {
            self.told.lock().unwrap().push((endpoint, cluster, attr));
        }
        fn notify_cluster_changed(&self, _: EndptId, _: ClusterId) {}
        fn notify_endpoint_changed(&self, _: EndptId) {}
        fn notify_all_changed(&self) {}
    }

    impl OwnAttrChangeNotifier for Ctx {
        fn notify_own_attr_changed(&self, attr: AttrId) {
            self.notify_attr_changed(self.attr.endpoint_id, self.attr.cluster_id, attr);
        }
        fn notify_own_cluster_changed(&self) {}
        fn notify_own_endpoint_changed(&self) {}
    }

    impl rs_matter::dm::EventEmitter for Ctx {
        fn emit_event<F>(
            &self,
            _: EndptId,
            _: ClusterId,
            _: EventId,
            _: EventPriority,
            _: F,
        ) -> Result<EventNumber, Error>
        where
            F: FnOnce(EventTLVWrite<'_>) -> Result<(), Error>,
        {
            unreachable!()
        }
    }

    impl OwnEventEmitter for Ctx {
        fn emit_own_event<F>(&self, _: EventId, _: EventPriority, _: F) -> Result<EventNumber, Error>
        where
            F: FnOnce(EventTLVWrite<'_>) -> Result<(), Error>,
        {
            unreachable!()
        }
    }

    impl MatchContext for Ctx {
        fn endpt(&self) -> Option<EndptId> {
            Some(self.attr.endpoint_id)
        }
        fn cluster(&self) -> Option<ClusterId> {
            None
        }
    }

    impl OperationContext for Ctx {
        // A session test_matter() does not have: no peer node.
        fn transaction_id(&self) -> TransactionId {
            TransactionId::from_raw(1)
        }
    }

    impl ReadContext for Ctx {
        fn attr(&self) -> &AttrDetails {
            &self.attr
        }
    }

    impl WriteContext for Ctx {
        fn attr(&self) -> &AttrDetails {
            &self.attr
        }
        fn data(&self) -> &TLVElement<'_> {
            unreachable!()
        }
    }

    impl InvokeContext for Ctx {
        fn cmd(&self) -> &CmdDetails {
            &self.cmd
        }
        fn data(&self) -> &TLVElement<'_> {
            unreachable!()
        }
    }

    #[test]
    fn thread_root_advertises_thread_network_commissioning() {
        let network = THREAD_ROOT.clusters.iter().find(|cluster| cluster.id == 0x31).unwrap();
        assert_eq!(network.feature_map & 7, 2);
        assert!(THREAD_ROOT.clusters.iter().any(|cluster| cluster.id == 0x35));
        let diagnostics = THREAD_ROOT.clusters.iter().find(|cluster| cluster.id == 0x35).unwrap();
        assert_eq!(diagnostics.feature_map, rs_matter::dm::clusters::thread_diag::Feature::MAC_COUNTS.bits());
        let counter = diagnostics.attributes.iter().find(|attr| attr.id == 22).unwrap();
        assert!((diagnostics.with_attrs)(counter, diagnostics.revision, diagnostics.feature_map));
        assert!(!THREAD_ROOT.clusters.iter().any(|cluster| cluster.id == 0x37));
        assert_eq!(ROOT.clusters.iter().find(|cluster| cluster.id == 0x31).unwrap().feature_map & 7, 1);
        assert!(ROOT.clusters.iter().any(|cluster| cluster.id == 0x36), "WiFi diagnostics");
    }

    #[test]
    fn the_root_endpoint_is_the_power_source() {
        for root in [ROOT, THREAD_ROOT] {
            assert!(root.device_types.iter().any(|t| t.dtype == DEV_TYPE_POWER_SOURCE.dtype));
            assert!(root.clusters.iter().any(|cluster| cluster.id == Battery::CLUSTER.id));
        }
        let shape = Shape::of(&nest(crate::fields! {}, crate::fields! {"can_heat" => true}));
        for endpoint in endpoints_for(&shape, false, false).iter().skip(1) {
            assert!(
                !endpoint.device_types.iter().any(|t| t.dtype == DEV_TYPE_POWER_SOURCE.dtype),
                "endpoint {}",
                endpoint.id
            );
        }
    }

    #[test]
    fn temperatures_to_hundredths() {
        for scale in ["C", "F"] {
            let dev = crate::fields! {"temperature_scale" => scale, "away_temperature_high" => 24.44443};
            let sh = crate::fields! {"target_temperature" => 21.38377, "current_temperature" => 18.20557};
            let view = View { state: bridge::state(&dev, &sh), dev, sh };
            // The target as the screen shows it: 21.5 °C, or 70 °F.
            assert_eq!(view.shown_centi("target"), Some(if scale == "C" { 2150 } else { 2111 }));
            assert_eq!(view.shown_centi("current_temperature"), Some(if scale == "C" { 1800 } else { 1833 }));
            assert_eq!(view.shown_centi("away_temperature_high"), Some(2444));
        }
    }

    #[test]
    fn endpoints_follow_the_equipment() {
        let ids = |has_fan: bool, dev: Fields, sh: Fields| {
            let unit = nest(dev, sh);
            let mut shape = Shape::of(&unit);
            shape.has_fan = has_fan;
            shape.endpoints(false, false)
        };
        assert_eq!(
            ids(false, crate::fields! {}, crate::fields! {"can_heat" => true}),
            [0, 1, 2, 10, 11, 12, 13, 14, 43, 44, 45, 46, 47, 48, 49, 56, 57, 58, 60, 63]
        );
        assert_eq!(
            ids(
                true,
                crate::fields! {"has_humidifier" => true},
                crate::fields! {"can_heat" => true, "can_cool" => true}
            ),
            [0, 1, 2, 4, 5, 10, 11, 12, 13, 14, 15, 16, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 56, 57, 58, 60, 63]
        );
    }

    #[test]
    fn theme_deployment_is_advertised_only_on_the_theme_endpoint() {
        let mut shape = Shape::of(&nest(crate::fields! {}, crate::fields! {}));
        for themes in [false, true] {
            shape.themes = themes;
            let endpoints = endpoints_for(&shape, false, false);
            let deployment_endpoints: Vec<_> = endpoints
                .iter()
                .filter(|e| e.clusters.iter().any(|c| c.id == theme_deploy::CLUSTER.id))
                .map(|e| e.id)
                .collect();
            assert_eq!(deployment_endpoints, if themes { vec![extras::THEME] } else { vec![] });
        }
    }

    #[test]
    fn boiler_temperatures_add_distinct_endpoints() {
        let mut shape = Shape::of(&nest(crate::fields! {}, crate::fields! {}));
        let before = shape.endpoints(false, false);
        shape.boiler.telemetry = true;
        let after = shape.endpoints(false, false);
        assert!(after.windows(2).all(|pair| pair[0] < pair[1]));
        for &(id, key, _) in extras::BOILER_TEMPERATURES {
            assert!(!before.contains(&id) && after.contains(&id));
            assert!(crate::thermostat::opentherm::METRICS
                .iter()
                .any(|metric| metric.key == key && metric.unit == "°C"));
        }
    }

    #[test]
    fn known_boiler_endpoints_survive_startup_without_enabling_writes() {
        let unit = nest(crate::fields! {"radiant_control_enabled"=>true}, crate::fields! {"can_heat"=>true});
        let previous = [64, 75, 76, 77];
        let shape = Shape::of(&unit).retain_boiler(&previous);
        let endpoints = shape.endpoints(false, false);
        assert!(previous.iter().all(|id| endpoints.contains(id)));
        assert!(!endpoints.contains(&extras::LIVE_SUPPLY_LIMIT));
        assert_eq!(shape.switches.iter().filter(|s| s.endpoint == extras::TRUE_RADIANT).count(), 1);
        for (key, target) in [
            ("opentherm_hot_water_target", "50"),
            ("radiant_control_enabled", "ON"),
            ("opentherm_live_supply_limit", "65"),
        ] {
            assert!(unit.apply(key, target).is_err());
        }
    }

    #[test]
    fn settings_belong_to_the_thermostat_or_water_heater_but_not_both() {
        use desc::PartsMatcher;
        let unit = nest(
            crate::fields! {"has_hot_water_control" => true, "has_fan" => true},
            crate::fields! {"can_heat" => true},
        );
        let mut shape = Shape::of(&unit);
        shape.boiler.dhw_target = true;
        let ids = shape.endpoints(false, true);
        let parts = |parent| ids.iter().copied().filter(|&id| Parts.matches(parent, id)).collect::<Vec<_>>();
        assert_eq!(parts(water_heater::WATER_HEATER), [30, 31, 32, 77]);
        let thermostat = parts(THERMOSTAT);
        for id in [2, 4, 5, 6, 7, 10, 11, 12, 13, 14, 15, 40, 41, 42, 43, 44, 45, 58] {
            assert!(thermostat.contains(&id), "missing {id}");
        }
        for id in [1, 8, 30, 31, 32, 46, 47, 48, 49, 50, 59, 60, 77] {
            assert!(!thermostat.contains(&id), "unexpected {id}");
        }
        for &id in &ids {
            if ![0, THERMOSTAT, water_heater::WATER_HEATER].contains(&id) {
                assert!(parts(id).is_empty(), "unexpected parent {id}");
            }
        }
    }

    #[test]
    fn each_paired_sensor_is_a_bridged_device_on_its_slots_endpoint() {
        use crate::sensor::paired::offer;
        use rs_matter::dm::clusters::desc::PartsMatcher;
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true});
        offer(&unit.bridge, &[("18B4300000000001", "Hall"), ("18B4300000000002", "Office")]);
        let shape = Shape::of(&unit);
        assert_eq!(shape.sensors, [101, 102]);
        let endpoints = endpoints_for(&shape, false, false);
        let endpoint = |id| endpoints.iter().find(|e| e.id == id).unwrap();
        assert_eq!(endpoint(sensors::AGGREGATOR).device_types[0].dtype, DEV_TYPE_AGGREGATOR.dtype);
        let hall = endpoint(101);
        assert!(hall.device_types.iter().any(|d| d.dtype == DEV_TYPE_BRIDGED_NODE.dtype));
        assert!(hall.clusters.iter().any(|c| c.id == sensors::Info::CLUSTER.id));
        assert_eq!(sensors::sensor(&unit, 102).unwrap().label, "Office");
        // The parts of every endpoint but the root's, whose handler lists them all.
        assert!(Parts.matches(sensors::AGGREGATOR, 101));
        assert!(!Parts.matches(sensors::AGGREGATOR, extras::BACKPLATE));
        assert!(!Parts.matches(sensors::AGGREGATOR, sensors::AGGREGATOR));
        assert!(!Parts.matches(THERMOSTAT, 101), "bridged sensors belong to the aggregator");
        assert!(!Parts.matches(101, 102));
        // A sensor gone keeps its endpoint, unreachable, and the next one still grows the node.
        offer(&unit.bridge, &[("18B4300000000002", "Office")]);
        let without = Shape::of(&unit);
        assert_eq!(without.sensors, [101, 102]);
        assert!(sensors::sensor(&unit, 101).is_none());
        offer(&unit.bridge, &[("18B4300000000002", "Office"), ("18B4300000000003", "Hall")]);
        assert!(shape.grows_into(&Shape::of(&unit), false, false));
        assert_eq!(Shape::of(&unit).sensors, [101, 102, 103]);
    }

    #[test]
    fn hot_water_reported_later_changes_the_shape() {
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true});
        let before = Shape::of(&unit);
        assert_eq!(before, Shape::of(&unit), "unchanged without a change");
        let device = format!("device.{}", unit.bridge.serial);
        unit.bridge.store.merge(&device, &crate::fields! {"has_hot_water_control" => true}, 0, 0, true);
        let after = Shape::of(&unit);
        assert!(after.hot_water && after.switches.iter().any(|s| s.key == "hot_water_boost"));
        assert_ne!(before, after);
        // Ordinary readings leave it.
        unit.bridge.store.merge(&device, &crate::fields! {"current_humidity" => 41}, 0, 0, true);
        assert_eq!(after, Shape::of(&unit));
    }

    #[test]
    fn the_maintenance_band_offered_later_adds_its_endpoints_and_moves_none() {
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true, "can_cool" => true});
        let before = Shape::of(&unit);
        unit.bridge.band.set_shown(Some(crate::nlclient::band::Shown::default()));
        let after = Shape::of(&unit);
        let (served, next) = (before.endpoints(false, false), after.endpoints(false, false));
        let added: Vec<_> = next.iter().filter(|e| !served.contains(e)).copied().collect();
        assert_eq!(added, [extras::HEAT_BAND, extras::COOL_BAND]);
        assert_eq!(next.len(), served.len() + 2);
        // Served at once; the band gone again waits for a restart.
        assert!(before.grows_into(&after, false, false));
        unit.bridge.band.set_shown(None);
        assert!(!after.grows_into(&Shape::of(&unit), false, false));
    }

    #[test]
    fn a_remote_thermostat_has_an_endpoint_for_the_others_status() {
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true, "can_cool" => true});
        assert!(!Shape::of(&unit).endpoints(false, false).contains(&extras::REMOTE_STATUS));
        let _ = unit.bridge.remote.set(Default::default());
        assert!(Shape::of(&unit).endpoints(false, false).contains(&extras::REMOTE_STATUS));
        unit.apply("remote_status", "heat fan").unwrap();
        assert_eq!(unit.remote_status(), 2);
        assert!(unit.apply("remote_status", "heat cooling").is_err());
    }

    #[test]
    fn hot_water_adds_endpoints_and_moves_none() {
        let dev = |hot_water| crate::fields! {"has_fan" => true, "has_air_filter" => true, "has_hot_water_control" => hot_water};
        let sh = crate::fields! {"can_heat" => true, "can_cool" => true};
        let without = Shape::of(&nest(dev(false), sh.clone()));
        let with = Shape::of(&nest(dev(true), sh));
        let endpoint = |shape: &Shape, key| shape.switches.iter().find(|s| s.key == key).map(|s| s.endpoint);
        for key in ["filter_reminder_enabled", "filter_reset", "fan_schedule"] {
            assert_eq!(endpoint(&without, key), endpoint(&with, key), "{key}");
        }
        assert_eq!((endpoint(&with, "hot_water_boost"), endpoint(&with, "hot_water_schedule")), (Some(30), Some(31)));
        let ids = with.endpoints(false, false);
        assert!(
            ids.contains(&extras::HOT_WATER_BOOST)
                && !without.endpoints(false, false).contains(&extras::HOT_WATER_BOOST)
        );
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "ascending: {ids:?}");
        // Hot water reported later is served at once; hot water gone waits for a restart.
        assert!(without.grows_into(&with, false, false));
        assert!(!with.grows_into(&without, false, false));
        assert!(!with.grows_into(
            &Shape::of(&nest(dev(true), crate::fields! {"can_heat" => true, "can_cool" => true})),
            false,
            false
        ));
    }

    #[test]
    fn endpoints_sharing_a_device_type_carry_distinct_non_empty_tags() {
        let dev = crate::fields! {
            "has_fan" => true,
            "has_air_filter" => true,
            "has_hot_water_control" => true,
            "has_heat_pump" => true,
            "has_aux_heat" => true,
            "has_emer_heat" => true,
        };
        let sh = crate::fields! {"can_heat" => true, "can_cool" => true};
        let shape = Shape::of(&nest(dev, sh));
        let endpoints = endpoints_for(&shape, false, true);
        let mut by_device_type: std::collections::HashMap<u16, Vec<&Endpoint>> = std::collections::HashMap::new();
        for e in &endpoints {
            if e.id == endpoints::ROOT_ENDPOINT_ID {
                continue;
            }
            for dt in e.device_types {
                by_device_type.entry(dt.dtype).or_default().push(e);
            }
        }
        let mut sharing_a_device_type = 0;
        for (dtype, group) in by_device_type {
            if group.len() < 2 {
                continue;
            }
            sharing_a_device_type += group.len();
            let mut seen = std::collections::HashSet::new();
            for e in group {
                assert!(
                    !e.semantic_tags.is_empty(),
                    "endpoint {} (device type {dtype:#06x}) has an empty TagList",
                    e.id
                );
                for tag in e.semantic_tags {
                    assert!(tag.namespace_id != 0 && tag.label.is_some(), "endpoint {} has an unnamed tag", e.id);
                    assert!(
                        seen.insert((tag.mfg_code, tag.namespace_id, tag.tag)),
                        "endpoint {} repeats a sibling's tag (device type {dtype:#06x})",
                        e.id
                    );
                }
            }
        }
        assert!(sharing_a_device_type > 10, "this shape should exercise several duplicated device types");
    }

    /// The 1.6 data model's revisions of the standard clusters and device
    /// types the node serves, which SpecificationVersion 1.6.0 commits to.
    #[test]
    fn clusters_and_device_types_are_at_their_1_6_revisions() {
        const CLUSTERS: &[(u32, u16)] = &[
            (0x0003, 6),
            (0x0004, 4),
            (0x0006, 6),
            (0x001D, 3),
            (0x001F, 3),
            (0x0028, 6),
            (0x002A, 1),
            (0x002F, 3),
            (0x0030, 2),
            (0x0031, 2),
            (0x0033, 3),
            (0x0034, 1),
            (0x0035, 3),
            (0x0036, 1),
            (0x0038, 2),
            (0x0039, 6),
            (0x003C, 1),
            (0x003E, 2),
            (0x003F, 3),
            (0x0040, 1),
            (0x0050, 2),
            (0x0062, 1),
            (0x0094, 2),
            (0x009E, 1),
            (0x0201, 11),
            (0x0202, 6),
            (0x0204, 2),
            (0x0400, 5),
            (0x0402, 6),
            (0x0405, 5),
            (0x0406, 7),
        ];
        const DEVICE_TYPES: &[(u16, u16)] = &[
            (0x000E, 2),
            (0x0011, 1),
            (0x0012, 1),
            (0x0013, 3),
            (0x0016, 4),
            (0x0027, 1),
            (0x002B, 4),
            (0x0106, 4),
            (0x0107, 4),
            (0x010A, 4),
            (0x0301, 6),
            (0x0302, 3),
            (0x050F, 1),
        ];
        let dev = crate::fields! {
            "has_fan" => true, "has_air_filter" => true, "has_hot_water_control" => true,
            "has_heat_pump" => true, "has_aux_heat" => true, "has_emer_heat" => true,
        };
        let mut shape = Shape::of(&nest(dev, crate::fields! {"can_heat" => true, "can_cool" => true}));
        shape.boiler.telemetry = true;
        shape.themes = true;
        shape.sensors = vec![sensors::AGGREGATOR + 1];
        for thread in [false, true] {
            for e in endpoints_for(&shape, thread, true) {
                // Manufacturer-specific clusters carry a vendor prefix.
                for c in e.clusters.iter().filter(|c| c.id >> 16 == 0) {
                    let spec = CLUSTERS.iter().find(|(id, _)| *id == c.id).map(|(_, rev)| *rev);
                    assert_eq!(Some(c.revision), spec, "cluster {:#06x} on endpoint {}", c.id, e.id);
                }
                for d in e.device_types {
                    let spec = DEVICE_TYPES.iter().find(|(id, _)| *id == d.dtype).map(|(_, rev)| *rev);
                    assert_eq!(Some(d.drev), spec, "device type {:#06x} on endpoint {}", d.dtype, e.id);
                }
            }
        }
    }

    #[test]
    fn a_new_shape_bumps_the_configuration_version_once() {
        use rs_matter::dm::devices::test::TEST_DEV_ATT;
        use rs_matter::sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef};
        let dir = std::env::temp_dir().join(format!("nestlocal-matter-shape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let comm = BasicCommData {
            password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
                &20202021u32.to_le_bytes(),
            )),
            discriminator: 3840,
        };
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, comm.into(), &TEST_DEV_ATT, MATTER_PORT);
        let kv = matter.kv(DirKvBlobStore::new(dir.clone()));
        matter.startup(&kv).unwrap();
        let version = || matter.with_state(|state| state.basic_info_settings.configuration_version);
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true});
        let first = version();
        let note = |thread, external| {
            let shape = Shape::of(&unit);
            let network = if thread { "thread" } else { "wifi" };
            note_shape(&matter, &kv, &dir, network, &shape, &shape.endpoints(thread, external))
        };
        assert!(note(false, false), "none served before");
        assert!(!note(false, false), "the same again");
        let device = format!("device.{}", unit.bridge.serial);
        unit.bridge.store.merge(&device, &crate::fields! {"has_hot_water_control" => true}, 0, 0, true);
        assert!(note(false, false));
        // The external temperature's endpoints, with the unit's own unchanged.
        assert!(note(false, true));
        assert!(!note(false, true));
        assert_eq!(version(), first + 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn logs_rs_matters_warnings_and_pairing_codes_only() {
        use log::{Level, Log as _, Metadata};
        let enabled =
            |level: Level, target: &str| LOG.enabled(&Metadata::builder().level(level).target(target).build());
        assert!(enabled(Level::Warn, "rs_matter_transport"));
        assert!(enabled(Level::Error, "rs_matter_sc::pase"));
        assert!(enabled(Level::Info, "rs_matter_node"));
        // A controller reading a cluster the unit lacks is routine.
        assert!(!enabled(Level::Error, "rs_matter_im::busy"));
        assert!(!enabled(Level::Info, "rs_matter_transport"));
        assert!(!enabled(Level::Debug, "rs_matter_node"));
    }

    #[test]
    fn the_serial_gives_the_week_the_unit_was_made() {
        // The gen 3's: week 25 of 2016, the week of its build_date, 2016-06-18.
        assert_eq!(serial_week("09AA01AC25160NMZ"), chrono::NaiveDate::from_ymd_opt(2016, 6, 12));
        // The gen 2's: week 50 of 2012, as its credentials' AB201250 says.
        assert_eq!(serial_week("02AA01AB501203EQ"), chrono::NaiveDate::from_ymd_opt(2012, 12, 9));
        assert_eq!(serial_week("02AA01ABQEMU0001"), None);
        assert_eq!(serial_week("short"), None);
    }

    #[test]
    fn passcodes() {
        assert!(check_passcode(20202021).is_ok());
        for bad in [0, 11111111, 12345678, 87654321, 99999999, 100_000_000] {
            assert!(check_passcode(bad).is_err(), "{bad} accepted");
        }
    }

    #[test]
    fn the_device_name_becomes_the_node_label_and_stays_after_a_restart() {
        use rs_matter::dm::devices::test::TEST_DEV_ATT;
        use rs_matter::sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef};
        let dir = std::env::temp_dir().join(format!("nestlocal-matter-label-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let comm = || BasicCommData {
            password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
                &20202021u32.to_le_bytes(),
            )),
            discriminator: 3840,
        };
        let info = BasicInfoConfig::new();
        let matter = Matter::new(&info, comm().into(), &TEST_DEV_ATT, MATTER_PORT);
        let kv = matter.kv(DirKvBlobStore::new(dir.clone()));
        matter.startup(&kv).unwrap();
        assert!(label_node(&matter, &kv, "Nest FamRm"));
        assert!(!label_node(&matter, &kv, &"x".repeat(33)), "past Matter's 32 bytes");
        assert_eq!(
            matter.with_state(|state| state.basic_info_settings.node_label.to_string()),
            "Nest FamRm",
            "a name refused leaves the label"
        );
        let restarted = Matter::new(&info, comm().into(), &TEST_DEV_ATT, MATTER_PORT);
        restarted.startup(restarted.kv(DirKvBlobStore::new(dir.clone()))).unwrap();
        assert_eq!(restarted.with_state(|state| state.basic_info_settings.node_label.to_string()), "Nest FamRm");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
