//! The last change of the unit's targets: where it came from, by how much
//! and when, kept with the shared bucket so a restart keeps it.
//!
//! nestlocal's own writes (MQTT, Matter and Zigbee commands, and resuming the
//! week for one) are external. A change the unit makes itself is the
//! schedule's when it follows one of the running week's transitions to that
//! transition's target, and a manual one (its dial or screen) otherwise. A
//! timed hold expiring resumes the week: the schedule's too.

use crate::cloud::json::{number, Fields};
use crate::cloud::store::Object;
use serde::{Deserialize, Serialize};

/// Where a change came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Manual,
    Schedule,
    External,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Schedule => "schedule",
            Self::External => "external",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub source: Source,
    /// The new target less the previous one, in hundredths of a degree.
    pub amount: i16,
    /// Unix seconds.
    pub at: i64,
}

/// The shared bucket's targets, in the order a change is reported from.
const TARGETS: [&str; 3] = ["target_temperature", "target_temperature_low", "target_temperature_high"];

/// The least change taken for a move: the unit's targets are whole halves
/// of a degree or Fahrenheit degrees, and its rounding moves them less.
const STEP: f64 = 0.05;

/// How long after a transition of the running week the unit's change to its
/// target is taken for the schedule's.
const TRANSITION_WINDOW: i64 = 10 * 60;

fn moved(before: Option<f64>, after: Option<f64>) -> Option<f64> {
    let delta = after? - before?;
    (delta.abs() >= STEP).then_some(delta)
}

/// The change of the first target that moved from `before` to `after`.
pub fn amount(before: &Fields, after: &Fields) -> Option<i16> {
    TARGETS.iter().find_map(|t| {
        let delta = moved(number(before.get(*t)), number(after.get(*t)))?;
        Some((delta * 100.0).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16)
    })
}

/// Records on `shared` a change of its targets from `before`, if one moved.
pub fn record(before: &Fields, shared: &mut Object, source: Source, now: i64) {
    if let Some(amount) = amount(before, &shared.value) {
        shared.setpoint_change = Some(Change { source, amount, at: now });
    }
}

/// Where a change the unit made itself to `after` came from: the schedule
/// when the running `week` had a transition within the window before `now`
/// and every target it sets is the one the unit now has.
pub fn of_unit(week: Option<&Fields>, after: &Fields, now: i64) -> Source {
    let Some(week) = week else { return Source::Manual };
    let due = crate::thermostat::schedule_control::due_target(week, now);
    let transition =
        !due.is_empty() && due != crate::thermostat::schedule_control::due_target(week, now - TRANSITION_WINDOW);
    let followed = due
        .iter()
        .all(|(t, v)| matches!((number(Some(v)), number(after.get(t))), (Some(a), Some(b)) if (a - b).abs() < STEP));
    if transition && followed {
        Source::Schedule
    } else {
        Source::Manual
    }
}

/// Records the change a store write made to a shared bucket, from `source`
/// given its new value, unless the write recorded one itself.
pub fn on_write(old: &Object, o: &mut Object, source: impl FnOnce(&Fields) -> Source, now: i64) {
    if o.key.starts_with("shared.") && old.setpoint_change == o.setpoint_change {
        let source = source(&o.value);
        record(&old.value, o, source, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;
    use chrono::TimeZone;

    fn at(hour: u32, minute: u32) -> i64 {
        chrono::Local.with_ymd_and_hms(2026, 6, 3, hour, minute, 0).earliest().unwrap().timestamp()
    }

    fn week() -> Fields {
        let day = serde_json::json!({
            "0": {"time": 25200, "temp": 21.0, "type": "HEAT", "entry_type": "setpoint"},
            "1": {"time": 79200, "temp": 17.0, "type": "HEAT", "entry_type": "setpoint"},
        });
        let days: serde_json::Map<_, _> = (0..7).map(|d| (d.to_string(), day.clone())).collect();
        fields! {"schedule_mode" => "HEAT", "days" => serde_json::Value::Object(days)}
    }

    #[test]
    fn the_amount_is_the_first_moved_target_in_hundredths() {
        let before = fields! {"target_temperature" => 20.0, "target_temperature_low" => 18.0};
        assert_eq!(
            amount(&before, &fields! {"target_temperature" => 21.5, "target_temperature_low" => 18.0}),
            Some(150)
        );
        assert_eq!(
            amount(&before, &fields! {"target_temperature" => 20.0, "target_temperature_low" => 17.5}),
            Some(-50)
        );
        assert_eq!(amount(&before, &fields! {"target_temperature" => 20.01, "target_temperature_low" => 18.0}), None);
        assert_eq!(amount(&before, &fields! {"target_temperature_low" => 18.0}), None, "a target gone is no change");
    }

    #[test]
    fn the_unit_following_a_transition_is_the_schedule_and_anything_else_manual() {
        let week = week();
        let scheduled = fields! {"target_temperature" => 21.0};
        assert_eq!(of_unit(Some(&week), &scheduled, at(7, 1)), Source::Schedule);
        assert_eq!(of_unit(Some(&week), &scheduled, at(7, 9)), Source::Schedule);
        assert_eq!(of_unit(Some(&week), &scheduled, at(7, 30)), Source::Manual, "long after the transition");
        assert_eq!(of_unit(Some(&week), &fields! {"target_temperature" => 22.0}, at(7, 1)), Source::Manual);
        assert_eq!(of_unit(Some(&week), &fields! {"target_temperature" => 17.0}, at(22, 0)), Source::Schedule);
        assert_eq!(of_unit(None, &scheduled, at(7, 1)), Source::Manual, "no week");
        let suspended =
            fields! {"schedule_mode" => "HEAT", "days" => crate::thermostat::schedule_control::empty_days()};
        assert_eq!(of_unit(Some(&suspended), &scheduled, at(7, 1)), Source::Manual, "a suspended week runs nothing");
    }

    fn change(b: &crate::thermostat::bridge::Bridge) -> Option<Change> {
        b.store.get("shared.S").unwrap().setpoint_change
    }

    #[test]
    fn commands_are_external_and_the_dial_manual_echoes_aside() {
        let b = crate::thermostat::bridge::tests::test_bridge();
        b.store.merge(
            "shared.S",
            &fields! {"target_temperature_type" => "heat", "target_temperature" => 20.0},
            0,
            0,
            true,
        );
        assert_eq!(change(&b), None, "the first report is no change");
        b.apply("mqtt", "target", "21.5").unwrap();
        let external = change(&b).unwrap();
        assert_eq!((external.source, external.amount), (Source::External, 150));
        b.store.merge(
            "shared.S",
            &fields! {"target_temperature" => 21.5, "target_change_pending" => false},
            0,
            0,
            true,
        );
        assert_eq!(change(&b), Some(external), "the unit taking it is no change of its own");
        b.store.merge("shared.S", &fields! {"target_temperature" => 21.0}, 0, 0, true);
        let manual = change(&b).unwrap();
        assert_eq!((manual.source, manual.amount), (Source::Manual, -50));
        let state = b.state(&Fields::new(), &b.store.get("shared.S").unwrap().value);
        assert_eq!(state["setpoint_change_source"], "manual");
        assert_eq!(state["setpoint_change_amount"], -0.5);
        assert_eq!(state["setpoint_change_time"], manual.at);
    }
}
