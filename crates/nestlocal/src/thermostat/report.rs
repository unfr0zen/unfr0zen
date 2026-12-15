//! How far the unit's own readings move before they are reported. They
//! change by hundredths every few minutes, and each report costs radio
//! time on a unit that may run on its battery: the battery goes out on a
//! whole percent's change or on crossing into low or critical, which can
//! fall inside one percent, a temperature on 0.1 °C and the humidity on 1 %,
//! each counted from the value last reported, so a slow drift still goes
//! out once it adds up. Every other field goes out on any change.

use serde_json::Value;

use crate::cloud::json::{number, Fields};

/// The fields these steps apply to, under the names the buckets and the
/// state give them.
pub const READINGS: [&str; 5] =
    ["battery_level", "current_temperature", "backplate_temperature", "external_temperature", "current_humidity"];

/// Whether `field` moved from `before` to `after` enough to report.
pub fn moved(field: &str, before: Option<&Value>, after: Option<&Value>) -> bool {
    let step = match field {
        "battery_level" => {
            use crate::system::power::{charge, percent};
            let level = |v| number(v).map(|volts| (percent(volts), charge(volts)));
            return match (level(before), level(after)) {
                (Some(b), Some(a)) => b != a,
                _ => before != after,
            };
        }
        "current_temperature" | "backplate_temperature" | "external_temperature" => 0.1,
        "current_humidity" => 1.0,
        _ => return before != after,
    };
    match (number(before), number(after)) {
        // The margin keeps 20.0 to 20.1, which f64 makes 0.0999…, a step.
        (Some(b), Some(a)) => (a - b).abs() >= step - 1e-6,
        _ => before != after,
    }
}

/// Whether anything in `after` moved enough from `before` to report.
pub fn differs(before: &Fields, after: &Fields) -> bool {
    before.keys().chain(after.keys()).any(|k| moved(k, before.get(k), after.get(k)))
}

/// `after`, with each reading that did not move enough back at its value
/// in `before`: what was last reported of it.
pub fn held(before: &Fields, after: &Fields) -> Fields {
    let mut held = after.clone();
    for field in READINGS {
        if !moved(field, before.get(field), after.get(field)) {
            match before.get(field) {
                Some(v) => held.insert(field.into(), v.clone()),
                None => held.remove(field),
            };
        }
    }
    held
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;
    use serde_json::json;

    #[test]
    fn readings_move_by_their_step_and_everything_else_on_any_change() {
        let m = |field, b: Value, a: Value| moved(field, Some(&b), Some(&a));
        assert!(!m("backplate_temperature", json!(22.137), json!(22.21)));
        assert!(m("backplate_temperature", json!(22.137), json!(22.237)));
        assert!(m("current_temperature", json!(20.0), json!(20.1)), "0.1 exactly");
        assert!(m("current_temperature", json!(20.1), json!(20.0)), "down too");
        assert!(!m("external_temperature", json!(20.0), json!(20.05)));
        assert!(!m("current_humidity", json!(41.4), json!(42.2)));
        assert!(m("current_humidity", json!(41), json!(42)));
        // 4 mV a percent: 3.7 V and 3.701 V are 50 %, 3.705 V 51 %.
        assert!(!m("battery_level", json!(3.7), json!(3.701)));
        assert!(m("battery_level", json!(3.7), json!(3.705)));
        assert!(!m("battery_level", json!(3.92), json!(3.95)), "full either way");
        // 25 % and 0 % either side of the low and critical thresholds.
        assert!(m("battery_level", json!(3.6001), json!(3.5999)), "low");
        assert!(m("battery_level", json!(3.5001), json!(3.4999)), "critical");
        assert!(m("battery_level", json!(3.5999), json!(3.6001)), "no longer low");
        assert!(m("target_temperature", json!(20.0), json!(20.01)), "not a reading");
        assert!(m("current_temperature", Value::Null, json!(20.0)), "a first value");
        assert!(moved("current_humidity", None, Some(&json!(40))));
        assert!(!moved("current_humidity", None, None));
    }

    #[test]
    fn a_drift_goes_out_once_it_adds_up_from_what_was_reported() {
        let reported = fields! {"backplate_temperature" => 22.0, "mode" => "heat"};
        let mut now = reported.clone();
        for t in [22.03, 22.06, 22.09] {
            now.insert("backplate_temperature".into(), json!(t));
            assert!(!differs(&reported, &now), "{t}");
            assert_eq!(held(&reported, &now), reported);
        }
        now.insert("backplate_temperature".into(), json!(22.12));
        assert!(differs(&reported, &now));
        assert_eq!(held(&reported, &now), now);
        now.insert("mode".into(), json!("cool"));
        now.insert("backplate_temperature".into(), json!(22.01));
        assert!(differs(&reported, &now), "another field");
        assert_eq!(held(&reported, &now)["backplate_temperature"], json!(22.0), "the reading stays as reported");
    }
}
