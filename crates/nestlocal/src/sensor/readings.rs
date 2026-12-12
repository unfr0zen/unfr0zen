//! Time-stamped samples decoded by nlclient from KR1 advertisements.
use crate::nlclient::eventlog::Reader;
use chrono::NaiveDateTime;
use std::collections::BTreeMap;
use std::sync::Mutex;

type Watcher = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Readings {
    samples: Mutex<BTreeMap<String, Sample>>,
    observers: Mutex<Vec<Watcher>>,
}

/// One KR1Data event: Name, Temp1..Temp5, Battery, SequenceNo, RSSI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Unix seconds.
    pub at: i64,
    /// °C, to the tenth.
    pub temperature: f64,
    /// Percent.
    pub battery: Option<i64>,
    /// dBm.
    pub rssi: Option<i64>,
}

fn sample(line: &str) -> Option<(&str, Sample)> {
    let (time, fields) = line.split_once(" KR1Data ")?;
    let (bucket, fields) = fields.strip_prefix('"')?.split_once("\" ")?;
    if !nest_sensors::valid_id(bucket.strip_prefix("kryptonite.")?) {
        return None;
    }
    let at = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?.and_utc().timestamp();
    let fields: Vec<&str> = fields.split_ascii_whitespace().collect();
    let temperature = fields.first()?.parse::<f64>().ok().filter(|t| t.is_finite())?;
    let temperature = (temperature * 10.0).round() / 10.0;
    let integer = |at: usize| fields.get(at)?.parse::<i64>().ok();
    Some((bucket, Sample { at, temperature, battery: integer(5), rssi: integer(7) }))
}

fn fresh(at: i64, now: i64) -> bool {
    (0..super::SILENCE.as_secs() as i64).contains(&now.saturating_sub(at))
}

impl Readings {
    pub fn temperature(&self, bucket: &str, now: i64) -> Option<f64> {
        self.latest(bucket, now).map(|sample| sample.temperature)
    }

    /// The sensor's last event, while it is fresh.
    pub fn latest(&self, bucket: &str, now: i64) -> Option<Sample> {
        let sample = *self.samples.lock().unwrap().get(bucket)?;
        fresh(sample.at, now).then_some(sample)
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
        let Some((bucket, new)) = sample(line) else { return };
        if !fresh(new.at, chrono::Utc::now().timestamp()) {
            return;
        }
        let mut samples = self.samples.lock().unwrap();
        if samples.get(bucket).is_some_and(|last| last.at > new.at) {
            return;
        }
        let old = samples.insert(bucket.to_owned(), new);
        drop(samples);
        // Every new sample: its time and signal are news too.
        if old != Some(new) {
            self.notify();
        }
    }
    fn tick(&self, now: i64) {
        let mut samples = self.samples.lock().unwrap();
        let count = samples.len();
        samples.retain(|_, sample| fresh(sample.at, now));
        let changed = count != samples.len();
        drop(samples);
        if changed {
            self.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sample_requires_a_kr1_event_and_expires_at_the_silence_limit() {
        let (id, value) = sample("2026-11-24T20:02:10 KR1Data \"kryptonite.18B4300000000001\" 22.5 22").unwrap();
        assert_eq!((value.temperature, value.battery, value.rssi), (22.5, None, None));
        let (at, readings) = (value.at, Readings::default());
        readings.samples.lock().unwrap().insert(id.into(), value);
        assert_eq!(readings.temperature(id, at + 692), Some(22.5));
        assert_eq!(readings.temperature(id, at + 693), None);
        assert_eq!(readings.temperature(id, at - 1), None);
    }

    #[test]
    fn sample_reads_the_battery_and_signal_after_the_five_temperatures() {
        let line = "2026-12-12T04:22:46 KR1Data \"kryptonite.18B4300000000001\" 20.800 20.800 20.800 20.800 20.800 87 1334 -71";
        let (_, value) = sample(line).unwrap();
        assert_eq!((value.temperature, value.battery, value.rssi), (20.8, Some(87), Some(-71)));
    }

    #[test]
    fn sample_rounds_the_temperature_to_the_tenth() {
        for (logged, want) in [("20.837", 20.8), ("20.850", 20.9), ("-0.04", -0.0)] {
            let line = format!("2026-12-12T04:22:46 KR1Data \"kryptonite.18B4300000000001\" {logged}");
            assert_eq!(sample(&line).unwrap().1.temperature, want, "{logged}");
        }
    }
}
