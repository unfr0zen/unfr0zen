//! Shared thermostat state and bucket access for MQTT, Matter and Zigbee.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::cloud::json::{num, number, sprint, truthy, Fields};
use crate::cloud::liveness::Liveness;
use crate::cloud::store::{Object, Store};
use crate::cloud::weather::Outdoor;
use crate::logf;
use crate::mqtt;
use crate::thermostat::commands::{
    AUX_LOCKOUT, COMPRESSOR_LOCKOUT, ECO_HIGH, ECO_LOW, LOCK, LOCK_HIGH, LOCK_LOW, LOCK_ON, LOCK_PIN_HASH,
};
use crate::thermostat::naming::Naming;
use crate::thermostat::occupancy::Occupancy;
use crate::units::{from_centi, hundredths, tenths};

/// A Nest Temperature Sensor the unit regulates with.
#[derive(Clone, Debug, PartialEq)]
pub struct PairedSensor {
    /// The 16 hex digits after `kryptonite.`, its serial number.
    pub id: String,
    /// Its name on the unit, or the id.
    pub label: String,
    pub reading: Option<crate::sensor::readings::Sample>,
}

pub struct Bridge {
    pub(crate) me: Weak<Bridge>,
    pub serial: String,
    pub store: Arc<Store>,
    pub outdoor: Arc<Outdoor>,
    /// nlclient runs with using_wwn_boiler: it heats while it reports
    /// can_heat false (heatlink.rs).
    wwn_boiler: bool,
    pub readings: Arc<crate::sensor::readings::Readings>,
    /// The stand-in sensor, with -external-temperature (sensor/).
    pub sensor: OnceLock<Arc<crate::sensor::Sensor>>,
    sensor_endpoint: OnceLock<()>,
    /// The paired sensors' slots offered since nestlocal started (sensor_slots).
    sensor_slots: Mutex<std::collections::BTreeSet<u8>>,
    /// The home screen themes, with -themes (nlclient/theme.rs).
    themes: OnceLock<Arc<crate::nlclient::theme::Catalog>>,
    /// unfr0zen's versions and updates (update/).
    updates: OnceLock<Arc<crate::update::Updates>>,
    /// Motion seen lately, from nlclient's event log (occupancy.rs).
    pub occupancy: Arc<Occupancy>,
    /// Boiler measurements collected by stock nlclient.
    pub opentherm: Arc<crate::thermostat::opentherm::Watch>,
    /// Motion seen elsewhere, handed to nlclient, where the unit has a
    /// backplate UART for it (motion.rs).
    pub motion: OnceLock<Arc<crate::thermostat::motion::Motion>>,
    /// The screen brightness the unit shows (nlclient/brightness.rs).
    pub brightness: Arc<crate::nlclient::brightness::Watch>,
    /// The maintenance band the unit reports (nlclient/band.rs).
    pub band: Arc<crate::nlclient::band::Watch>,
    /// Whether the unit has outside power (system/power.rs).
    pub power: Arc<crate::system::power::Watch>,
    /// Whether temperatures go out as the screen shows them (rounding.rs).
    pub rounding: Arc<crate::thermostat::rounding::Rounding>,
    pub(crate) mqtt: mqtt::State,
    /// Held while a command reads a bucket and writes its change, so two
    /// commands editing one bucket don't undo each other.
    pub(crate) applying: Mutex<()>,
    pub(crate) schedule_alarm: OnceLock<Arc<crate::system::wake::Alarm>>,
    /// Serializes reading the next deadline with programming its wake alarm.
    pub(crate) schedule_programming: Mutex<()>,
    /// The wake alarm retries a failed hold expiry no earlier than this, Unix seconds.
    pub(crate) hold_retry: Mutex<i64>,
    pub(crate) naming: Mutex<Naming>,
}

impl Bridge {
    /// Keep an advertised Zigbee or Matter endpoint through roster changes and network restarts.
    pub fn has_sensor_endpoint(&self) -> bool {
        if self.sensor_endpoint.get().is_none() && self.paired_menu().choices.len() > 1 {
            let _ = self.sensor_endpoint.set(());
        }
        self.sensor_endpoint.get().is_some()
    }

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
        Arc::new_cyclic(|me| Bridge {
            me: me.clone(),
            serial: serial.into(),
            store,
            outdoor,
            wwn_boiler,
            readings: Arc::default(),
            sensor: OnceLock::new(),
            sensor_endpoint: OnceLock::new(),
            sensor_slots: Mutex::default(),
            themes: OnceLock::new(),
            updates: OnceLock::new(),
            occupancy: Arc::new(Occupancy::default()),
            opentherm: Arc::new(crate::thermostat::opentherm::Watch::default()),
            motion: OnceLock::new(),
            brightness: Arc::new(crate::nlclient::brightness::Watch::default()),
            band: Arc::new(crate::nlclient::band::Watch::default()),
            power: Arc::new(crate::system::power::Watch::default()),
            rounding: Arc::default(),
            mqtt: mqtt::State::new(prefix, discovery, serial, live),
            applying: Mutex::new(()),
            schedule_alarm: OnceLock::new(),
            schedule_programming: Mutex::new(()),
            hold_retry: Mutex::new(0),
            naming: Mutex::new(naming),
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

    fn regulating(&self) -> Option<(&'static str, Option<f64>)> {
        let external = self.sensor.get();
        let settings = self.store.get(&format!("rcs_settings.{}", self.serial));
        let field = |name| settings.as_ref()?.shown().get(name)?.as_array();
        let associated = field("associated_rcs_sensors");
        if external.is_none() && associated.is_none_or(Vec::is_empty) {
            return None;
        }
        if let Some(active) = field("active_rcs_sensors").and_then(|v| v.first()).and_then(Value::as_str) {
            if let Some(sensor) = external.filter(|s| s.bucket == active) {
                if sensor.source() == "external" {
                    return Some(("external", sensor.reading()));
                }
                if let Some(calibrated) = sensor.calibrated_reading() {
                    return Some(("backplate", Some(calibrated)));
                }
            } else if associated.is_some_and(|ids| ids.iter().any(|id| id == active)) {
                if let Some(temp) = self.readings.temperature(active, chrono::Utc::now().timestamp()) {
                    return Some(("sensor", Some(temp)));
                }
            }
        }
        Some(("backplate", None))
    }

    /// The Nest Temperature Sensors associated with the unit, without the
    /// external temperature's stand-in, with their latest fresh reading.
    pub fn paired_sensors(&self) -> Vec<PairedSensor> {
        let external = self.sensor.get().map(|sensor| sensor.bucket.as_str());
        let settings = self.store.get(&format!("rcs_settings.{}", self.serial));
        let now = chrono::Utc::now().timestamp();
        let associated = settings.as_ref().and_then(|s| s.shown().get("associated_rcs_sensors")?.as_array().cloned());
        associated
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .filter(|bucket| Some(*bucket) != external)
            .filter_map(|bucket| {
                let id = bucket.strip_prefix("kryptonite.").filter(|id| nest_sensors::valid_id(id))?;
                let label = self.store.get(bucket).map(|o| {
                    let text = |field| o.shown().get(field).and_then(Value::as_str).unwrap_or_default();
                    crate::sensor::paired::name(text("description"), text("where_id"))
                });
                Some(PairedSensor {
                    id: id.to_owned(),
                    label: label.filter(|l| !l.is_empty()).unwrap_or_else(|| id.to_owned()),
                    reading: self.readings.latest(bucket, now),
                })
            })
            .collect()
    }

    /// The paired sensors that have a slot in the sensor selection (1 to
    /// 254, kept while the sensor stays paired), by slot.
    pub fn paired_sensor_slots(&self) -> Vec<(u8, PairedSensor)> {
        let menu = self.paired_menu();
        let mut slots: Vec<_> = self
            .paired_sensors()
            .into_iter()
            .filter_map(|sensor| {
                let slot = menu.choices.iter().find(|c| c.id == sensor.id && (1..=254).contains(&c.mode))?.mode;
                Some((slot, sensor))
            })
            .collect();
        slots.sort_by_key(|(slot, _)| *slot);
        slots
    }

    /// Every slot a paired sensor has had since nestlocal started, ascending:
    /// a Matter endpoint, once served, stays until restart, as a controller
    /// drops a device whose endpoint goes.
    pub fn sensor_slots(&self) -> Vec<u8> {
        let mut slots = self.sensor_slots.lock().unwrap();
        slots.extend(self.paired_sensor_slots().into_iter().map(|(slot, _)| slot));
        slots.iter().copied().collect()
    }

    pub fn temperature_source(&self) -> Option<&'static str> {
        self.regulating().map(|(source, _)| source)
    }

    /// The external thermometer's reading while it counts: to the tenth, as
    /// the unit hears it, or without the stock rounding as it was given.
    pub fn external_temperature(&self) -> Option<f64> {
        let sensor = self.sensor.get()?;
        if self.rounding.rounded() {
            sensor.reading()
        } else {
            sensor.given()
        }
    }

    /// What the entities show, from the device and shared buckets, with the
    /// regulating sensor's reading as the current temperature while one other
    /// than the backplate regulates, or the calibrated backplate's while it
    /// does: nlclient updates shared's only in steps of half a degree. Without
    /// the stock rounding, the room and backplate temperatures are the
    /// buckets' own, to the hundredth.
    pub fn state(&self, dev: &Fields, sh: &Fields) -> Fields {
        let mut s = state(dev, sh);
        let rounded = self.rounding.rounded();
        s.insert("stock_temperature_rounding".into(), rounded.into());
        if !rounded {
            for (key, bucket) in [("current_temperature", sh), ("backplate_temperature", dev)] {
                s.insert(key.into(), shown(bucket.get(key)));
            }
        }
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
        let change = self.setpoint_change();
        s.insert("setpoint_change_source".into(), change.map_or(Value::Null, |c| c.source.name().into()));
        s.insert("setpoint_change_amount".into(), change.map_or(Value::Null, |c| from_centi(c.amount).into()));
        s.insert("setpoint_change_time".into(), change.map_or(Value::Null, |c| c.at.into()));
        // Another sensor's reading to the tenth; without the stock rounding,
        // the external thermometer's as it was given.
        let other = |v: Option<&Value>| if rounded { tenth(v) } else { shown(v) };
        if let Some(sensor) = self.sensor.get() {
            s.insert("temperature_calibration".into(), num(f64::from(sensor.offset()) / 10.0));
        }
        match self.regulating() {
            None | Some(("backplate", None)) => {}
            Some((source, Some(reading))) => {
                let reading =
                    if source == "external" { self.external_temperature().unwrap_or(reading) } else { reading };
                s.insert("current_temperature".into(), other(Some(&reading.into())));
            }
            Some((_, None)) => {
                s.insert("current_temperature".into(), other(sh.get("current_temperature")));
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

    /// Publishes the themes on offer and the one shown, again as they
    /// change, and takes set/theme.
    pub fn attach_themes(self: &Arc<Self>, themes: Arc<crate::nlclient::theme::Catalog>) {
        let bridge = Arc::downgrade(self);
        themes.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
                bridge.publish_theme_inventory();
            }
        });
        let _ = self.themes.set(themes);
        self.start_theme_installer();
        self.publish_theme_inventory();
    }

    /// The home screen themes, with -themes.
    pub fn themes(&self) -> Option<&Arc<crate::nlclient::theme::Catalog>> {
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

    /// Wakes at hot water boost expiry. Remaining-minute reports must not
    /// wake a sleeping thermostat every minute.
    pub fn wake_for_boost(self: &Arc<Self>) {
        let alarm = match crate::system::wake::Alarm::new() {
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

    /// The hot water schedule's bucket, once nlclient has synced it.
    pub fn hot_water_schedule(&self) -> Option<Object> {
        self.store
            .all()
            .into_iter()
            .find(|o| o.key.starts_with("custom_schedule.") && crate::thermostat::hotwater::is_hot_water(&o.value))
    }

    /// Buckets of this unit, by type: device, shared, ..., as the unit holds
    /// them (a change it has yet to receive is left out). With
    /// using_wwn_boiler, shared has can_heat true, as the unit heats.
    pub fn buckets(&self) -> BTreeMap<String, Fields> {
        self.buckets_written(&BTreeMap::new())
    }

    /// As `buckets`, except that a bucket `written` names reads as the
    /// change it names left it, while the unit has yet to receive exactly
    /// that change (its `Unconfirmed` revision).
    pub fn buckets_written(&self, written: &BTreeMap<String, i64>) -> BTreeMap<String, Fields> {
        self.store
            .all()
            .into_iter()
            .filter_map(|o| {
                let (typ, id) = o.key.split_once('.').unwrap_or((o.key.as_str(), ""));
                (id == self.serial).then(|| {
                    let pending = o.unconfirmed.as_ref().is_some_and(|u| written.get(&o.key) == Some(&u.revision));
                    let mut value = if pending { o.value.clone() } else { o.shown().clone() };
                    if self.wwn_boiler && typ == "shared" {
                        value.insert("can_heat".into(), true.into());
                    }
                    (typ.to_string(), value)
                })
            })
            .collect()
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
        "screen_always_on" => crate::nlclient::screen::always_on(dev),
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
    num(hundredths(c))
}

/// A temperature (°C) to the tenth of a degree.
fn tenth(v: Option<&Value>) -> Value {
    number(v).map_or_else(|| shown(v), |c| num(tenths(c)))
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

pub(crate) fn rfc3339(t: f64) -> Value {
    chrono::DateTime::from_timestamp(t as i64, 0)
        .map_or(Value::Null, |t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string().into())
}

/// How long True Radiant may start heating early, in whole hours as the
/// thermostat's menu offers them (0-5); the bucket keeps seconds.
pub(crate) fn radiant_hours(dev: &Fields) -> Option<u8> {
    let stored = dev.get("max_nighttime_preconditioning_seconds").and_then(Value::as_f64)?;
    (0..=5u8).find(|&hours| f64::from(hours) * 3600.0 == stored)
}

/// The backplate's reading as the unit shows it. The bucket's carries a
/// few hundredths of noise on top of its steps.
pub(crate) fn backplate_temperature(dev: &Fields) -> Option<f64> {
    on_screen(dev, dev.get("backplate_temperature"))
}

/// A temperature as the unit's screen shows it: to the half degree in °C,
/// the whole degree in °F, given in °C to the hundredth.
pub(crate) fn on_screen(dev: &Fields, v: Option<&Value>) -> Option<f64> {
    let shown = crate::thermostat::commands::round_temperature(number(v)?, sprint(dev.get("temperature_scale")) == "F");
    Some(hundredths(shown))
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
    // The unit's own setpoints can sit between the steps its screen shows.
    for (key, field) in [
        ("target", "target_temperature"),
        ("target_low", "target_temperature_low"),
        ("target_high", "target_temperature_high"),
    ] {
        s.insert(key.into(), on_screen(dev, sh.get(field)).map_or(Value::Null, num));
    }
    let current = sh.get("current_temperature");
    s.insert("current_temperature".into(), on_screen(dev, current).map_or_else(|| shown(current), num));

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

    s.insert("backplate_temperature".into(), backplate_temperature(dev).map_or(Value::Null, num));
    for k in [
        "current_humidity",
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
    let battery = number(dev.get("battery_level")).map(crate::system::power::percent);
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
    s.insert("screen_timeout".into(), crate::nlclient::screen::seconds(dev).into());
    s.insert("screen_always_on".into(), crate::nlclient::screen::always_on(dev).into());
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
    use crate::cloud::json::canonical;
    use crate::cloud::store::tests::temp_store;
    use crate::fields;
    use serde_json::json;
    use std::time::Duration;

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

    pub fn external_sensor(b: &Arc<Bridge>, dir: &std::path::Path) -> Arc<crate::sensor::Sensor> {
        let sensor = crate::sensor::Sensor::open(
            &dir.join("identity"),
            &b.serial,
            &dir.join("settings"),
            Duration::from_secs(60),
        )
        .unwrap();
        b.store.merge(&format!("link.{}", b.serial), &crate::fields! {"structure" => "structure.home"}, 0, 0, false);
        crate::sensor::ensure_buckets(&b.store, &b.serial, &sensor.bucket, None);
        b.attach_sensor(sensor.clone());
        sensor
    }

    pub(crate) fn obj(v: Value) -> Fields {
        match canonical(v) {
            Value::Object(m) => m,
            _ => unreachable!(),
        }
    }

    #[test]
    fn only_the_selected_fresh_kr1_overrides_the_shared_temperature() {
        use crate::nlclient::eventlog::Reader;
        let bridge = test_bridge();
        let sensor = "kryptonite.18B4300000000001";
        let shared = fields! {"current_temperature"=>18.0};
        let current = || bridge.state(&Fields::new(), &shared)["current_temperature"].clone();
        bridge.store.merge("rcs_settings.S", &fields! {"associated_rcs_sensors"=>vec![sensor]}, 0, 0, true);
        let now = chrono::Utc::now();
        bridge.readings.line(&format!("{} KR1Data \"{}\" 21.5", now.format("%Y-%m-%dT%H:%M:%S"), sensor));
        assert_eq!(bridge.temperature_source(), Some("backplate"));
        crate::sensor::select(&bridge.store, "S", sensor);
        assert_eq!(bridge.temperature_source(), Some("sensor"));
        assert_eq!(current(), json!(21.5));
        bridge.readings.tick(now.timestamp() + 693);
        assert_eq!(bridge.temperature_source(), Some("backplate"));
        assert_eq!(current(), json!(18));
    }

    #[test]
    fn without_rounding_the_room_and_backplate_temperatures_are_the_buckets_to_the_hundredth() {
        let bridge = test_bridge();
        let dev = fields! {"temperature_scale" => "F", "backplate_temperature" => 22.137};
        let sh = fields! {"current_temperature" => 18.20557, "target_temperature" => 21.38377};
        let shown = |key: &str| bridge.state(&dev, &sh)[key].clone();
        assert_eq!(shown("stock_temperature_rounding"), json!(true));
        assert_eq!((shown("current_temperature"), shown("backplate_temperature")), (json!(18.33), json!(22.22)));
        bridge.apply("mqtt", "stock_temperature_rounding", "OFF").unwrap();
        assert_eq!(shown("stock_temperature_rounding"), json!(false));
        assert_eq!((shown("current_temperature"), shown("backplate_temperature")), (json!(18.21), json!(22.14)));
        assert_eq!(shown("target"), json!(21.11), "setpoints stay in the unit's steps");
        assert!(bridge.apply("mqtt", "stock_temperature_rounding", "maybe").is_err());
        assert_eq!(shown("stock_temperature_rounding"), json!(false));
    }

    #[test]
    fn a_sensor_selection_the_unit_lacks_leaves_the_source_as_it_was() {
        use crate::nlclient::eventlog::Reader;
        let bridge = test_bridge();
        let sensor = "kryptonite.18B4300000000001";
        bridge.store.merge("rcs_settings.S", &fields! {"associated_rcs_sensors"=>vec![sensor]}, 0, 0, true);
        let now = chrono::Utc::now();
        bridge.readings.line(&format!("{} KR1Data \"{}\" 21.5", now.format("%Y-%m-%dT%H:%M:%S"), sensor));
        bridge.store.confirm("rcs_settings.S", bridge.store.get("rcs_settings.S").unwrap().revision);
        crate::sensor::select(&bridge.store, "S", sensor);
        assert_eq!(bridge.temperature_source(), Some("backplate"));
        bridge.store.confirm("rcs_settings.S", bridge.store.get("rcs_settings.S").unwrap().revision);
        assert_eq!(bridge.temperature_source(), Some("sensor"));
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
        sensor.set(26.76).unwrap();
        assert_eq!(current(), json!(26.8), "another sensor's to the tenth");
        assert_eq!(b.external_temperature(), Some(26.8));
        b.apply("mqtt", "stock_temperature_rounding", "OFF").unwrap();
        assert_eq!(current(), json!(26.76), "without rounding, the reading as given");
        assert_eq!(b.external_temperature(), Some(26.76), "external_temperature too");
        b.apply("mqtt", "stock_temperature_rounding", "ON").unwrap();
        b.store.merge("rcs_settings.S", &fields! {"active_rcs_sensors" => Vec::<Value>::new()}, 0, 0, true);
        assert_eq!(current(), json!(26.5), "the backplate chosen on the screen");
    }

    #[test]
    fn the_current_temperature_is_the_calibrated_backplate_while_it_regulates() {
        let b = test_bridge();
        b.store.merge("device.S", &fields! {"backplate_temperature" => 21.04}, 0, 0, false);
        let dir = tempfile::tempdir().unwrap();
        let sensor = external_sensor(&b, dir.path());
        let sh = obj(json!({"current_temperature": 21.0}));
        let state = || b.state(&Fields::new(), &sh);
        assert_eq!(state()["temperature_calibration"], json!(0));
        assert_eq!(b.fields("temperature_calibration", "-1.2"), Ok(None));
        assert_eq!(state()["temperature_calibration"], json!(-1.2));
        assert_eq!(state()["current_temperature"], json!(21), "until nlclient hears the sensor");
        sensor.due().unwrap();
        assert_eq!(state()["current_temperature"], json!(19.8));
        assert_eq!(b.temperature_source(), Some("backplate"));
        assert!(b.fields("temperature_calibration", "6").is_err());
        assert_eq!(b.fields("temperature_calibration", "0"), Ok(None));
        assert_eq!(state()["current_temperature"], json!(21), "the backplate again");
        assert!(test_bridge().fields("temperature_calibration", "1").is_err(), "no -external-temperature");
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
                &obj(json!({"current_temperature": 19.87})),
            );
            for (k, want) in [("current_temperature", 20.0), ("away_temperature_low", 19.98)] {
                assert_eq!(s[k], num(want), "state {k} in {scale}");
            }
        }
    }

    #[test]
    fn eco_state_stays_within_its_number_entities() {
        for (key, fahrenheit, want) in [
            ("away_temperature_low", 40.0, ECO_LOW.0),
            ("away_temperature_low", 41.0, 5.0),
            ("away_temperature_low", 70.0, ECO_LOW.1),
            ("away_temperature_high", 76.0, 24.44),
            ("away_temperature_high", 90.0, ECO_HIGH.1),
        ] {
            let s = state(
                &obj(json!({"temperature_scale": "F", key: crate::units::to_celsius(fahrenheit)})),
                &obj(json!({})),
            );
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

    #[test]
    fn the_backplate_temperature_is_shown_in_the_units_steps() {
        let shown = |scale: &str, t: f64| {
            state(&obj(json!({"temperature_scale": scale, "backplate_temperature": t})), &obj(json!({})))
                ["backplate_temperature"]
                .clone()
        };
        for (t, want) in [(22.137, 22.0), (22.25, 22.5), (21.73999, 21.5), (21.76, 22.0), (-0.3, -0.5)] {
            assert_eq!(shown("C", t), num(want), "{t} °C");
        }
        // 72.4 °F and 72.6 °F: 72 °F and 73 °F.
        assert_eq!(shown("F", 22.444), num(22.22));
        assert_eq!(shown("F", 22.556), num(22.78));
        assert_eq!(state(&Fields::new(), &Fields::new())["backplate_temperature"], Value::Null);
    }

    #[test]
    fn the_targets_are_shown_in_the_units_steps() {
        let targets = |scale: &str, sh: Value| {
            let s = state(&obj(json!({"temperature_scale": scale})), &obj(sh));
            [s["target"].clone(), s["target_low"].clone(), s["target_high"].clone()]
        };
        // Where a dial turned to 20, 19 and 24 °C stopped.
        let dial =
            json!({"target_temperature": 19.94, "target_temperature_low": 19.24, "target_temperature_high": 23.76});
        assert_eq!(targets("C", dial.clone()), [num(20.0), num(19.0), num(24.0)]);
        // 67.9 °F, 66.6 °F and 74.8 °F: 68 °F, 67 °F and 75 °F.
        assert_eq!(targets("F", dial), [num(20.0), num(19.44), num(23.89)]);
        assert_eq!(targets("C", json!({})), [Value::Null, Value::Null, Value::Null]);
    }

    #[test]
    fn the_state_says_this_firmware_has_schedules() {
        assert_eq!(state(&Fields::new(), &Fields::new())["schedules"], json!(true));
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
}
