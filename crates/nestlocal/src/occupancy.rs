//! Occupancy, from the unit's motion sensors, as nlclient logs them to its
//! event log (times UTC). Where the unit reports occupancy to the service,
//! each 30-second slot with motion is a line, when logged then when detected:
//!
//!   2026-11-10T00:40:48 RealTimeOccupancy 2026-11-10T00:40:45
//!
//! Every unit also logs its PIR and near PIR readings, a bucket a line, each
//! type's columns named by a schema line before its first bucket:
//!
//!   2026-11-29T12:55:55 %BufferedPassiveInfrared { "fields": [{"name":"bucketTime",...},
//!       {"name":"threshold",...}, {"name":"max",...}]}
//!   2026-11-29T12:55:55 BufferedPassiveInfrared 2026-11-29T12:55:55 100 1000
//!
//! A bucket whose max is over its threshold is motion at its bucketTime.
//!
//! The unit is occupied until HOLD after the last detection. The log is
//! read where nlclient writes it: its uploads come about every 20 minutes.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::logf;

/// nlclient's event log, rotated by renaming: a new file takes the name.
pub const EVENT_LOG: &str = "/nestlabs/var/log/nlevent";
/// How long a detection keeps the unit occupied, seconds.
pub const HOLD: i64 = 15 * 60;
/// How often the log is read for new lines, and the hold checked.
const POLL: Duration = Duration::from_secs(2);
/// The buffered motion readings.
const BUFFERS: [&str; 2] = ["BufferedPassiveInfrared", "BufferedNearPir"];

type Watcher = Box<dyn Fn() + Send + Sync>;

/// Where a buffer line's bucketTime, threshold and max are, counted from
/// the first word after the type.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Columns {
    time: usize,
    threshold: usize,
    max: usize,
}

#[derive(Default)]
pub struct Occupancy {
    /// The last detection, seconds since 1970.
    last: Mutex<Option<i64>>,
    /// Each buffer type's columns, from its schema line.
    columns: Mutex<HashMap<String, Columns>>,
    /// What the watchers were last told.
    shown: Mutex<bool>,
    watchers: Mutex<Vec<Watcher>>,
}

impl Occupancy {
    /// Whether the last detection is under HOLD old.
    pub fn occupied(&self) -> bool {
        self.occupied_at(chrono::Utc::now().timestamp())
    }

    fn occupied_at(&self, now: i64) -> bool {
        self.last.lock().unwrap().is_some_and(|t| now - t < HOLD)
    }

    /// A detection at t, seconds since 1970, as a log line would give.
    #[cfg(test)]
    pub fn detected(&self, t: i64) {
        *self.last.lock().unwrap() = Some(t);
    }

    /// Calls f whenever occupied changes.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }

    /// Takes an event log line: a schema line names a buffer's columns, and a
    /// detection later than the last moves it.
    fn line(&self, line: &str) {
        if let Some((kind, columns)) = schema(line) {
            self.columns.lock().unwrap().insert(kind, columns);
            return;
        }
        if let Some(t) = detection(line, &self.columns.lock().unwrap()) {
            let mut last = self.last.lock().unwrap();
            if last.is_none_or(|l| t > l) {
                *last = Some(t);
            }
        }
    }

    /// Tells the watchers when occupied has changed, as of now.
    fn update(&self, now: i64) {
        let occupied = self.occupied_at(now);
        let changed = std::mem::replace(&mut *self.shown.lock().unwrap(), occupied) != occupied;
        if changed {
            for w in self.watchers.lock().unwrap().iter() {
                w();
            }
        }
    }
}

/// A buffer's schema line: its type and where its columns are.
fn schema(line: &str) -> Option<(String, Columns)> {
    let (_logged, rest) = line.split_once(' ')?;
    let (kind, json) = rest.strip_prefix('%')?.split_once(' ')?;
    if !BUFFERS.contains(&kind) {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(json).ok()?;
    let names: Vec<&str> = json["fields"].as_array()?.iter().filter_map(|f| f["name"].as_str()).collect();
    let at = |name| names.iter().position(|&n| n == name);
    Some((kind.to_string(), Columns { time: at("bucketTime")?, threshold: at("threshold")?, max: at("max")? }))
}

/// When a line's motion was detected: a RealTimeOccupancy line's, or a
/// buffer bucket's over its threshold.
fn detection(line: &str, columns: &HashMap<String, Columns>) -> Option<i64> {
    let mut words = line.split_whitespace();
    let _logged = words.next()?;
    let kind = words.next()?;
    let values: Vec<&str> = words.collect();
    let time = if kind == "RealTimeOccupancy" {
        values.first()?
    } else {
        let c = columns.get(kind)?;
        let number = |i: usize| values.get(i)?.parse::<i64>().ok();
        if number(c.max)? <= number(c.threshold)? {
            return None;
        }
        values.get(c.time)?
    };
    let t = chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(t.and_utc().timestamp())
}

/// Follows the event log on a thread of its own, from the start of the
/// current file (its detections set the state at start), into each new one.
pub fn watch(occupancy: Arc<Occupancy>, path: PathBuf) {
    std::thread::spawn(move || {
        let mut missing = false;
        loop {
            let file = match File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    if !missing {
                        logf!("occupancy: {}: {e}", path.display());
                        missing = true;
                    }
                    occupancy.update(chrono::Utc::now().timestamp());
                    std::thread::sleep(POLL);
                    continue;
                }
            };
            missing = false;
            follow(&occupancy, file, &path);
        }
    });
}

/// Reads one file of the log until it is no longer the one at path.
fn follow(occupancy: &Occupancy, file: File, path: &PathBuf) {
    let Ok(inode) = file.metadata().map(|m| m.ino()) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                occupancy.update(chrono::Utc::now().timestamp());
                std::thread::sleep(POLL);
                let position = reader.stream_position().unwrap_or(0);
                match std::fs::metadata(path) {
                    Ok(m) if m.ino() == inode && m.len() >= position => {}
                    _ => return, // rotated, or cut short: reopen
                }
            }
            Ok(_) if line.ends_with('\n') => {
                occupancy.line(&line);
                occupancy.update(chrono::Utc::now().timestamp());
            }
            // Half a line: nlclient is still writing it.
            Ok(n) => {
                let _ = reader.seek_relative(-(n as i64));
                std::thread::sleep(POLL);
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn detections_are_read_from_realtimeoccupancy_lines() {
        let none = HashMap::new();
        assert_eq!(
            detection("2026-11-10T00:40:48 RealTimeOccupancy 2026-11-10T00:40:45\n", &none),
            Some(1_794_271_245)
        );
        assert_eq!(detection("2026-11-10T00:40:48 %RealTimeOccupancy { \"fields\": [] }", &none), None);
        assert_eq!(detection("2026-11-10T00:40:00 BufferedPassiveInfrared 2026-11-10T00:40:00 100 1000", &none), None);
        assert_eq!(detection("2026-11-10T00:40:48 RealTimeOccupancy garbage", &none), None);
        assert_eq!(detection("", &none), None);
    }

    #[test]
    fn buffer_buckets_over_their_threshold_are_detections() {
        // As a gen 3 on 6.4-8 logs them: each type's columns in its own order.
        let o = Occupancy::default();
        o.line(r#"2026-11-29T12:55:55 %BufferedPassiveInfrared { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"threshold","summarize":"first","type":"integer"},{"name":"max","summarize":"max","type":"integer"}]}"#);
        o.line(r#"2026-11-29T12:55:55 %BufferedNearPir { "sampleRate": 300000, "fields": [{"name":"bucketTime","summarize":"first","type":"timestamp"},{"name":"max","summarize":"max","type":"integer"},{"name":"threshold","summarize":"first","type":"integer"}]}"#);
        let columns = o.columns.lock().unwrap().clone();
        let t = 1_796_000_000; // 2026-11-30T00:53:20
        let at = |s: &str| detection(s, &columns);

        // Quiet: the max at or under the threshold.
        assert_eq!(at("2026-11-30T00:53:20 BufferedPassiveInfrared 2026-11-30T00:53:20 100 100"), None);
        assert_eq!(at("2026-11-30T00:53:20 BufferedNearPir 2026-11-30T00:53:20 10 15"), None);
        // Motion.
        assert_eq!(at("2026-11-30T00:53:50 BufferedPassiveInfrared 2026-11-30T00:53:20 100 17476"), Some(t));
        assert_eq!(at("2026-11-30T00:53:50 BufferedNearPir 2026-11-30T00:53:20 100 15"), Some(t));
        // Other buffers, and buffers whose schema has not been seen.
        assert_eq!(at("2026-11-30T00:53:20 BufferedProximity 2026-11-30T00:53:20 500 10 30 500 10 30"), None);
        assert_eq!(detection("2026-11-30T00:53:50 BufferedNearPir 2026-11-30T00:53:20 100 15", &HashMap::new()), None);

        o.line("2026-11-30T00:53:50 BufferedPassiveInfrared 2026-11-30T00:53:20 100 1000");
        assert!(o.occupied_at(t + HOLD - 1) && !o.occupied_at(t + HOLD));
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
        assert!(!o.occupied_at(t));
        o.line("2026-11-10T00:40:48 RealTimeOccupancy 2026-11-10T00:40:45");
        o.update(t + 3);
        assert!(o.occupied_at(t + HOLD - 1) && !o.occupied_at(t + HOLD));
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
        watch(o.clone(), path.clone());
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
        *o.last.lock().unwrap() = Some(now.timestamp() - HOLD - 10);
        std::fs::rename(&path, dir.join("nlevent#1")).unwrap();
        std::fs::write(&path, line(now + chrono::Duration::seconds(30))).unwrap();
        std::thread::sleep(2 * POLL + Duration::from_millis(500));
        assert_eq!(*o.last.lock().unwrap(), Some(now.timestamp() + 30));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
