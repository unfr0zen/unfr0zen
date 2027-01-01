//! Heat Link boiler telemetry and OpenTherm controls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

mod live;

use crate::cloud::json::{num, Fields};
use crate::nlclient::eventlog::Reader;
use crate::units::hundredths;

const STALE: i64 = 15 * 60;
const FUTURE: i64 = 30;
const DIAG: &str = "RemoteModulatingBoilerDiag";
const INFO: &str = "RemoteModulatingBoilerInfo";
const COUNTERS: &str = "RemoteModulatingBoilerCounters";
const CONTROL: &str = "RethinkStateResults";
const LIMIT: &str = "BoilerSupplySetTemp";
/// OpenTherm data IDs 49 and 57 encode heating setpoint bounds and values as non-negative signed degrees.
const MAX_SUPPLY_DEGREES: u32 = i8::MAX as u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Flag,
    Boolean,
    Decimal,
    Integer,
    Counter,
    Timestamp,
}

#[derive(Clone, Copy)]
pub struct Metric {
    pub attribute: u32,
    pub category: Option<&'static str>,
    event: &'static str,
    native: &'static str,
    pub key: &'static str,
    pub name: &'static str,
    pub kind: Kind,
    pub unit: &'static str,
    pub class: &'static str,
}

impl Metric {
    pub fn live(self) -> bool {
        self.event == DIAG && self.kind != Kind::Timestamp
    }

    pub fn measurement(self) -> bool {
        self.kind == Kind::Decimal && [DIAG, CONTROL].contains(&self.event)
    }
}

macro_rules! metrics {
    ($($event:ident: $($attribute:literal, $category:ident, $native:literal => $key:literal, $name:literal, $kind:ident, $unit:literal, $class:literal;)+)*) => {
        pub const MATTER_ATTRIBUTES: &[rs_matter::dm::Attribute] = rs_matter::attributes!(
            $($(rs_matter::dm::Attribute::new($attribute, rs_matter::dm::Access::RV, rs_matter::dm::Quality::NONE),)+)*
        );
        pub const METRICS: &[Metric] = &[
            $($(Metric { attribute: $attribute, category: $category, event: $event, native: $native, key: $key, name: $name, kind: Kind::$kind, unit: $unit, class: $class },)+)*
        ];
    };
}

const SENSOR: Option<&str> = None;
const DIAGNOSTIC: Option<&str> = Some("diagnostic");

metrics! {
    DIAG:
        0, DIAGNOSTIC, "FaultIndication" => "fault", "Fault", Flag, "", "problem";
        1, SENSOR, "CentralHeatingActive" => "heating", "Central heating active", Flag, "", "running";
        2, SENSOR, "HotWaterActive" => "hot_water", "Hot water active", Flag, "", "running";
        3, SENSOR, "SourceOn" => "flame", "Burner active", Flag, "", "running";
        4, SENSOR, "CoolingActive" => "cooling", "Cooling active", Flag, "", "running";
        5, SENSOR, "CentralHeating2Active" => "heating_2", "Secondary heating active", Flag, "", "running";
        6, DIAGNOSTIC, "DiagOrServiceIndication" => "diagnostic", "Diagnostic or service indication", Flag, "", "problem";
        7, DIAGNOSTIC, "ServiceRequestRequired" => "service_required", "Service required", Flag, "", "problem";
        8, DIAGNOSTIC, "LockoutResetFault" => "lockout", "Lockout reset required", Flag, "", "problem";
        9, DIAGNOSTIC, "LowWaterPressureFault" => "low_water_pressure", "Low water pressure fault", Flag, "", "problem";
        10, DIAGNOSTIC, "GasOrFlameOutFault" => "flame_fault", "Gas or flame fault", Flag, "", "problem";
        11, DIAGNOSTIC, "AirPressureFault" => "air_pressure_fault", "Air pressure fault", Flag, "", "problem";
        12, DIAGNOSTIC, "WaterOverTempFault" => "water_over_temperature", "Water overtemperature fault", Flag, "", "problem";
        13, DIAGNOSTIC, "OEMFaultCode" => "oem_fault_code", "OEM fault code", Integer, "", "";
        14, SENSOR, "RelativeModulationLevel" => "modulation", "Relative modulation", Decimal, "%", "";
        15, SENSOR, "CentralHeatingWaterPressure" => "pressure", "Water pressure", Decimal, "bar", "pressure";
        16, SENSOR, "BoilerSupplyWaterOutTemp" => "flow_temperature", "Flow temperature", Decimal, "°C", "temperature";
        17, SENSOR, "HotWaterTemperature" => "hot_water_temperature", "Hot water temperature", Decimal, "°C", "temperature";
        18, SENSOR, "OutdoorTemperature" => "outdoor_temperature", "Outdoor temperature", Decimal, "°C", "temperature";
        19, SENSOR, "BoilerReturnWaterInTemp" => "return_temperature", "Return temperature", Decimal, "°C", "temperature";
        20, DIAGNOSTIC, "DiagnosticCode" => "diagnostic_code", "Diagnostic code", Integer, "", "";
        21, DIAGNOSTIC, "CurrentSense" => "current_sense", "Current sense", Integer, "", "";
        22, SENSOR, "" => "temperature_difference", "Flow/return temperature difference", Decimal, "°C", "";
        23, DIAGNOSTIC, "Timestamp" => "diagnostics_updated", "Diagnostics last measured", Timestamp, "", "timestamp";
    INFO:
        24, DIAGNOSTIC, "OpenThermCapable" => "opentherm_capable", "OpenTherm capable", Boolean, "", "";
        25, SENSOR, "HeatlinkIsInManualMode" => "manual_mode", "Heat Link manual mode", Boolean, "", "";
        26, DIAGNOSTIC, "ModulationCapable" => "modulation_capable", "Modulation capable", Flag, "", "";
        27, DIAGNOSTIC, "OutdoorTempSensorAvailable" => "outdoor_sensor", "Outdoor temperature sensor available", Flag, "", "";
        28, DIAGNOSTIC, "MinModulationLevel" => "min_modulation", "Minimum modulation", Decimal, "%", "";
        29, DIAGNOSTIC, "MaxCapacity" => "max_capacity", "Maximum capacity (raw)", Integer, "", "";
        30, DIAGNOSTIC, "OpenThermVersion" => "opentherm_version", "OpenTherm version (raw)", Integer, "", "";
        31, DIAGNOSTIC, "OpenThermProductType" => "product_type", "OpenTherm product type", Integer, "", "";
        32, DIAGNOSTIC, "OpenThermProductVersion" => "product_version", "OpenTherm product version", Integer, "", "";
        33, DIAGNOSTIC, "PumpControlCapable" => "pump_control_capable", "Pump control capable", Flag, "", "";
        34, DIAGNOSTIC, "RemoteWaterFillingCapable" => "remote_filling_capable", "Remote water filling capable", Flag, "", "";
        35, DIAGNOSTIC, "CentralHeating2Capable" => "heating_2_capable", "Secondary heating capable", Flag, "", "";
        36, DIAGNOSTIC, "CoolingCapable" => "cooling_capable", "Cooling capable", Flag, "", "";
        37, DIAGNOSTIC, "CentralHeatingMinSetpoint" => "heating_min_setpoint", "Minimum heating setpoint", Decimal, "°C", "temperature";
        38, DIAGNOSTIC, "CentralHeatingMaxSetpoint" => "heating_max_setpoint", "Maximum heating setpoint", Decimal, "°C", "temperature";
        39, DIAGNOSTIC, "HeatCoolSwitchByThermostat" => "heat_cool_switch_by_thermostat", "Heat/cool switch by thermostat", Flag, "", "";
        40, DIAGNOSTIC, "DomesticHotWaterCapable" => "hot_water_capable", "Hot water capable", Flag, "", "";
        41, DIAGNOSTIC, "DomesticHotWaterMinSetpoint" => "hot_water_min_setpoint", "Minimum hot water setpoint", Decimal, "°C", "temperature";
        42, DIAGNOSTIC, "DomesticHotWaterMaxSetpoint" => "hot_water_max_setpoint", "Maximum hot water setpoint", Decimal, "°C", "temperature";
        43, DIAGNOSTIC, "DomesticHotWaterTankless" => "tankless", "Tankless hot water", Flag, "", "";
        44, DIAGNOSTIC, "" => "info_updated", "Boiler information last reported", Timestamp, "", "timestamp";
    COUNTERS:
        45, DIAGNOSTIC, "TimesFlameTooLow" => "low_flame_events", "Low flame events", Counter, "", "";
        46, DIAGNOSTIC, "SuccessfulBurnerStarts" => "burner_starts", "Successful burner starts", Counter, "", "";
        47, DIAGNOSTIC, "UnsuccessfulBurnerStarts" => "failed_burner_starts", "Failed burner starts", Counter, "", "";
        48, DIAGNOSTIC, "CentralHeatingPumpStarts" => "heating_pump_starts", "Heating pump starts", Counter, "", "";
        49, DIAGNOSTIC, "HotWaterPumpStarts" => "hot_water_pump_starts", "Hot water pump starts", Counter, "", "";
        50, DIAGNOSTIC, "HotWaterBurnerStarts" => "hot_water_burner_starts", "Hot water burner starts", Counter, "", "";
        51, DIAGNOSTIC, "BurnerOperationHours" => "burner_hours", "Burner operation hours", Counter, "h", "duration";
        52, DIAGNOSTIC, "CentralHeatingPumpOpHours" => "heating_pump_hours", "Heating pump operation hours", Counter, "h", "duration";
        53, DIAGNOSTIC, "HotWaterPumpOperationHours" => "hot_water_pump_hours", "Hot water pump operation hours", Counter, "h", "duration";
        54, DIAGNOSTIC, "HotWaterBurnerOperationHours" => "hot_water_burner_hours", "Hot water burner operation hours", Counter, "h", "duration";
        55, DIAGNOSTIC, "" => "counters_updated", "Boiler counters last reported", Timestamp, "", "timestamp";
    CONTROL:
        56, SENSOR, "BoilerSetPoint" => "requested_flow_temperature", "Requested flow temperature", Decimal, "°C", "temperature";
        57, SENSOR, "BoilerTemperature" => "controller_boiler_temperature", "Controller boiler temperature", Decimal, "°C", "temperature";
        58, DIAGNOSTIC, "" => "control_updated", "Requested flow last calculated", Timestamp, "", "timestamp";
    LIMIT:
        59, DIAGNOSTIC, "Temp" => "max_supply_temperature", "Configured maximum supply temperature", Decimal, "°C", "temperature";
}

/// A log line's time, event and payload: the first two words, then the rest.
fn split_line(line: &str) -> Option<(&str, &str, &str)> {
    fn word(text: &str) -> Option<(&str, &str)> {
        let text = text.trim_start();
        let end = text.find(char::is_whitespace)?;
        Some((&text[..end], &text[end..]))
    }
    let (logged, rest) = word(line)?;
    let (event, rest) = word(rest)?;
    Some((logged, event, rest.trim()))
}

/// The log's own time, local to nothing: `2026-11-30T00:53:20`.
fn logged_time(text: &str) -> Option<i64> {
    let time = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(time.and_utc().timestamp())
}

fn iso_time(seconds: i64) -> Value {
    match chrono::DateTime::from_timestamp(seconds, 0) {
        Some(time) => time.format("%Y-%m-%dT%H:%M:%SZ").to_string().into(),
        None => Value::Null,
    }
}

fn fresh(at: i64, now: i64) -> bool {
    (-FUTURE..STALE).contains(&now.saturating_sub(at))
}

/// An event's columns, as its `%Event {"fields": [...]}` line declares them.
/// A column's type is one name or a list of names; it reads as a kind only
/// when that kind is its one non-null type.
#[derive(Debug)]
struct Layout {
    columns: Vec<(String, Option<String>)>,
}

impl Layout {
    fn declared(payload: &str) -> Option<Layout> {
        let declaration: Value = serde_json::from_str(payload).ok()?;
        let fields = declaration.get("fields")?.as_array().filter(|f| (1..=256).contains(&f.len()))?;
        let mut columns: Vec<(String, Option<String>)> = Vec::with_capacity(fields.len());
        for field in fields {
            let name = field.get("name")?.as_str().filter(|n| !n.is_empty())?;
            let types: Vec<&str> = match field.get("type")? {
                Value::String(one) => vec![one],
                Value::Array(list) if !list.is_empty() => list.iter().map(Value::as_str).collect::<Option<_>>()?,
                _ => return None,
            };
            if columns.iter().any(|(seen, _)| seen == name) {
                return None;
            }
            let mut kinds: Vec<&str> = types.into_iter().filter(|t| *t != "null").collect();
            kinds.dedup();
            let kind = match kinds[..] {
                [one] => Some(one.to_string()),
                _ => None,
            };
            columns.push((name.to_string(), kind));
        }
        Some(Layout { columns })
    }

    fn len(&self) -> usize {
        self.columns.len()
    }

    /// The word in `name`'s column, when it holds a `kind`.
    fn column<'a>(&self, words: &[&'a str], name: &str, kind: &str) -> Option<&'a str> {
        let at = self.columns.iter().position(|(n, k)| n == name && k.as_deref() == Some(kind))?;
        words.get(at).copied()
    }
}

/// A record's words: bare, or JSON strings in quotes that may hold spaces.
/// None for a malformed line, or one of more than 256.
fn words_of(payload: &str) -> Option<Vec<&str>> {
    let mut words = Vec::new();
    let mut rest = payload.trim_start();
    while !rest.is_empty() {
        let end = if rest.starts_with('"') {
            let mut strings = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            strings.next()?.ok()?;
            strings.byte_offset()
        } else {
            rest.find(char::is_whitespace).unwrap_or(rest.len())
        };
        let (word, after) = rest.split_at(end);
        let bare_quote = !word.starts_with('"') && word.contains('"');
        if bare_quote || after.chars().next().is_some_and(|c| !c.is_whitespace()) || words.len() == 256 {
            return None;
        }
        words.push(word);
        rest = after.trim_start();
    }
    Some(words)
}

fn decode(metric: Metric, layout: &Layout, words: &[&str]) -> Value {
    let expected = match metric.kind {
        Kind::Boolean => "boolean",
        Kind::Decimal => "decimal",
        _ => "integer",
    };
    let Some(raw) = layout.column(words, metric.native, expected) else {
        return Value::Null;
    };
    match metric.kind {
        Kind::Flag | Kind::Boolean => match raw {
            "0" | "false" => false.into(),
            "1" | "true" => true.into(),
            _ => Value::Null,
        },
        Kind::Decimal => raw.parse::<f64>().ok().filter(|v| v.is_finite()).map_or(Value::Null, |v| num(hundredths(v))),
        Kind::Integer => raw
            .parse::<i64>()
            .ok()
            .filter(|v| match metric.native {
                "OEMFaultCode" => (0..255).contains(v),
                "DiagnosticCode" => (0..=65535).contains(v),
                _ => true,
            })
            .map_or(Value::Null, Value::from),
        Kind::Counter => raw.parse::<u64>().ok().map_or(Value::Null, Value::from),
        Kind::Timestamp => Value::Null,
    }
}

#[derive(Debug, PartialEq)]
struct Sample {
    at: i64,
    values: Fields,
}

#[derive(Default)]
struct Samples {
    layouts: BTreeMap<String, Layout>,
    records: BTreeMap<String, Sample>,
    reported: bool,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Snapshot {
    pub reported: bool,
    pub online: bool,
    pub live_supply: Option<(u32, u32, u32)>,
    pub live_status: Option<&'static str>,
    pub values: Fields,
}

impl Samples {
    fn line(&mut self, line: &str, now: i64) {
        let Some((logged, event, payload)) = split_line(line) else { return };
        let name = event.strip_prefix('%').unwrap_or(event);
        if ![DIAG, INFO, COUNTERS, CONTROL, LIMIT].contains(&name) {
            return;
        }
        if event.starts_with('%') {
            // A declaration that doesn't parse leaves the event unreadable.
            match Layout::declared(payload) {
                Some(layout) => self.layouts.insert(name.into(), layout),
                None => self.layouts.remove(name),
            };
            return;
        }
        let Some(logged) = logged_time(logged) else { return };
        let Some(words) = words_of(payload) else { return };
        let (at, values) = match (name, &words[..]) {
            // The setting's own event: one number, the new limit.
            (LIMIT, [degrees]) => {
                let Some(v) = degrees.parse::<f64>().ok().filter(|v| *v > 0.0 && *v <= f64::from(MAX_SUPPLY_DEGREES))
                else {
                    return;
                };
                (logged, crate::fields! {"max_supply_temperature" => num(v)})
            }
            _ => {
                let Some(layout) = self.layouts.get(name).filter(|l| l.len() == words.len()) else { return };
                // Diagnostics carry the time they were measured.
                let measured = layout.column(&words, "Timestamp", "integer").and_then(|t| t.parse::<i64>().ok());
                let at = match (name, measured) {
                    (DIAG, Some(at)) => at,
                    (DIAG, None) => return,
                    _ => logged,
                };
                let mut values = Fields::new();
                for metric in METRICS.iter().filter(|m| m.event == name && !m.native.is_empty()) {
                    if metric.kind != Kind::Timestamp {
                        values.insert(metric.key.into(), decode(*metric, layout, &words));
                    }
                }
                if name == DIAG {
                    let flow = values["flow_temperature"].as_f64();
                    let back = values["return_temperature"].as_f64();
                    let difference = match (flow, back) {
                        (Some(flow), Some(back)) => num(hundredths(flow - back)),
                        _ => Value::Null,
                    };
                    values.insert("temperature_difference".into(), difference);
                }
                (at, values)
            }
        };
        if at <= 0 || at > now.saturating_add(FUTURE) {
            return;
        }
        if self.records.get(name).is_some_and(|old| old.at > at && old.at <= now.saturating_add(FUTURE)) {
            return;
        }
        self.reported |= match name {
            DIAG | COUNTERS => values.values().any(|v| !v.is_null()),
            INFO => values.get("opentherm_capable") == Some(&Value::Bool(true)),
            _ => false,
        };
        self.records.insert(name.into(), Sample { at, values });
    }

    fn snapshot(&self, now: i64) -> Snapshot {
        let reported = self.reported;
        let diagnostics = self.records.get(DIAG);
        let disconnected = self.records.get(INFO).is_some_and(|s| {
            s.values.get("opentherm_capable") == Some(&Value::Bool(false)) && diagnostics.is_none_or(|d| s.at >= d.at)
        });
        let online =
            !disconnected && diagnostics.is_some_and(|s| fresh(s.at, now) && s.values.values().any(|v| !v.is_null()));
        let mut values = METRICS.iter().map(|m| (m.key.into(), Value::Null)).collect::<Fields>();
        if reported {
            for (event, sample) in &self.records {
                if let Some(m) = METRICS.iter().find(|m| m.event == event && m.kind == Kind::Timestamp) {
                    values.insert(m.key.into(), iso_time(sample.at));
                }
                if ![DIAG, CONTROL].contains(&event.as_str()) || (!disconnected && fresh(sample.at, now)) {
                    values.extend(sample.values.clone());
                }
            }
        }
        Snapshot { reported, online, values, ..Default::default() }
    }
}

impl Snapshot {
    pub fn compatible(&self) -> bool {
        self.values.get("opentherm_capable").and_then(Value::as_bool) == Some(true)
    }

    pub fn available(&self) -> bool {
        self.online && self.compatible()
    }

    pub fn true_radiant(&self, dev: &Fields) -> bool {
        self.available() && dev.get("radiant_control_enabled").and_then(Value::as_bool).is_some()
    }

    pub fn hot_water_limits(&self, dev: &Fields) -> Option<(i32, i32)> {
        if !self.available()
            || !crate::cloud::json::truthy(dev.get("has_hot_water_temperature"))
            || dev.get("hot_water_temperature")?.as_f64().is_none()
            || !["tankless", "hot_water_capable"]
                .iter()
                .all(|key| self.values.get(*key).and_then(Value::as_bool) == Some(true))
        {
            return None;
        }
        let low = self.values.get("hot_water_min_setpoint").and_then(Value::as_f64).unwrap_or(40.0).ceil();
        let high = self.values.get("hot_water_max_setpoint").and_then(Value::as_f64).unwrap_or(65.0).floor();
        (low <= high).then_some((low as i32, high as i32))
    }

    fn supply_limits(&self) -> Option<(u32, u32)> {
        let low = self.values.get("heating_min_setpoint").and_then(Value::as_f64).unwrap_or(1.0).ceil();
        let high = self.values.get("heating_max_setpoint").and_then(Value::as_f64).unwrap_or(100.0).floor();
        let (low, high) = (whole_supply(low)?, whole_supply(high)?);
        (low <= high).then_some((low, high))
    }
}

fn whole_supply(value: f64) -> Option<u32> {
    (value.fract() == 0.0 && (0.0..=f64::from(MAX_SUPPLY_DEGREES)).contains(&value)).then_some(value as u32)
}

struct LiveInputs {
    event: Option<(u32, u32)>,
    low: u32,
    high: u32,
}

type Watcher = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Watch {
    samples: Mutex<Samples>,
    shown: Mutex<Snapshot>,
    settings: OnceLock<PathBuf>,
    live: OnceLock<Mutex<live::Live>>,
    watchers: Mutex<BTreeMap<&'static str, Watcher>>,
}

impl Watch {
    #[cfg(feature = "simulator")]
    pub(crate) fn simulate_water(&self, temperature: f64) {
        let mut boiler = self.shown.lock().unwrap();
        boiler.online = true;
        boiler.reported = true;
        boiler.values = crate::fields! {
            "opentherm_capable" => true, "tankless" => true, "hot_water_capable" => true,
            "hot_water_temperature" => temperature, "hot_water_min_setpoint" => 40, "hot_water_max_setpoint" => 65
        };
    }

    pub fn settings(&self, path: PathBuf) {
        let _ = self.settings.set(path);
        self.live.get_or_init(|| Mutex::new(live::Live::new()));
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut snapshot = self.shown.lock().unwrap().clone();
        if snapshot.values.is_empty() {
            snapshot.values = METRICS.iter().map(|m| (m.key.into(), Value::Null)).collect();
        }
        snapshot
    }

    pub fn configured_for_opentherm(&self) -> bool {
        self.settings
            .get()
            .and_then(|p| std::fs::read(p).ok())
            .is_some_and(|data| crate::nlclient::nlsettings::value(&data, "heatlinkheat") == Some(b"opentherm"))
    }

    fn live_inputs(&self, snapshot: &Snapshot) -> Option<LiveInputs> {
        if !snapshot.available() {
            return None;
        }
        if !self.configured_for_opentherm() {
            return None;
        }
        let (low, high) = snapshot.supply_limits()?;
        let samples = self.samples.lock().unwrap();
        let event = samples.records.get(LIMIT).and_then(|s| {
            let n = whole_supply(s.values.get("max_supply_temperature")?.as_f64()?)?;
            Some((u32::try_from(s.at).ok()?, n))
        });
        Some(LiveInputs { event, low, high })
    }

    pub fn set_live_supply(&self, arg: &str) -> Result<(), String> {
        let LiveInputs { event, low, high } =
            self.live_inputs(&self.snapshot()).ok_or("live supply control unavailable")?;
        let target = arg.parse::<f64>().ok().and_then(whole_supply).ok_or("expected whole degrees")?;
        let now = chrono::Utc::now().timestamp();
        self.live.get().ok_or("native worker not installed")?.lock().unwrap().submit(
            event,
            low,
            high,
            target,
            now.try_into().map_err(|_| "invalid clock")?,
        )?;
        // The event-log reader polls and publishes acknowledgement independently.
        Ok(())
    }

    /// Whether a live supply write waits for nlclient's answer, which the
    /// unit stays awake for (system/wake.rs): at most until the request expires.
    pub fn writing(&self) -> bool {
        self.live.get().is_some_and(|live| live.lock().unwrap().waiting())
    }

    pub fn on_change(&self, consumer: &'static str, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().insert(consumer, Box::new(f));
    }
}

impl Reader for Watch {
    fn line(&self, line: &str) {
        self.samples.lock().unwrap().line(line, chrono::Utc::now().timestamp());
    }

    fn tick(&self, now: i64) {
        let mut next = self.samples.lock().unwrap().snapshot(now);
        if next.reported {
            if let Some(value) = self.settings.get().and_then(|path| std::fs::read(path).ok()).and_then(|data| {
                crate::nlclient::nlsettings::value(&data, "supplytemp")
                    .and_then(|v| std::str::from_utf8(v).ok()?.parse::<u32>().ok())
                    .filter(|fixed| (1..=MAX_SUPPLY_DEGREES << 16).contains(fixed))
                    .map(|v| num(v as f64 / 65536.0))
            }) {
                next.values.insert("max_supply_temperature".into(), value);
            }
        }
        if let (Some(worker), Ok(at)) = (self.live.get(), u32::try_from(now)) {
            let mut worker = worker.lock().unwrap();
            worker.poll(at);
            if let Some(LiveInputs { event, low, high }) = self.live_inputs(&next) {
                next.live_supply = worker.setting(event, low, high, at);
                if let Some((current, _, _)) = next.live_supply {
                    next.values.insert("max_supply_temperature".into(), current.into());
                } else if let Some(current) = worker.last_confirmed(event) {
                    next.values.insert("max_supply_temperature".into(), current.into());
                }
            }
            if next.live_supply.is_some() || worker.status != live::Status::Idle {
                next.live_status = Some(worker.status.name());
            }
        }
        let changed = std::mem::replace(&mut *self.shown.lock().unwrap(), next.clone()) != next;
        if changed {
            for watcher in self.watchers.lock().unwrap().values() {
                watcher();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T: i64 = 1_796_000_000;

    /// The `%Event` line declaring `columns`, each nullable.
    fn header(event: &str, columns: &[(&str, &str)]) -> String {
        let declared: Vec<String> =
            columns.iter().map(|(name, kind)| format!(r#"{{"name":"{name}","type":["{kind}","null"]}}"#)).collect();
        format!(r#"2026-11-30T00:53:20 %{event} {{"fields":[{}]}}"#, declared.join(","))
    }

    #[test]
    fn hot_water_control_requires_live_combi_support_and_valid_limits() {
        let dev = crate::fields! {"has_hot_water_temperature" => true, "hot_water_temperature" => 50};
        let mut s = Snapshot {
            live_supply: None,
            live_status: None,
            reported: true,
            online: true,
            values: crate::fields! {
                "tankless" => true, "hot_water_capable" => true, "opentherm_capable" => true,
                "hot_water_min_setpoint" => 35.2, "hot_water_max_setpoint" => 72.8
            },
        };
        assert_eq!(s.hot_water_limits(&dev), Some((36, 72)));
        s.online = false;
        assert_eq!(s.hot_water_limits(&dev), None);
        s.online = true;
        s.values.insert("hot_water_min_setpoint".into(), 73.into());
        assert_eq!(s.hot_water_limits(&dev), None);
        s.values.remove("hot_water_min_setpoint");
        assert_eq!(s.hot_water_limits(&dev), Some((40, 72)));
        s.values.insert("hot_water_max_setpoint".into(), Value::Null);
        assert_eq!(s.hot_water_limits(&dev), Some((40, 65)));
        s.values.insert("hot_water_min_setpoint".into(), 35.into());
        assert_eq!(s.hot_water_limits(&dev), Some((35, 65)));
        s.values.insert("hot_water_capable".into(), false.into());
        assert_eq!(s.hot_water_limits(&dev), None);
    }

    #[test]
    fn supply_limits_use_reported_bounds_or_defaults() {
        let mut s = Snapshot::default();
        assert_eq!(s.supply_limits(), Some((1, 100)));
        s.values.insert("heating_min_setpoint".into(), 32.2.into());
        assert_eq!(s.supply_limits(), Some((33, 100)));
        s.values.insert("heating_max_setpoint".into(), 105.8.into());
        assert_eq!(s.supply_limits(), Some((33, 105)));
        s.values.insert("heating_min_setpoint".into(), Value::Null);
        assert_eq!(s.supply_limits(), Some((1, 105)));
        s.values.insert("heating_min_setpoint".into(), 0.into());
        assert_eq!(s.supply_limits(), Some((0, 105)));
        s.values.insert("heating_max_setpoint".into(), 128.into());
        assert_eq!(s.supply_limits(), None);
        s.values.insert("heating_min_setpoint".into(), 60.into());
        s.values.insert("heating_max_setpoint".into(), 50.into());
        assert_eq!(s.supply_limits(), None);
        assert_eq!(whole_supply(105.0), Some(105));
        assert_eq!(whole_supply(105.5), None);
        assert_eq!(whole_supply(128.0), None);
    }

    #[test]
    fn all_native_fields_are_mapped() {
        assert_eq!(METRICS.iter().filter(|m| m.event == DIAG && !m.native.is_empty()).count(), 23);
        assert_eq!(METRICS.iter().filter(|m| m.event == INFO && !m.native.is_empty()).count(), 20);
        assert_eq!(METRICS.iter().filter(|m| m.event == COUNTERS && !m.native.is_empty()).count(), 10);
        let mut s = Samples::default();
        for event in [DIAG, INFO, COUNTERS] {
            let metrics: Vec<_> = METRICS.iter().filter(|m| m.event == event && !m.native.is_empty()).collect();
            let names: Vec<_> = metrics
                .iter()
                .map(|m| {
                    (
                        m.native,
                        match m.kind {
                            Kind::Decimal => "decimal",
                            Kind::Boolean => "boolean",
                            _ => "integer",
                        },
                    )
                })
                .collect();
            let data: Vec<_> = metrics
                .iter()
                .map(|m| match m.kind {
                    Kind::Timestamp => T.to_string(),
                    Kind::Decimal => "12.5".into(),
                    Kind::Boolean => "true".into(),
                    _ => "1".into(),
                })
                .collect();
            s.line(&header(event, &names), T);
            s.line(&format!("2026-11-30T00:53:20 {event} {}", data.join(" ")), T);
        }
        let v = s.snapshot(T);
        assert!(v.reported && v.online);
        for metric in METRICS.iter().filter(|m| [DIAG, INFO, COUNTERS].contains(&m.event)) {
            assert!(!v.values[metric.key].is_null(), "{}", metric.key);
        }
        assert_eq!(v.values["temperature_difference"], 0);
        assert_eq!(v.values["burner_hours"], 1);
    }

    #[test]
    fn measurement_time_controls_freshness_but_counters_and_info_survive() {
        let mut s = Samples::default();
        s.line(
            &header(
                DIAG,
                &[
                    ("BoilerReturnWaterInTemp", "decimal"),
                    ("Timestamp", "integer"),
                    ("SourceOn", "integer"),
                    ("BoilerSupplyWaterOutTemp", "decimal"),
                    ("OEMFaultCode", "integer"),
                ],
            ),
            T,
        );
        s.line(&format!("2026-11-30T00:53:20 {DIAG} 41.25 {T} 1 52.125 255"), T);
        s.line(&header(INFO, &[("OpenThermCapable", "boolean"), ("ModulationCapable", "integer")]), T);
        s.line(&format!("2026-11-30T00:53:20 {INFO} true 1"), T);
        s.line(&header(COUNTERS, &[("BurnerOperationHours", "integer")]), T);
        s.line(&format!("2026-11-30T00:53:20 {COUNTERS} 512"), T);
        let v = s.snapshot(T);
        assert!(v.online && v.reported);
        assert_eq!(v.values["flow_temperature"], json!(52.13));
        assert_eq!(v.values["temperature_difference"], json!(10.88));
        assert_eq!(v.values["flame"], true);
        assert!(v.values["oem_fault_code"].is_null());
        assert!(v.values["pressure"].is_null());
        let stale = s.snapshot(T + STALE);
        assert!(!stale.online && stale.reported);
        assert!(stale.values["flame"].is_null());
        assert_eq!(stale.values["burner_hours"], 512);
        assert_eq!(stale.values["modulation_capable"], true);
        assert_eq!(stale.values["diagnostics_updated"], iso_time(T));
    }

    #[test]
    fn rejects_wrong_layout_future_and_out_of_order_records() {
        let mut s = Samples::default();
        let fields = &[("Timestamp", "integer"), ("SourceOn", "integer")];
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        assert!(!s.snapshot(T).reported, "headerless record is not guessed");
        s.line(&header(DIAG, fields), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        for t in [T - 1, T + FUTURE + 1] {
            s.line(&format!("2026-11-30T00:53:20 {DIAG} {t} 0"), T);
        }
        s.line(&format!("2026-11-30T00:53:20 %{DIAG} garbage"), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 0"), T);
        assert_eq!(s.snapshot(T).values["flame"], true);
        s.line(&header(DIAG, &[("Timestamp", "integer"), ("SourceOn", "decimal")]), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        assert!(!s.snapshot(T).online);
        assert!(s.snapshot(T).values["flame"].is_null());
        s.line(&header(DIAG, fields), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 0"), T);
        assert_eq!(s.snapshot(T).values["flame"], false);
    }

    #[test]
    fn a_newer_non_opentherm_report_clears_live_telemetry() {
        let mut s = Samples::default();
        s.line(&header(DIAG, &[("Timestamp", "integer"), ("SourceOn", "integer")]), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        s.line(&header(INFO, &[("OpenThermCapable", "boolean")]), T);
        s.line(&format!("2026-11-30T00:53:21 {INFO} false"), T + 1);
        let view = s.snapshot(T + 1);
        assert!(view.reported && !view.online);
        assert!(view.values["flame"].is_null());
        s.line(&format!("2026-11-30T00:53:22 {DIAG} {} 0", T + 2), T + 2);
        assert!(s.snapshot(T + 2).online);
    }

    #[test]
    fn control_without_a_boiler_does_not_discover_one() {
        let mut s = Samples::default();
        s.line(&header(CONTROL, &[("ControllerName", "string"), ("BoilerSetPoint", "decimal")]), T);
        s.line(&format!("2026-11-30T00:53:20 {CONTROL} \"True Radiant\" 48"), T);
        assert!(!s.snapshot(T).reported);
        s.line(&header(INFO, &[("OpenThermCapable", "boolean")]), T);
        s.line(&format!("2026-11-30T00:53:20 {INFO} true"), T);
        assert!(s.snapshot(T).reported);
        assert!(!s.snapshot(T).online);
        assert_eq!(s.snapshot(T).values["requested_flow_temperature"], 48);
    }
}
