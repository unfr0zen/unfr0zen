//! Time-stamped samples decoded by nlclient from KR1 advertisements.
use crate::nlclient::eventlog::Reader;
use chrono::NaiveDateTime;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;

type Watcher = Box<dyn Fn() + Send + Sync>;

/// One decoded KR1 advertisement sample from nlclient's event log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub temperature: f64,
    pub battery: Option<u8>,
    pub rssi: Option<i16>,
}

/// Column indices after the leading quoted sensor name.
#[derive(Clone, Copy, Debug)]
struct Layout {
    temperature: usize,
    battery: Option<usize>,
    rssi: Option<usize>,
}

impl Default for Layout {
    /// Stock KR1Data column order: Temp1..Temp5, Battery, SequenceNo, RSSI.
    fn default() -> Self {
        Self { temperature: 0, battery: Some(5), rssi: Some(7) }
    }
}

impl Layout {
    fn from_schema(payload: &str) -> Option<Self> {
        let parsed: Value = serde_json::from_str(payload.trim()).ok()?;
        let fields = parsed.get("fields")?.as_array()?;
        let names: Vec<&str> = fields.iter().filter_map(|f| f.get("name")?.as_str()).collect();
        if names.first() != Some(&"Name") {
            return None;
        }
        let col = |want| names.iter().skip(1).position(|&name| name == want);
        Some(Self { temperature: col("Temp1")?, battery: col("Battery"), rssi: col("RSSI") })
    }
}

#[derive(Default)]
struct State {
    layout: Layout,
    samples: BTreeMap<String, (i64, Sample)>,
    dirty: bool,
}

#[derive(Default)]
pub struct Readings {
    state: Mutex<State>,
    observers: Mutex<Vec<Watcher>>,
}

fn sample(line: &str, layout: Layout) -> Option<(&str, i64, Sample)> {
    let (time, fields) = line.split_once(" KR1Data ")?;
    let (bucket, fields) = fields.strip_prefix('"')?.split_once("\" ")?;
    if !nest_sensors::valid_id(bucket.strip_prefix("kryptonite.")?) {
        return None;
    }
    let at = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?.and_utc().timestamp();
    let cols: Vec<&str> = fields.split_ascii_whitespace().collect();
    let temperature = cols.get(layout.temperature)?.parse::<f64>().ok().filter(|v| v.is_finite())?;
    let battery = layout.battery.and_then(|i| cols.get(i)).and_then(|s| s.parse::<u8>().ok()).filter(|&pct| pct <= 100);
    let rssi = layout
        .rssi
        .and_then(|i| cols.get(i))
        .and_then(|s| s.parse::<i16>().ok())
        .filter(|dbm| (-128..=20).contains(dbm));
    Some((bucket, at, Sample { temperature, battery, rssi }))
}

fn fresh(at: i64, now: i64) -> bool {
    (0..super::SILENCE.as_secs() as i64).contains(&now.saturating_sub(at))
}

impl Readings {
    pub fn reading(&self, bucket: &str, now: i64) -> Option<Sample> {
        let (at, sample) = *self.state.lock().unwrap().samples.get(bucket)?;
        fresh(at, now).then_some(sample)
    }

    pub fn temperature(&self, bucket: &str, now: i64) -> Option<f64> {
        self.reading(bucket, now).map(|s| s.temperature)
    }

    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.observers.lock().unwrap().push(Box::new(f));
    }

    fn notify(&self) {
        for f in self.observers.lock().unwrap().iter() {
            f();
        }
    }
}

impl Reader for Readings {
    fn line(&self, line: &str) {
        if let Some((_, payload)) = line.split_once(" %KR1Data ") {
            if let Some(layout) = Layout::from_schema(payload) {
                self.state.lock().unwrap().layout = layout;
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        let Some((bucket, at, sample)) = sample(line, state.layout) else { return };
        if !fresh(at, chrono::Utc::now().timestamp()) {
            return;
        }
        if state.samples.get(bucket).is_some_and(|(last, _)| *last > at) {
            return;
        }
        let old = state.samples.insert(bucket.to_owned(), (at, sample));
        if old.is_none_or(|(_, prev)| prev != sample) {
            state.dirty = true;
        }
    }

    fn tick(&self, now: i64) {
        let mut state = self.state.lock().unwrap();
        let count = state.samples.len();
        state.samples.retain(|_, (at, _)| fresh(*at, now));
        let changed = state.dirty || count != state.samples.len();
        state.dirty = false;
        drop(state);
        if changed {
            self.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn sample_requires_a_kr1_event_and_expires_at_the_silence_limit() {
        let (id, at, value) =
            sample("2026-11-24T20:02:10 KR1Data \"kryptonite.18B4300000000001\" 22.5 22", Layout::default()).unwrap();
        assert_eq!(value, Sample { temperature: 22.5, battery: None, rssi: None });
        let readings = Readings::default();
        readings.state.lock().unwrap().samples.insert(id.into(), (at, value));
        assert_eq!(readings.temperature(id, at + 692), Some(22.5));
        assert_eq!(readings.temperature(id, at + 693), None);
        assert_eq!(readings.temperature(id, at - 1), None);
    }

    #[test]
    fn schema_and_stock_rows_parse_battery_and_rssi_and_batch_notifications() {
        let readings = Readings::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        readings.on_change(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let now = chrono::Utc::now();
        let ts = now.format("%Y-%m-%dT%H:%M:%S");
        readings.line(&format!(
            r#"{ts} %KR1Data {{"fields":[{{"name":"Name","type":"string"}},{{"name":"Temp1","type":"decimal"}},{{"name":"RSSI","type":"integer"}},{{"name":"Battery","type":"integer"}}]}}"#
        ));
        readings.line(&format!("{ts} KR1Data \"kryptonite.18B4300000000001\" 20.1 -59 95"));
        readings.line(&format!("{ts} KR1Data \"kryptonite.18B4300000000002\" 21.3 -51 100"));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "batch notifies once on tick");
        readings.tick(now.timestamp());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            readings.reading("kryptonite.18B4300000000001", now.timestamp()),
            Some(Sample { temperature: 20.1, battery: Some(95), rssi: Some(-59) })
        );
        // Repeating the same values resets freshness without notifying again.
        readings.line(&format!("{ts} KR1Data \"kryptonite.18B4300000000001\" 20.1 -59 95"));
        readings.tick(now.timestamp());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Out-of-range battery and RSSI are dropped while keeping the valid temperature.
        let (_, _, bounded) = sample(
            "2026-11-24T20:02:10 KR1Data \"kryptonite.18B4300000000003\" 19.5 19.5 19.5 19.5 19.5 101 1 50",
            Layout::default(),
        )
        .unwrap();
        assert_eq!(bounded, Sample { temperature: 19.5, battery: None, rssi: None });
    }
}
