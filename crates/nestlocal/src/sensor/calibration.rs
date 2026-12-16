//! The backplate's calibration offset. Nest's software has none, so
//! nestlocal corrects the backplate's own reading (the device bucket's
//! backplate_temperature, what the unit shows while the backplate regulates)
//! and hands it to nlclient through the stand-in sensor (mod.rs), which
//! nlclient then shows and regulates from. A fresh thermometer reading comes
//! first: the offset is the backplate's alone. A paired Nest Temperature
//! Sensor, or the backplate chosen on the unit's Sensors menu, stays chosen.
//! The offset is kept with the sensor's identity.

use std::ops::RangeInclusive;
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::Sensor;
use crate::cloud::store::Store;
use crate::logf;

/// The offsets taken, 0.1 °C.
pub const RANGE: RangeInclusive<i16> = -50..=50;
pub const RANGE_ERROR: &str = "expected a calibration, -5-5 °C in steps of 0.1";
/// How often the corrected reading is taken again when the backplate's has
/// not changed, so that it stays fresh (the sensor's -external-temperature-timeout).
const REFRESH: Duration = super::REPEAT;

/// What a new backplate reading did to the calibration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Same,
    /// The corrected reading changed.
    Moved,
    /// The first corrected reading; with whether a fresh thermometer
    /// reading carries on meanwhile.
    Started {
        thermometer: bool,
    },
    /// The offset went to 0.
    Stopped {
        thermometer: bool,
    },
}

/// An offset in °C, as MQTT and Zigbee's converter give it, in 0.1 °C.
pub fn parse(arg: &str) -> Result<i16, String> {
    let celsius = arg.trim().parse::<f64>().map_err(|_| RANGE_ERROR)?;
    let tenths = (celsius * 10.0).round();
    if !celsius.is_finite() || (celsius * 10.0 - tenths).abs() > 1e-6 || !(-50.0..=50.0).contains(&tenths) {
        return Err(RANGE_ERROR.into());
    }
    Ok(tenths as i16)
}

/// The backplate's reading now, corrected, to the sensor; nlclient chooses
/// the sensor when the calibration starts and the backplate when it ends,
/// unless a fresh thermometer reading carries on.
pub fn apply(sensor: &Sensor, store: &Store, serial: &str) {
    let device = store.get(&format!("device.{serial}"));
    let backplate = device.as_ref().and_then(|o| o.shown().get("backplate_temperature")?.as_f64());
    if sensor.offset() != 0 && backplate.is_none() {
        return;
    }
    match sensor.calibrate(backplate) {
        Step::Started { thermometer } => {
            logf!("temperature calibration: {:+.1} °C", f64::from(sensor.offset()) / 10.0);
            if !thermometer {
                sensor.select_when_ready(store, serial);
            }
        }
        Step::Stopped { thermometer } => {
            logf!("temperature calibration: off");
            if !thermometer {
                super::choose(store, serial, &sensor.bucket, false);
            }
        }
        Step::Same | Step::Moved => {}
    }
}

/// Keeps the corrected reading with the backplate's, and fresh.
pub fn start(sensor: &Arc<Sensor>, store: &Arc<Store>, serial: &str) {
    let key = format!("device.{serial}");
    let (weak_sensor, weak_store, owner) = (Arc::downgrade(sensor), Arc::downgrade(store), serial.to_string());
    store.watch(move |object| {
        if object.key == key {
            if let (Some(sensor), Some(store)) = (weak_sensor.upgrade(), weak_store.upgrade()) {
                apply(&sensor, &store, &owner);
            }
        }
    });
    let (sensor, store, serial): (Weak<Sensor>, Weak<Store>, String) =
        (Arc::downgrade(sensor), Arc::downgrade(store), serial.to_string());
    let _ = std::thread::Builder::new().name("calibration".into()).spawn(move || loop {
        let (Some(sensor), Some(store)) = (sensor.upgrade(), store.upgrade()) else { return };
        apply(&sensor, &store, &serial);
        drop((sensor, store));
        std::thread::sleep(REFRESH);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::store::tests::temp_store;
    use crate::fields;
    use crate::sensor::{boot_time, ensure_buckets, selected};
    use serde_json::{json, Value};

    fn sensor(name: &str) -> (Arc<Sensor>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("nestlocal-calibration-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sensor.json");
        (Sensor::open(&path, "S", &dir.join("none"), Duration::from_secs(1800)).unwrap(), path)
    }

    fn unit(sensor: &Sensor, backplate: f64) -> Arc<Store> {
        let store = temp_store();
        store.merge("link.S", &fields! {"structure" => "structure.home"}, 0, 0, false);
        store.merge("structure.home", &fields! {"swarm" => Vec::<Value>::new()}, 0, 0, false);
        store.merge("device.S", &fields! {"backplate_temperature" => backplate}, 0, 0, false);
        ensure_buckets(&store, "S", &sensor.bucket, None);
        store
    }

    #[test]
    fn offsets_are_tenths_within_five_degrees() {
        assert_eq!(parse("-1.5"), Ok(-15));
        assert_eq!(parse("0"), Ok(0));
        assert_eq!(parse("5"), Ok(50));
        assert_eq!(parse(" 0.3 "), Ok(3));
        for bad in ["5.1", "-5.1", "0.25", "nan", "inf", "", "one"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let (sensor, _) = sensor("range");
        assert!(sensor.set_offset(51).is_err());
        assert_eq!(sensor.offset(), 0);
    }

    #[test]
    fn the_offset_is_kept_with_the_identity() {
        let (sensor, path) = sensor("kept");
        sensor.set_offset(-12).unwrap();
        let id = sensor.id();
        drop(sensor);
        let again = Sensor::open(&path, "S", &path.with_file_name("none"), Duration::from_secs(1800)).unwrap();
        assert_eq!((again.offset(), again.id()), (-12, id));
        let identity: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(identity["offset"], json!(-12));
    }

    #[test]
    fn an_identity_from_before_the_offset_reads_as_none() {
        let (sensor, path) = sensor("older");
        let mut identity: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        identity.as_object_mut().unwrap().remove("offset");
        std::fs::write(&path, identity.to_string()).unwrap();
        drop(sensor);
        let again = Sensor::open(&path, "S", &path.with_file_name("none"), Duration::from_secs(1800)).unwrap();
        assert_eq!(again.offset(), 0);
    }

    #[test]
    fn the_corrected_backplate_goes_out_and_the_sensor_is_chosen() {
        let (sensor, _) = sensor("start");
        let store = unit(&sensor, 21.04);
        apply(&sensor, &store, "S");
        assert!(!sensor.has_reading(), "no offset, no reading");
        assert!(!selected(&store, "S", &sensor.bucket));

        sensor.set_offset(-10).unwrap();
        apply(&sensor, &store, "S");
        assert!(selected(&store, "S", &sensor.bucket), "the sensor regulates");
        let now = boot_time();
        let report = sensor.next_report(now).expect("the corrected reading goes out at once");
        assert_eq!(sensor.state.lock().unwrap().calibration.map(|(t, _)| t), Some(200));
        assert_eq!(sensor.source(), "backplate", "the corrected backplate is the backplate");
        assert_eq!(sensor.reading(), None, "no thermometer reading");
        assert_eq!(sensor.calibrated_reading(), Some(20.0));
        assert!(sensor.next_report(now + Duration::from_secs(1)).is_none(), "the same reading waits a minute");

        store.merge("device.S", &fields! {"backplate_temperature" => 21.52}, 0, 0, false);
        apply(&sensor, &store, "S");
        let moved = sensor.next_report(now + Duration::from_secs(2)).expect("a new reading goes out at once");
        assert_ne!(report, moved);
        assert_eq!(sensor.calibrated_reading(), Some(20.5));
    }

    #[test]
    fn a_fresh_thermometer_reading_comes_first() {
        let (sensor, _) = sensor("thermometer");
        let store = unit(&sensor, 21.0);
        sensor.set(19.0).unwrap();
        sensor.set_offset(10).unwrap();
        apply(&sensor, &store, "S");
        let now = boot_time();
        sensor.next_report(now).unwrap();
        assert_eq!(sensor.source(), "external");
        assert_eq!(sensor.calibrated_reading(), None);
        let state = sensor.state.lock().unwrap();
        assert_eq!(sensor.beacon_reading(&state, now), Some((190, false)));
        let stale = now + Duration::from_secs(1801);
        assert_eq!(sensor.beacon_reading(&state, stale), None, "the calibration is as old");
    }

    #[test]
    fn a_stale_thermometer_reading_gives_way_to_the_calibration() {
        let (sensor, _) = sensor("stale");
        let store = unit(&sensor, 21.0);
        sensor.set(19.0).unwrap();
        sensor.set_offset(10).unwrap();
        apply(&sensor, &store, "S");
        let mut state = sensor.state.lock().unwrap();
        // Past the thermometer's timeout, with the calibration taken again
        // meanwhile, as its refresh does.
        let later = state.reading.unwrap().1 + Duration::from_secs(1801);
        state.calibration = state.calibration.map(|(tenths, _)| (tenths, later));
        assert_eq!(sensor.beacon_reading(&state, later), Some((220, true)));
    }

    #[test]
    fn an_offset_of_zero_hands_back_to_the_backplate() {
        let (sensor, _) = sensor("stop");
        let store = unit(&sensor, 21.0);
        sensor.set_offset(5).unwrap();
        apply(&sensor, &store, "S");
        assert!(selected(&store, "S", &sensor.bucket));
        sensor.next_report(boot_time()).unwrap();
        sensor.set_offset(0).unwrap();
        apply(&sensor, &store, "S");
        assert!(!selected(&store, "S", &sensor.bucket), "nlclient goes back to the backplate at once");
        assert!(!sensor.has_reading());
        assert!(sensor.next_report(boot_time() + Duration::from_secs(60)).is_none(), "no echo of the unit");
    }

    #[test]
    fn the_backplate_chosen_on_the_unit_stays() {
        let (sensor, _) = sensor("backplate");
        let store = unit(&sensor, 21.0);
        let _ = store.update("rcs_settings.S", 0, 0, false, |_, o| {
            o.backplate_selected = true;
            Ok(())
        });
        sensor.set_offset(5).unwrap();
        apply(&sensor, &store, "S");
        assert!(!selected(&store, "S", &sensor.bucket));
    }

    #[test]
    fn a_missing_backplate_reading_keeps_the_calibration() {
        let (sensor, _) = sensor("missing");
        let store = unit(&sensor, 21.0);
        sensor.set_offset(5).unwrap();
        apply(&sensor, &store, "S");
        let _ = store.update("device.S", 0, 0, false, |_, o| {
            o.value.remove("backplate_temperature");
            Ok(())
        });
        apply(&sensor, &store, "S");
        assert!(sensor.has_reading());
        assert!(selected(&store, "S", &sensor.bucket));
    }

    #[test]
    fn a_backplate_change_takes_a_new_reading() {
        let (sensor, _) = sensor("watch");
        let store = unit(&sensor, 21.0);
        sensor.set_offset(-5).unwrap();
        start(&sensor, &store, "S");
        crate::thermostat::bridge::tests::eventually(|| sensor.has_reading());
        store.merge("device.S", &fields! {"backplate_temperature" => 23.0}, 0, 0, false);
        crate::thermostat::bridge::tests::eventually(|| {
            sensor.state.lock().unwrap().calibration.map(|(t, _)| t) == Some(225)
        });
    }
}
