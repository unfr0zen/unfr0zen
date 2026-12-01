//! The Home Assistant side: MQTT discovery for the thermostat, one JSON
//! state topic every entity reads from, and command topics that change
//! buckets. A changed bucket goes to nlclient on its held subscribe; what
//! the unit then does comes back through its own PUTs, so Home Assistant
//! shows what the unit did, not what was asked.
//!
//!   <prefix>/<serial>/availability     online while nlclient calls in and the
//!                                      broker has nestlocal, else offline
//!                                      (retained, will)
//!   <prefix>/<serial>/state            the computed state (retained)
//!   <prefix>/<serial>/opentherm/state  read-only boiler state (retained)
//!   <prefix>/<serial>/opentherm/availability  freshness of boiler diagnostics
//!   <prefix>/<serial>/raw/<bucket>     each bucket, whole (retained)
//!   <prefix>/<serial>/heating_times    the schedule by day, schedule.rs's
//!                                      shown (retained); set/heating_times
//!                                      replaces the days it names
//!   <prefix>/<serial>/hot_water_times  the hot water schedule by day,
//!                                      hotwater.rs's shown (retained) while
//!                                      the unit has hot water control and
//!                                      nlclient has synced it, else empty;
//!                                      set/hot_water_times likewise
//!   <prefix>/<serial>/set/<command>    Home Assistant's commands
//!   <prefix>/<serial>/set/raw/<bucket> merge a JSON object into a bucket
//!                                      (anything the entities don't cover)
//!   <prefix>/<serial>/update           unfr0zen's installed and latest
//!                                      versions (retained, update.rs)
//!   <prefix>/<serial>/set/update       install installs the latest; an
//!                                      http(s) URL, the bundle there
//!   <prefix>/<serial>/set/theme        the home screen theme to show, by its
//!                                      id or label (with -themes, theme.rs)

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::sync::{mpsc, Notify};

use crate::clock;
use crate::commands::{
    AUX_LOCKOUT, COMPRESSOR_LOCKOUT, ECO_HIGH, ECO_LOW, HEAT_PUMP_BALANCE, LOCK, LOCK_HIGH, LOCK_LOW, LOCK_ON,
    LOCK_PIN_HASH,
};
use crate::fields;
use crate::json::{num, number, sprint, truthy, Fields};
use crate::liveness::Liveness;
use crate::logf;
use crate::mqtt;
use crate::naming::{Names, Naming};
use crate::occupancy::Occupancy;
use crate::store::{Object, Store};
use crate::weather::Outdoor;

/// How long Home Assistant is given to remove the entities before they are
/// announced under a new root; announced sooner, it would keep their IDs.
const RENAME_WAIT: Duration = Duration::from_secs(2);

pub struct Bridge {
    pub(crate) me: Weak<Bridge>,
    pub serial: String,
    pub base: String,
    discovery: String,
    pub store: Arc<Store>,
    pub outdoor: Arc<Outdoor>,
    live: Option<Arc<Liveness>>,
    /// nlclient runs with using_wwn_boiler: it heats while it reports
    /// can_heat false (heatlink.rs).
    wwn_boiler: bool,
    /// The stand-in sensor, with -external-temperature (sensor/).
    pub sensor: OnceLock<Arc<crate::sensor::Sensor>>,
    /// The home screen themes, with -themes (theme.rs).
    themes: OnceLock<Arc<crate::theme::Catalog>>,
    /// unfr0zen's versions and updates (update.rs).
    updates: OnceLock<Arc<crate::update::Updates>>,
    /// Motion seen lately, from nlclient's event log (occupancy.rs).
    pub occupancy: Arc<Occupancy>,
    /// Boiler measurements collected by stock nlclient.
    pub opentherm: Arc<crate::opentherm::Watch>,
    boiler_published: Mutex<Option<crate::opentherm::Snapshot>>,
    /// Motion seen elsewhere, handed to nlclient, where the unit has a
    /// backplate UART for it (motion.rs).
    pub motion: OnceLock<Arc<crate::motion::Motion>>,
    /// The screen brightness the unit shows (brightness.rs).
    pub brightness: Arc<crate::brightness::Watch>,
    /// Whether the unit has outside power (power.rs).
    pub power: Arc<crate::power::Watch>,
    mqtt: OnceLock<mqtt::Client>,
    /// The unit's wakes since nestlocal started (wake.rs).
    wakes: AtomicU64,
    announced: Mutex<Option<BTreeMap<String, String>>>, // discovery topic -> config last published
    /// <base>/hot_water_times as last published; None: not since connecting.
    hot_water_times: Mutex<Option<String>>,
    /// Held while a command reads a bucket and writes its change, so two
    /// commands editing one bucket don't undo each other.
    pub(crate) applying: Mutex<()>,
    pub(crate) schedule_alarm: OnceLock<Arc<crate::wake::Alarm>>,
    /// Serializes reading the next deadline with programming its wake alarm.
    pub(crate) schedule_programming: Mutex<()>,
    /// The wake alarm retries a failed hold expiry no earlier than this, Unix seconds.
    pub(crate) hold_retry: Mutex<i64>,
    naming: Mutex<Naming>,
    /// The entities are removed, waiting out RENAME_WAIT.
    renaming: AtomicBool,
    time_asked: Mutex<Option<SystemTime>>, // when ask_time last asked, wall clock
    time_ok: mpsc::Sender<()>,             // Home Assistant answered in time
    time_ok_rx: Mutex<Option<mpsc::Receiver<()>>>,
    /// Has keep_boost look at the running hot water boost again: a bucket
    /// changed, or the unit woke.
    boost_check: Notify,
}

impl Bridge {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        prefix: &str,
        discovery: &str,
        serial: &str,
        store: Arc<Store>,
        outdoor: Arc<Outdoor>,
        live: Option<Arc<Liveness>>,
        wwn_boiler: bool,
        naming: Naming,
    ) -> Arc<Bridge> {
        let (time_ok, time_ok_rx) = mpsc::channel(1);
        Arc::new_cyclic(|me| Bridge {
            me: me.clone(),
            serial: serial.into(),
            base: format!("{prefix}/{serial}"),
            discovery: discovery.into(),
            store,
            outdoor,
            live,
            wwn_boiler,
            sensor: OnceLock::new(),
            themes: OnceLock::new(),
            updates: OnceLock::new(),
            occupancy: Arc::new(Occupancy::default()),
            opentherm: Arc::new(crate::opentherm::Watch::default()),
            boiler_published: Mutex::new(None),
            motion: OnceLock::new(),
            brightness: Arc::new(crate::brightness::Watch::default()),
            power: Arc::new(crate::power::Watch::default()),
            mqtt: OnceLock::new(),
            wakes: AtomicU64::new(0),
            announced: Mutex::new(None),
            hot_water_times: Mutex::new(None),
            applying: Mutex::new(()),
            schedule_alarm: OnceLock::new(),
            schedule_programming: Mutex::new(()),
            hold_retry: Mutex::new(0),
            naming: Mutex::new(naming),
            renaming: AtomicBool::new(false),
            time_asked: Mutex::new(None),
            time_ok,
            time_ok_rx: Mutex::new(Some(time_ok_rx)),
            boost_check: Notify::new(),
        })
    }

    /// The device's name, for MQTT and Matter alike.
    pub fn device_name(&self) -> String {
        self.naming.lock().unwrap().wanted.device.clone()
    }

    /// The name Matter's NodeLabel is to take, if the install gave a new one.
    pub fn matter_label_due(&self) -> Option<String> {
        self.naming.lock().unwrap().matter_label_due()
    }

    /// Matter's NodeLabel took the name given.
    pub fn matter_labelled(&self) {
        self.naming.lock().unwrap().matter_labelled();
    }

    /// What regulates, with the stand-in sensor: it, or the backplate.
    pub fn temperature_source(&self) -> Option<&'static str> {
        let sensor = self.sensor.get()?;
        let active = crate::sensor::selected(&self.store, &self.serial, &sensor.bucket);
        Some(if active { sensor.source() } else { "backplate" })
    }

    /// What the entities show, from the device and shared buckets, with the
    /// stand-in sensor's reading as the current temperature while it
    /// regulates: nlclient updates shared's only in steps of half a degree.
    pub fn state(&self, dev: &Fields, sh: &Fields) -> Fields {
        let mut s = state(dev, sh);
        // The boiler's controls, each only while it can be used.
        let boiler = self.opentherm.snapshot();
        let radiant = boiler.true_radiant(dev);
        let controls: [(&str, Option<Value>); 5] = [
            ("radiant_control_enabled", radiant.then(|| dev["radiant_control_enabled"].clone())),
            ("true_radiant_max_duration", radiant.then(|| radiant_hours(dev).into())),
            ("opentherm_hot_water_target", boiler.hot_water_limits(dev).map(|_| dev["hot_water_temperature"].clone())),
            ("opentherm_live_supply_limit", boiler.live_supply.map(|(now, _, _)| now.into())),
            ("opentherm_supply_write_status", boiler.live_status.map(Value::from)),
        ];
        for (key, value) in controls {
            if let Some(value) = value {
                s.insert(key.into(), value);
            }
        }
        let schedule = self.schedule_status();
        s.insert("schedule_enabled".into(), schedule.enabled.into());
        s.insert("hold".into(), schedule.hold_until.is_some().into());
        s.insert("hold_duration".into(), schedule.hold_minutes.into());
        s.insert("hold_until".into(), schedule.hold_until.map_or(Value::Null, Value::from));
        if self.temperature_source() == Some("external") {
            if let Some(reading) = self.sensor.get().and_then(|sensor| sensor.reading()) {
                s.insert("current_temperature".into(), shown(Some(&reading.into())));
            }
        }
        s
    }

    /// Takes readings for the sensor and shows what it does.
    pub fn attach_updates(self: &Arc<Self>, updates: Arc<crate::update::Updates>) {
        let bridge = Arc::downgrade(self);
        updates.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_update();
            }
        });
        let _ = self.updates.set(updates);
    }

    pub fn updates(&self) -> Option<&Arc<crate::update::Updates>> {
        self.updates.get()
    }

    fn publish_update(&self) {
        if let Some(updates) = self.updates.get() {
            self.publish(&format!("{}/update", self.base), true, updates.state().to_string().as_bytes());
        }
    }

    /// Publishes the themes on offer and the one shown, again as they
    /// change, and takes set/theme.
    pub fn attach_themes(self: &Arc<Self>, themes: Arc<crate::theme::Catalog>) {
        let bridge = Arc::downgrade(self);
        themes.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        let _ = self.themes.set(themes);
    }

    /// The home screen themes, with -themes.
    pub fn themes(&self) -> Option<&Arc<crate::theme::Catalog>> {
        self.themes.get()
    }

    pub fn attach_sensor(self: &Arc<Self>, sensor: Arc<crate::sensor::Sensor>) {
        let bridge = Arc::downgrade(self);
        sensor.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        let _ = self.sensor.set(sensor);
    }

    /// Connects to the broker, and from then on publishes every change and
    /// takes Home Assistant's commands.
    pub fn run(
        self: &Arc<Self>,
        broker: &mqtt::Broker,
        user: &str,
        password: &str,
        tls: Option<Arc<rustls::ClientConfig>>,
    ) {
        let options = mqtt::Options {
            client_id: format!("nestlocal-{}", self.serial),
            user: (!user.is_empty()).then(|| user.to_string()),
            password: password.into(),
            will: (format!("{}/availability", self.base), b"offline".to_vec()),
            tls,
        };
        let (client, connection) = mqtt::Client::new(broker.clone(), options);
        let _ = self.mqtt.set(client);
        let bridge = self.clone();
        self.store.watch(move |o| bridge.changed(o));
        let bridge = Arc::downgrade(self);
        self.occupancy.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        let bridge = Arc::downgrade(self);
        self.opentherm.on_change("mqtt", move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        let bridge = Arc::downgrade(self);
        self.brightness.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        let bridge = Arc::downgrade(self);
        self.power.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        if let Some(live) = &self.live {
            let bridge = self.clone();
            live.on_change(move |alive| bridge.publish_availability(alive));
        }
        tokio::spawn(self.clone().keep_time());
        tokio::spawn(self.clone().keep_boost());
        tokio::spawn(connection.run(self.clone()));
    }

    /// Asks Home Assistant for the time (its time automation); the answer
    /// comes to <base>/set/time.
    fn ask_time(&self) {
        let Some(c) = self.mqtt.get().filter(|c| c.is_connected()) else {
            return;
        };
        // The wall clock, not the monotonic one: that one stops while the
        // unit sleeps, and an answer that waited out a sleep must count as
        // late.
        *self.time_asked.lock().unwrap() = Some(SystemTime::now());
        c.publish(&format!("{}/time/request", self.base), b"", 0, false);
    }

    /// Takes Home Assistant's answer, seconds since 1970, if it is prompt.
    pub fn time_answer(&self, arg: &str) -> Result<(), String> {
        let seconds =
            arg.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 1e9).ok_or("expected seconds since 1970")?;
        let Some(asked) = self.time_asked.lock().unwrap().take() else {
            return Ok(()); // not asked
        };
        if clock::answer(asked, UNIX_EPOCH + Duration::from_secs_f64(seconds), "Home Assistant") {
            let _ = self.time_ok.try_send(());
        }
        Ok(())
    }

    /// Asks Home Assistant for the time every minute until it answers, then
    /// every 6 hours.
    async fn keep_time(self: Arc<Self>) {
        let Some(mut answered) = self.time_ok_rx.lock().unwrap().take() else {
            return;
        };
        loop {
            self.ask_time();
            tokio::select! {
                Some(()) = answered.recv() => tokio::time::sleep(clock::RECHECK).await,
                _ = tokio::time::sleep(clock::RETRY) => {}
            }
        }
    }

    /// Wakes at hot water boost expiry. Remaining-minute reports must not
    /// wake a sleeping thermostat every minute.
    pub fn wake_for_boost(self: &Arc<Self>) {
        let alarm = match crate::wake::Alarm::new() {
            Ok(alarm) => Arc::new(alarm),
            Err(e) => {
                logf!("wake: no alarm clock ({e}): hot water boost expiry is reported at the next wake");
                return;
            }
        };
        let key = format!("device.{}", self.serial);
        let arm = {
            let (store, alarm, key) = (self.store.clone(), alarm.clone(), key.clone());
            let programming = Arc::new(Mutex::new(()));
            move || {
                let _programming = programming.lock().unwrap();
                let dev = store.get(&key).map(|o| o.value).unwrap_or_default();
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
                let at = number(dev.get("hot_water_boost_time_to_end")).filter(|end| *end > now).map(|end| end + 2.0);
                if let Err(e) = alarm.set(at) {
                    logf!("wake: boost alarm: {e}");
                }
            }
        };
        arm();
        let watched = arm.clone();
        let (store, timed_key) = (self.store.clone(), key.clone());
        self.store.watch(move |o| {
            if o.key == key {
                watched();
            }
        });
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _runtime = runtime.enter();
            loop {
                match alarm.wait() {
                    Ok(()) => {
                        store.notify_time_changed(&timed_key);
                        arm();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        logf!("wake: boost alarm wait: {e}");
                        break;
                    }
                }
            }
        });
    }

    /// Publishes the state when the running hot water boost's length steps
    /// down or ends, which no bucket change marks. The boost ends on the
    /// wall clock and tokio's timers stop while the unit sleeps: each wake
    /// looks again.
    async fn keep_boost(self: Arc<Self>) {
        let mut seen = None;
        loop {
            let dev = self.store.get(&format!("device.{}", self.serial)).map(|o| o.value).unwrap_or_default();
            if boost_stepped(&dev, &mut seen) {
                self.publish_state();
            }
            let step = hot_water_boost_step(&dev).map(|left| Duration::from_secs_f64(left + 1.0));
            tokio::select! {
                _ = self.boost_check.notified() => {}
                _ = tokio::time::sleep(step.unwrap_or(Duration::ZERO)), if step.is_some() => {}
            }
        }
    }

    fn connected(&self) {
        logf!("mqtt: connected");
        *self.announced.lock().unwrap() = None;
        *self.hot_water_times.lock().unwrap() = None;
        *self.boiler_published.lock().unwrap() = None;
        if let Some(c) = self.mqtt.get() {
            c.subscribe(&format!("{}/set/#", self.base));
            c.subscribe("homeassistant/status");
        }
        self.publish_availability(self.live.as_ref().is_some_and(|l| l.alive()));
        self.ask_time();
        for o in self.store.all() {
            self.publish_raw(&o);
        }
        self.publish_state();
        self.publish_update();
    }

    fn message(&self, topic: &str, payload: &[u8]) {
        if topic == "homeassistant/status" {
            if payload == b"online" {
                // Home Assistant restarted: announce again, and rename again
                // if it may have missed the last.
                self.naming.lock().unwrap().home_assistant_started();
                *self.announced.lock().unwrap() = None;
                *self.boiler_published.lock().unwrap() = None;
                self.publish_state();
            }
        } else if topic == format!("{}/set/update", self.base) {
            let text = String::from_utf8_lossy(payload);
            match (self.updates.get(), crate::update::request(&text)) {
                (Some(updates), Some(request)) => updates.install(request),
                _ => logf!("mqtt: update {text:?}: install, or a bundle's http(s) URL"),
            }
        } else if topic == format!("{}/set/theme", self.base) {
            let name = String::from_utf8_lossy(payload);
            match self.themes.get() {
                Some(themes) => {
                    if let Err(e) = themes.pick(&name) {
                        logf!("mqtt: theme: {e}");
                    }
                }
                None => logf!("mqtt: theme {name:?}: themes are not installed (-themes)"),
            }
        } else if topic.starts_with(&format!("{}/set/", self.base)) {
            self.command(topic, payload);
        }
    }

    /// The unit woke (wake.rs): the connection checks its keepalive.
    pub fn woke(&self) {
        self.wakes.fetch_add(1, Ordering::Relaxed);
        self.boost_check.notify_one();
        if let Some(c) = self.mqtt.get() {
            c.woke();
        }
    }

    /// Whether `topic` sets the boiler's supply limit. A retained one is an
    /// old command the broker replays on every subscription, which must not
    /// move the boiler's limit again: the handler drops it.
    fn supply_command(&self, topic: &str) -> bool {
        topic.strip_prefix(&self.base) == Some("/set/opentherm_live_supply_limit")
    }

    /// Whether the connection, an update or a supply write needs the unit
    /// awake for now (wake.rs).
    pub fn holds_awake(&self) -> bool {
        self.mqtt.get().is_some_and(mqtt::Client::holds_awake)
            || self.updates.get().is_some_and(|u| u.installing())
            || self.opentherm.writing()
    }

    fn publish_availability(&self, alive: bool) {
        if let Some(c) = self.mqtt.get() {
            c.publish(
                &format!("{}/availability", self.base),
                if alive { "online" } else { "offline" }.as_bytes(),
                1,
                true,
            );
        }
    }

    /// Whether the publish was queued.
    fn publish(&self, topic: &str, retain: bool, payload: &[u8]) -> bool {
        self.mqtt.get().is_some_and(|c| c.publish(topic, payload, 0, retain))
    }

    fn changed(&self, o: &Object) {
        self.publish_raw(o);
        self.publish_state();
        self.boost_check.notify_one();
    }

    fn publish_raw(&self, o: &Object) {
        let typ = o.key.split_once('.').map_or(o.key.as_str(), |(t, _)| t);
        // The lock PIN's hash stays on the unit: four digits are soon guessed from it.
        let mut value = o.value.clone();
        value.remove(LOCK_PIN_HASH);
        self.publish(&format!("{}/raw/{typ}", self.base), true, Value::Object(value).to_string().as_bytes());
        if o.key == format!("schedule.{}", self.serial) {
            let configured = self.configured_schedule();
            let o = configured.as_ref().unwrap_or(o);
            let times = crate::schedule::shown(&o.value);
            self.publish(
                &format!("{}/schedule", self.base),
                true,
                crate::schedule::schedule_json(&o.value, &times).to_string().as_bytes(),
            );
            self.publish(&format!("{}/heating_times", self.base), true, times.to_string().as_bytes());
        }
    }

    /// The hot water schedule's bucket, once nlclient has synced it.
    pub fn hot_water_schedule(&self) -> Option<Object> {
        self.store
            .all()
            .into_iter()
            .find(|o| o.key.starts_with("custom_schedule.") && crate::hotwater::is_hot_water(&o.value))
    }

    /// Buckets of this unit, by type: device, shared, ... With
    /// using_wwn_boiler, shared has can_heat true, as the unit heats.
    pub fn buckets(&self) -> BTreeMap<String, Fields> {
        self.store
            .all()
            .into_iter()
            .filter_map(|o| {
                let (typ, id) = o.key.split_once('.').unwrap_or((o.key.as_str(), ""));
                (id == self.serial).then(|| {
                    let mut value = o.value.clone();
                    if self.wwn_boiler && typ == "shared" {
                        value.insert("can_heat".into(), true.into());
                    }
                    (typ.to_string(), value)
                })
            })
            .collect()
    }

    /// What nlclient runs with since heatlink.rs restarted it.
    pub(crate) fn publish_state(&self) {
        self.publish_boiler();
        let buckets = self.buckets();
        let (Some(dev), Some(sh)) = (buckets.get("device"), buckets.get("shared")) else {
            return; // the unit has not reported yet
        };
        self.announce(dev, sh);
        let shown = self.shown(dev, sh);
        self.publish(&format!("{}/state", self.base), true, Value::Object(shown).to_string().as_bytes());
        self.publish_hot_water_times(dev);
    }

    /// The boiler is a linked device, with its own state and freshness.
    fn publish_boiler(&self) {
        let snapshot = self.opentherm.snapshot();
        let mut last = self.boiler_published.lock().unwrap();
        if last.as_ref() == Some(&snapshot) {
            return;
        }
        let state = Value::Object(snapshot.values.clone()).to_string();
        let sent = self.publish(&format!("{}/opentherm/state", self.base), true, state.as_bytes());
        let available = if snapshot.available() { b"online".as_slice() } else { b"offline".as_slice() };
        if self.publish(&format!("{}/opentherm/availability", self.base), true, available) && sent {
            *last = Some(snapshot);
        }
    }

    /// The hot water schedule, only on a unit with hot water control: an
    /// empty retained message clears it otherwise. Sent when it changes.
    fn publish_hot_water_times(&self, dev: &Fields) {
        let times = match self.hot_water_schedule() {
            Some(hw) if truthy(dev.get("has_hot_water_control")) => crate::hotwater::shown(&hw.value).to_string(),
            _ => String::new(),
        };
        let mut last = self.hot_water_times.lock().unwrap();
        // Remembered once queued: one dropped goes again with the next state.
        if last.as_deref() != Some(times.as_str())
            && self.publish(&format!("{}/hot_water_times", self.base), true, times.to_string().as_bytes())
        {
            *last = Some(times);
        }
    }

    /// The state, with what no bucket holds: occupancy, the brightness the
    /// unit shows, outside power and the stand-in sensor.
    fn shown(&self, dev: &Fields, sh: &Fields) -> Fields {
        let mut shown = self.state(dev, sh);
        if let Some((heat, cool)) = eco_targets(&shown) {
            let low = heat.map_or(Value::Null, num);
            let high = cool.map_or(Value::Null, num);
            match shown["mode"].as_str() {
                Some("heat") => {
                    shown.insert("target".into(), low);
                }
                Some("cool") => {
                    shown.insert("target".into(), high);
                }
                Some("heat_cool") => {
                    shown.insert("target_low".into(), low);
                    shown.insert("target_high".into(), high);
                }
                _ => {}
            }
        }
        shown.insert("occupancy".into(), self.occupancy.occupied().into());
        let (brightness, automatic) = crate::brightness::reported(dev, self.brightness.shown());
        shown.insert("screen_brightness".into(), brightness.map_or(Value::Null, Value::from));
        shown.insert("screen_brightness_auto".into(), automatic.into());
        shown.insert("external_power".into(), self.power.external().map_or(Value::Null, Value::from));
        if let Some(sensor) = self.sensor.get() {
            shown.insert("external_temperature".into(), sensor.reading().map_or(Value::Null, Value::from));
            shown.insert("temperature_source".into(), self.temperature_source().map_or(Value::Null, Value::from));
        }
        // How the connection fares, since nestlocal started: in the state a
        // reconnection publishes, so a drop shows at once.
        if let Some(themes) = self.themes.get() {
            shown.insert("theme".into(), themes.shown().into());
            let offered = themes.offered().into_iter().map(|(id, label)| serde_json::json!({"id": id, "label": label}));
            shown.insert("themes".into(), Value::Array(offered.collect()));
        }
        let (reconnects, last_end) = self.mqtt.get().map(mqtt::Client::diagnostics).unwrap_or_default();
        shown.insert("mqtt_reconnects".into(), reconnects.into());
        shown.insert("mqtt_last_disconnect".into(), last_end.map_or(Value::Null, Value::from));
        shown.insert("wakes".into(), self.wakes.load(Ordering::Relaxed).into());
        shown
    }

    /// Publishes Home Assistant discovery, for what this unit's equipment
    /// can do (can_heat, has_fan, ...). Again only when that changes.
    fn announce(&self, dev: &Fields, sh: &Fields) {
        let connected = self.mqtt.get().is_some_and(|c| c.is_connected());
        let (names, rename) = {
            let naming = self.naming.lock().unwrap();
            (naming.wanted.clone(), naming.rename_due())
        };
        if rename && (!connected || self.renaming.load(Ordering::Relaxed)) {
            return;
        }
        let Names { device: name, root } = names;
        let id = Names::default_for(&self.serial).root;
        let mut device = fields! {
            "identifiers" => vec![id.clone()],
            "name" => name,
            "manufacturer" => "Google Nest",
            "serial_number" => self.serial.clone(),
        };
        for (field, key) in [("model", "model_version"), ("sw_version", "current_version")] {
            if let Some(value) = dev.get(key).and_then(Value::as_str) {
                device.insert(field.into(), value.into());
            }
        }
        let st = format!("{}/state", self.base);
        let set = format!("{}/set/", self.base);
        let mut configs = BTreeMap::new(); // discovery topic -> config
        let mut add = |component: &str, key: &str, name: &str, extra: Fields| {
            let mut c = fields! {
                "name" => if name.is_empty() { Value::Null } else { name.into() }, // null: the device's own name
                "unique_id" => format!("{id}_{key}"),
                "default_entity_id" => format!("{component}.{root}_{key}"),
                "device" => Value::Object(device.clone()),
                "availability_topic" => format!("{}/availability", self.base),
                "state_topic" => st.clone(),
                // Commands at QoS 1, which the broker queues for the unit's
                // session while it is away; at 0 they would be dropped.
                "qos" => 1,
            };
            for (k, v) in extra {
                if v.is_null() {
                    c.remove(&k);
                } else {
                    c.insert(k, v);
                }
            }
            configs.insert(format!("{}/{component}/{id}/{key}/config", self.discovery), Value::Object(c).to_string());
        };
        let tmpl = |k: &str| format!("{{{{ value_json.{k} }}}}");
        let on_off = |k: &str| format!("{{{{ 'ON' if value_json.{k} else 'OFF' }}}}");

        let (can_heat, can_cool) = (truthy(sh.get("can_heat")), truthy(sh.get("can_cool")));
        let mut modes = vec!["off"];
        if can_heat {
            modes.push("heat");
        }
        if can_cool {
            modes.push("cool");
        }
        if can_heat && can_cool {
            modes.push("heat_cool");
        }
        // The setpoint step the unit's screen takes; Home Assistant takes a
        // step in its own unit, unconverted. Its finest precision is 0.1.
        let step = if sprint(dev.get("temperature_scale")) == "F" { 1.0 } else { 0.5 };
        let mut climate = fields! {
            "state_topic" => Value::Null,
            "modes" => modes,
            "temperature_unit" => "C",
            "precision" => num(0.1),
            "temp_step" => num(step),
            "min_temp" => 9,
            "max_temp" => 32,
            "mode_state_topic" => st.clone(),
            "mode_state_template" => tmpl("mode"),
            "mode_command_topic" => format!("{set}mode"),
            "action_topic" => st.clone(),
            "action_template" => tmpl("action"),
            "current_temperature_topic" => st.clone(),
            "current_temperature_template" => tmpl("current_temperature"),
            "current_humidity_topic" => st.clone(),
            "current_humidity_template" => tmpl("current_humidity"),
            "temperature_state_topic" => st.clone(),
            "temperature_state_template" => tmpl("target"),
            "temperature_command_topic" => format!("{set}target"),
            "preset_modes" => vec!["eco"],
            "preset_mode_state_topic" => st.clone(),
            "preset_mode_value_template" => tmpl("preset"),
            "preset_mode_command_topic" => format!("{set}preset"),
        };
        if can_heat && can_cool {
            // Home Assistant clears the single setpoint when a range is active.
            climate.extend(fields!{
                "temperature_state_template" => "{{ value_json.target if value_json.mode != 'heat_cool' else None }}",
                "temperature_low_state_topic" => st.clone(),
                "temperature_low_state_template" => "{{ value_json.target_low if value_json.mode == 'heat_cool' else None }}",
                "temperature_low_command_topic" => format!("{set}target_low"),
                "temperature_high_state_topic" => st.clone(),
                "temperature_high_state_template" => "{{ value_json.target_high if value_json.mode == 'heat_cool' else None }}",
                "temperature_high_command_topic" => format!("{set}target_high"),
            });
        }
        let has_fan = truthy(dev.get("has_fan"));
        if has_fan {
            climate.extend(fields! {
                "fan_modes" => vec!["auto", "on"],
                "fan_mode_state_topic" => st.clone(),
                "fan_mode_state_template" => tmpl("fan_mode"),
                "fan_mode_command_topic" => format!("{set}fan_mode"),
            });
        }
        add("climate", "thermostat", "", climate);

        let sensor = |add: &mut dyn FnMut(&str, &str, &str, Fields),
                      key: &str,
                      name: &str,
                      unit: &str,
                      class: &str,
                      extra: Fields| {
            let mut c = fields! {"value_template" => tmpl(key), "state_class" => "measurement"};
            if !unit.is_empty() {
                c.insert("unit_of_measurement".into(), unit.into());
            }
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            c.extend(extra);
            add("sensor", key, name, c);
        };
        let diag = || fields! {"entity_category" => "diagnostic"};
        sensor(&mut add, "current_temperature", "Temperature", "°C", "temperature", Fields::new());
        sensor(&mut add, "current_humidity", "Humidity", "%", "humidity", Fields::new());
        sensor(&mut add, "backplate_temperature", "Backplate temperature", "°C", "temperature", diag());
        if self.sensor.get().is_some() {
            sensor(&mut add, "external_temperature", "External temperature", "°C", "temperature", diag());
            add(
                "sensor",
                "temperature_source",
                "Temperature source",
                fields! {"value_template" => tmpl("temperature_source"), "entity_category" => "diagnostic", "icon" => "mdi:thermometer-lines"},
            );
        }
        sensor(&mut add, "battery", "Battery", "%", "battery", diag());
        sensor(&mut add, "battery_level", "Battery voltage", "V", "voltage", diag());
        sensor(
            &mut add,
            "rssi",
            "WiFi signal",
            "",
            "",
            fields! {"entity_category" => "diagnostic", "icon" => "mdi:wifi"},
        );
        add(
            "sensor",
            "time_to_target",
            "Time to temperature",
            fields! {"value_template" => tmpl("time_to_target"), "device_class" => "timestamp"},
        );
        add("sensor", "hvac_action", "HVAC action", fields! {"value_template" => tmpl("action"), "icon" => "mdi:hvac"});
        add(
            "sensor",
            "local_ip",
            "IP address",
            fields! {"value_template" => tmpl("local_ip"), "entity_category" => "diagnostic", "icon" => "mdi:ip-network"},
        );
        for (key, name, icon) in
            [("mqtt_reconnects", "MQTT reconnects", "mdi:connection"), ("wakes", "Wakes", "mdi:sleep-off")]
        {
            add(
                "sensor",
                key,
                name,
                fields! {"value_template" => tmpl(key), "state_class" => "total_increasing", "entity_category" => "diagnostic", "icon" => icon},
            );
        }
        add(
            "sensor",
            "mqtt_last_disconnect",
            "MQTT last disconnect",
            fields! {"value_template" => tmpl("mqtt_last_disconnect"), "entity_category" => "diagnostic", "icon" => "mdi:lan-disconnect"},
        );
        if truthy(dev.get("has_air_filter")) {
            sensor(
                &mut add,
                "filter_runtime_h",
                "Filter runtime",
                "h",
                "duration",
                fields! {"state_class" => "total_increasing", "entity_category" => "diagnostic"},
            );
        }

        let mut binary = |key: &str, name: &str, class: &str, extra: Fields| {
            let mut c = fields! {"value_template" => on_off(key)};
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            c.extend(extra);
            add("binary_sensor", key, name, c);
        };
        if can_heat {
            binary("heating", "Heating", "heat", Fields::new());
        }
        if can_cool {
            binary("cooling", "Cooling", "cold", Fields::new());
        }
        if has_fan {
            binary("fan_running", "Fan", "running", Fields::new());
        }
        for (key, name) in wired_stages(dev) {
            binary(key, name, "running", Fields::new());
        }
        binary("leaf", "Leaf", "", fields! {"icon" => "mdi:leaf"});
        binary("occupancy", "Occupancy", "occupancy", Fields::new());
        binary("external_power", "External power", "plug", fields! {"entity_category" => "diagnostic"});
        binary("preconditioning_active", "Early-On active", "", fields! {"icon" => "mdi:clock-fast"});
        binary("sunlight_correction_active", "Sunblock active", "", fields! {"icon" => "mdi:weather-sunny"});
        binary("hvac_safety_shutoff_active", "Safety shutoff", "problem", fields! {"entity_category" => "diagnostic"});
        if truthy(dev.get("has_air_filter")) {
            binary("filter_replacement_needed", "Filter replacement", "problem", Fields::new());
        }
        if truthy(dev.get("has_hot_water_control")) {
            binary("hot_water_active", "Hot water", "heat", Fields::new());
        }
        if truthy(dev.get("has_humidifier")) {
            binary("humidifier_state", "Humidifier", "running", Fields::new());
        }
        if truthy(dev.get("has_dehumidifier")) {
            binary("dehumidifier_state", "Dehumidifier", "running", Fields::new());
        }

        let sw = |add: &mut dyn FnMut(&str, &str, &str, Fields), key: &str, name: &str, icon: &str| {
            add(
                "switch",
                key,
                name,
                fields! {
                    "value_template" => on_off(key),
                    "command_topic" => format!("{set}{key}"),
                    "entity_category" => "config",
                    "icon" => icon,
                },
            );
        };
        for (key, name, icon) in
            [("schedule_enabled", "Schedule", "mdi:calendar-clock"), ("hold", "Timed hold", "mdi:timer-pause")]
        {
            add(
                "switch",
                key,
                name,
                fields! {
                    "value_template" => on_off(key), "command_topic" => format!("{set}{key}"), "icon" => icon,
                },
            );
        }
        add(
            "number",
            "hold_duration",
            "Hold duration",
            fields! {
                "value_template" => tmpl("hold_duration"), "command_topic" => format!("{set}hold_duration"),
                "min" => 1, "max" => 1440, "step" => 1, "unit_of_measurement" => "min", "mode" => "box",
                "icon" => "mdi:timer-edit-outline",
            },
        );
        add(
            "button",
            "hold_renew",
            "Start or renew hold",
            fields! {
                "command_topic" => format!("{set}hold"), "payload_press" => "ON", "icon" => "mdi:timer-refresh-outline",
            },
        );
        sw(&mut add, "learning_mode", "Auto-Schedule", "mdi:school");
        sw(&mut add, "auto_away_enable", "Home/Away Assist", "mdi:home-account");
        sw(&mut add, "sunlight_correction_enabled", "Sunblock", "mdi:weather-sunny");
        let boiler_state = self.opentherm.snapshot();
        // With True Radiant, Early-On is the cooling's alone.
        let radiant = boiler_state.true_radiant(dev);
        if can_cool || !radiant {
            sw(&mut add, "preconditioning_enabled", "Early-On", "mdi:clock-fast");
        }
        if radiant {
            sw(&mut add, "radiant_control_enabled", "True Radiant", "mdi:heating-coil");
        }
        if radiant && radiant_hours(dev).is_some() {
            let topic = "true_radiant_max_duration";
            add(
                "number",
                topic,
                "True Radiant early start limit",
                fields! {
                    "command_topic" => format!("{set}{topic}"), "value_template" => tmpl(topic),
                    "min" => 0, "max" => 5, "step" => 1, "mode" => "box",
                    "unit_of_measurement" => "h", "device_class" => "duration", "entity_category" => "config",
                },
            );
        }
        if truthy(dev.get("has_hot_water_control")) {
            add(
                "switch",
                "hot_water_schedule",
                "Hot water schedule",
                fields! {
                    "value_template" => on_off("hot_water_schedule"),
                    "command_topic" => format!("{set}hot_water_schedule"),
                    "icon" => "mdi:water-boiler",
                },
            );
            add(
                "number",
                "hot_water_boost",
                "Hot water boost",
                fields! {
                    "value_template" => tmpl("hot_water_boost"),
                    "command_topic" => format!("{set}hot_water_boost"),
                    "min" => 0, "max" => HOT_WATER_BOOST_MAX_MINUTES, "step" => 1, "mode" => "box",
                    "unit_of_measurement" => "min",
                    "icon" => "mdi:water-boiler-alert",
                },
            );
        }
        if can_heat {
            sw(&mut add, "away_temperature_low_enabled", "Eco heat limit", "mdi:leaf");
        }
        if can_cool {
            sw(&mut add, "away_temperature_high_enabled", "Eco cool limit", "mdi:leaf");
        }

        let number_entity = |add: &mut dyn FnMut(&str, &str, &str, Fields),
                             key: &str,
                             name: &str,
                             min: f64,
                             max: f64,
                             step: f64,
                             unit: &str,
                             class: &str| {
            let mut c = fields! {
                "value_template" => tmpl(key),
                "command_topic" => format!("{set}{key}"),
                "min" => num(min),
                "max" => num(max),
                "step" => num(step),
                "unit_of_measurement" => unit,
                "entity_category" => "config",
                "mode" => "box",
            };
            // Home Assistant converts a temperature to its own unit system only with the class.
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            add("number", key, name, c);
        };
        if can_heat {
            number_entity(
                &mut add,
                "away_temperature_low",
                "Eco heat temperature",
                ECO_LOW.0,
                ECO_LOW.1,
                step,
                "°C",
                "temperature",
            );
        }
        if can_cool {
            number_entity(
                &mut add,
                "away_temperature_high",
                "Eco cool temperature",
                ECO_HIGH.0,
                ECO_HIGH.1,
                step,
                "°C",
                "temperature",
            );
        }
        // The temperature lock: on once a PIN is set, and the range it keeps
        // the setpoint in (low and high the same keep one temperature).
        sw(&mut add, "temperature_lock", "Temperature lock", "mdi:lock");
        for (key, name) in
            [("temperature_lock_low", "Temperature lock low"), ("temperature_lock_high", "Temperature lock high")]
        {
            number_entity(&mut add, key, name, LOCK.0, LOCK.1, step, "°C", "temperature");
        }
        add(
            "text",
            "temperature_lock_pin",
            "Temperature lock PIN",
            // Never read back: its state stays empty, so the PIN sent isn't
            // kept as the entity's state.
            fields! {
                "value_template" => "{{ '' }}",
                "command_topic" => format!("{set}temperature_lock_pin"),
                "mode" => "password",
                "pattern" => "^([0-9]{4})?$",
                "min" => 0,
                "max" => 4,
                "entity_category" => "config",
                "icon" => "mdi:dialpad",
            },
        );
        // A heat pump's outdoor lockouts and Heat Pump Balance, as its
        // Equipment settings and Nest Sense offer them.
        if truthy(dev.get("has_heat_pump")) {
            sw(&mut add, "heat_pump_comp_threshold_enabled", "Compressor lockout", "mdi:heat-pump-outline");
            number_entity(
                &mut add,
                "heat_pump_comp_threshold",
                "Compressor lockout temperature",
                COMPRESSOR_LOCKOUT.0,
                COMPRESSOR_LOCKOUT.1,
                step,
                "°C",
                "temperature",
            );
            if truthy(dev.get("has_aux_heat")) {
                sw(&mut add, "heat_pump_aux_threshold_enabled", "Aux heat lockout", "mdi:radiator-disabled");
                number_entity(
                    &mut add,
                    "heat_pump_aux_threshold",
                    "Aux heat lockout temperature",
                    AUX_LOCKOUT.0,
                    AUX_LOCKOUT.1,
                    step,
                    "°C",
                    "temperature",
                );
                add(
                    "select",
                    "heatpump_savings",
                    "Heat Pump Balance",
                    fields! {
                        "value_template" => tmpl("heatpump_savings"),
                        "command_topic" => format!("{set}heatpump_savings"),
                        "options" => HEAT_PUMP_BALANCE.to_vec(),
                        "entity_category" => "config",
                        "icon" => "mdi:scale-balance",
                    },
                );
            }
        }
        if truthy(dev.get("has_emer_heat")) {
            add(
                "switch",
                "emer_heat_enable",
                "Emergency heat mode",
                fields! {
                    "value_template" => on_off("emer_heat_enable"),
                    "command_topic" => format!("{set}emer_heat_enable"),
                    "icon" => "mdi:fire-alert",
                },
            );
        }
        if truthy(dev.get("has_humidifier")) || truthy(dev.get("has_dehumidifier")) {
            number_entity(&mut add, "target_humidity", "Target humidity", 10.0, 60.0, 5.0, "%", "");
            sw(&mut add, "target_humidity_enabled", "Humidity control", "mdi:water-percent");
        }
        if truthy(dev.get("has_air_filter")) {
            sw(&mut add, "filter_reminder_enabled", "Filter reminder", "mdi:air-filter");
            add(
                "button",
                "filter_reset",
                "Reset filter",
                fields! {
                    "command_topic" => format!("{set}filter_reset"),
                    "entity_category" => "config",
                    "icon" => "mdi:air-filter",
                },
            );
        }
        if has_fan {
            add(
                "select",
                "fan_timer_duration",
                "Fan timer duration",
                fields! {
                    "value_template" => tmpl("fan_timer_duration"),
                    "command_topic" => format!("{set}fan_timer_duration"),
                    "options" => vec!["15", "30", "45", "60", "120", "240", "480", "720"],
                    "unit_of_measurement" => "min",
                    "entity_category" => "config",
                    "icon" => "mdi:fan-clock",
                },
            );
            sw(&mut add, "fan_schedule", "Fan schedule", "mdi:fan-auto");
            add(
                "select",
                "fan_schedule_minutes",
                "Fan schedule run time",
                fields! {
                    "value_template" => tmpl("fan_schedule_minutes"),
                    "command_topic" => format!("{set}fan_schedule_minutes"),
                    "options" => FAN_SCHEDULE_MINUTES.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                    "unit_of_measurement" => "min/h",
                    "entity_category" => "config",
                    "icon" => "mdi:fan-clock",
                },
            );
            let hours: Vec<String> = (0..24).map(|h| format!("{h:02}:00")).collect();
            for (key, name) in [("fan_schedule_start", "Fan schedule start"), ("fan_schedule_end", "Fan schedule end")]
            {
                add(
                    "select",
                    key,
                    name,
                    fields! {
                        "value_template" => tmpl(key),
                        "command_topic" => format!("{set}{key}"),
                        "options" => hours.clone(),
                        "entity_category" => "config",
                        "icon" => "mdi:clock-outline",
                    },
                );
            }
        }
        add(
            "select",
            "temperature_scale",
            "Temperature scale",
            fields! {
                "value_template" => tmpl("temperature_scale"),
                "command_topic" => format!("{set}temperature_scale"),
                "options" => vec!["C", "F"],
                "entity_category" => "config",
            },
        );
        number_entity(
            &mut add,
            "screen_timeout",
            "Screen timeout",
            *crate::screen::SECONDS.start() as f64,
            *crate::screen::SECONDS.end() as f64,
            5.0,
            "s",
            "",
        );
        sw(&mut add, "screen_always_on", "Screen always on", "mdi:monitor-shimmer");
        add(
            "number",
            "screen_brightness",
            "Screen brightness",
            fields! {
                "value_template" => tmpl("screen_brightness"),
                "command_topic" => format!("{set}screen_brightness"),
                "min" => num(*crate::brightness::PERCENTS.start() as f64),
                "max" => num(*crate::brightness::PERCENTS.end() as f64),
                "step" => num(1.0),
                "unit_of_measurement" => "%",
                "entity_category" => "config",
                "icon" => "mdi:brightness-6",
            },
        );
        sw(&mut add, "screen_brightness_auto", "Screen brightness auto", "mdi:brightness-auto");
        add(
            "button",
            "wake_screen",
            "Wake screen",
            fields! {
                "command_topic" => format!("{set}wake_screen"),
                "icon" => "mdi:gesture-tap-button",
            },
        );
        if self.motion.get().is_some() {
            add(
                "button",
                "motion",
                "Motion",
                fields! {
                    "command_topic" => format!("{set}motion"),
                    "icon" => "mdi:motion-sensor",
                },
            );
        }
        add(
            "button",
            "clear_schedule",
            "Clear Nest schedule",
            fields! {
                "command_topic" => format!("{set}clear_schedule"),
                "entity_category" => "config",
                "icon" => "mdi:calendar-remove",
            },
        );
        if let Some(themes) = self.themes.get() {
            // Its options follow the themes folder: a theme added or removed
            // announces it again.
            let options: Vec<Value> = themes.offered().into_iter().map(|(_, label)| label.into()).collect();
            add(
                "select",
                "theme",
                "Home screen theme",
                fields! {
                    "value_template" => tmpl("theme"),
                    "command_topic" => format!("{set}theme"),
                    "options" => Value::Array(options),
                    "entity_category" => "config",
                    "icon" => "mdi:palette",
                },
            );
        }
        if let Some(updates) = self.updates.get() {
            // Install only on a unit that installs updates itself.
            add(
                "update",
                "unfr0zen",
                "unfr0zen",
                fields! {
                    "state_topic" => format!("{}/update", self.base),
                    "device_class" => "firmware",
                    "entity_category" => "config",
                    "title" => "unfr0zen",
                    "command_topic" => if updates.can_install() { format!("{set}update").into() } else { Value::Null },
                    "payload_install" => "install",
                },
            );
        }

        if boiler_state.compatible() {
            use crate::opentherm::Kind;
            // The boiler is a device of its own, reached through the thermostat.
            let thermostat = device["name"].as_str().unwrap_or("Nest");
            let boiler = fields! {
                "name" => format!("{thermostat} Domestic hot water"), "model" => "Domestic hot water via Heat Link (OpenTherm)",
                "identifiers" => [format!("{id}_boiler")], "via_device" => id.as_str(),
            };
            if let Some((low, high)) = boiler_state.hot_water_limits(dev) {
                let telemetry = format!("{}/opentherm/state", self.base);
                for (key, device_info) in [("dhw", device.clone()), ("boiler_dhw", boiler.clone())] {
                    add(
                        "climate",
                        key,
                        "Domestic hot water",
                        fields! {
                            "device" => Value::Object(device_info), "icon" => "mdi:faucet",
                            "state_topic" => Value::Null, "availability_topic" => Value::Null,
                            "availability" => serde_json::json!([
                                {"topic": format!("{}/availability", self.base)},
                                {"topic": format!("{}/opentherm/availability", self.base)}
                            ]), "availability_mode" => "all",
                            "modes" => ["heat"], "mode_state_topic" => st.clone(), "mode_state_template" => "heat",
                            "action_topic" => telemetry.clone(),
                            "action_template" => "{{ {true: 'heating', false: 'idle'}.get(value_json.get('hot_water'), 'None') }}",
                            "current_temperature_topic" => telemetry.clone(),
                            "current_temperature_template" => "{{ value_json.get('hot_water_temperature') }}",
                            "temperature_state_topic" => st.clone(), "temperature_state_template" => tmpl("opentherm_hot_water_target"),
                            "temperature_command_topic" => format!("{set}opentherm_hot_water_target"),
                            "temperature_unit" => "C", "temp_step" => 1, "precision" => num(0.1), "min_temp" => low, "max_temp" => high
                        },
                    );
                }
            }
            if let Some((_, low, high)) = boiler_state.live_supply {
                add(
                    "number",
                    "opentherm_live_supply_limit",
                    "Maximum supply temperature",
                    fields! {
                        "device"=>Value::Object(boiler.clone()), "entity_category"=>"config",
                        "command_topic"=>format!("{set}opentherm_live_supply_limit"), "value_template"=>tmpl("opentherm_live_supply_limit"),
                        "min"=>low,"max"=>high,"step"=>1,"unit_of_measurement"=>"°C","device_class"=>"temperature"
                    },
                );
            }
            if boiler_state.live_status.is_some() {
                add(
                    "sensor",
                    "opentherm_supply_write_status",
                    "Supply limit write status",
                    fields! {
                        "device"=>Value::Object(boiler.clone()),"entity_category"=>"diagnostic","value_template"=>tmpl("opentherm_supply_write_status")
                    },
                );
            }
            for metric in crate::opentherm::METRICS {
                let key = format!("opentherm_{}", metric.key);
                let binary = matches!(metric.kind, Kind::Flag | Kind::Boolean);
                let value = format!("value_json.{}", metric.key);
                let template = if binary {
                    format!("{{{{ None if {value} is none else ('ON' if {value} else 'OFF') }}}}")
                } else {
                    format!("{{{{ {value} }}}}")
                };
                let mut extra = fields! {
                    "device" => Value::Object(boiler.clone()),
                    "state_topic" => format!("{}/opentherm/state", self.base),
                    "value_template" => template,
                };
                if let Some(category) = metric.category {
                    extra.insert("entity_category".into(), category.into());
                }
                if metric.live() {
                    extra.insert("availability_topic".into(), Value::Null);
                    extra.insert(
                        "availability".into(),
                        serde_json::json!([
                            {"topic": format!("{}/availability", self.base)},
                            {"topic": format!("{}/opentherm/availability", self.base)}
                        ]),
                    );
                    extra.insert("availability_mode".into(), "all".into());
                }
                if !metric.unit.is_empty() {
                    extra.insert("unit_of_measurement".into(), metric.unit.into());
                }
                if !metric.class.is_empty() {
                    extra.insert("device_class".into(), metric.class.into());
                }
                if metric.kind == Kind::Counter {
                    extra.insert("state_class".into(), "total_increasing".into());
                } else if metric.measurement() {
                    extra.insert("state_class".into(), "measurement".into());
                }
                add(if binary { "binary_sensor" } else { "sensor" }, &key, metric.name, extra);
            }
        }

        if rename {
            self.rename(configs.into_keys(), root);
            return;
        }
        // Publish what changed; remove what the equipment no longer offers.
        let old = self.announced.lock().unwrap().replace(configs.clone()).unwrap_or_default();
        if old.is_empty() {
            // Announced again below if offered; the next-start supply limit is gone.
            for key in ["opentherm_hot_water_target", "opentherm_boiler_dhw_target", "opentherm_supply_limit"] {
                self.publish(&format!("{}/number/{id}/{key}/config", self.discovery), true, b"");
            }
            // Only the numeric boost entity owns this setting.
            for component in ["select", "switch"] {
                self.publish(&format!("{}/{component}/{id}/hot_water_boost/config", self.discovery), true, b"");
            }
        }
        for topic in old.keys().filter(|t| !configs.contains_key(*t)) {
            self.publish(topic, true, b"");
        }
        let mut n = 0;
        for (topic, config) in &configs {
            if old.get(topic) != Some(config) {
                self.publish(topic, true, config.as_bytes());
                n += 1;
            }
        }
        if n > 0 {
            logf!("mqtt: announced {n} entities");
        }
        if connected {
            self.naming.lock().unwrap().announced_as_wanted();
        }
    }

    /// Removes the entities, so that Home Assistant takes the new root's IDs
    /// when they are announced again, after RENAME_WAIT.
    fn rename(&self, topics: impl Iterator<Item = String>, root: String) {
        self.renaming.store(true, Ordering::Relaxed);
        *self.announced.lock().unwrap() = None;
        if let Some(c) = self.mqtt.get() {
            for topic in topics {
                c.publish(&topic, b"", 1, true);
            }
        }
        logf!("mqtt: entity IDs move to {root}_*: entities removed from Home Assistant, announced again shortly");
        let me = self.me.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RENAME_WAIT).await;
            let Some(bridge) = me.upgrade() else {
                return;
            };
            // Disconnected meanwhile, the removal may not have arrived: it
            // is done again on connecting.
            if bridge.mqtt.get().is_some_and(|c| c.is_connected()) {
                bridge.naming.lock().unwrap().renamed();
            }
            bridge.renaming.store(false, Ordering::Relaxed);
            bridge.publish_state();
        });
    }
}

impl mqtt::Handler for Bridge {
    fn connected(&self) {
        Bridge::connected(self);
    }
    fn message(&self, topic: &str, payload: &[u8], retained: bool) {
        if retained && self.supply_command(topic) {
            return logf!("mqtt: {topic}: ignored a retained supply limit, publish it unretained");
        }
        Bridge::message(self, topic, payload);
    }
}

/// Convenience presets for the native Matter select, in minutes.
pub const HOT_WATER_BOOST_MINUTES: [i64; 3] = [30, 60, 120];
/// The boost command's limit, independent of the convenience presets.
pub const HOT_WATER_BOOST_MAX_MINUTES: i64 = 120;

/// Whole minutes remaining, rounding a partial minute up; none after expiry.
pub(crate) fn hot_water_boost(dev: &Fields) -> Option<i64> {
    Some((hot_water_boost_left(dev)? / 60.0).ceil() as i64)
}

/// Seconds until the reported remaining minutes next change, or the boost ends.
pub(crate) fn hot_water_boost_step(dev: &Fields) -> Option<f64> {
    let left = hot_water_boost_left(dev)?;
    let shown = (left / 60.0).ceil();
    Some(left - (shown - 1.0) * 60.0)
}

/// Whether the boost length shown differs from the one `seen` holds, which
/// it then takes; the first look sees no change.
fn boost_stepped(dev: &Fields, seen: &mut Option<Option<i64>>) -> bool {
    let now = Some(hot_water_boost(dev));
    let stepped = seen.is_some() && *seen != now;
    *seen = now;
    stepped
}

/// Seconds the running boost has left, if one runs.
fn hot_water_boost_left(dev: &Fields) -> Option<f64> {
    let left = number(dev.get("hot_water_boost_time_to_end"))? - chrono::Utc::now().timestamp() as f64;
    (left > 0.0).then_some(left)
}

/// Whether hot water follows its schedule: "off" is the unit's one other mode.
fn hot_water_schedule(dev: &Fields) -> bool {
    sprint(dev.get("hot_water_mode")) != "off"
}

/// The fan schedule's run times the Nest app offered, minutes per hour (60:
/// always on).
pub const FAN_SCHEDULE_MINUTES: [i64; 4] = [15, 30, 45, 60];

/// Whether the fan follows its schedule: the unit's fan_mode for it.
fn fan_schedule(dev: &Fields) -> bool {
    sprint(dev.get("fan_mode")) == "duty-cycle"
}

/// A fan schedule bound, seconds after midnight, as its select's options
/// write it ("07:00"). The same start and end run it all day.
pub fn fan_schedule_time(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round() as i64;
    format!("{:02}:{:02}", minutes / 60 % 24, minutes % 60)
}

/// Whether a switch is on: its device field, or what the hot water's or the
/// fan schedule's fields say.
pub fn switch_on(dev: &Fields, key: &str) -> bool {
    match key {
        "hot_water_boost" => hot_water_boost(dev).is_some(),
        "hot_water_schedule" => hot_water_schedule(dev),
        "fan_schedule" => fan_schedule(dev),
        "screen_always_on" => crate::screen::always_on(dev),
        _ => truthy(dev.get(key)),
    }
}

/// The HVAC stages, heat's then cool's: the state's key, the shared bucket's
/// relay field, a name, and the device bucket's flag for its wire. A first
/// stage has no flag: it shows beside any other of its kind that is wired.
/// Zigbee numbers its endpoints in this order.
pub const HEAT_STAGES: &[(&str, &str, &str, &str)] = &[
    ("heat_stage_1", "hvac_heater_state", "Heat stage 1", ""),
    ("heat_stage_2", "hvac_heat_x2_state", "Heat stage 2", "has_x2_heat"),
    ("heat_stage_3", "hvac_heat_x3_state", "Heat stage 3", "has_x3_heat"),
    ("aux_heat", "hvac_aux_heater_state", "Aux heat", "has_aux_heat"),
    ("alt_heat", "hvac_alt_heat_state", "Alt heat", "has_alt_heat"),
    ("alt_heat_stage_2", "hvac_alt_heat_x2_state", "Alt heat stage 2", "has_x2_alt_heat"),
    ("emergency_heat", "hvac_emer_heat_state", "Emergency heat", "has_emer_heat"),
];
pub const COOL_STAGES: &[(&str, &str, &str, &str)] = &[
    ("cool_stage_1", "hvac_ac_state", "Cool stage 1", ""),
    ("cool_stage_2", "hvac_cool_x2_state", "Cool stage 2", "has_x2_cool"),
    ("cool_stage_3", "hvac_cool_x3_state", "Cool stage 3", "has_x3_cool"),
];

/// The stages the unit's wiring has, as `HEAT_STAGES` and `COOL_STAGES` list
/// them: the state's key and the name.
pub fn wired_stages(dev: &Fields) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    for stages in [HEAT_STAGES, COOL_STAGES] {
        if stages.iter().any(|s| !s.3.is_empty() && truthy(dev.get(s.3))) {
            out.extend(stages.iter().filter(|s| s.3.is_empty() || truthy(dev.get(s.3))).map(|s| (s.0, s.2)));
        }
    }
    out
}

/// A temperature (°C) to hundredths of a degree, the resolution Matter and
/// ZCL carry, whatever the unit's scale: 0.01 °C is finer than 0.1 °F. The
/// raw/ topics keep the unit's values exact.
pub fn shown(v: Option<&Value>) -> Value {
    let Some(c) = number(v) else {
        return v.cloned().unwrap_or(Value::Null);
    };
    num((c * 100.0).round() / 100.0)
}

/// A temperature as `shown`, within the range its number entity offers.
/// Home Assistant refuses a state outside that range, and the unit's eco
/// limits in Fahrenheit (40, 70 and 90 °F) fall just outside its Celsius
/// bounds; the bound itself still shows the same whole degree on the unit's
/// screen. A heat pump's lockout keeps its temperature while turned off,
/// which can be any.
fn shown_within(v: Option<&Value>, (low, high): (f64, f64)) -> Value {
    let t = shown(v);
    number(Some(&t)).map_or(t, |c| num(c.clamp(low, high)))
}

/// The enabled heat and cool targets while Eco is active, in °C.
pub fn eco_targets(state: &Fields) -> Option<(Option<f64>, Option<f64>)> {
    if state["preset"] != "eco" {
        return None;
    }
    let limit = |key, enabled| {
        if state[enabled] == true {
            number(state.get(key))
        } else {
            None
        }
    };
    Some((
        limit("away_temperature_low", "away_temperature_low_enabled"),
        limit("away_temperature_high", "away_temperature_high_enabled"),
    ))
}

fn rfc3339(t: f64) -> Value {
    chrono::DateTime::from_timestamp(t as i64, 0)
        .map_or(Value::Null, |t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string().into())
}

/// How long True Radiant may start heating early, in whole hours as the
/// thermostat's menu offers them (0-5); the bucket keeps seconds.
pub(crate) fn radiant_hours(dev: &Fields) -> Option<u8> {
    let stored = dev.get("max_nighttime_preconditioning_seconds").and_then(Value::as_f64)?;
    (0..=5u8).find(|&hours| f64::from(hours) * 3600.0 == stored)
}

/// What the entities show, from the device and shared buckets.
pub fn state(dev: &Fields, sh: &Fields) -> Fields {
    let now = chrono::Utc::now().timestamp() as f64;
    let mut s = Fields::new();

    let mode = match sprint(sh.get("target_temperature_type")).as_str() {
        "heat" => "heat",
        "cool" => "cool",
        "range" => "heat_cool",
        _ => "off",
    };
    s.insert("mode".into(), mode.into());
    s.insert("target".into(), shown(sh.get("target_temperature")));
    s.insert("target_low".into(), shown(sh.get("target_temperature_low")));
    s.insert("target_high".into(), shown(sh.get("target_temperature_high")));
    s.insert("current_temperature".into(), shown(sh.get("current_temperature")));

    let any = |stages: &[(&str, &str, &str, &str)]| stages.iter().any(|s| truthy(sh.get(s.1)));
    let action = if mode == "off" {
        "off"
    } else if any(HEAT_STAGES) {
        "heating"
    } else if any(COOL_STAGES) {
        "cooling"
    } else if truthy(sh.get("hvac_fan_state")) {
        "fan"
    } else {
        "idle"
    };
    s.insert("action".into(), action.into());
    for (stages, kind) in [(HEAT_STAGES, "heating"), (COOL_STAGES, "cooling")] {
        for &(key, field, _, _) in stages {
            s.insert(key.into(), (action == kind && truthy(sh.get(field))).into());
        }
    }
    s.insert("heating".into(), (action == "heating").into());
    s.insert("cooling".into(), (action == "cooling").into());
    s.insert("fan_running".into(), truthy(sh.get("hvac_fan_state")).into());

    match number(dev.get("fan_timer_timeout")) {
        Some(t) if t > now => {
            s.insert("fan_mode".into(), "on".into());
            s.insert("fan_timer_end".into(), rfc3339(t));
        }
        _ => {
            s.insert("fan_mode".into(), "auto".into());
            s.insert("fan_timer_end".into(), Value::Null);
        }
    }
    if let Some(d) = number(dev.get("fan_timer_duration")) {
        s.insert("fan_timer_duration".into(), ((d / 60.0) as i64).to_string().into());
    }
    s.insert("fan_schedule".into(), fan_schedule(dev).into());
    if let Some(d) = number(dev.get("fan_duty_cycle")) {
        s.insert("fan_schedule_minutes".into(), ((d / 60.0).round() as i64).to_string().into());
    }
    for (key, field) in [("fan_schedule_start", "fan_duty_start_time"), ("fan_schedule_end", "fan_duty_end_time")] {
        if let Some(t) = number(dev.get(field)) {
            s.insert(key.into(), fan_schedule_time(t).into());
        }
    }
    s.insert("hot_water_boost".into(), hot_water_boost(dev).unwrap_or(0).into());
    s.insert("hot_water_schedule".into(), hot_water_schedule(dev).into());
    // This nestlocal reads and writes heating_times and hot_water_times: a
    // retained schedule from older firmware can't say so, as the state,
    // sent again on each connect, does.
    s.insert("schedules".into(), true.into());

    let eco_mode = sprint(dev.get("eco").and_then(|e| e.get("mode")));
    let preset = if eco_mode == "manual-eco" || eco_mode == "auto-eco" { "eco" } else { "none" };
    s.insert("eco_mode".into(), eco_mode.into());
    s.insert("preset".into(), preset.into());

    for k in [
        "current_humidity",
        "backplate_temperature",
        "battery_level",
        "rssi",
        "local_ip",
        "current_version",
        "filter_runtime_sec",
        "target_humidity",
        "temperature_scale",
    ] {
        s.insert(k.into(), dev.get(k).cloned().unwrap_or(Value::Null));
    }
    let battery = number(dev.get("battery_level")).map(crate::power::percent);
    s.insert("battery".into(), battery.map_or(Value::Null, Value::from));
    s.insert("away_temperature_low".into(), shown_within(dev.get("away_temperature_low"), ECO_LOW));
    s.insert("away_temperature_high".into(), shown_within(dev.get("away_temperature_high"), ECO_HIGH));
    s.insert("heat_pump_aux_threshold".into(), shown_within(dev.get("heat_pump_aux_threshold"), AUX_LOCKOUT));
    s.insert("heat_pump_comp_threshold".into(), shown_within(dev.get("heat_pump_comp_threshold"), COMPRESSOR_LOCKOUT));
    s.insert("heatpump_savings".into(), dev.get("heatpump_savings").cloned().unwrap_or(Value::Null));
    // The temperature lock: whether a PIN is set, never the PIN's hash.
    s.insert("temperature_lock".into(), truthy(dev.get(LOCK_ON)).into());
    s.insert("temperature_lock_low".into(), shown_within(dev.get(LOCK_LOW), LOCK));
    s.insert("temperature_lock_high".into(), shown_within(dev.get(LOCK_HIGH), LOCK));
    let pin = dev.get(LOCK_PIN_HASH).and_then(Value::as_str).is_some_and(|h| !h.is_empty());
    s.insert("temperature_lock_pin_set".into(), pin.into());
    for k in [
        "leaf",
        "hot_water_active",
        "preconditioning_active",
        "sunlight_correction_active",
        "filter_replacement_needed",
        "hvac_safety_shutoff_active",
        "humidifier_state",
        "dehumidifier_state",
        "learning_mode",
        "auto_away_enable",
        "sunlight_correction_enabled",
        "preconditioning_enabled",
        "away_temperature_low_enabled",
        "away_temperature_high_enabled",
        "target_humidity_enabled",
        "filter_reminder_enabled",
        "hot_water_boiling_state",
        "heatpump_ready",
        "heatpump_setback_active",
        "heat_pump_aux_threshold_enabled",
        "heat_pump_comp_threshold_enabled",
        "emer_heat_enable",
    ] {
        s.insert(k.into(), truthy(dev.get(k)).into());
    }
    s.insert("screen_timeout".into(), crate::screen::seconds(dev).into());
    s.insert("screen_always_on".into(), crate::screen::always_on(dev).into());
    match number(dev.get("time_to_target")) {
        Some(t) if t > now => s.insert("time_to_target".into(), rfc3339(t)),
        _ => s.insert("time_to_target".into(), Value::Null),
    };
    if let Some(v) = number(dev.get("filter_runtime_sec")) {
        s.insert("filter_runtime_h".into(), num((v / 360.0).round() / 10.0));
    }
    s
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::json::canonical;
    use crate::store::tests::temp_store;
    use serde_json::json;

    /// The names of a unit never named: nothing saved, nothing given.
    fn defaults() -> Naming {
        Naming::load("/nonexistent/nestlocal-ha.json", "S", None, None)
    }

    /// Waits up to 5 s for `done`, which a thread of the bridge's brings about.
    pub fn eventually(done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "not done in 5 s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn test_bridge() -> Arc<Bridge> {
        Bridge::new(
            "nestlocal",
            "homeassistant",
            "S",
            temp_store(),
            Arc::new(Outdoor::default()),
            None,
            false,
            defaults(),
        )
    }

    fn obj(v: Value) -> Fields {
        match canonical(v) {
            Value::Object(m) => m,
            _ => unreachable!(),
        }
    }

    #[test]
    fn only_the_supply_limit_command_is_kept_from_retained_replays() {
        let b = test_bridge();
        assert!(b.supply_command("nestlocal/S/set/opentherm_live_supply_limit"));
        for topic in [
            "nestlocal/T/set/opentherm_live_supply_limit",
            "nestlocal/S/set/mode",
            "nestlocal/S/set/opentherm_hot_water_target",
            "homeassistant/status",
        ] {
            assert!(!b.supply_command(topic), "{topic}");
        }
    }

    #[test]
    fn mqtt_targets_follow_the_active_eco_limits() {
        let b = test_bridge();
        let mut dev = obj(json!({
            "away_temperature_low": 16,
            "away_temperature_high": 29,
            "away_temperature_low_enabled": true,
            "away_temperature_high_enabled": true,
        }));
        let mut sh = obj(json!({
            "target_temperature": 22, "target_temperature_low": 20, "target_temperature_high": 24,
        }));
        for (mode, preset, cool_enabled, targets) in [
            ("range", "schedule", true, [json!(22), json!(20), json!(24)]),
            ("range", "manual-eco", true, [json!(22), json!(16), json!(29)]),
            ("range", "auto-eco", false, [json!(22), json!(16), Value::Null]),
            ("range", "schedule", false, [json!(22), json!(20), json!(24)]),
            ("heat", "manual-eco", true, [json!(16), json!(20), json!(24)]),
            ("cool", "manual-eco", true, [json!(29), json!(20), json!(24)]),
            ("cool", "manual-eco", false, [Value::Null, json!(20), json!(24)]),
        ] {
            dev.insert("eco".into(), json!({"mode": preset}));
            dev.insert("away_temperature_high_enabled".into(), cool_enabled.into());
            sh.insert("target_temperature_type".into(), mode.into());
            let shown = b.shown(&dev, &sh);
            for (key, target) in ["target", "target_low", "target_high"].into_iter().zip(targets) {
                assert_eq!(shown[key], target, "{mode}, {preset}, {key}");
            }
        }
    }

    #[test]
    fn the_current_temperature_is_the_external_reading_while_it_regulates() {
        let b = test_bridge();
        b.store.merge("link.S", &fields! {"structure" => "structure.home"}, 0, 0, false);
        let dir = std::env::temp_dir().join(format!("nestlocal-bridge-sensor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sensor =
            crate::sensor::Sensor::open(&dir.join("sensor.json"), "S", &dir.join("none"), Duration::from_secs(1800))
                .unwrap();
        b.attach_sensor(sensor.clone());
        crate::sensor::ensure_buckets(&b.store, "S", &sensor.bucket, None);
        let sh = obj(json!({"current_temperature": 26.5}));
        let current = || b.state(&Fields::new(), &sh)["current_temperature"].clone();
        sensor.set(26.6).unwrap();
        assert_eq!(current(), json!(26.5), "the backplate regulates until the sensor is chosen and heard");
        crate::sensor::select(&b.store, "S", &sensor.bucket);
        sensor.due().unwrap();
        assert_eq!(current(), json!(26.6), "nlclient regulates from the reading its shared bucket rounds away");
        sensor.set(26.73).unwrap();
        assert_eq!(current(), json!(26.7));
        b.store.merge("rcs_settings.S", &fields! {"active_rcs_sensors" => Vec::<Value>::new()}, 0, 0, true);
        assert_eq!(current(), json!(26.5), "the backplate chosen on the screen");
    }

    #[test]
    fn state_from_buckets() {
        let future = chrono::Utc::now().timestamp() + 600;
        let dev = obj(json!({"fan_timer_timeout": future, "fan_timer_duration": 900.0, "eco": {"mode": "manual-eco"}}));
        let sh = obj(json!({"target_temperature_type": "range", "hvac_heater_state": true}));
        let s = state(&dev, &sh);
        for (k, want) in [
            ("mode", json!("heat_cool")),
            ("action", json!("heating")),
            ("heating", json!(true)),
            ("fan_mode", json!("on")),
            ("fan_timer_duration", json!("15")),
            ("preset", json!("eco")),
        ] {
            assert_eq!(s[k], want, "{k}");
        }
        let off = state(&Fields::new(), &obj(json!({"target_temperature_type": "off", "hvac_heater_state": true})));
        assert_eq!(off["action"], json!("off"));
    }

    #[test]
    fn stages_show_what_runs_and_what_is_wired() {
        let s = state(
            &Fields::new(),
            &obj(json!({"target_temperature_type": "heat", "hvac_heat_x2_state": true,
                                                   "hvac_alt_heat_x2_state": true})),
        );
        assert_eq!(s["action"], json!("heating"));
        for (k, want) in [
            ("heat_stage_1", false),
            ("heat_stage_2", true),
            ("alt_heat_stage_2", true),
            ("aux_heat", false),
            ("cool_stage_1", false),
        ] {
            assert_eq!(s[k], json!(want), "{k}");
        }
        let alt =
            state(&Fields::new(), &obj(json!({"target_temperature_type": "heat", "hvac_alt_heat_x2_state": true})));
        assert_eq!(alt["action"], json!("heating"), "a second alt heat stage alone heats");
        let off = state(&Fields::new(), &obj(json!({"target_temperature_type": "off", "hvac_heat_x2_state": true})));
        assert_eq!(off["heat_stage_2"], json!(false), "nothing runs while off");

        assert!(wired_stages(&Fields::new()).is_empty(), "a single stage has none of its own");
        let heat_pump = obj(json!({"has_heat_pump": true, "has_aux_heat": true, "has_x2_cool": false}));
        assert_eq!(wired_stages(&heat_pump), [("heat_stage_1", "Heat stage 1"), ("aux_heat", "Aux heat")]);
        let two_cool = obj(json!({"has_x2_cool": true}));
        assert_eq!(wired_stages(&two_cool), [("cool_stage_1", "Cool stage 1"), ("cool_stage_2", "Cool stage 2")]);
    }

    #[test]
    fn shown_temperatures() {
        for (input, want) in [
            (19.87, 19.87),
            (18.59038, 18.59),
            (22.70377, 22.7),
            (19.98209, 19.98),
            (19.995, 20.0),
            (20.0, 20.0),
            (-0.504, -0.5),
            (24.44444, 24.44), // an away high set as 76 °F
        ] {
            assert_eq!(shown(Some(&json!(input))), num(want), "shown({input})");
        }
        assert_eq!(shown(None), Value::Null);
        for scale in ["C", "F"] {
            let s = state(
                &obj(json!({"temperature_scale": scale, "away_temperature_low": 19.98209})),
                &obj(json!({"current_temperature": 19.87, "target_temperature": 18.59038})),
            );
            for (k, want) in [("current_temperature", 19.87), ("target", 18.59), ("away_temperature_low", 19.98)] {
                assert_eq!(s[k], num(want), "state {k} in {scale}");
            }
        }
    }

    #[test]
    fn eco_state_stays_within_its_number_entities() {
        let degrees = |f: f64| (f - 32.0) * 5.0 / 9.0;
        for (key, fahrenheit, want) in [
            ("away_temperature_low", 40.0, ECO_LOW.0),
            ("away_temperature_low", 41.0, 5.0),
            ("away_temperature_low", 70.0, ECO_LOW.1),
            ("away_temperature_high", 76.0, 24.44),
            ("away_temperature_high", 90.0, ECO_HIGH.1),
        ] {
            let s = state(&obj(json!({"temperature_scale": "F", key: degrees(fahrenheit)})), &obj(json!({})));
            assert_eq!(s[key], num(want), "{key} at {fahrenheit} °F");
        }
        let s = state(&obj(json!({"temperature_scale": "F"})), &obj(json!({})));
        assert_eq!(s["away_temperature_low"], Value::Null);
    }

    #[test]
    fn heat_pump_state_stays_within_its_number_entities() {
        // As the unit's Equipment screen wrote them: 37 °F and 32 °F.
        let s = state(
            &obj(json!({"heat_pump_aux_threshold": 2.77779, "heat_pump_aux_threshold_enabled": true,
                "heat_pump_comp_threshold": 0, "heat_pump_comp_threshold_enabled": true,
                "heatpump_savings": "max-savings", "emer_heat_enable": true})),
            &obj(json!({})),
        );
        for (k, want) in [
            ("heat_pump_aux_threshold", num(2.78)),
            ("heat_pump_comp_threshold", num(0.0)),
            ("heat_pump_aux_threshold_enabled", json!(true)),
            ("heatpump_savings", json!("max-savings")),
            ("emer_heat_enable", json!(true)),
        ] {
            assert_eq!(s[k], want, "{k}");
        }
        // A raw write past the screen's range reads as the nearest bound.
        let s = state(&obj(json!({"heat_pump_aux_threshold": -40, "heat_pump_comp_threshold": 7})), &obj(json!({})));
        assert_eq!((&s["heat_pump_aux_threshold"], &s["heat_pump_comp_threshold"]), (&num(-17.5), &num(0.0)));
        let s = state(&Fields::new(), &Fields::new());
        assert_eq!((&s["heatpump_savings"], &s["emer_heat_enable"]), (&Value::Null, &json!(false)));
    }

    #[test]
    fn the_temperature_lock_state_tells_whether_a_pin_is_set_but_never_its_hash() {
        // As the gen E's unit reported its lock: 20-22.2 °C, then locked.
        let s = state(
            &obj(json!({"temperature_lock": true, "temperature_lock_low_temp": 20,
                "temperature_lock_high_temp": 22.22223, "temperature_lock_pin_hash": "4C2oWRVhVsTtM2/oVVcM5IffYAM="})),
            &obj(json!({})),
        );
        for (k, want) in [
            ("temperature_lock", json!(true)),
            ("temperature_lock_low", num(20.0)),
            ("temperature_lock_high", num(22.22)),
            ("temperature_lock_pin_set", json!(true)),
        ] {
            assert_eq!(s[k], want, "{k}");
        }
        assert!(!s.values().any(|v| v.as_str() == Some("4C2oWRVhVsTtM2/oVVcM5IffYAM=")));
        let s = state(&obj(json!({"temperature_lock_pin_hash": ""})), &Fields::new());
        assert_eq!((&s["temperature_lock"], &s["temperature_lock_pin_set"]), (&json!(false), &json!(false)));
        assert_eq!(s["temperature_lock_low"], Value::Null);
    }

    #[test]
    fn time_answers() {
        let b = test_bridge();
        let mut answered = b.time_ok_rx.lock().unwrap().take().unwrap();
        let now = || format!("{:.3}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64());
        b.time_answer(&now()).unwrap();
        assert!(answered.try_recv().is_err(), "took an answer nobody asked for");
        *b.time_asked.lock().unwrap() = Some(SystemTime::now() - Duration::from_secs(10));
        b.time_answer(&now()).unwrap();
        assert!(answered.try_recv().is_err(), "took a late answer");
        *b.time_asked.lock().unwrap() = Some(SystemTime::now());
        b.time_answer(&now()).unwrap();
        assert!(answered.try_recv().is_ok(), "did not take a prompt answer");
        assert!(b.time_answer("unavailable").is_err(), "took a payload that is not a time");
    }

    #[test]
    fn discovery_follows_the_equipment() {
        let b = test_bridge();
        let dev = obj(json!({"has_fan": true, "temperature_scale": "F", "model_version": "Display-3.4"}));
        let sh = obj(json!({"can_heat": true, "can_cool": false}));
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let climate: Value =
            serde_json::from_str(&configs["homeassistant/climate/nestlocal_s/thermostat/config"]).unwrap();
        assert_eq!(climate["modes"], json!(["off", "heat"]));
        assert_eq!(climate["precision"], json!(0.1));
        assert_eq!(climate["temp_step"], json!(1));
        assert_eq!(climate["name"], Value::Null);
        assert!(climate.get("state_topic").is_none() && climate.get("temperature_low_command_topic").is_none());
        assert!(configs.contains_key("homeassistant/binary_sensor/nestlocal_s/heating/config"));
        assert!(!configs.contains_key("homeassistant/binary_sensor/nestlocal_s/cooling/config"));
        assert!(configs.contains_key("homeassistant/select/nestlocal_s/fan_timer_duration/config"));
        let eco: Value =
            serde_json::from_str(&configs["homeassistant/number/nestlocal_s/away_temperature_low/config"]).unwrap();
        assert_eq!(
            (&eco["unit_of_measurement"], &eco["device_class"]),
            (&json!("°C"), &json!("temperature")),
            "Home Assistant shows it in its own unit"
        );
        assert_eq!(eco["step"], json!(1), "Home Assistant takes the step in its own unit");
    }

    #[test]
    fn a_wwn_boiler_unit_heats_without_can_heat() {
        let b = Bridge::new(
            "nestlocal",
            "homeassistant",
            "S",
            temp_store(),
            Arc::new(Outdoor::default()),
            None,
            true,
            defaults(),
        );
        b.store.merge("shared.S", &obj(json!({"can_heat": false, "can_cool": false})), 0, 0, true);
        let shared = &b.buckets()["shared"];
        assert_eq!((shared["can_heat"].clone(), shared["can_cool"].clone()), (json!(true), json!(false)));
        assert_eq!(
            b.store.get("shared.S").unwrap().value["can_heat"],
            json!(false),
            "the store keeps what the unit said"
        );
        let plain = Bridge::new(
            "nestlocal",
            "homeassistant",
            "S",
            temp_store(),
            Arc::new(Outdoor::default()),
            None,
            false,
            defaults(),
        );
        plain.store.merge("shared.S", &obj(json!({"can_heat": false})), 0, 0, true);
        assert_eq!(plain.buckets()["shared"]["can_heat"], json!(false));
        assert_eq!(test_bridge().buckets().len(), 0);
    }

    #[test]
    fn the_hot_water_schedule_shows_only_on_a_unit_with_hot_water() {
        let b = test_bridge();
        let sent = |b: &Bridge| b.hot_water_times.lock().unwrap().clone();
        let interval = json!({"start_day": 0, "start_time": 21600, "end_day": 0, "end_time": 28800});
        b.store.merge(
            "custom_schedule.hotwater",
            &fields! {"mode" => "hotwater", "intervals" => json!([interval])},
            0,
            0,
            true,
        );
        b.publish_hot_water_times(&Fields::new());
        assert_eq!(sent(&b), None, "not remembered as sent while not connected");
        let (client, _connection) = mqtt::Client::connected_for_tests();
        let _ = b.mqtt.set(client);
        b.publish_hot_water_times(&Fields::new());
        assert_eq!(sent(&b).as_deref(), Some(""), "cleared without hot water control");
        b.publish_hot_water_times(&fields! {"has_hot_water_control" => true});
        let shown: Value = serde_json::from_str(&sent(&b).unwrap()).unwrap();
        assert_eq!(shown["days"]["mon"], json!([{"on": "06:00", "off": "08:00"}]));
        b.store.merge("custom_schedule.hotwater", &fields! {"mode" => "heat"}, 0, 0, true);
        b.publish_hot_water_times(&fields! {"has_hot_water_control" => true});
        assert_eq!(sent(&b).as_deref(), Some(""), "cleared without the schedule");
    }

    #[test]
    fn a_boost_stepping_down_or_ending_is_seen_once() {
        let now = chrono::Utc::now().timestamp();
        let boost = |left: i64| obj(json!({"hot_water_boost_time_to_end": now + left}));
        let mut seen = None;
        assert!(!boost_stepped(&boost(2220), &mut seen), "the first look");
        assert!(!boost_stepped(&boost(2210), &mut seen), "37 min shown still");
        assert!(boost_stepped(&boost(2160), &mut seen), "down to 36 min");
        assert!(!boost_stepped(&boost(2150), &mut seen));
        assert!(boost_stepped(&boost(-1), &mut seen), "ended");
        assert!(!boost_stepped(&Fields::new(), &mut seen), "none, as before");
    }

    #[test]
    fn hot_water_controls_come_with_the_equipment_and_read_its_fields() {
        let announced = |dev: Fields| {
            let b = test_bridge();
            b.announce(&dev, &Fields::new());
            let configs = b.announced.lock().unwrap().clone().unwrap();
            [("number", "hot_water_boost"), ("switch", "hot_water_schedule")]
                .map(|(component, key)| configs.keys().any(|t| t.contains(component) && t.contains(key)))
        };
        assert_eq!(announced(Fields::new()), [false, false]);
        assert_eq!(announced(obj(json!({"has_hot_water_control": true}))), [true, true]);

        let now = chrono::Utc::now().timestamp();
        let read = |dev: Value| {
            let s = state(&obj(dev), &Fields::new());
            (s["hot_water_boost"].as_i64().unwrap(), s["hot_water_schedule"].as_bool().unwrap())
        };
        assert_eq!(read(json!({})), (0, true), "a unit that has said nothing follows its schedule");
        assert_eq!(read(json!({"hot_water_mode": "off", "hot_water_boost_time_to_end": 0})), (0, false));
        for (left, shown) in [(60, 1), (90, 2), (1800, 30), (1830, 31), (2220, 37), (4500, 75), (90000, 1500)] {
            assert_eq!(read(json!({"hot_water_boost_time_to_end": now + left})).0, shown, "{left} s left");
        }
        assert_eq!(read(json!({"hot_water_boost_time_to_end": now - 5})).0, 0, "a boost that ended");
        assert!(switch_on(&obj(json!({"hot_water_boost_time_to_end": now + 60})), "hot_water_boost"));
        assert!(!switch_on(&obj(json!({"hot_water_mode": "off"})), "hot_water_schedule"));
        assert!(switch_on(&obj(json!({"learning_mode": true})), "learning_mode"));
    }

    #[test]
    fn fan_schedule_reads_the_units_duty_cycle_fields() {
        let s = state(
            &obj(json!({"fan_mode": "duty-cycle", "fan_duty_cycle": 1800, "fan_duty_start_time": 0,
                                  "fan_duty_end_time": 82800})),
            &Fields::new(),
        );
        assert_eq!(
            (&s["fan_schedule"], &s["fan_schedule_minutes"], &s["fan_schedule_start"], &s["fan_schedule_end"]),
            (&json!(true), &json!("30"), &json!("00:00"), &json!("23:00"))
        );
        assert!(switch_on(&obj(json!({"fan_mode": "duty-cycle"})), "fan_schedule"));
        // A timer runs with fan_mode auto: no schedule.
        let s = state(&obj(json!({"fan_mode": "auto"})), &Fields::new());
        assert_eq!(s["fan_schedule"], json!(false));
        assert!(s.get("fan_schedule_minutes").is_none() && s.get("fan_schedule_start").is_none());
        assert_eq!(fan_schedule_time(5400.0), "01:30");
    }

    /// Equipment with everything discovery can announce.
    fn everything() -> (Fields, Fields) {
        (
            obj(json!({"has_fan": true, "has_air_filter": true, "has_hot_water_control": true, "has_humidifier": true,
                    "has_dehumidifier": true, "has_x2_heat": true, "has_x3_heat": true, "has_aux_heat": true,
                    "has_alt_heat": true, "has_x2_alt_heat": true, "has_emer_heat": true, "has_x2_cool": true,
                    "has_x3_cool": true, "fan_timer_duration": 900, "filter_runtime_sec": 7200,
                    "fan_mode": "duty-cycle", "fan_duty_cycle": 1800, "fan_duty_start_time": 0,
                    "fan_duty_end_time": 82800, "temperature_scale": "C", "has_heat_pump": true,
                    "heat_pump_aux_threshold": 4.5, "heat_pump_aux_threshold_enabled": true,
                    "heat_pump_comp_threshold": -31.5, "heat_pump_comp_threshold_enabled": false,
                    "heatpump_savings": "balanced", "emer_heat_enable": false})),
            obj(json!({"can_heat": true, "can_cool": true, "target_temperature_type": "range"})),
        )
    }

    #[test]
    fn every_entity_reads_the_state_and_commands_what_commands_take() {
        let b = test_bridge();
        let (dev, sh) = everything();
        b.store.merge("device.S", &dev, 0, 0, true);
        b.store.merge("shared.S", &sh, 0, 0, true);
        b.store.merge(
            "schedule.S",
            &fields! {"schedule_mode" => "RANGE", "days" => json!({"0":{"0":{"time":0,"temp-min":18,"temp-max":25}}})},
            0,
            0,
            true,
        );
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let s = b.shown(&dev, &sh);
        let mut ids = std::collections::BTreeSet::new();
        for (topic, config) in &configs {
            let c: Value = serde_json::from_str(config).unwrap();
            let id = c["unique_id"].as_str().unwrap();
            assert!(ids.insert(id.to_string()), "{topic}: unique_id {id} used twice");
            let component = topic.split('/').nth(1).unwrap();
            assert_eq!(c["default_entity_id"], json!(format!("{component}.{id}")), "{topic}");
            assert!(c.get("object_id").is_none(), "{topic}");
            let key = id.strip_prefix("nestlocal_s_").unwrap_or_else(|| panic!("{topic}: unique_id {id}"));
            assert!(topic.ends_with(&format!("/nestlocal_s/{key}/config")), "{topic}");
            assert_eq!(c["availability_topic"], json!("nestlocal/S/availability"), "{topic}");
            assert_eq!(c["qos"], json!(1), "{topic}: commands the broker queues while the unit is away");
            assert_eq!(c["device"]["identifiers"], json!(["nestlocal_s"]), "{topic}");
            for (k, v) in c.as_object().unwrap() {
                let Some(v) = v.as_str() else { continue };
                // Every key a template reads, the state has.
                for (i, _) in v.match_indices("value_json.") {
                    let field: String = v[i + 11..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                    assert!(s.contains_key(&field), "{topic}: {k} reads {field}, which the state lacks");
                }
                if k.ends_with("state_topic") {
                    assert_eq!(v, "nestlocal/S/state", "{topic}: {k}");
                }
                // Every command topic names a command (for a payload the
                // entity would send).
                if k.ends_with("command_topic") {
                    let name = v.strip_prefix("nestlocal/S/set/").unwrap_or_else(|| panic!("{topic}: {k} {v}"));
                    let arg = match name {
                        "mode" => "heat",
                        "preset" => "eco",
                        "fan_mode" => "auto",
                        "fan_timer_duration" | "fan_schedule_minutes" | "hold_duration" => "30",
                        "fan_schedule_start" | "fan_schedule_end" => "07:00",
                        "temperature_scale" => "F",
                        "target_humidity" => "40",
                        "screen_timeout" | "screen_brightness" => "60",
                        "clear_schedule" | "wake_screen" | "motion" => "PRESS",
                        n if n.ends_with("_enabled") => "ON",
                        "away_temperature_high" => "28",
                        "heat_pump_aux_threshold" => "5",
                        "heat_pump_comp_threshold" => "-10",
                        "heatpump_savings" => "max-savings",
                        // Locking takes a PIN set first.
                        "temperature_lock" => "OFF",
                        "temperature_lock_pin" => "1234",
                        n if n.starts_with("target")
                            || n.starts_with("away_temperature_")
                            || n.starts_with("temperature_lock_") =>
                        {
                            "20"
                        }
                        _ => "ON",
                    };
                    if matches!(name, "hold" | "hold_duration" | "schedule_enabled") {
                        let arg = c.get("payload_press").and_then(Value::as_str).unwrap_or(arg);
                        assert!(b.apply("test", name, arg).is_ok(), "{topic}: {name} {arg}");
                    } else {
                        assert!(b.fields(name, arg).is_ok(), "{topic}: {k} {name} {arg}: {:?}", b.fields(name, arg));
                    }
                }
            }
        }
        // Every select's options are ones its command takes, and the state
        // shows the unit's own value as one of them.
        for (topic, config) in configs.iter().filter(|(topic, _)| topic.starts_with("homeassistant/select/")) {
            let select: Value = serde_json::from_str(config).unwrap();
            let name = select["command_topic"].as_str().unwrap().strip_prefix("nestlocal/S/set/").unwrap();
            let options = select["options"].as_array().unwrap();
            for option in options {
                assert!(b.fields(name, option.as_str().unwrap()).is_ok(), "{topic}: {option}");
            }
            assert!(options.contains(&s[name]), "{topic}: state {}", s[name]);
        }
        assert_eq!(s["filter_runtime_h"], json!(2));
    }

    #[test]
    fn the_themes_are_a_select_whose_options_follow_the_folder() {
        let b = test_bridge();
        let (dev, sh) = everything();
        let themes = Arc::new(crate::theme::Catalog::default());
        b.attach_themes(themes.clone());
        let select = |b: &Bridge| -> Value {
            *b.announced.lock().unwrap() = None;
            b.announce(&dev, &sh);
            let configs = b.announced.lock().unwrap().clone().unwrap();
            serde_json::from_str(&configs["homeassistant/select/nestlocal_s/theme/config"]).unwrap()
        };
        assert_eq!(select(&b)["options"], json!([]), "none known before the theme thread reports");
        // The test catalog is filled as the theme thread fills it.
        let offered = |extra: bool| {
            let mut v = vec![("stock".to_string(), "Stock".to_string()), ("lcd".to_string(), "LCD".to_string())];
            if extra {
                v.push(("analog".to_string(), "Analog".to_string()));
            }
            v
        };
        crate::theme::tests::set(&themes, offered(false), "lcd");
        let config = select(&b);
        assert_eq!(config["options"], json!(["Stock", "LCD"]));
        assert_eq!(config["command_topic"], json!("nestlocal/S/set/theme"));
        let s = b.shown(&dev, &sh);
        assert_eq!(s["theme"], json!("LCD"));
        assert_eq!(s["themes"], json!([{"id": "stock", "label": "Stock"}, {"id": "lcd", "label": "LCD"}]));
        assert!(config["options"].as_array().unwrap().contains(&s["theme"]));
        crate::theme::tests::set(&themes, offered(true), "lcd");
        assert_eq!(select(&b)["options"], json!(["Stock", "LCD", "Analog"]), "a theme added is offered");
    }

    #[test]
    fn the_state_says_this_firmware_has_schedules() {
        assert_eq!(state(&Fields::new(), &Fields::new())["schedules"], json!(true));
    }

    #[test]
    fn the_state_shows_the_brightness_the_unit_shows_else_the_fields() {
        let b = test_bridge();
        let dev = obj(json!({crate::brightness::PERCENT: 30, crate::brightness::AUTO: false}));
        let shown = |b: &Bridge| {
            let s = b.shown(&dev, &Fields::new());
            (s["screen_brightness"].clone(), s["screen_brightness_auto"].clone())
        };
        assert_eq!(shown(&b), (json!(30), json!(false)));
        b.brightness.set_shown(Some(crate::brightness::Shown::Auto));
        assert_eq!(shown(&b), (json!(30), json!(true)));
        b.brightness.set_shown(Some(crate::brightness::Shown::Percent(90)));
        assert_eq!(shown(&b), (json!(90), json!(false)));
        assert_eq!(b.shown(&Fields::new(), &Fields::new())["screen_brightness"], json!(90));
        b.brightness.set_shown(None);
        assert_eq!(b.shown(&Fields::new(), &Fields::new())["screen_brightness"], Value::Null, "nothing set or shown");
        assert_eq!(b.shown(&Fields::new(), &Fields::new())["screen_brightness_auto"], json!(true));
    }

    #[test]
    fn the_state_shows_the_battery_percentage_and_outside_power() {
        let b = test_bridge();
        let shown = |b: &Bridge, dev: &Fields| {
            let s = b.shown(dev, &Fields::new());
            (s["battery"].clone(), s["external_power"].clone())
        };
        assert_eq!(shown(&b, &Fields::new()), (Value::Null, Value::Null), "nothing reported or read");
        let dev = obj(json!({"battery_level": 3.7}));
        b.power.set(Some(true));
        assert_eq!(shown(&b, &dev), (json!(50), json!(true)));
        b.power.set(Some(false));
        assert_eq!(shown(&b, &dev), (json!(50), json!(false)));
        let (dev, sh) = everything();
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let battery: Value = serde_json::from_str(&configs["homeassistant/sensor/nestlocal_s/battery/config"]).unwrap();
        assert_eq!((&battery["device_class"], &battery["unit_of_measurement"]), (&json!("battery"), &json!("%")));
        let plug: Value =
            serde_json::from_str(&configs["homeassistant/binary_sensor/nestlocal_s/external_power/config"]).unwrap();
        assert_eq!(plug["device_class"], json!("plug"));
    }

    #[test]
    fn number_entities_offer_what_their_commands_take() {
        let b = test_bridge();
        let (dev, sh) = everything();
        b.store.merge("device.S", &dev, 0, 0, true);
        b.store.merge("shared.S", &sh, 0, 0, true);
        b.store.merge(
            "schedule.S",
            &fields! {"schedule_mode" => "RANGE", "days" => json!({"0":{"0":{"time":0,"temp-min":18,"temp-max":25}}})},
            0,
            0,
            true,
        );
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let numbers: Vec<Value> = configs
            .iter()
            .filter(|(topic, _)| topic.starts_with("homeassistant/number/"))
            .map(|(_, c)| serde_json::from_str(c).unwrap())
            .collect();
        assert_eq!(numbers.len(), 11);
        for c in numbers {
            let name = c["command_topic"].as_str().unwrap().strip_prefix("nestlocal/S/set/").unwrap();
            let (min, max) = (c["min"].as_f64().unwrap(), c["max"].as_f64().unwrap());
            for (v, ok) in [(min, true), (max, true), (min - 0.5, false), (max + 0.5, false)] {
                let accepted = if name == "hold_duration" {
                    b.apply("test", name, &v.to_string()).is_ok()
                } else {
                    b.fields(name, &v.to_string()).is_ok()
                };
                assert_eq!(accepted, ok, "{name} {v}");
            }
        }
    }

    #[test]
    fn state_with_nothing_reported() {
        let s = state(&Fields::new(), &Fields::new());
        for (k, want) in [
            ("mode", json!("off")),
            ("action", json!("off")),
            ("target", Value::Null),
            ("fan_mode", json!("auto")),
            ("fan_timer_end", Value::Null),
            ("preset", json!("none")),
            ("eco_mode", json!("<nil>")),
            ("time_to_target", Value::Null),
            ("leaf", json!(false)),
        ] {
            assert_eq!(s[k], want, "{k}");
        }
        assert!(s.get("fan_timer_duration").is_none() && s.get("filter_runtime_h").is_none());
        // A fan timer or time to temperature already past reads as none.
        let past = chrono::Utc::now().timestamp() - 1;
        let s = state(
            &obj(json!({"fan_timer_timeout": past, "time_to_target": past})),
            &obj(json!({"target_temperature_type": "cool",
            "hvac_fan_state": true, "current_temperature": "n/a"})),
        );
        assert_eq!((&s["fan_mode"], &s["time_to_target"], &s["action"]), (&json!("auto"), &Value::Null, &json!("fan")));
        assert_eq!(s["current_temperature"], json!("n/a"), "a value that is no number passes as it is");
        let future = chrono::Utc::now().timestamp() + 3600;
        let s = state(
            &obj(json!({"time_to_target": future, "eco": {"mode": "auto-eco"}})),
            &obj(json!({"target_temperature_type": "cool",
            "hvac_ac_state": true, "hvac_fan_state": true})),
        );
        assert_eq!((&s["action"], &s["cooling"], &s["preset"]), (&json!("cooling"), &json!(true), &json!("eco")));
        assert_eq!(s["time_to_target"], rfc3339(future as f64));
    }

    /// The next PUBLISH the loopback broker gets that matches: its topic,
    /// payload and retain flag.
    async fn published(
        broker: &mut tokio::net::TcpStream,
        buf: &mut bytes::BytesMut,
        want: impl Fn(&str, &[u8]) -> bool,
    ) -> (String, Vec<u8>, bool) {
        let read = async {
            loop {
                let (header, body) = crate::mqtt::tests::read_packet(broker, buf).await;
                if header >> 4 != 3 {
                    continue;
                }
                let (topic, payload) = crate::mqtt::tests::publish_of(header, &body);
                if want(&topic, &payload) {
                    return (topic, payload, header & 1 == 1);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read).await.expect("no such publish")
    }

    #[test]
    fn opentherm_has_separate_state_and_discovery() {
        use crate::eventlog::Reader;
        let b = test_bridge();
        let dev = Fields::new();
        let sh = Fields::new();
        b.announce(&dev, &sh);
        assert!(!b.announced.lock().unwrap().as_ref().unwrap().keys().any(|t| t.contains("/opentherm_")));
        let now = chrono::Utc::now();
        let logged = now.format("%Y-%m-%dT%H:%M:%S");
        b.opentherm.line(&format!(
            r#"{logged} %RemoteModulatingBoilerInfo {{"fields":[{{"name":"OpenThermCapable","type":"boolean"}}]}}"#
        ));
        b.opentherm.line(&format!("{logged} RemoteModulatingBoilerInfo true"));
        b.opentherm.line(&format!(
            r#"{logged} %RemoteModulatingBoilerDiag {{"fields":[{{"name":"Timestamp","type":"integer"}},{{"name":"SourceOn","type":["integer","null"]}},{{"name":"BoilerSupplyWaterOutTemp","type":["decimal","null"]}}]}}"#
        ));
        b.opentherm.line(&format!("{logged} RemoteModulatingBoilerDiag {} 1 55.5", now.timestamp()));
        b.opentherm.tick(now.timestamp());
        let snapshot = b.opentherm.snapshot();
        assert!(snapshot.online);
        assert_eq!(snapshot.values["flow_temperature"], json!(55.5));
        assert!(snapshot.values["pressure"].is_null());
        assert!(!b.shown(&dev, &sh).contains_key("flow_temperature"));
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        assert_eq!(configs.keys().filter(|t| t.contains("/opentherm_")).count(), crate::opentherm::METRICS.len());
        let config: Value =
            serde_json::from_str(&configs["homeassistant/binary_sensor/nestlocal_s/opentherm_flame/config"]).unwrap();
        assert_eq!(config["device"]["identifiers"], json!(["nestlocal_s_boiler"]));
        assert_eq!(config["device"]["via_device"], "nestlocal_s");
        assert_eq!(config["state_topic"], "nestlocal/S/opentherm/state");
        assert_eq!(config["availability_mode"], "all");
        assert!(config.get("command_topic").is_none());
        assert!(config.get("availability_topic").is_none());
        let counter: Value =
            serde_json::from_str(&configs["homeassistant/sensor/nestlocal_s/opentherm_burner_hours/config"]).unwrap();
        assert_eq!(counter["state_class"], "total_increasing");
        assert_eq!(counter["availability_topic"], "nestlocal/S/availability");

        let fields = [
            ("OpenThermCapable", "boolean"),
            ("DomesticHotWaterCapable", "integer"),
            ("DomesticHotWaterTankless", "integer"),
            ("DomesticHotWaterMinSetpoint", "decimal"),
            ("DomesticHotWaterMaxSetpoint", "decimal"),
        ]
        .map(|(name, ty)| json!({"name": name, "type": ty}));
        b.opentherm.line(&format!("{logged} %RemoteModulatingBoilerInfo {}", json!({"fields": fields})));
        b.opentherm.line(&format!("{logged} RemoteModulatingBoilerInfo true 1 1 42 60"));
        b.opentherm.tick(now.timestamp());
        let dev = fields! {"has_hot_water_temperature" => true, "hot_water_temperature" => 50};
        b.store.merge("device.S", &dev, 0, 0, true);
        b.announce(&dev, &sh);
        for key in ["dhw", "boiler_dhw"] {
            let topic = format!("homeassistant/climate/nestlocal_s/{key}/config");
            let config: Value = serde_json::from_str(&b.announced.lock().unwrap().as_ref().unwrap()[&topic]).unwrap();
            assert!(config["device"].get("sw_version").is_none());
            assert!(!config["device"].get("model").is_some_and(Value::is_null));
            assert_eq!(config["current_temperature_topic"], "nestlocal/S/opentherm/state");
            assert_eq!(config["temperature_state_topic"], "nestlocal/S/state");
            assert_eq!(config["temperature_command_topic"], "nestlocal/S/set/opentherm_hot_water_target");
            assert_eq!((config["min_temp"].as_i64(), config["max_temp"].as_i64()), (Some(42), Some(60)));
        }
        b.apply("mqtt", "opentherm_hot_water_target", "52.0").unwrap();
        assert_eq!(b.store.get("device.S").unwrap().value["hot_water_temperature"], 52);
        for invalid in ["52.5", "61"] {
            assert!(b.apply("mqtt", "opentherm_hot_water_target", invalid).is_err());
        }
    }

    #[tokio::test]
    async fn numeric_boost_discovery_retires_legacy_control_types() {
        let b = test_bridge();
        b.store.merge("device.S", &fields! {"has_hot_water_control" => true}, 0, 0, true);
        b.store.merge("shared.S", &Fields::new(), 0, 0, true);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker = mqtt::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
        b.run(&broker, "", "", None);
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buf = bytes::BytesMut::new();
        crate::mqtt::tests::read_packet(&mut conn, &mut buf).await;
        tokio::io::AsyncWriteExt::write_all(&mut conn, &[0x20, 2, 0, 0]).await.unwrap();
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| {
            t == "homeassistant/number/nestlocal_s/opentherm_supply_limit/config"
        })
        .await;
        assert!(payload.is_empty() && retain, "the next-start supply limit is removed");
        let (_, payload, retain) =
            published(&mut conn, &mut buf, |t, _| t == "homeassistant/select/nestlocal_s/hot_water_boost/config").await;
        assert!(payload.is_empty() && retain);
        let (_, payload, retain) =
            published(&mut conn, &mut buf, |t, _| t == "homeassistant/switch/nestlocal_s/hot_water_boost/config").await;
        assert!(payload.is_empty() && retain);
        let (_, payload, retain) =
            published(&mut conn, &mut buf, |t, _| t == "homeassistant/number/nestlocal_s/hot_water_boost/config").await;
        let config: Value = serde_json::from_slice(&payload).unwrap();
        assert!(retain);
        assert_eq!(
            (config["min"].as_i64(), config["max"].as_i64(), config["step"].as_i64()),
            (Some(0), Some(120), Some(1))
        );
        assert_eq!(config["command_topic"], "nestlocal/S/set/hot_water_boost");
        assert!(config.get("options").is_none());
    }

    #[test]
    fn discovery_takes_the_names_given() {
        let named =
            Naming::load("/nonexistent/nestlocal-ha.json", "S", Some("Nest FamRm".into()), Some("nest_famrm".into()));
        let b = Bridge::new(
            "nestlocal",
            "homeassistant",
            "S",
            temp_store(),
            Arc::new(Outdoor::default()),
            None,
            false,
            named,
        );
        let (dev, sh) = everything();
        // Not connected: nothing to remove the old entities from, so nothing is announced.
        b.announce(&dev, &sh);
        assert!(b.announced.lock().unwrap().is_none());
        let wanted = b.naming.lock().unwrap().wanted.clone();
        b.naming.lock().unwrap().announced = wanted;
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let climate: Value =
            serde_json::from_str(&configs["homeassistant/climate/nestlocal_s/thermostat/config"]).unwrap();
        assert_eq!(climate["default_entity_id"], json!("climate.nest_famrm_thermostat"));
        assert_eq!(climate["unique_id"], json!("nestlocal_s_thermostat"), "Home Assistant's entity stays the same one");
        assert_eq!(climate["device"]["name"], json!("Nest FamRm"));
        assert_eq!(climate["device"]["identifiers"], json!(["nestlocal_s"]));
    }

    #[tokio::test]
    async fn a_new_root_removes_the_entities_then_announces_them_again() {
        let dir = std::env::temp_dir().join(format!("nestlocal-rename-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("ha.json").to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&store);
        let named = Naming::load(&store, "S", None, Some("nest_famrm".into()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = Bridge::new(
            "nestlocal",
            "homeassistant",
            "S",
            temp_store(),
            Arc::new(Outdoor::default()),
            None,
            false,
            named,
        );
        let (dev, sh) = everything();
        b.store.merge("device.S", &dev, 0, 0, true);
        b.store.merge("shared.S", &sh, 0, 0, true);
        let broker = mqtt::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
        b.run(&broker, "", "", None);
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buf = bytes::BytesMut::new();
        crate::mqtt::tests::read_packet(&mut conn, &mut buf).await; // CONNECT
        tokio::io::AsyncWriteExt::write_all(&mut conn, &[0x20, 2, 0, 0]).await.unwrap();

        let climate = "homeassistant/climate/nestlocal_s/thermostat/config";
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == climate).await;
        assert!(payload.is_empty() && retain, "the old entity is not removed first");
        assert!(std::fs::read(&store).is_err(), "the new root is saved before Home Assistant has it");
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == climate).await;
        assert!(retain);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload).unwrap()["default_entity_id"],
            json!("climate.nest_famrm_thermostat")
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        assert_eq!(
            saved,
            json!({"device": "Nest Thermostat", "root": "nest_famrm", "unconfirmed": true, "matter_label": null})
        );

        // Home Assistant starts: it may have missed that, so it is done again.
        let set = |topic: &str, payload: &[u8]| crate::mqtt::tests::publish_packet(topic, payload);
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == climate).await;
        assert!(payload.is_empty(), "not removed again for a Home Assistant that may have missed it");
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == climate).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&payload).unwrap()["default_entity_id"],
            json!("climate.nest_famrm_thermostat")
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        assert_eq!(saved["unconfirmed"], json!(false));

        // Once it surely has it, a restart only announces.
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == climate).await;
        assert!(!payload.is_empty(), "removed again after Home Assistant had it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn bridge_over_a_loopback_broker() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = test_bridge();
        let (dev, sh) = everything();
        b.store.merge("device.S", &dev, 0, 0, true);
        b.store.merge("shared.S", &sh, 0, 0, true);
        let broker = mqtt::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
        b.run(&broker, "", "", None);
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buf = bytes::BytesMut::new();
        crate::mqtt::tests::read_packet(&mut conn, &mut buf).await; // CONNECT
        tokio::io::AsyncWriteExt::write_all(&mut conn, &[0x20, 2, 0, 0]).await.unwrap();

        // On connecting: availability (offline: no nlclient to vouch for the
        // unit), discovery and the state, all retained.
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/availability").await;
        assert_eq!((payload.as_slice(), retain), (&b"offline"[..], true));
        let cooling = "homeassistant/binary_sensor/nestlocal_s/cooling/config";
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == cooling).await;
        assert!(retain && !payload.is_empty());
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/state").await;
        assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["mode"], json!("heat_cool"));

        // A command changes the bucket; the bridge publishes the bucket and
        // the state again.
        let set = |topic: &str, payload: &[u8]| crate::mqtt::tests::publish_packet(topic, payload);
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("nestlocal/S/set/target_low", b" 18.7 \n")).await.unwrap();
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/raw/shared").await;
        let raw: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!((&raw["target_temperature_low"], &raw["target_change_pending"]), (&json!(18.5), &json!(true)));

        // Equipment that can no longer cool: its entities are removed.
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("nestlocal/S/set/raw/shared", br#"{"can_cool": false}"#))
            .await
            .unwrap();
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == cooling).await;
        assert!(payload.is_empty() && retain, "cooling entity not removed");
        // Home Assistant back: everything announced again, the unchanged too.
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
        let (_, payload, _) =
            published(&mut conn, &mut buf, |t, _| t == "homeassistant/binary_sensor/nestlocal_s/leaf/config").await;
        assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["unique_id"], json!("nestlocal_s_leaf"));
    }
}
