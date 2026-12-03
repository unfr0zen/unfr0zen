//! Time-stamped samples decoded by nlclient from KR1 advertisements.
use crate::nlclient::eventlog::Reader;
use chrono::NaiveDateTime;
use std::collections::BTreeMap;
use std::sync::Mutex;

type Watcher = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Readings {
    samples: Mutex<BTreeMap<String, (i64, f64)>>,
    observers: Mutex<Vec<Watcher>>,
}

fn sample(line: &str) -> Option<(&str, i64, f64)> {
    let (time, fields) = line.split_once(" KR1Data ")?;
    let (bucket, fields) = fields.strip_prefix('"')?.split_once("\" ")?;
    if !nest_sensors::valid_id(bucket.strip_prefix("kryptonite.")?) {
        return None;
    }
    let at = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?.and_utc().timestamp();
    let value = fields.split_ascii_whitespace().next()?.parse::<f64>().ok()?;
    value.is_finite().then_some((bucket, at, value))
}

fn fresh(at: i64, now: i64) -> bool {
    (0..super::SILENCE.as_secs() as i64).contains(&now.saturating_sub(at))
}

impl Readings {
    pub fn temperature(&self, bucket: &str, now: i64) -> Option<f64> {
        let (at, temp) = *self.samples.lock().unwrap().get(bucket)?;
        fresh(at, now).then_some(temp)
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
        let Some((bucket, at, temp)) = sample(line) else { return };
        if !fresh(at, chrono::Utc::now().timestamp()) {
            return;
        }
        let mut samples = self.samples.lock().unwrap();
        if samples.get(bucket).is_some_and(|(last, _)| *last > at) {
            return;
        }
        let old = samples.insert(bucket.to_owned(), (at, temp));
        drop(samples);
        if old.is_none_or(|(_, v)| v != temp) {
            self.notify();
        }
    }
    fn tick(&self, now: i64) {
        let mut samples = self.samples.lock().unwrap();
        let count = samples.len();
        samples.retain(|_, (at, _)| fresh(*at, now));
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
        let (id, at, value) = sample("2026-11-24T20:02:10 KR1Data \"kryptonite.18B4300000000001\" 22.5 22").unwrap();
        assert_eq!(value, 22.5);
        let readings = Readings::default();
        readings.samples.lock().unwrap().insert(id.into(), (at, value));
        assert_eq!(readings.temperature(id, at + 692), Some(22.5));
        assert_eq!(readings.temperature(id, at + 693), None);
        assert_eq!(readings.temperature(id, at - 1), None);
    }
}
