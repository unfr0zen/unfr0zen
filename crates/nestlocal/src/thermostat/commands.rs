//! Commands shared by MQTT, Matter and Zigbee, as bucket fields that the
//! store merges and the held subscribe pushes to nlclient.

use serde_json::Value;

use crate::cloud::json::{num, unmarshal_object, Fields};
use crate::cloud::weather::HAWeather;
use crate::fields;
use crate::logf;
use crate::thermostat::bridge::Bridge;
use crate::units::{to_celsius, to_fahrenheit};

/// Marks a change as made by the unit's own owner, as the Nest app's
/// changes were (eco.touched_by and friends).
const TOUCHED_BY_LOCAL: i64 = 4;

/// Setpoints, °C.
const SETPOINT: (f64, f64) = (4.5, 35.0);
/// Eco's heat and cool limits, °C: what the commands take and Home
/// Assistant's number entities offer.
pub const ECO_LOW: (f64, f64) = (4.5, 21.0);
pub const ECO_HIGH: (f64, f64) = (24.0, 32.0);
/// A heat pump's outdoor lockouts, °C: the ranges the unit's own Equipment
/// screen offers (aux heat 0-90 °F, the compressor -25-32 °F), in the
/// commands' half degrees.
pub const AUX_LOCKOUT: (f64, f64) = (-17.5, 32.0);
pub const COMPRESSOR_LOCKOUT: (f64, f64) = (-31.5, 0.0);
/// The temperature lock's range, °C: the setpoints'.
pub const LOCK: (f64, f64) = SETPOINT;
/// The device bucket's temperature lock fields.
pub const LOCK_ON: &str = "temperature_lock";
pub const LOCK_PIN_HASH: &str = "temperature_lock_pin_hash";
pub const LOCK_LOW: &str = "temperature_lock_low_temp";
pub const LOCK_HIGH: &str = "temperature_lock_high_temp";
/// How long emergency heat waits for the unit to take the heat mode it needs.
const EMERGENCY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// Heat Pump Balance's levels, the device bucket's heatpump_savings.
pub const HEAT_PUMP_BALANCE: [&str; 4] = ["off", "max-comfort", "balanced", "max-savings"];

/// What a command does: change a bucket, or nothing more (the outdoor
/// weather, which is no bucket).
pub type Change = Option<(String, Fields)>;

pub(crate) fn on_off(arg: &str) -> Result<bool, String> {
    match arg.to_uppercase().as_str() {
        "ON" | "TRUE" | "1" => Ok(true),
        "OFF" | "FALSE" | "0" => Ok(false),
        _ => Err("expected ON or OFF".into()),
    }
}

/// A finite float, as strconv.ParseFloat read the numbers that matter here.
fn float(arg: &str) -> Option<f64> {
    arg.parse::<f64>().ok().filter(|f| f.is_finite())
}

fn round_temperature_step(c: f64, limits: Option<(f64, f64)>, fahrenheit: bool) -> f64 {
    if fahrenheit {
        let degrees = to_fahrenheit(c).round();
        let degrees = match limits {
            Some((low, high)) => degrees.clamp(to_fahrenheit(low).ceil(), to_fahrenheit(high).floor()),
            None => degrees,
        };
        (to_celsius(degrees) * 100_000.0).round() / 100_000.0
    } else {
        let halves = (c * 2.0).round();
        let halves = match limits {
            Some((low, high)) => halves.clamp((low * 2.0).ceil(), (high * 2.0).floor()),
            None => halves,
        };
        halves / 2.0
    }
}

/// A temperature in °C rounded to the unit's steps: half degrees in °C,
/// whole degrees in °F (given in °C, as nlclient stores them).
pub(crate) fn round_temperature(c: f64, fahrenheit: bool) -> f64 {
    round_temperature_step(c, None, fahrenheit)
}

/// A temperature in °C rounded to the unit's steps inside `(low, high)`.
pub(crate) fn round_temperature_in(c: f64, limits: (f64, f64), fahrenheit: bool) -> f64 {
    round_temperature_step(c, Some(limits), fahrenheit)
}

/// A temperature in °C within (low, high), to the unit's steps.
pub(crate) fn temperature(arg: &str, limits: (f64, f64), fahrenheit: bool) -> Result<f64, String> {
    let (low, high) = limits;
    match float(arg) {
        Some(t) if (low..=high).contains(&t) => Ok(round_temperature_in(t, limits, fahrenheit)),
        _ => Err(format!("expected a temperature, {low}-{high} °C")),
    }
}

/// The temperature lock's PIN as nlclient keeps it: four digits, hashed
/// with the unit's serial (SHA-1, base64).
pub(crate) fn lock_pin_hash(pin: &str, serial: &str) -> Result<String, String> {
    use sha1::{Digest, Sha1};
    if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected a PIN of four digits".into());
    }
    Ok(crate::sensor::base64(&Sha1::digest(format!("{pin}{serial}").as_bytes())))
}

/// JSON text with the PIN's hash masked, for the log: a 4-digit PIN falls
/// to its hash in 10,000 tries.
pub(crate) fn redact_pin_hash(text: &str) -> std::borrow::Cow<'_, str> {
    let key = format!("\"{LOCK_PIN_HASH}\"");
    if !text.contains(&key) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(&key) {
        let (head, tail) = rest.split_at(at + key.len());
        out.push_str(head);
        rest = tail;
        // `: "value"`, spaces allowed round the colon.
        let value = tail.trim_start().strip_prefix(':').map(str::trim_start);
        let Some(inner) = value.and_then(|v| v.strip_prefix('"')) else { continue };
        let Some(end) = inner.find('"') else { continue };
        out.push_str(&tail[..tail.len() - inner.len()]);
        out.push_str("****\"");
        rest = &inner[end + 1..];
    }
    out.push_str(rest);
    out.into()
}

/// An hour of the day: "7", "07" or "07:00".
fn hour(arg: &str) -> Result<i64, String> {
    let h = arg.strip_suffix(":00").unwrap_or(arg);
    match h.parse::<i64>() {
        Ok(h) if (0..24).contains(&h) => Ok(h),
        _ => Err("expected an hour, 00:00-23:00".into()),
    }
}

fn shared(fields: Fields) -> Result<Change, String> {
    Ok(Some(("shared".into(), fields)))
}

fn device(fields: Fields) -> Result<Change, String> {
    Ok(Some(("device".into(), fields)))
}

impl Bridge {
    /// Whether the unit displays temperatures in Fahrenheit.
    pub(crate) fn fahrenheit(&self) -> bool {
        self.store
            .get(&format!("device.{}", self.serial))
            .is_some_and(|o| o.value.get("temperature_scale").and_then(Value::as_str) == Some("F"))
    }

    /// Applies one command, from MQTT, Matter or Zigbee (`from`, for the log).
    pub fn apply(&self, from: &str, name: &str, arg: &str) -> Result<(), String> {
        self.apply_in_mode(from, name, arg, None)
    }

    /// As `apply`, and the buckets the command changed that the unit has yet
    /// to receive, each with the revision it left them at.
    pub fn apply_written(&self, from: &str, name: &str, arg: &str) -> Result<Vec<(String, i64)>, String> {
        let mut written = Vec::new();
        self.run_command(from, name, arg, None, &mut written)?;
        Ok(written)
    }

    pub fn apply_in_mode(
        &self,
        from: &str,
        name: &str,
        arg: &str,
        expected: Option<crate::thermostat::schedule::Kind>,
    ) -> Result<(), String> {
        self.run_command(from, name, arg, expected, &mut Vec::new())
    }

    fn run_command(
        &self,
        from: &str,
        name: &str,
        arg: &str,
        expected: Option<crate::thermostat::schedule::Kind>,
        written: &mut Vec<(String, i64)>,
    ) -> Result<(), String> {
        let _applying = self.applying.lock().unwrap();
        if name == "opentherm_live_supply_limit" {
            return self.opentherm.set_live_supply(arg);
        }
        if name == "paired_sensor" {
            return self.select_paired(arg).inspect_err(|e| logf!("{from}: paired_sensor: {e}"));
        }
        if name == "stock_temperature_rounding" {
            return on_off(arg)
                .and_then(|rounded| self.rounding.set(rounded))
                .inspect_err(|e| logf!("{from}: stock_temperature_rounding {arg:?}: {e}"));
        }
        if name == "theme" {
            let themes = self.themes().ok_or("themes are not installed (-themes)")?;
            return themes.pick(arg).inspect_err(|e| logf!("{from}: theme: {e}"));
        }
        if matches!(name, "schedule_enabled" | "hold" | "hold_duration") {
            return self
                .control_schedule(name, arg, chrono::Utc::now().timestamp())
                .inspect_err(|e| logf!("{from}: {name} {arg:?}: {e}"));
        }
        let raw_learning = name == "raw/device"
            && unmarshal_object(arg.as_bytes()).ok().flatten().is_some_and(|f| f.contains_key("learning_mode"));
        if matches!(name, "raw/schedule" | "clear_schedule" | "learning_mode") || raw_learning {
            let suspended = self
                .store
                .get(&format!("schedule.{}", self.serial))
                .and_then(|o| o.local_schedules)
                .is_some_and(|c| c.control.values().any(|s| s.saved.is_some()));
            if suspended {
                let error = "resume the schedule before changing raw schedule or learning settings";
                logf!("{from}: {name}: {error}");
                return Err(error.into());
            }
        }
        let schedule = if matches!(name, "heating_times" | "schedule") {
            let snapshot = self.configured_schedule().ok_or("no schedule bucket yet")?;
            if expected.is_some() && crate::thermostat::schedule::kind(&snapshot.value) != expected {
                return Err("schedule mode changed during the write".into());
            }
            Some(snapshot)
        } else {
            None
        };
        // The lock's PIN, and its hash, stay out of the log.
        let shown = if name == "temperature_lock_pin" { "****".into() } else { redact_pin_hash(arg) };
        let (bucket, fields) = match self.command_fields(from, name, arg, schedule.as_ref().map(|s| &s.value)) {
            Err(e) => {
                logf!("{from}: {name} {shown:?}: {e}");
                return Err(e);
            }
            Ok(None) => return Ok(()),
            Ok(Some(change)) => change,
        };
        if let Some(snapshot) = schedule {
            return self
                .replace_schedule(&snapshot, fields.get("days"), snapshot.local_schedules.clone())
                .inspect_err(|e| logf!("{from}: {name}: {e}"));
        }
        // The hot water schedule's bucket is named whole (custom_schedule.<name>),
        // not after the serial; every other command is the serial's.
        let key = if name == "hot_water_times" { bucket.clone() } else { format!("{bucket}.{}", self.serial) };
        let mut changes = vec![(key, fields)];
        if name == "clear_schedule" {
            // Learning off too, or the unit would rebuild the schedule.
            changes.push((format!("device.{}", self.serial), fields! {"learning_mode" => false}));
        }
        // Emergency heat is a heat mode of its own: it heats, and any other
        // mode ends it, which the unit leaves to whoever changes the mode.
        // nlclient takes it only once it heats, and a change to heat ends it
        // even in the same update: from another mode, heat goes first and
        // emergency heat follows once nlclient has taken it.
        let (dev_key, shared_key) = (format!("device.{}", self.serial), format!("shared.{}", self.serial));
        let mut emergency_after_heat = false;
        if name == "emer_heat_enable" && changes[0].1.get(name) == Some(&Value::Bool(true)) {
            let heating = self.store.get(&shared_key).and_then(|o| o.value.get("target_temperature_type").cloned());
            if heating.as_ref().and_then(Value::as_str) != Some("heat") {
                changes =
                    vec![(shared_key, fields! {"target_temperature_type" => "heat", "target_change_pending" => true})];
                emergency_after_heat = true;
            }
        }
        if name == "mode"
            && self.store.get(&dev_key).is_some_and(|o| crate::cloud::json::truthy(o.value.get("emer_heat_enable")))
        {
            changes.push((dev_key, fields! {"emer_heat_enable" => false}));
        }
        if let Some((key, _)) = changes.iter().find(|(key, _)| self.store.get(key).is_none()) {
            logf!("{from}: {name}: no {key} bucket yet");
            return Err(format!("no {key} bucket yet"));
        }
        // nlclient takes the screen timeout, brightness and maintenance band
        // from their files when the change makes it commit: the files come
        // first.
        let screen = &changes[0].1;
        if bucket == "device"
            && (screen.contains_key(crate::nlclient::screen::TIMEOUT)
                || screen.contains_key(crate::nlclient::screen::ALWAYS_ON))
        {
            crate::nlclient::screen::publish_with(&self.store, &self.serial, screen);
        }
        if bucket == "device" && crate::nlclient::brightness::changes(screen) {
            crate::nlclient::brightness::publish_with(&self.store, &self.serial, screen);
        }
        if bucket == "device" && crate::nlclient::band::changes(screen) {
            crate::nlclient::band::publish_with(&self.store, &self.serial, screen);
        }
        if bucket == "device" && screen.contains_key(crate::nlclient::calibration::FIELD) {
            crate::nlclient::calibration::publish(crate::nlclient::calibration::stored(screen));
        }
        if changes.iter().any(|(key, fields)| self.display_change(key, fields)) {
            // Publish before notifying held subscribes: nlclient consumes the
            // request when its bucket parser has applied the new settings.
            if let Err(e) = crate::nlclient::settings_ui::request_wake() {
                logf!("display wake: {e}");
            }
        }
        for (key, fields) in &changes {
            let mut logged = fields.clone();
            if logged.contains_key(LOCK_PIN_HASH) {
                logged.insert(LOCK_PIN_HASH.into(), "****".into());
            }
            logf!("{from}: {name} {shown:?} -> {key} {}", Value::Object(logged));
            let (merged, _) = self.store.merge(key, fields, 0, 0, false);
            if let Some(u) = merged.unconfirmed {
                written.push((key.clone(), u.revision));
            }
        }
        if emergency_after_heat {
            self.emergency_once_heating(from);
        }
        Ok(())
    }

    /// The device bucket, if the unit reports each of `flags` (has_heat_pump,
    /// has_aux_heat, has_emer_heat): a setting for equipment it lacks is
    /// refused.
    fn equipped(&self, flags: &[&str]) -> Result<Fields, String> {
        let dev = self.store.get(&format!("device.{}", self.serial)).map(|o| o.value).unwrap_or_default();
        match flags.iter().find(|flag| !crate::cloud::json::truthy(dev.get(**flag))) {
            Some(&"has_heat_pump") => Err("no heat pump".into()),
            Some(&"has_aux_heat") => Err("no aux heat".into()),
            Some(&"has_emer_heat") => Err("no emergency heat".into()),
            Some(flag) => Err(format!("no {flag}")),
            None => Ok(dev),
        }
    }

    /// Turns emergency heat on once nlclient has taken the heat mode just
    /// sent (it clears target_change_pending), unless another mode came
    /// first; gives up after EMERGENCY_WAIT.
    fn emergency_once_heating(&self, from: &str) {
        let Some(bridge) = self.me.upgrade() else {
            return;
        };
        let from = from.to_string();
        std::thread::spawn(move || {
            let shared_key = format!("shared.{}", bridge.serial);
            let deadline = std::time::Instant::now() + EMERGENCY_WAIT;
            while std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(250));
                let shared = bridge.store.get(&shared_key).map(|o| o.value).unwrap_or_default();
                if shared.get("target_temperature_type").and_then(Value::as_str) != Some("heat") {
                    return;
                }
                if !crate::cloud::json::truthy(shared.get("target_change_pending")) {
                    let _ = bridge.apply(&from, "emer_heat_enable", "ON");
                    return;
                }
            }
            logf!("{from}: emer_heat_enable: the unit didn't take heat in {}s", EMERGENCY_WAIT.as_secs());
        });
    }

    /// Installs the days and the Matter handles naming them as one store change.
    pub fn replace_schedule(
        &self,
        expected: &crate::cloud::store::Object,
        days: Option<&Value>,
        catalog: Option<crate::thermostat::schedule::Catalog>,
    ) -> Result<(), String> {
        self.replace_schedule_inner(expected, days, catalog, false)
    }

    /// Selecting a Matter schedule installs and resumes it in one durable write.
    pub fn replace_schedule_active(
        &self,
        expected: &crate::cloud::store::Object,
        days: Option<&Value>,
        catalog: Option<crate::thermostat::schedule::Catalog>,
    ) -> Result<(), String> {
        self.replace_schedule_inner(expected, days, catalog, true)
    }

    fn replace_schedule_inner(
        &self,
        expected: &crate::cloud::store::Object,
        days: Option<&Value>,
        mut catalog: Option<crate::thermostat::schedule::Catalog>,
        resume: bool,
    ) -> Result<(), String> {
        let shared_key = format!("shared.{}", self.serial);
        self.store.transaction(|objects| {
            let shared = objects.get(&shared_key).map(|o| o.value.clone()).unwrap_or_default();
            let o = objects.get_mut(&expected.key).ok_or("no schedule bucket yet")?;
            if o.revision != expected.revision || o.local_schedules != expected.local_schedules {
                return Err("schedule changed during the write".into());
            }
            Self::schedule_mode(&o.value, &shared)?;
            let native = o.value.clone();
            let name = crate::thermostat::schedule_control::mode(&o.value).ok_or("unknown schedule mode")?;
            if let Some(previous) = &o.local_schedules {
                if !previous.control.is_empty() || previous.learning.is_some() {
                    let c = catalog.get_or_insert_with(Default::default);
                    c.control = previous.control.clone();
                    c.learning = previous.learning.clone();
                    for (mode, handle) in &previous.active {
                        if mode == name {
                            continue;
                        }
                        let Some(week) = c.named.get(handle) else { continue };
                        let Some(control) = c.control.get_mut(mode) else { continue };
                        if previous.named.get(handle).map(|w| &w.bucket) == Some(&week.bucket) {
                            continue;
                        }
                        if control.saved.is_some() {
                            if control.until.is_some()
                                && !crate::thermostat::schedule_control::has_targets(&week.bucket)
                            {
                                return Err(
                                    "resume the schedule before removing its last target during a timed hold".into()
                                );
                            }
                            control.saved = Some(week.bucket.clone());
                        }
                        if control.restored.is_some() {
                            control.restored = Some(week.bucket.clone());
                        }
                    }
                }
            }
            o.local_schedules = catalog;
            if let Some(days) = days {
                let days = crate::cloud::json::canonical(days.clone());
                let timed =
                    o.local_schedules.as_ref().and_then(|c| c.control.get(name)).is_some_and(|c| c.until.is_some());
                let saved =
                    o.local_schedules.as_mut().and_then(|c| c.control.get_mut(name)).and_then(|c| c.saved.as_mut());
                if let Some(saved) = saved {
                    saved.insert("days".into(), days);
                    if timed && !resume && !crate::thermostat::schedule_control::has_targets(saved) {
                        return Err("resume the schedule before removing its last target during a timed hold".into());
                    }
                } else {
                    o.value.insert("days".into(), days);
                    if let Some(control) = o.local_schedules.as_mut().and_then(|c| c.control.get_mut(name)) {
                        control.restored = None;
                    }
                }
            }
            if resume {
                crate::thermostat::schedule_control::resume(
                    objects,
                    &self.serial,
                    chrono::Utc::now().timestamp(),
                    crate::thermostat::setpoint_change::Source::External,
                )?;
            }
            if objects[&expected.key].value != native || objects.get(&shared_key).is_some_and(|o| o.value != shared) {
                let _ = crate::nlclient::settings_ui::request_wake();
            }
            Ok(())
        })?;
        self.rearm_hold();
        Ok(())
    }

    pub(crate) fn schedule_mode(bucket: &Fields, shared: &Fields) -> Result<&'static str, String> {
        let kind = crate::thermostat::schedule::kind(bucket).ok_or("unknown schedule mode")?;
        let (mode, needs_heat, needs_cool) = match kind {
            crate::thermostat::schedule::Kind::Heat => ("heat", true, false),
            crate::thermostat::schedule::Kind::Cool => ("cool", false, true),
            crate::thermostat::schedule::Kind::Range => ("range", true, true),
        };
        if let Some(running @ ("heat" | "cool" | "range")) =
            shared.get("target_temperature_type").and_then(Value::as_str)
        {
            if mode != running {
                return Err(format!("waiting for the {running} schedule"));
            }
        }
        let heat = crate::cloud::json::truthy(shared.get("can_heat"));
        let cool = crate::cloud::json::truthy(shared.get("can_cool"));
        if (heat || cool) && ((needs_heat && !heat) || (needs_cool && !cool)) {
            return Err(format!("the equipment cannot run the {mode} schedule"));
        }
        Ok(mode)
    }

    fn display_change(&self, key: &str, fields: &Fields) -> bool {
        if !["device.", "shared.", "schedule."].iter().any(|prefix| key.starts_with(prefix)) {
            return false;
        }
        let Some(current) = self.store.get(key) else {
            return false;
        };
        fields.iter().any(|(name, value)| {
            if name == "eco" {
                current.value.get(name).and_then(|v| v.get("mode")) != value.get("mode")
            } else {
                name != "target_change_pending"
                    && current.value.get(name) != Some(&crate::cloud::json::canonical(value.clone()))
            }
        })
    }

    #[cfg(test)]
    pub fn fields(&self, name: &str, arg: &str) -> Result<Change, String> {
        let bucket = self.store.get(&format!("schedule.{}", self.serial));
        self.command_fields("mqtt", name, arg, bucket.as_ref().map(|s| &s.value))
    }

    fn command_fields(&self, from: &str, name: &str, arg: &str, schedule: Option<&Fields>) -> Result<Change, String> {
        let now = chrono::Utc::now().timestamp();
        if let Some(bucket) = name.strip_prefix("raw/") {
            return match unmarshal_object(arg.as_bytes()) {
                Ok(Some(f)) => Ok(Some((bucket.into(), f))),
                Ok(None) => Ok(None),
                Err(_) => Err("expected a JSON object".into()),
            };
        }

        match name {
            "mode" => {
                let t = match arg {
                    "off" => "off",
                    "heat" => "heat",
                    "cool" => "cool",
                    "heat_cool" => "range",
                    _ => return Err("unknown mode".into()),
                };
                shared(fields! {"target_temperature_type" => t, "target_change_pending" => true})
            }

            "target" | "target_low" | "target_high" => {
                let t = temperature(arg, SETPOINT, self.fahrenheit())?;
                let field = match name {
                    "target" => "target_temperature",
                    "target_low" => "target_temperature_low",
                    _ => "target_temperature_high",
                };
                shared(fields! {field => num(t), "target_change_pending" => true})
            }

            "fan_mode" => match arg {
                "on" => {
                    let duration = self
                        .store
                        .get(&format!("device.{}", self.serial))
                        .and_then(|d| d.value.get("fan_timer_duration").and_then(Value::as_f64))
                        .filter(|d| *d > 0.0)
                        .unwrap_or(900.0);
                    device(fields! {"fan_timer_timeout" => num(now as f64 + duration)})
                }
                "auto" => device(fields! {"fan_timer_timeout" => num(0.0)}),
                _ => Err("expected on or auto".into()),
            },

            "fan_timer_duration" => match arg.parse::<i64>() {
                Ok(m) if (15..=1440).contains(&m) => device(fields! {"fan_timer_duration" => num((m * 60) as f64)}),
                _ => Err("expected minutes, 15-1440".into()),
            },

            // The fan's daily schedule: it runs fan_duty_cycle seconds of
            // each hour from its start to its end (the same: all day).
            "fan_schedule" => device(fields! {"fan_mode" => if on_off(arg)? { "duty-cycle" } else { "auto" }}),

            "fan_schedule_minutes" => match arg.parse::<i64>() {
                Ok(m) if crate::thermostat::bridge::FAN_SCHEDULE_MINUTES.contains(&m) => {
                    device(fields! {"fan_duty_cycle" => num((m * 60) as f64)})
                }
                _ => Err("expected 15, 30, 45 or 60".into()),
            },

            "fan_schedule_start" | "fan_schedule_end" => {
                let field = if name == "fan_schedule_start" { "fan_duty_start_time" } else { "fan_duty_end_time" };
                device(fields! {field => num((hour(arg)? * 3600) as f64)})
            }

            "radiant_control_enabled" | "true_radiant_max_duration" => {
                let dev = self.store.get(&format!("device.{}", self.serial)).ok_or("missing device")?;
                if !self.opentherm.snapshot().true_radiant(&dev.value) {
                    return Err("the heating has no True Radiant".into());
                }
                if name == "radiant_control_enabled" {
                    return device(fields! {"radiant_control_enabled" => on_off(arg)?});
                }
                if crate::thermostat::bridge::radiant_hours(&dev.value).is_none() {
                    return Err("the unit doesn't report True Radiant's early start limit".into());
                }
                match float(arg).filter(|h| h.fract() == 0.0 && (0.0..=5.0).contains(h)) {
                    Some(hours) => device(fields! {"max_nighttime_preconditioning_seconds" => hours as u64 * 3600}),
                    None => Err("expected 0 to 5 whole hours".into()),
                }
            }

            "hot_water_temperature" | "opentherm_hot_water_target" => {
                let dev = self.store.get(&format!("device.{}", self.serial)).ok_or("missing device")?;
                let (low, high) = self
                    .opentherm
                    .snapshot()
                    .hot_water_limits(&dev.value)
                    .ok_or("boiler hot water setpoint unavailable")?;
                let target = float(arg)
                    .filter(|v| v.fract() == 0.0 && (f64::from(low)..=f64::from(high)).contains(v))
                    .map(|v| v as i32)
                    .ok_or_else(|| format!("expected whole degrees {low}-{high} °C"))?;
                device(fields! {"hot_water_temperature" => target})
            }

            // Whole minutes: zero cancels. On/Off endpoints keep their default boost.
            "hot_water_boost" => {
                let longest = crate::thermostat::bridge::HOT_WATER_BOOST_MAX_MINUTES;
                let minutes = match arg.to_uppercase().as_str() {
                    "ON" => crate::thermostat::bridge::HOT_WATER_BOOST_MINUTES[0],
                    "OFF" => 0,
                    other => match other.parse() {
                        Ok(m) if (0..=longest).contains(&m) => m,
                        _ => return Err(format!("expected whole minutes 0-{longest}, or off")),
                    },
                };
                let end = if minutes == 0 { 0 } else { now + minutes * 60 };
                device(fields! {"hot_water_boost_time_to_end" => num(end as f64)})
            }

            "hot_water_schedule" => device(fields! {"hot_water_mode" => if on_off(arg)? { "schedule" } else { "off" }}),

            "preset" => {
                let mode = match arg {
                    "eco" => "manual-eco",
                    "none" | "" => "schedule",
                    _ => return Err("expected eco or none".into()),
                };
                let eco = fields! {
                    "mode" => mode,
                    "mode_update_timestamp" => num(now as f64),
                    "touched_by" => num(TOUCHED_BY_LOCAL as f64),
                };
                device(fields! {"eco" => Value::Object(eco)})
            }

            "learning_mode"
            | "auto_away_enable"
            | "sunlight_correction_enabled"
            | "preconditioning_enabled"
            | "away_temperature_low_enabled"
            | "away_temperature_high_enabled"
            | "target_humidity_enabled"
            | "filter_reminder_enabled" => device(fields! {name => on_off(arg)?}),

            // The lock takes a PIN set first: on the unit, or here.
            "temperature_lock" => {
                let on = on_off(arg)?;
                let dev = self.equipped(&[])?;
                if on && dev.get(LOCK_PIN_HASH).and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err("set a PIN first (temperature_lock_pin)".into());
                }
                device(fields! {LOCK_ON => on})
            }
            "temperature_lock_pin" => device(fields! {LOCK_PIN_HASH => lock_pin_hash(arg, &self.serial)?}),
            // The lock's range; low and high the same lock one temperature.
            "temperature_lock_low" | "temperature_lock_high" => {
                let t = temperature(arg, LOCK, self.fahrenheit())?;
                let dev = self.equipped(&[])?;
                let (field, other, low) = if name == "temperature_lock_low" {
                    (LOCK_LOW, LOCK_HIGH, true)
                } else {
                    (LOCK_HIGH, LOCK_LOW, false)
                };
                if let Some(other) = dev.get(other).and_then(Value::as_f64) {
                    if low && t > other {
                        return Err(format!("expected at most the high, {other} °C"));
                    }
                    if !low && t < other {
                        return Err(format!("expected at least the low, {other} °C"));
                    }
                }
                device(fields! {field => num(t)})
            }
            "away_temperature_low" => device(fields! {name => num(temperature(arg, ECO_LOW, self.fahrenheit())?)}),
            "away_temperature_high" => device(fields! {name => num(temperature(arg, ECO_HIGH, self.fahrenheit())?)}),

            // While Heat Pump Balance is on the unit sets the aux heat
            // lockout itself and puts back any other: a lockout of one's
            // own turns it off, in the same change.
            "heat_pump_aux_threshold" | "heat_pump_aux_threshold_enabled" => {
                let dev = self.equipped(&["has_heat_pump", "has_aux_heat"])?;
                let mut f = if name == "heat_pump_aux_threshold" {
                    fields! {name => num(temperature(arg, AUX_LOCKOUT, self.fahrenheit())?)}
                } else {
                    fields! {name => on_off(arg)?}
                };
                if dev.get("heatpump_savings").and_then(Value::as_str).is_some_and(|s| s != "off") {
                    f.insert("heatpump_savings".into(), "off".into());
                }
                device(f)
            }
            "heat_pump_comp_threshold" => {
                self.equipped(&["has_heat_pump"])?;
                device(fields! {name => num(temperature(arg, COMPRESSOR_LOCKOUT, self.fahrenheit())?)})
            }
            "heat_pump_comp_threshold_enabled" => {
                self.equipped(&["has_heat_pump"])?;
                device(fields! {name => on_off(arg)?})
            }
            "heatpump_savings" => {
                self.equipped(&["has_heat_pump", "has_aux_heat"])?;
                match HEAT_PUMP_BALANCE.iter().find(|level| **level == arg) {
                    Some(level) => device(fields! {name => *level}),
                    None => Err(format!("expected one of {}", HEAT_PUMP_BALANCE.join(", "))),
                }
            }
            // apply also makes it heat, which emergency heat needs.
            "emer_heat_enable" => {
                self.equipped(&["has_emer_heat"])?;
                device(fields! {name => on_off(arg)?})
            }

            "target_humidity" => match float(arg) {
                Some(h) if (10.0..=60.0).contains(&h) => device(fields! {"target_humidity" => num(h)}),
                _ => Err("expected 10-60 %".into()),
            },

            "screen_timeout" => {
                device(fields! {crate::nlclient::screen::TIMEOUT => crate::nlclient::screen::parse_seconds(arg)?})
            }
            "screen_always_on" => device(fields! {crate::nlclient::screen::ALWAYS_ON => on_off(arg)?}),
            "screen_brightness" => {
                device(crate::nlclient::brightness::percent_change(crate::nlclient::brightness::parse_percent(arg)?))
            }
            "screen_brightness_auto" => {
                let dev = self.store.get(&format!("device.{}", self.serial)).map(|o| o.value).unwrap_or_default();
                device(crate::nlclient::brightness::auto_change(on_off(arg)?, &dev, self.brightness.shown()))
            }

            // The maintenance band of either side: a band of the owner's, or
            // the unit's own (nlclient/band.rs).
            "heat_band" | "cool_band" | "heat_band_auto" | "cool_band_auto" => {
                use crate::nlclient::band;
                if !self.band.offered() {
                    return Err("this unit's nlclient takes no maintenance band (-maintenance-band)".into());
                }
                let (side, auto) = band::Side::of_command(name).ok_or("unknown band")?;
                if !auto {
                    return device(band::band_change(side, band::parse_band(arg)?));
                }
                let dev = self.store.get(&format!("device.{}", self.serial)).map(|o| o.value).unwrap_or_default();
                device(band::auto_change(side, on_off(arg)?, &dev, self.band.shown()))
            }

            // The offset on the backplate's readings (nlclient/calibration.rs).
            "backplate_temperature_offset" => {
                use crate::nlclient::calibration::{celsius, parse, FIELD};
                if !self.calibration.offered() {
                    return Err("this unit's nlclient takes no offset".into());
                }
                device(fields! {FIELD => celsius(parse(arg)?)})
            }

            "temperature_scale" => match arg {
                "C" | "F" => device(fields! {"temperature_scale" => arg}),
                _ => Err("expected C or F".into()),
            },

            "outdoor_temperature" => {
                // Not a bucket: /weather answers with it.
                match float(arg) {
                    Some(v) if (-60.0..=60.0).contains(&v) => {
                        self.outdoor.set(Some(v), None);
                        logf!("mqtt: {name} {v}");
                        Ok(None)
                    }
                    _ => Err("expected a temperature, -60-60 °C".into()),
                }
            }

            // Not a bucket: the stand-in sensor's reading (sensor/).
            "external_temperature" => {
                let Some(sensor) = self.sensor.get() else {
                    return Err("this unit runs without -external-temperature".into());
                };
                let v = float(arg).ok_or("expected a temperature")?;
                let first = !sensor.has_reading();
                sensor.set(v)?;
                if first {
                    sensor.select_when_ready(&self.store, &self.serial);
                }
                // A remote shows the other thermostat's temperature, whatever sensor was chosen before.
                let id = sensor.bucket.trim_start_matches("kryptonite.");
                if self.remote.get().is_some() && self.paired_menu().selected.as_deref() != Some(id) {
                    if let Err(e) = self.select_paired(id) {
                        logf!("external temperature: {e}");
                    }
                }
                logf!("external temperature: reading {v} °C");
                Ok(None)
            }

            // Not a bucket: a motion report on the backplate UART (motion.rs).
            // OFF does nothing, for On/Off endpoints.
            "motion" => {
                if arg.eq_ignore_ascii_case("OFF") {
                    return Ok(None);
                }
                let Some(motion) = self.motion.get() else {
                    return Err("not on this unit".into());
                };
                motion.report()?;
                Ok(None)
            }

            "outdoor_humidity" => match float(arg) {
                Some(v) if (0.0..=100.0).contains(&v) => {
                    self.outdoor.set(None, Some(v));
                    logf!("mqtt: {name} {v}");
                    Ok(None)
                }
                _ => Err("expected 0-100 %".into()),
            },

            "weather" => match serde_json::from_str::<HAWeather>(arg) {
                Ok(w) => {
                    self.outdoor.set_weather(&w);
                    logf!(
                        "mqtt: weather {:?}, {} hourly, {} daily",
                        w.condition,
                        w.hourly.as_ref().map_or(0, Vec::len),
                        w.daily.as_ref().map_or(0, Vec::len)
                    );
                    Ok(None)
                }
                Err(e) => Err(format!("expected Home Assistant's weather as JSON: {e}")),
            },

            // Not a bucket: the unit's clock (system/clock.rs).
            "time" => self.time_answer(arg).map(|()| None),
            // Not a bucket either: nlclient takes it from the weather answer,
            // at once (clock::apply_zones).
            "time_zone" => {
                if self.outdoor.set_zone(arg)? {
                    logf!("time zone {arg}");
                }
                Ok(None)
            }

            // What the thermostat this one stands in for has and does (remote.rs).
            "remote_status" => {
                let remote = self.remote.get().ok_or("this unit is no remote thermostat (-remote)")?;
                let status = crate::thermostat::remote::parse(arg)?;
                let dev = self.store.get(&format!("device.{}", self.serial)).map(|o| o.value).unwrap_or_default();
                Ok(remote.set(status, &dev).map(|change| ("device".into(), change)))
            }

            // The filter was changed now: nlclient zeroes its runtime and
            // clears the reminder. OFF does nothing, for On/Off endpoints.
            "filter_reset" => {
                if arg.eq_ignore_ascii_case("OFF") {
                    return Ok(None);
                }
                device(fields! {"filter_changed_date" => num(now as f64)})
            }

            "heating_times" | "schedule" => {
                // The days the command names replace theirs (schedule.rs).
                let empty = Fields::new();
                let bucket = schedule.unwrap_or(&empty);
                let shared = self.store.get(&format!("shared.{}", self.serial)).map(|o| o.value).unwrap_or_default();
                let mode = Self::schedule_mode(bucket, &shared)?;
                let fahrenheit = self.fahrenheit();
                let limits = if matches!(from, "zigbee" | "matter") { (9., 32.) } else { (4.5, 35.) };
                let translated;
                let arg = if name == "schedule" {
                    translated = crate::thermostat::schedule::schedule_days(arg, mode, bucket)?;
                    &translated
                } else {
                    arg
                };
                Ok(Some(("schedule".into(), crate::thermostat::schedule::write(bucket, arg, now, fahrenheit, limits)?)))
            }

            "hot_water_times" => {
                // The days the command names replace theirs (hotwater.rs).
                let dev = self.store.get(&format!("device.{}", self.serial)).map(|o| o.value).unwrap_or_default();
                if !crate::cloud::json::truthy(dev.get("has_hot_water_control")) {
                    return Err("no hot water control".into());
                }
                let hw = self.hot_water_schedule().ok_or("no hot water schedule yet")?;
                Ok(Some((hw.key, crate::thermostat::hotwater::write(&hw.value, arg, now)?)))
            }

            "clear_schedule" => {
                // Every day empty: the unit keeps whatever setpoint it has
                // until told otherwise, so Home Assistant does the scheduling.
                // apply turns learning off too.
                let mut days = Fields::new();
                for d in 0..7 {
                    days.insert(d.to_string(), Value::Object(Fields::new()));
                }
                Ok(Some(("schedule".into(), fields! {"days" => Value::Object(days)})))
            }

            // Not a bucket change: nlclient lights the display, as for a
            // press, when it commits the device bucket sent again.
            "wake_screen" => {
                let key = format!("device.{}", self.serial);
                if self.store.get(&key).is_none() {
                    return Err(format!("no {key} bucket yet"));
                }
                // The request first: nlclient takes it as it commits.
                if let Err(e) = crate::nlclient::settings_ui::request_wake() {
                    logf!("display wake: {e}");
                }
                self.store.resend(&key);
                Ok(None)
            }

            _ => Err("unknown command".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{lock_pin_hash, LOCK_HIGH, LOCK_LOW, LOCK_ON, LOCK_PIN_HASH};
    use crate::cloud::json::{canonical, num};
    use crate::fields;
    use crate::thermostat::bridge::tests::test_bridge;
    use serde_json::{json, Value};

    #[test]
    fn an_external_temperature_needs_the_sensor_and_a_sane_number() {
        let b = test_bridge();
        assert!(b.fields("external_temperature", "21.5").is_err(), "no -external-temperature");
        let dir = std::env::temp_dir().join(format!("nestlocal-commands-sensor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sensor = crate::sensor::Sensor::open(
            &dir.join("sensor.json"),
            "S",
            &dir.join("none"),
            std::time::Duration::from_secs(1800),
        )
        .unwrap();
        b.attach_sensor(sensor.clone());
        assert!(!crate::sensor::selected(&b.store, "S", &sensor.bucket));
        assert_eq!(b.fields("external_temperature", "21.5"), Ok(None));
        assert_eq!(sensor.reading(), Some(21.5));
        assert!(crate::sensor::selected(&b.store, &b.serial, &sensor.bucket), "the first reading selects it");
        for bad in ["unavailable", "", "NaN", "95"] {
            assert!(b.fields("external_temperature", bad).is_err(), "{bad}");
        }
        assert_eq!(sensor.reading(), Some(21.5));
    }

    #[test]
    fn a_remote_thermostat_takes_the_external_temperature_over_any_sensor_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let paired = "kryptonite.18B4300000000001";
        for (remote, backplate) in [(false, false), (false, true), (true, false), (true, true)] {
            let b = test_bridge();
            let sensor = crate::thermostat::bridge::tests::external_sensor(&b, dir.path());
            if remote {
                let _ = b.remote.set(Default::default());
            }
            let chosen = fields! {
                "associated_rcs_sensors" => json!([paired, sensor.bucket]), "active_rcs_sensors" => json!([paired]),
                "rcs_control_setting" => "OVERRIDE",
            };
            b.store.merge("rcs_settings.S", &chosen, 0, 0, false);
            if backplate {
                b.select_paired("backplate").unwrap();
            }
            assert_eq!(b.fields("external_temperature", "21.5"), Ok(None));
            assert_eq!(crate::sensor::selected(&b.store, "S", &sensor.bucket), remote, "backplate: {backplate}");
        }
    }

    #[test]
    fn motion_is_reported_where_the_unit_has_a_backplate_uart_and_off_does_nothing() {
        use std::sync::atomic::Ordering;
        let b = test_bridge();
        assert_eq!(b.fields("motion", "OFF"), Ok(None));
        assert!(b.fields("motion", "PRESS").is_err(), "no backplate UART");
        let (motion, sent) = crate::thermostat::motion::counting();
        let _ = b.motion.set(motion);
        assert_eq!(b.fields("motion", "off"), Ok(None));
        assert_eq!(sent.load(Ordering::Relaxed), 0);
        assert_eq!(b.fields("motion", "PRESS"), Ok(None));
        assert_eq!(b.fields("motion", ""), Ok(None), "within the spacing: taken, and dropped");
        assert_eq!(sent.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_filter_reset_dates_the_change_now_and_off_does_nothing() {
        let b = test_bridge();
        assert_eq!(b.fields("filter_reset", "off"), Ok(None));
        let (bucket, fields) = b.fields("filter_reset", "PRESS").unwrap().unwrap();
        let changed = fields["filter_changed_date"].as_f64().unwrap() as i64;
        assert_eq!(bucket, "device");
        assert!((chrono::Utc::now().timestamp() - changed).abs() <= 2);
    }

    #[test]
    fn wake_screen_sends_the_device_bucket_again_unchanged() {
        let b = test_bridge();
        assert!(b.apply("mqtt", "wake_screen", "PRESS").is_err(), "no device bucket yet");
        b.store.merge("device.S", &fields! {"temperature_scale" => "C"}, 0, 0, true);
        let before = b.store.get("device.S").unwrap();
        let (mut rx, _sub) = b.store.subscribe();
        assert_eq!(b.apply("mqtt", "wake_screen", "PRESS"), Ok(()));
        let sent = rx.try_recv().expect("the device bucket, sent again");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].value, before.value);
        assert!(sent[0].revision > before.revision);
    }

    #[test]
    fn display_wake_requires_a_changed_setting() {
        let b = test_bridge();
        b.store.merge(
            "shared.S",
            &fields! {"target_temperature" => 21.0,
            "target_temperature_type" => "heat", "target_change_pending" => false},
            0,
            0,
            true,
        );
        b.store.merge(
            "device.S",
            &fields! {"fan_timer_timeout" => 0.0,
            "eco" => json!({"mode":"schedule","mode_update_timestamp":0,"touched_by":4})},
            0,
            0,
            true,
        );
        for (name, arg, expected) in [
            ("target", "22", true),
            ("target", "21", false),
            ("mode", "cool", true),
            ("mode", "heat", false),
            ("fan_mode", "on", true),
            ("fan_mode", "auto", false),
            ("preset", "eco", true),
            ("preset", "none", false),
        ] {
            let (bucket, fields) = b.fields(name, arg).unwrap().unwrap();
            assert_eq!(b.display_change(&format!("{bucket}.S"), &fields), expected, "{name} {arg}");
        }
        assert!(!b.display_change("shared.missing", &fields! {"target_temperature" => 22.0}));
        b.store.merge("structure.S", &fields! {"away" => false}, 0, 0, true);
        assert!(!b.display_change("structure.S", &fields! {"away" => true}));
        assert!(b.fields("target", "99").is_err());
        assert!(b.fields("outdoor_temperature", "10").unwrap().is_none());
    }

    #[test]
    fn remote_protocols_share_the_display_change_path() {
        for source in ["mqtt", "matter", "zigbee"] {
            for (name, arg) in [("target", "22"), ("mode", "cool"), ("preset", "eco"), ("fan_mode", "on")] {
                let b = test_bridge();
                b.store.merge(
                    "device.S",
                    &fields! {"fan_timer_timeout" => 0.0,
                    "eco" => json!({"mode":"schedule"})},
                    0,
                    0,
                    true,
                );
                b.store.merge(
                    "shared.S",
                    &fields! {"target_temperature" => 21.0,
                    "target_temperature_type" => "heat"},
                    0,
                    0,
                    true,
                );
                let (bucket, fields) = b.fields(name, arg).unwrap().unwrap();
                let key = format!("{bucket}.S");
                assert!(b.display_change(&key, &fields), "{source} {name}");
                if source == "mqtt" {
                    b.command(&format!("{}/set/{name}", b.mqtt.base), arg.as_bytes());
                } else {
                    b.apply(source, name, arg).unwrap();
                }
                assert!(!b.display_change(&key, &fields), "{source} {name} was not applied");
            }
        }
    }

    #[test]
    fn commands() {
        let b = test_bridge();
        b.store.merge("device.S", &fields! {"fan_timer_duration" => 1800.0}, 0, 0, true);
        for (name, arg, bucket, want) in [
            ("mode", "heat_cool", "shared", json!({"target_temperature_type": "range", "target_change_pending": true})),
            ("target", "20.3", "shared", json!({"target_temperature": 20.5, "target_change_pending": true})),
            ("fan_mode", "auto", "device", json!({"fan_timer_timeout": 0.0})),
            ("learning_mode", "OFF", "device", json!({"learning_mode": false})),
            ("raw/device", r#"{"x":1}"#, "device", json!({"x": 1.0})),
        ] {
            let (got_bucket, got) = b.fields(name, arg).unwrap().unwrap();
            assert_eq!((got_bucket.as_str(), Value::Object(got)), (bucket, canonical(want)), "{name} {arg}");
        }
        let (_, f) = b.fields("fan_mode", "on").unwrap().unwrap();
        let ahead = f["fan_timer_timeout"].as_f64().unwrap() - chrono::Utc::now().timestamp() as f64;
        assert!((1795.0..=1801.0).contains(&ahead), "fan on: timeout {ahead} s from now, want the unit's 1800");
        for (name, arg) in [
            ("mode", "auto"),
            ("target", "99"),
            ("preset", "away"),
            ("nope", ""),
            ("outdoor_temperature", "unavailable"),
            ("outdoor_humidity", "101"),
            ("time_zone", "No/Such_Zone"),
            ("time_zone", "../UTC"),
        ] {
            assert!(b.fields(name, arg).is_err(), "{name} {arg} accepted");
        }
    }

    #[test]
    fn fahrenheit_setpoints_round_to_whole_degrees_fahrenheit() {
        let b = test_bridge();
        b.store.merge("device.S", &fields! {"temperature_scale" => "F"}, 0, 0, true);
        // 71.0 °F (21.667 °C) and 71.2 °F (21.778 °C) both round to 71 °F,
        // and 70.2 °F (21.222 °C) rounds to 70 °F.
        for (name, arg, bucket, field, want) in [
            ("target", "21.6667", "shared", "target_temperature", 21.66667),
            ("target", "21.7778", "shared", "target_temperature", 21.66667),
            ("target_low", "21.2222", "shared", "target_temperature_low", 21.11111),
            ("target_high", "22.7778", "shared", "target_temperature_high", 22.77778),
            ("away_temperature_low", "18.89", "device", "away_temperature_low", 18.88889),
            ("away_temperature_high", "24.44", "device", "away_temperature_high", 24.44444),
        ] {
            let (got_bucket, got) = b.fields(name, arg).unwrap().unwrap();
            assert_eq!(got_bucket, bucket, "{name} {arg}");
            assert_eq!(got[field], num(want), "{name} {arg}");
        }
        // Limit values clamp to whole °F inside their bounds instead of rounding past them.
        b.store.merge("device.S", &fields! {"has_heat_pump" => true, "has_aux_heat" => true}, 0, 0, true);
        for (name, arg, bucket, field, want) in [
            ("target", "4.5", "shared", "target_temperature", 5.0),
            ("target", "35.0", "shared", "target_temperature", 35.0),
            ("temperature_lock_low", "4.5", "device", LOCK_LOW, 5.0),
            ("away_temperature_low", "4.5", "device", "away_temperature_low", 5.0),
            ("away_temperature_low", "21.0", "device", "away_temperature_low", 20.55556),
            ("away_temperature_high", "24.0", "device", "away_temperature_high", 24.44444),
            ("away_temperature_high", "32.0", "device", "away_temperature_high", 31.66667),
            ("heat_pump_aux_threshold", "-17.5", "device", "heat_pump_aux_threshold", -17.22222),
            ("heat_pump_aux_threshold", "32.0", "device", "heat_pump_aux_threshold", 31.66667),
            ("heat_pump_comp_threshold", "-31.5", "device", "heat_pump_comp_threshold", -31.11111),
            ("heat_pump_comp_threshold", "0", "device", "heat_pump_comp_threshold", 0.0),
        ] {
            let (got_bucket, got) = b.fields(name, arg).unwrap().unwrap();
            assert_eq!(got_bucket, bucket, "{name} {arg}");
            assert_eq!(got[field], num(want), "{name} {arg}");
        }
        // Switching back to Celsius restores 0.5 °C rounding.
        b.store.merge("device.S", &fields! {"temperature_scale" => "C"}, 1, 0, true);
        let (_, got) = b.fields("target", "21.7778").unwrap().unwrap();
        assert_eq!(got["target_temperature"], num(22.0));
        let (_, got) = b.fields("target", "4.5").unwrap().unwrap();
        assert_eq!(got["target_temperature"], num(4.5));
    }

    #[test]
    fn weather() {
        let b = test_bridge();
        let get = |query: &str| b.outdoor.answer().map(|a| json!({query: Value::Object(a)})).unwrap_or(json!({}));
        b.fields("outdoor_temperature", "-3.4").unwrap();
        // The unit rejects an answer without humidity.
        assert_eq!(get("94304,US"), json!({}));
        b.fields("outdoor_humidity", "81.6").unwrap();
        assert_eq!(get("94304,US"), canonical(json!({"94304,US": {"current": {"temp_c": -3.4, "humidity": 82.0}}})));
    }

    #[test]
    fn weather_forecast() {
        let b = test_bridge();
        b.fields("outdoor_temperature", "22.5").unwrap();
        b.fields("outdoor_humidity", "64").unwrap();
        // As Home Assistant sends it: by day, next_rising is tomorrow's.
        b.fields("weather", r#"{"condition": "partlycloudy",
            "next_rising": "2026-09-30T11:02:03.718805+00:00", "next_setting": "2026-09-29T22:55:04+00:00",
            "hourly": [{"datetime": "2026-09-29T12:00:00-04:00", "condition": "cloudy", "temperature": 22.8, "humidity": 66},
                {"datetime": "2026-09-29T13:00:00-04:00", "temperature": 23.1, "humidity": null}],
            "daily": [{"datetime": "2026-09-29T11:00:00-04:00", "is_daytime": true, "temperature": 23.3, "humidity": null},
                {"datetime": "2026-09-29T18:00:00-04:00", "is_daytime": false, "temperature": 15.0},
                {"datetime": "2026-09-30T06:00:00-04:00", "is_daytime": true, "temperature": 27.8}]}"#).unwrap();
        let want = canonical(json!({
            "current": {"temp_c": 22.5, "humidity": 64.0, "icon": "partlycloudy",
                        "sunrise": 1790679723_i64, "sunset": 1790722504_i64}, // today's 11:02 and 22:55 UTC
            "forecast": {
                "hourly": [
                    {"hour": 1, "time": 1790697600_i64, "temp_c": 22.8, "humidity": 66.0},
                    {"hour": 2, "time": 1790701200_i64, "temp_c": 23.1},
                ],
                "daily": [
                    {"date": 1790694000_i64, "temp_high_c": 23.3, "temp_low_c": 15.0},
                    {"date": 1790762400_i64, "temp_high_c": 27.8},
                ],
            },
        }));
        assert_eq!(Value::Object(b.outdoor.answer().unwrap()), want);

        // By night both are ahead, and pass as they are; an unknown condition
        // leaves the icon out (the unit's default image).
        b.fields(
            "weather",
            r#"{"condition": "windy", "next_rising": "2026-09-30T11:02:03+00:00",
            "next_setting": "2026-09-30T22:53:00+00:00"}"#,
        )
        .unwrap();
        let current = b.outdoor.answer().unwrap()["current"].clone();
        assert!(
            current.get("icon").is_none()
                && current["sunrise"] == num(1790766123.0)
                && current["sunset"] == num(1790808780.0),
            "night: {current}"
        );
        assert!(b.fields("weather", "unavailable").is_err(), "non-JSON weather accepted");
    }

    #[test]
    fn arguments_at_and_past_their_limits() {
        let b = test_bridge();
        let field = |name: &str, arg: &str, key: &str| b.fields(name, arg).map(|c| c.unwrap().1[key].clone());
        for (arg, want) in [
            ("4.5", Some(4.5)),
            ("35", Some(35.0)),
            ("4.74", Some(4.5)),
            ("4.75", Some(5.0)),
            ("21.25", Some(21.5)),
            ("4.4", None),
            ("35.1", None),
            ("NaN", None),
            ("inf", None),
            ("20,5", None),
            ("", None),
            ("20°C", None),
        ] {
            assert_eq!(field("target_high", arg, "target_temperature_high").ok(), want.map(num), "target_high {arg:?}");
        }
        for (name, arg, want) in [
            ("away_temperature_low", "4.5", Some(4.5)),
            ("away_temperature_low", "21", Some(21.0)),
            ("away_temperature_low", "4.4", None),
            ("away_temperature_low", "21.1", None),
            ("away_temperature_high", "24", Some(24.0)),
            ("away_temperature_high", "32", Some(32.0)),
            ("away_temperature_high", "23.9", None),
            ("away_temperature_high", "32.1", None),
        ] {
            assert_eq!(field(name, arg, name).ok(), want.map(num), "{name} {arg:?}");
        }
        for (arg, want) in
            [("15", Some(900)), ("1440", Some(86_400)), ("14", None), ("1441", None), ("30.0", None), ("-15", None)]
        {
            assert_eq!(
                field("fan_timer_duration", arg, "fan_timer_duration").ok(),
                want.map(Value::from),
                "fan_timer_duration {arg:?}"
            );
        }
        for (arg, want) in [("ON", Some("duty-cycle")), ("OFF", Some("auto")), ("duty-cycle", None)] {
            assert_eq!(field("fan_schedule", arg, "fan_mode").ok(), want.map(Value::from), "fan_schedule {arg:?}");
        }
        for (arg, want) in [("15", Some(900)), ("60", Some(3600)), ("20", None), ("0", None), ("90", None)] {
            assert_eq!(
                field("fan_schedule_minutes", arg, "fan_duty_cycle").ok(),
                want.map(Value::from),
                "fan_schedule_minutes {arg:?}"
            );
        }
        for (arg, want) in [
            ("00:00", Some(0)),
            ("23:00", Some(82_800)),
            ("7", Some(25_200)),
            ("07", Some(25_200)),
            ("24:00", None),
            ("07:30", None),
            ("-1", None),
            ("", None),
        ] {
            assert_eq!(
                field("fan_schedule_start", arg, "fan_duty_start_time").ok(),
                want.map(Value::from),
                "start {arg:?}"
            );
            assert_eq!(field("fan_schedule_end", arg, "fan_duty_end_time").ok(), want.map(Value::from), "end {arg:?}");
        }
        for (arg, want) in [("10", true), ("60", true), ("42.5", true), ("9.9", false), ("60.5", false)] {
            assert_eq!(b.fields("target_humidity", arg).is_ok(), want, "target_humidity {arg:?}");
        }
        for (arg, want) in [("-60", true), ("60", true), ("-60.1", false), ("60.1", false)] {
            assert_eq!(b.fields("outdoor_temperature", arg).is_ok(), want, "outdoor_temperature {arg:?}");
        }
        for (arg, want) in [
            ("on", Some(true)),
            ("True", Some(true)),
            ("1", Some(true)),
            ("off", Some(false)),
            ("0", Some(false)),
            ("yes", None),
            ("", None),
        ] {
            assert_eq!(
                field("sunlight_correction_enabled", arg, "sunlight_correction_enabled").ok(),
                want.map(Value::from),
                "{arg:?}"
            );
        }
        assert!(b.fields("temperature_scale", "f").is_err() && b.fields("mode", "HEAT").is_err());
        // raw/: a JSON object; null is no change; anything else is refused.
        assert_eq!(b.fields("raw/schedule", "null"), Ok(None));
        assert_eq!(b.fields("raw/schedule", "{}"), Ok(Some(("schedule".into(), fields! {}))));
        assert!(b.fields("raw/schedule", "[1]").is_err() && b.fields("raw/schedule", "{").is_err());
    }

    #[test]
    fn presets_mark_eco_as_the_owners() {
        let b = test_bridge();
        let eco = |arg: &str| b.fields("preset", arg).unwrap().unwrap().1["eco"].clone();
        let now = chrono::Utc::now().timestamp() as f64;
        let e = eco("eco");
        assert_eq!((&e["mode"], &e["touched_by"]), (&json!("manual-eco"), &json!(4)));
        assert!((e["mode_update_timestamp"].as_f64().unwrap() - now).abs() <= 2.0, "{e}");
        assert_eq!(eco("none")["mode"], json!("schedule"));
        assert_eq!(eco("")["mode"], json!("schedule"));
    }

    #[test]
    fn hot_water_commands_set_the_fields_nlclient_takes() {
        let b = test_bridge();
        let field = |name: &str, arg: &str, key: &str| b.fields(name, arg).unwrap().unwrap().1[key].clone();
        let left = |arg: &str| {
            field("hot_water_boost", arg, "hot_water_boost_time_to_end").as_f64().unwrap()
                - chrono::Utc::now().timestamp() as f64
        };
        for (arg, seconds) in [("ON", 1800.0), ("1", 60.0), ("37", 2220.0), ("75", 4500.0), ("120", 7200.0)] {
            assert!((seconds - 2.0..=seconds).contains(&left(arg)), "{arg}");
        }
        for arg in ["0", "off", "OFF"] {
            assert_eq!(field("hot_water_boost", arg, "hot_water_boost_time_to_end").as_f64(), Some(0.0), "{arg}");
        }
        for arg in ["121", "-1", "30.5", "NaN", "", "maybe"] {
            assert!(b.fields("hot_water_boost", arg).is_err(), "{arg}");
        }
        assert_eq!(field("hot_water_schedule", "ON", "hot_water_mode"), json!("schedule"));
        assert_eq!(field("hot_water_schedule", "OFF", "hot_water_mode"), json!("off"));
        assert!(b.fields("hot_water_schedule", "maybe").is_err());
    }

    #[test]
    fn apply_merges_into_buckets_the_unit_has() {
        let b = test_bridge();
        assert_eq!(b.apply("mqtt", "target", "21"), Err("no shared.S bucket yet".into()));
        assert!(b.store.get("shared.S").is_none(), "a command made the bucket");
        b.store.merge("shared.S", &fields! {"target_temperature" => 19}, 3, 100, true);
        let (mut changes, _sub) = b.store.subscribe();
        b.apply("mqtt", "target", "21").unwrap();
        // A server-side change: it goes to the held subscribe.
        let pushed = changes.try_recv().unwrap();
        assert_eq!((pushed[0].revision, &pushed[0].value["target_temperature"]), (4, &json!(21)));
        // A bad argument changes nothing.
        assert!(b.apply("mqtt", "target", "99").is_err());
        assert_eq!(b.store.get("shared.S").unwrap().revision, 4);
        // Commands that are no bucket change: nothing merged, no error.
        assert_eq!(b.apply("mqtt", "outdoor_humidity", "50"), Ok(()));
        assert!(changes.try_recv().is_err());
    }

    #[test]
    fn heat_pump_lockouts_take_the_units_ranges_and_turn_heat_pump_balance_off() {
        let b = test_bridge();
        let field = |name: &str, arg: &str| b.fields(name, arg).map(|c| c.unwrap().1);
        // Refused for equipment the unit doesn't report.
        b.store.merge("device.S", &fields! {"has_heat_pump" => false, "has_aux_heat" => true}, 0, 0, true);
        for (name, arg) in [
            ("heat_pump_comp_threshold", "-10"),
            ("heat_pump_comp_threshold_enabled", "ON"),
            ("heat_pump_aux_threshold", "5"),
            ("heatpump_savings", "balanced"),
        ] {
            assert_eq!(field(name, arg), Err("no heat pump".into()), "{name}");
        }
        b.store.merge("device.S", &fields! {"has_heat_pump" => true, "has_aux_heat" => false}, 0, 0, true);
        assert!(field("heat_pump_comp_threshold", "-10").is_ok(), "the compressor's needs no aux heat");
        for name in ["heat_pump_aux_threshold_enabled", "heatpump_savings"] {
            assert_eq!(field(name, "ON"), Err("no aux heat".into()), "{name}");
        }
        b.store.merge("device.S", &fields! {"has_aux_heat" => true}, 0, 0, true);
        for (name, arg, want) in [
            ("heat_pump_aux_threshold", "-17.5", Some(-17.5)),
            ("heat_pump_aux_threshold", "32", Some(32.0)),
            ("heat_pump_aux_threshold", "2.78", Some(3.0)),
            ("heat_pump_aux_threshold", "-17.6", None),
            ("heat_pump_aux_threshold", "32.1", None),
            ("heat_pump_comp_threshold", "-31.5", Some(-31.5)),
            ("heat_pump_comp_threshold", "0", Some(0.0)),
            ("heat_pump_comp_threshold", "-31.6", None),
            ("heat_pump_comp_threshold", "0.1", None),
        ] {
            assert_eq!(field(name, arg).ok().map(|f| f[name].clone()), want.map(num), "{name} {arg:?}");
        }
        for level in ["off", "max-comfort", "balanced", "max-savings"] {
            assert_eq!(field("heatpump_savings", level).unwrap(), fields! {"heatpump_savings" => level});
        }
        assert!(field("heatpump_savings", "Balanced").is_err() && field("heatpump_savings", "").is_err());

        // Balance off: the lockout alone. On: turned off with it, as the unit
        // puts back a lockout of anyone else's while it runs.
        b.store.merge("device.S", &fields! {"heatpump_savings" => "off"}, 0, 0, true);
        assert_eq!(field("heat_pump_aux_threshold", "5").unwrap(), fields! {"heat_pump_aux_threshold" => num(5.0)});
        b.store.merge("device.S", &fields! {"heatpump_savings" => "balanced"}, 0, 0, true);
        assert_eq!(
            field("heat_pump_aux_threshold_enabled", "OFF").unwrap(),
            fields! {"heat_pump_aux_threshold_enabled" => false, "heatpump_savings" => "off"}
        );
        assert_eq!(
            field("heat_pump_aux_threshold", "5").unwrap(),
            fields! {"heat_pump_aux_threshold" => num(5.0), "heatpump_savings" => "off"}
        );
        // The compressor's lockout runs beside it.
        assert_eq!(
            field("heat_pump_comp_threshold_enabled", "ON").unwrap(),
            fields! {"heat_pump_comp_threshold_enabled" => true}
        );
    }

    #[test]
    fn the_lock_pin_hashes_as_the_unit_checks_it() {
        // A PIN the unit itself set (1236), as its settings keep it.
        assert_eq!(lock_pin_hash("1236", "09AA01AC00000001").unwrap(), "V0uKBFEkkKMoSLmQD+SOTslSj3o=");
        for bad in ["", "123", "12345", "12a4", " 123"] {
            assert!(lock_pin_hash(bad, "S").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_temperature_lock_takes_a_pin_first_and_a_range_low_to_high() {
        let b = test_bridge();
        let field = |name: &str, arg: &str| b.fields(name, arg).map(|c| c.unwrap().1);
        b.store.merge("device.S", &fields! {"temperature_lock" => false}, 0, 0, true);
        assert_eq!(field("temperature_lock", "ON"), Err("set a PIN first (temperature_lock_pin)".into()));
        assert_eq!(field("temperature_lock", "OFF").unwrap(), fields! {LOCK_ON => false});
        assert_eq!(
            field("temperature_lock_pin", "4321").unwrap(),
            fields! {LOCK_PIN_HASH => "4C2oWRVhVsTtM2/oVVcM5IffYAM="}
        );
        assert!(field("temperature_lock_pin", "43210").is_err());
        b.store.merge("device.S", &fields! {LOCK_PIN_HASH => "4C2oWRVhVsTtM2/oVVcM5IffYAM="}, 0, 0, true);
        assert_eq!(field("temperature_lock", "ON").unwrap(), fields! {LOCK_ON => true});

        // The range, in half degrees, the low at or below the high.
        b.store.merge("device.S", &fields! {LOCK_LOW => num(20.0), LOCK_HIGH => num(22.0)}, 0, 0, true);
        assert_eq!(field("temperature_lock_low", "18.7").unwrap(), fields! {LOCK_LOW => num(18.5)});
        assert_eq!(field("temperature_lock_high", "25").unwrap(), fields! {LOCK_HIGH => num(25.0)});
        // One temperature: low and high the same.
        assert_eq!(field("temperature_lock_low", "22").unwrap(), fields! {LOCK_LOW => num(22.0)});
        assert_eq!(field("temperature_lock_high", "20").unwrap(), fields! {LOCK_HIGH => num(20.0)});
        assert!(field("temperature_lock_low", "22.5").is_err());
        assert!(field("temperature_lock_high", "19.5").is_err());
        assert!(field("temperature_lock_low", "4").is_err() && field("temperature_lock_high", "36").is_err());
    }

    #[test]
    fn the_pin_hash_stays_out_of_logged_json() {
        use super::redact_pin_hash;
        assert_eq!(
            redact_pin_hash(r#"{"a":1,"temperature_lock_pin_hash":"4C2o/=","b":"x"}"#),
            r#"{"a":1,"temperature_lock_pin_hash":"****","b":"x"}"#
        );
        assert_eq!(
            redact_pin_hash(r#"[{"temperature_lock_pin_hash" : "Zm9v"},{"temperature_lock_pin_hash":""}]"#),
            r#"[{"temperature_lock_pin_hash" : "****"},{"temperature_lock_pin_hash":"****"}]"#
        );
        assert_eq!(redact_pin_hash(r#"{"temperature_lock":true}"#), r#"{"temperature_lock":true}"#);
    }

    #[test]
    fn emergency_heat_heats_and_any_mode_ends_it() {
        let b = test_bridge();
        b.store.merge("shared.S", &fields! {"target_temperature_type" => "cool"}, 0, 0, true);
        b.store.merge("device.S", &fields! {"emer_heat_enable" => false}, 0, 0, true);
        assert_eq!(b.apply("mqtt", "emer_heat_enable", "ON"), Err("no emergency heat".into()));
        b.store.merge("device.S", &fields! {"has_emer_heat" => true}, 0, 0, true);
        let value = |key: &str, field: &str| b.store.get(key).unwrap().value[field].clone();

        // From cool: heat first; emergency heat once nlclient has taken it.
        b.apply("mqtt", "emer_heat_enable", "ON").unwrap();
        assert_eq!(value("shared.S", "target_temperature_type"), json!("heat"));
        assert_eq!(value("device.S", "emer_heat_enable"), json!(false), "not before the unit heats");
        b.store.merge("shared.S", &fields! {"target_change_pending" => false}, 0, 0, true);
        crate::thermostat::bridge::tests::eventually(|| value("device.S", "emer_heat_enable") == json!(true));
        b.apply("mqtt", "mode", "heat").unwrap();
        assert_eq!(value("device.S", "emer_heat_enable"), json!(false), "heat is not emergency heat");

        b.apply("mqtt", "emer_heat_enable", "ON").unwrap();
        let shared = b.store.get("shared.S").unwrap().revision;
        b.apply("mqtt", "emer_heat_enable", "OFF").unwrap();
        assert_eq!(value("device.S", "emer_heat_enable"), json!(false));
        assert_eq!(b.store.get("shared.S").unwrap().revision, shared, "off leaves the mode as it is");
        b.apply("mqtt", "emer_heat_enable", "ON").unwrap();
        b.apply("mqtt", "mode", "off").unwrap();
        assert_eq!(value("device.S", "emer_heat_enable"), json!(false));
        assert_eq!(value("shared.S", "target_temperature_type"), json!("off"));
    }

    #[test]
    fn clear_schedule_empties_every_day_and_stops_learning() {
        let b = test_bridge();
        b.store.merge("device.S", &fields! {"learning_mode" => true}, 0, 0, true);
        b.store.merge("schedule.S", &fields! {"days" => json!({"0": {"0": {"temp": 20}}}), "ver" => 2}, 0, 0, true);
        b.apply("mqtt", "clear_schedule", "PRESS").unwrap();
        let schedule = b.store.get("schedule.S").unwrap().value;
        assert_eq!(schedule["days"], json!({"0": {}, "1": {}, "2": {}, "3": {}, "4": {}, "5": {}, "6": {}}));
        assert_eq!(schedule["ver"], json!(2));
        assert_eq!(b.store.get("device.S").unwrap().value["learning_mode"], json!(false));
    }

    #[test]
    fn heating_times_write_the_named_days_and_keep_the_learning_preference() {
        let b = test_bridge();
        b.store.merge("device.S", &fields! {"learning_mode" => true}, 0, 0, true);
        assert!(b.apply("mqtt", "heating_times", r#"{"mon": []}"#).is_err(), "no schedule bucket yet");
        b.store.merge("schedule.S", &fields! {"days" => json!({}), "schedule_mode" => "HEAT", "ver" => 2}, 0, 0, true);
        b.apply("mqtt", "heating_times", r#"{"tue": [{"time": "06:30", "temp": 20}]}"#).unwrap();
        let schedule = b.store.get("schedule.S").unwrap().value;
        assert_eq!(crate::thermostat::schedule::day(&schedule, 1), [(390, 20.0)]);
        assert_eq!(b.store.get("device.S").unwrap().value["learning_mode"], json!(true));
        assert!(b.apply("mqtt", "heating_times", r#"{"tue": [{"time": "06:30", "temp": 99}]}"#).is_err());
    }

    #[test]
    fn a_stale_mode_or_unsupported_equipment_cannot_overwrite_a_week() {
        let b = test_bridge();
        b.store.merge("schedule.S", &fields! {"schedule_mode"=>"HEAT","days"=>json!({})}, 0, 0, true);
        let edit = r#"{"mon":[{"time":"07:00","temp":21}]}"#;
        b.store.merge(
            "shared.S",
            &fields! {"can_heat"=>true,"can_cool"=>true,"target_temperature_type"=>"cool"},
            0,
            0,
            true,
        );
        assert!(b.apply("mqtt", "heating_times", edit).is_err());
        b.store.merge("shared.S", &fields! {"can_heat"=>false,"target_temperature_type"=>"off"}, 0, 0, true);
        assert!(b.apply("zigbee", "heating_times", edit).is_err());
        b.store.merge("shared.S", &fields! {"can_heat"=>true}, 0, 0, true);
        assert!(b.apply("mqtt", "schedule", r#"{"mode":"cool","days":{"monday":[]}}"#).is_err());
        b.apply("mqtt", "schedule", r#"{"mode":"heat","days":{"monday":[{"time":"07:00","temperature":21}]}}"#)
            .unwrap();
        assert_eq!(crate::thermostat::schedule::day(&b.store.get("schedule.S").unwrap().value, 0), [(420, 21.)]);
    }

    #[test]
    fn hot_water_times_write_the_hot_water_schedules_bucket() {
        let b = test_bridge();
        let cmd = r#"{"tue": [{"on": "06:30", "off": "07:30"}]}"#;
        assert_eq!(b.apply("mqtt", "hot_water_times", cmd), Err("no hot water control".into()));
        b.store.merge("device.S", &fields! {"has_hot_water_control" => true}, 0, 0, true);
        assert_eq!(b.apply("mqtt", "hot_water_times", cmd), Err("no hot water schedule yet".into()));
        b.store.merge("custom_schedule.hotwater", &fields! {"mode" => "hotwater", "name" => "HOTWATER"}, 0, 0, true);
        b.apply("mqtt", "hot_water_times", cmd).unwrap();
        let hw = b.store.get("custom_schedule.hotwater").unwrap().value;
        assert_eq!(crate::thermostat::hotwater::day(&hw, 1), [(390, 450)]);
        assert_eq!(hw["name"], json!("HOTWATER"), "the rest of the bucket stays");
    }

    #[test]
    fn clear_schedule_changes_nothing_when_it_fails() {
        let b = test_bridge();
        // No bucket at all: none is made.
        assert!(b.apply("mqtt", "clear_schedule", "PRESS").is_err());
        assert!(b.store.get("device.S").is_none() && b.store.get("schedule.S").is_none());
        // No schedule: learning stays on.
        b.store.merge("device.S", &fields! {"learning_mode" => true}, 0, 0, true);
        assert!(b.apply("mqtt", "clear_schedule", "PRESS").is_err());
        let d = b.store.get("device.S").unwrap();
        assert_eq!((d.revision, &d.value["learning_mode"]), (1, &json!(true)));
        // No device bucket: the schedule stays.
        let b = test_bridge();
        b.store.merge("schedule.S", &fields! {"days" => json!({"0": {"0": {"temp": 20}}})}, 0, 0, true);
        assert!(b.apply("mqtt", "clear_schedule", "PRESS").is_err());
        assert_eq!(b.store.get("schedule.S").unwrap().revision, 1);
        assert!(b.store.get("device.S").is_none());
    }
}
