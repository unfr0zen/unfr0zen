//! What the unit's front sensors saw, as nlclient logs them to its event log
//! (times UTC): motion, someone coming close, and the light. Where the unit
//! reports occupancy to the service, each 30-second slot with motion is a
//! line, when logged then when detected:
//!
//!   2026-11-10T00:40:48 RealTimeOccupancy 2026-11-10T00:40:45
//!
//! Every generation also logs its sensors' readings in five-minute buckets, a
//! bucket a line, each type's columns named by a schema line before its first
//! bucket:
//!
//!   2026-11-29T12:55:55 %BufferedPassiveInfrared { "fields": [{"name":"bucketTime",...},
//!       {"name":"threshold",...}, {"name":"max",...}]}
//!   2026-11-29T12:55:55 BufferedPassiveInfrared 2026-11-29T12:55:55 100 1000
//!
//! - BufferedPassiveInfrared (the far PIR) and BufferedNearPir: a bucket whose
//!   max is over its threshold is motion at its bucketTime.
//! - BufferedProximity: a bucket whose maxChannelN is over its
//!   thresholdChannelN, on any channel, is someone close at its bucketTime.
//! - BufferedAmbientLightSensor: its maxCalibrated is the light reading, the
//!   brightest of the bucket, which light.rs makes lux.
//!
//! The unit is occupied until HOLD after the last motion, and approached
//! until HOLD after someone was last close (only the gen 1 has a proximity
//! sensor, device::Device::proximity). nlclient writes the buckets in
//! batches, minutes after their bucketTime (about every 20 minutes on a unit
//! that sleeps), so what is read is that late.

use std::collections::HashMap;
use std::sync::Mutex;

/// How long a detection keeps the unit occupied, or approached, seconds.
pub const HOLD: i64 = 15 * 60;
/// The buffered motion readings.
const MOTION: [&str; 2] = ["BufferedPassiveInfrared", "BufferedNearPir"];
const PROXIMITY: &str = "BufferedProximity";
const LIGHT: &str = "BufferedAmbientLightSensor";

type Watcher = Box<dyn Fn() + Send + Sync>;

/// What the sensors show, as of a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub occupied: bool,
    pub approached: bool,
    /// The last motion, seconds since 1970.
    pub last_motion: Option<i64>,
    /// The last time someone was close, seconds since 1970.
    pub last_approach: Option<i64>,
    /// The light sensor's reading (light.rs).
    pub light: Option<u32>,
}

/// One line's reading, at its bucketTime (seconds since 1970).
#[derive(Debug, PartialEq)]
enum Logged {
    Motion(i64),
    Approach(i64),
    Light(i64, u32),
}

#[derive(Default)]
pub struct Occupancy {
    motion: Mutex<Option<i64>>,
    approach: Mutex<Option<i64>>,
    /// The latest bucket's light: its bucketTime and reading.
    light: Mutex<Option<(i64, u32)>>,
    /// Each buffer type's column names, from its schema line.
    columns: Mutex<HashMap<String, Vec<String>>>,
    /// What the watchers were last told.
    shown: Mutex<Seen>,
    watchers: Mutex<Vec<Watcher>>,
}

impl Occupancy {
    /// Whether the last motion is under HOLD old.
    pub fn occupied(&self) -> bool {
        self.seen().occupied
    }

    /// What the sensors show now.
    pub fn seen(&self) -> Seen {
        self.seen_at(chrono::Utc::now().timestamp())
    }

    fn seen_at(&self, now: i64) -> Seen {
        let recent = |t: Option<i64>| t.is_some_and(|t| now - t < HOLD);
        let last_motion = *self.motion.lock().unwrap();
        let last_approach = *self.approach.lock().unwrap();
        Seen {
            occupied: recent(last_motion),
            approached: recent(last_approach),
            last_motion,
            last_approach,
            light: self.light.lock().unwrap().map(|(_, reading)| reading),
        }
    }

    /// Motion at t, seconds since 1970, as a log line would give.
    #[cfg(test)]
    pub fn detected(&self, t: i64) {
        *self.motion.lock().unwrap() = Some(t);
    }

    /// Someone close at t, and the light, as log lines would give.
    #[cfg(test)]
    pub fn sensed(&self, approach: Option<i64>, light: Option<u32>) {
        *self.approach.lock().unwrap() = approach;
        *self.light.lock().unwrap() = light.map(|l| (0, l));
    }

    /// Calls f whenever what the sensors show changes: occupied or
    /// approached, a newer detection, or the light past its step.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }

    /// Takes an event log line: a schema line names a buffer's columns, and a
    /// reading later than the last moves it.
    fn line(&self, line: &str) {
        if let Some((kind, names)) = schema(line) {
            self.columns.lock().unwrap().insert(kind, names);
            return;
        }
        let later = |last: &Mutex<Option<i64>>, t: i64| {
            let mut last = last.lock().unwrap();
            if last.is_none_or(|l| t > l) {
                *last = Some(t);
            }
        };
        match reading(line, &self.columns.lock().unwrap()) {
            Some(Logged::Motion(t)) => later(&self.motion, t),
            Some(Logged::Approach(t)) => later(&self.approach, t),
            Some(Logged::Light(t, reading)) => {
                let mut light = self.light.lock().unwrap();
                if light.is_none_or(|(l, _)| t >= l) {
                    *light = Some((t, reading));
                }
            }
            None => {}
        }
    }

    /// Tells the watchers when what the sensors show has changed, as of now.
    fn update(&self, now: i64) {
        let seen = self.seen_at(now);
        let changed = {
            let mut shown = self.shown.lock().unwrap();
            let changed = Seen { light: shown.light, ..seen } != *shown || light_moved(shown.light, seen.light);
            if changed {
                *shown = seen;
            }
            changed
        };
        if changed {
            for w in self.watchers.lock().unwrap().iter() {
                w();
            }
        }
    }
}

/// Lux as the Illuminance Measurement cluster's MeasuredValue, Zigbee's and
/// Matter's: 10000 log10(lux) + 1, from 1 (1 lx) to 0xFFFE; 0 is under 1 lx,
/// too dark to measure.
pub fn measured_illuminance(lux: f64) -> u16 {
    if lux < 1.0 {
        return 0;
    }
    (10000.0 * lux.log10() + 1.0).round().min(f64::from(0xFFFE)) as u16
}

/// Whether the light reading moved enough to tell of: to or from none, or by
/// a tenth of the brighter reading.
pub fn light_moved(before: Option<u32>, after: Option<u32>) -> bool {
    match (before, after) {
        (Some(b), Some(a)) => b.abs_diff(a) * 10 >= b.max(a) && a != b,
        (b, a) => b != a,
    }
}

/// A buffer's schema line: its type and its column names.
fn schema(line: &str) -> Option<(String, Vec<String>)> {
    let (_logged, rest) = line.split_once(' ')?;
    let (kind, json) = rest.strip_prefix('%')?.split_once(' ')?;
    if !MOTION.contains(&kind) && kind != PROXIMITY && kind != LIGHT {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(json).ok()?;
    let names = json["fields"].as_array()?.iter().filter_map(|f| f["name"].as_str().map(String::from)).collect();
    Some((kind.to_string(), names))
}

/// A line's reading: a RealTimeOccupancy line's motion, or a buffer
/// bucket's motion, approach or light.
fn reading(line: &str, columns: &HashMap<String, Vec<String>>) -> Option<Logged> {
    let mut words = line.split_whitespace();
    let _logged = words.next()?;
    let kind = words.next()?;
    let values: Vec<&str> = words.collect();
    let time = |text: &str| {
        let t = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()?;
        Some(t.and_utc().timestamp())
    };
    if kind == "RealTimeOccupancy" {
        return time(values.first()?).map(Logged::Motion);
    }
    let names = columns.get(kind)?;
    let column = |name: &str| values.get(names.iter().position(|n| n == name)?).copied();
    let number = |name: &str| column(name)?.parse::<i64>().ok();
    let at = time(column("bucketTime")?)?;
    let over = |max: &str, threshold: &str| Some(number(max)? > number(threshold)?);
    if MOTION.contains(&kind) {
        over("max", "threshold")?.then_some(Logged::Motion(at))
    } else if kind == PROXIMITY {
        let channels = names.iter().filter_map(|n| n.strip_prefix("maxChannel"));
        let close = channels.filter_map(|c| over(&format!("maxChannel{c}"), &format!("thresholdChannel{c}")));
        close.reduce(|a, b| a || b)?.then_some(Logged::Approach(at))
    } else {
        let reading = u32::try_from(number("maxCalibrated")?).ok()?;
        Some(Logged::Light(at, reading))
    }
}

impl crate::nlclient::eventlog::Reader for Occupancy {
    fn line(&self, line: &str) {
        self.line(line);
        self.update(chrono::Utc::now().timestamp());
    }

    fn tick(&self, now: i64) {
        self.update(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nlclient::eventlog::{watch, POLL};
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn motion_at(line: &str, columns: &HashMap<String, Vec<String>>) -> Option<i64> {
        match reading(line, columns) {
            Some(Logged::Motion(t)) => Some(t),
            _ => None,
        }
    }

    /// The schema lines a gen 3 on 6.5-14 logs, each type's columns in its own order.
    const SCHEMAS: [&str; 4] = [
        r#"2026-12-10T17:49:51 %BufferedPassiveInfrared { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"threshold","summarize":"first","type":"integer"},{"name":"max","summarize":"max","type":"integer"}]}"#,
        r#"2026-12-10T17:49:51 %BufferedNearPir { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"max","summarize":"max","type":"integer"},{"name":"threshold","summarize":"first","type":"integer"}]}"#,
        r#"2026-12-10T17:49:51 %BufferedProximity { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"thresholdChannel1","summarize":"first","type":"integer"},{"name":"minChannel1","summarize":"min","type":"integer"},{"name":"maxChannel1","summarize":"max","type":"integer"},{"name":"thresholdChannel2","summarize":"first","type":"integer"},{"name":"minChannel2","summarize":"min","type":"integer"},{"name":"maxChannel2","summarize":"max","type":"integer"}]}"#,
        r#"2026-12-10T17:49:51 %BufferedAmbientLightSensor { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"min","summarize":"min","type":"integer"},{"name":"max","summarize":"max","type":"integer"},{"name":"minCalibrated","summarize":"min","type":"integer"},{"name":"maxCalibrated","summarize":"max","type":"integer"}]}"#,
    ];

    fn schemas() -> Occupancy {
        let o = Occupancy::default();
        SCHEMAS.iter().for_each(|l| o.line(l));
        o
    }

    #[test]
    fn proximity_over_its_threshold_on_any_channel_is_an_approach() {
        let o = schemas();
        let columns = o.columns.lock().unwrap().clone();
        let t = 1_796_000_000; // 2026-11-30T00:53:20
        let at = |s: &str| reading(s, &columns);
        assert_eq!(at("2026-11-30T00:53:20 BufferedProximity 2026-11-30T00:53:20 500 10 30 500 10 30"), None);
        assert_eq!(at("2026-11-30T00:53:20 BufferedProximity 2026-11-30T00:53:20 500 10 500 500 10 30"), None);
        assert_eq!(
            at("2026-11-30T00:53:50 BufferedProximity 2026-11-30T00:53:20 500 10 30 500 10 900"),
            Some(Logged::Approach(t))
        );
        assert_eq!(
            at("2026-11-30T00:53:50 BufferedProximity 2026-11-30T00:53:20 500 10 501 500 10 30"),
            Some(Logged::Approach(t))
        );
        o.line("2026-11-30T00:53:50 BufferedProximity 2026-11-30T00:53:20 500 10 30 500 10 900");
        let seen = o.seen_at(t + HOLD - 1);
        assert!(seen.approached && !seen.occupied);
        assert_eq!(seen.last_approach, Some(t));
        assert!(!o.seen_at(t + HOLD).approached);
    }

    #[test]
    fn the_light_is_the_latest_buckets_brightest_calibrated_reading() {
        let o = schemas();
        assert_eq!(o.seen().light, None);
        o.line("2026-12-10T17:49:51 BufferedAmbientLightSensor 2026-12-10T17:49:51 10 100 12 140");
        assert_eq!(o.seen().light, Some(140));
        // An older bucket, as when a file is read again, changes nothing.
        o.line("2026-12-10T17:40:00 BufferedAmbientLightSensor 2026-12-10T17:40:00 1 2 1 3");
        assert_eq!(o.seen().light, Some(140));
        o.line("2026-12-10T17:55:00 BufferedAmbientLightSensor 2026-12-10T17:54:51 0 0 0 0");
        assert_eq!(o.seen().light, Some(0));
        // Garbage and negative readings are none.
        o.line("2026-12-10T17:59:00 BufferedAmbientLightSensor 2026-12-10T17:59:51 0 0 0 -1");
        o.line("2026-12-10T17:59:00 BufferedAmbientLightSensor 2026-12-10T17:59:51 0 0 0 x");
        assert_eq!(o.seen().light, Some(0));
    }

    #[test]
    fn the_light_tells_the_watchers_past_a_tenth() {
        assert!(!light_moved(Some(100), Some(100)));
        assert!(!light_moved(Some(100), Some(109)));
        assert!(light_moved(Some(100), Some(112)));
        assert!(light_moved(Some(0), Some(1)));
        assert!(light_moved(None, Some(0)) && light_moved(Some(0), None));
        let o = schemas();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        o.on_change(move || {
            c.fetch_add(1, Ordering::SeqCst);
        });
        let light = |reading: u32, minute: u32| {
            o.line(&format!(
                "2026-12-10T18:{minute:02}:00 BufferedAmbientLightSensor 2026-12-10T18:{minute:02}:00 0 0 0 {reading}"
            ));
            o.update(0);
            calls.load(Ordering::SeqCst)
        };
        assert_eq!(light(200, 0), 1);
        assert_eq!(light(205, 5), 1, "under a tenth");
        assert_eq!(light(218, 10), 1, "under a tenth of the last told");
        assert_eq!(light(223, 15), 2);
        assert_eq!(o.seen().light, Some(223));
    }

    #[test]
    fn detections_are_read_from_realtimeoccupancy_lines() {
        let none = HashMap::new();
        assert_eq!(
            motion_at("2026-11-10T00:40:48 RealTimeOccupancy 2026-11-10T00:40:45\n", &none),
            Some(1_794_271_245)
        );
        assert_eq!(motion_at("2026-11-10T00:40:48 %RealTimeOccupancy { \"fields\": [] }", &none), None);
        assert_eq!(motion_at("2026-11-10T00:40:00 BufferedPassiveInfrared 2026-11-10T00:40:00 100 1000", &none), None);
        assert_eq!(motion_at("2026-11-10T00:40:48 RealTimeOccupancy garbage", &none), None);
        assert_eq!(motion_at("", &none), None);
    }

    #[test]
    fn buffer_buckets_over_their_threshold_are_detections() {
        // As a gen 3 on 6.4-8 logs them: each type's columns in its own order.
        let o = Occupancy::default();
        o.line(r#"2026-11-29T12:55:55 %BufferedPassiveInfrared { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"threshold","summarize":"first","type":"integer"},{"name":"max","summarize":"max","type":"integer"}]}"#);
        o.line(r#"2026-11-29T12:55:55 %BufferedNearPir { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"max","summarize":"max","type":"integer"},{"name":"threshold","summarize":"first","type":"integer"}]}"#);
        let columns = o.columns.lock().unwrap().clone();
        let t = 1_796_000_000; // 2026-11-30T00:53:20
        let at = |s: &str| motion_at(s, &columns);

        // Quiet: the max at or under the threshold.
        assert_eq!(at("2026-11-30T00:53:20 BufferedPassiveInfrared 2026-11-30T00:53:20 100 100"), None);
        assert_eq!(at("2026-11-30T00:53:20 BufferedNearPir 2026-11-30T00:53:20 10 15"), None);
        // Motion.
        assert_eq!(at("2026-11-30T00:53:50 BufferedPassiveInfrared 2026-11-30T00:53:20 100 17476"), Some(t));
        assert_eq!(at("2026-11-30T00:53:50 BufferedNearPir 2026-11-30T00:53:20 100 15"), Some(t));
        // Other buffers, and buffers whose schema has not been seen.
        assert_eq!(at("2026-11-30T00:53:20 BufferedProximity 2026-11-30T00:53:20 500 10 30 500 10 30"), None);
        assert_eq!(motion_at("2026-11-30T00:53:50 BufferedNearPir 2026-11-30T00:53:20 100 15", &HashMap::new()), None);

        o.line("2026-11-30T00:53:50 BufferedPassiveInfrared 2026-11-30T00:53:20 100 1000");
        assert!(o.seen_at(t + HOLD - 1).occupied && !o.seen_at(t + HOLD).occupied);
    }

    #[test]
    fn occupied_until_the_hold_after_the_last_detection() {
        let o = Occupancy::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        o.on_change(move || {
            c.fetch_add(1, Ordering::SeqCst);
        });
        let t = 1_794_271_245;
        assert!(!o.seen_at(t).occupied);
        o.line("2026-11-10T00:40:48 RealTimeOccupancy 2026-11-10T00:40:45");
        o.update(t + 3);
        assert!(o.seen_at(t + HOLD - 1).occupied && !o.seen_at(t + HOLD).occupied);
        // An older detection, as when a file is read again, changes nothing.
        o.line("2026-11-10T00:30:00 RealTimeOccupancy 2026-11-10T00:30:00");
        o.update(t + HOLD - 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        o.update(t + HOLD);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the hold ran out");
        o.update(t + HOLD + 60);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_complete_detection_notifies_before_the_next_poll() {
        let o = Occupancy::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        o.on_change(move || {
            c.fetch_add(1, Ordering::SeqCst);
        });
        let t = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S");
        crate::nlclient::eventlog::Reader::line(&o, &format!("{t} RealTimeOccupancy {t}"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_log_is_followed_across_half_lines_and_rotation() {
        let dir = std::env::temp_dir().join(format!("nestlocal-occupancy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nlevent");
        let now = chrono::Utc::now();
        let line = |t: chrono::DateTime<chrono::Utc>| {
            let t = t.format("%Y-%m-%dT%H:%M:%S");
            format!("{t} RealTimeOccupancy {t}\n")
        };
        std::fs::write(&path, "2026-11-10T00:00:01 BufferedNearPir 2026-11-10T00:00:01 5 15\n").unwrap();
        let o = Arc::new(Occupancy::default());
        watch(vec![o.clone()], path.clone());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!o.occupied());

        // A detection, its line written in two parts.
        let full = line(now);
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&full.as_bytes()[..10]).unwrap();
        f.flush().unwrap();
        std::thread::sleep(POLL + Duration::from_millis(500));
        assert!(!o.occupied(), "half a line is not read");
        f.write_all(&full.as_bytes()[10..]).unwrap();
        f.flush().unwrap();
        std::thread::sleep(2 * POLL + Duration::from_millis(500));
        assert!(o.occupied());

        // Rotated: the file is renamed and a new one starts.
        *o.motion.lock().unwrap() = Some(now.timestamp() - HOLD - 10);
        std::fs::rename(&path, dir.join("nlevent#1")).unwrap();
        std::fs::write(&path, line(now + chrono::Duration::seconds(30))).unwrap();
        std::thread::sleep(2 * POLL + Duration::from_millis(500));
        assert_eq!(*o.motion.lock().unwrap(), Some(now.timestamp() + 30));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
