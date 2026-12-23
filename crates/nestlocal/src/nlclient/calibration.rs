//! The backplate's temperature calibration, an offset of the owner's.
//! nlclient's patched screen code (platform/common/nlclient/src/calibration.h)
//! adds it to each reading it takes from the backplate, so the screen, the
//! regulation and the buckets have the corrected one. It takes the offset
//! from /var/run/unfr0zen/calibration (tenths of a °C, 0 for none) at the
//! backplate's next reading, and writes what that reading took to
//! calibration.state ("pid offset reading": the offset, and with one the
//! reading without it, in hundredths of a °C).
//!
//! That file shows that nlclient takes an offset, which a stock one does not.
//! It comes with the first reading after a start, so nestlocal keeps the size
//! of the nlclient that wrote it beside the bucket store, and offers the
//! setting from its own start while nlclient has that size.
//!
//! The offset is a field of the device bucket, which the store keeps.

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::cloud::json::{number, Fields};
use crate::cloud::store::Store;

/// The offsets taken, tenths of a °C. nlclient refuses others.
pub const RANGE: RangeInclusive<i8> = -50..=50;
/// The device bucket's field holding the offset, °C.
pub const FIELD: &str = "unfr0zen_temperature_calibration";
const FILE: &str = "calibration";
const STATE_FILE: &str = "calibration.state";
const NLCLIENT: &str = "/nestlabs/sbin/nlclient";
/// The size of the nlclient last seen to take an offset, beside the store.
const TAKEN_FILE: &str = "nestlocal-calibration";
const POLL: Duration = Duration::from_secs(5);

/// The offset of `celsius` degrees in tenths, if it is one taken.
fn tenths(celsius: f64) -> Option<i8> {
    RANGE.into_iter().find(|&t| (self::celsius(t) - celsius).abs() < 1e-6)
}

/// A command's offset, °C, in tenths.
pub fn parse(arg: &str) -> Result<i8, String> {
    let offset = arg.trim().parse().ok().and_then(tenths);
    offset.ok_or_else(|| format!("{arg:?} is no offset from -5 to 5 °C in steps of 0.1"))
}

/// The offset stored, tenths of a °C; 0 for none.
pub fn stored(dev: &Fields) -> i8 {
    number(dev.get(FIELD)).and_then(tenths).unwrap_or(0)
}

pub fn celsius(tenths: i8) -> f64 {
    f64::from(tenths) / 10.0
}

/// What the state file's text says: the backplate's reading before the offset,
/// °C, or none while the last reading took no offset: the bucket's is the
/// backplate's.
fn state(text: &str) -> Option<Option<f64>> {
    let numbers: Vec<i32> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
    let [_, offset, reading] = numbers[..] else { return None };
    Some((offset != 0).then(|| f64::from(reading) / 100.0))
}

/// Publishes the offset for nlclient.
pub fn publish(tenths: i8) {
    if let Err(e) = crate::nlclient::settings_ui::publish(FILE, format!("{tenths}\n").as_bytes()) {
        crate::logf!("temperature calibration: {e}");
    }
}

/// Publishes the stored offset at startup, before nlclient's first reading.
pub fn republish(store: &Store, serial: &str) {
    publish(stored(&store.get(&format!("device.{serial}")).map(|o| o.value).unwrap_or_default()));
}

type Watcher = Box<dyn Fn() + Send + Sync>;

/// The backplate's reading before the offset.
#[derive(Default)]
struct Reading {
    before: Option<f64>,
    /// The last reading took an offset.
    applies: bool,
    /// The bucket's reading, with the offset, `before` last stood in for.
    bucket: Option<f64>,
}

/// Whether nlclient takes an offset, the backplate's reading before it, and
/// who is told when that changes.
#[derive(Default)]
pub struct Watch {
    offered: AtomicBool,
    reading: Mutex<Reading>,
    watchers: Mutex<Vec<Watcher>>,
}

impl Watch {
    /// nlclient takes an offset.
    pub fn offer(&self) {
        self.offered.store(true, Ordering::Relaxed);
    }

    pub fn offered(&self) -> bool {
        self.offered.load(Ordering::Relaxed)
    }

    /// The offset of the device bucket `dev`, tenths of a °C, where nlclient
    /// takes one.
    pub fn offset(&self, dev: &Fields) -> Option<i8> {
        self.offered().then(|| stored(dev))
    }

    /// The backplate's reading before the offset, °C, for the device bucket's
    /// `bucket`: while one applies, and then until the bucket, which follows
    /// nlclient's readings, has another than the last one with it.
    pub fn uncorrected(&self, bucket: Option<f64>) -> Option<f64> {
        let mut reading = self.reading.lock().unwrap();
        if reading.applies {
            reading.bucket = bucket;
        } else if reading.bucket != bucket {
            reading.before = None;
        }
        reading.before
    }

    /// Calls f whenever that reading changes, or the offset is first offered.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }

    /// Takes the state file's text (none: no file, or a gone nlclient's),
    /// telling the watchers of a change.
    pub fn update(&self, text: Option<&str>) {
        let state = text.and_then(state);
        let first = state.is_some() && !self.offered.swap(true, Ordering::Relaxed);
        let before = state.flatten();
        {
            let mut reading = self.reading.lock().unwrap();
            if !first && reading.applies == before.is_some() && (before.is_none() || reading.before == before) {
                return;
            }
            reading.applies = before.is_some();
            reading.before = before.or(reading.before);
        }
        for w in self.watchers.lock().unwrap().iter() {
            w();
        }
    }
}

/// Whether the nlclient that wrote the state still runs.
fn current(text: &str) -> bool {
    text.split_whitespace().next().is_some_and(|pid| Path::new("/proc").join(pid).exists())
}

/// The size of the file at `path`, as TAKEN_FILE has it.
fn size(path: &Path) -> Option<String> {
    std::fs::metadata(path).ok().map(|m| m.len().to_string())
}

/// Offers the offset at once to an nlclient known to take it, then reads the
/// state file whenever nlclient writes it, and every POLL. `store` is the
/// bucket store's file.
pub fn watch(watch: Arc<Watch>, store: &Path) {
    let taken = store.with_file_name(TAKEN_FILE);
    let nlclient = size(Path::new(NLCLIENT));
    if nlclient.is_some() && std::fs::read_to_string(&taken).ok() == nlclient {
        watch.offer();
    }
    let mut kept = watch.offered();
    crate::nlclient::settings_ui::follow(STATE_FILE, POLL, move |text| {
        watch.update(text.filter(|t| current(t)));
        if let (false, true, Some(size)) = (kept, watch.offered(), &nlclient) {
            kept = true;
            if let Err(e) = crate::system::durable::replace(&taken, size.as_bytes(), 0o644) {
                crate::logf!("temperature calibration: {}: {e}", taken.display());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_command_gives_an_offset_in_range_to_the_tenth() {
        for t in RANGE {
            assert_eq!(parse(&celsius(t).to_string()), Ok(t));
        }
        assert_eq!(parse("+2.50\n"), Ok(25));
        for refused in ["-6", "5.05", "1.23", "1e9", "NaN", "2 C", " "] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn the_stored_offset_is_none_when_unset_or_out_of_range() {
        assert_eq!(stored(&fields! {}), 0);
        assert_eq!(stored(&fields! {FIELD => -1.5}), -15);
        assert_eq!(stored(&fields! {FIELD => 5.1}), 0);
    }

    #[test]
    fn the_state_has_the_reading_an_offset_went_on() {
        assert_eq!(state("812 -15 2618\n"), Some(Some(26.18)));
        assert_eq!(state("812 50 -525\n"), Some(Some(-5.25)));
        assert_eq!(state("812 0 0\n"), Some(None));
        for none in ["", "812 -15", "812 -15 2618 1", "a b c"] {
            assert_eq!(state(none), None, "{none}");
        }
    }

    #[test]
    fn watchers_hear_of_changes_only() {
        let watch = Watch::default();
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        watch.on_change(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        watch.update(None);
        assert!(!watch.offered() && told.load(Ordering::Relaxed) == 0, "no nlclient has taken an offset");
        watch.update(Some("812 0 0"));
        assert!(watch.offered() && told.load(Ordering::Relaxed) == 1);
        for text in [Some("812 0 0"), Some("812 10 2100"), Some("812 10 2100"), Some("812 0 0"), None] {
            watch.update(text);
        }
        assert!(watch.offered() && told.load(Ordering::Relaxed) == 3);
    }

    #[test]
    fn the_reading_stays_until_the_bucket_has_one_without_the_offset() {
        let watch = Watch::default();
        assert_eq!(watch.uncorrected(Some(21.0)), None);
        watch.update(Some("812 10 2100"));
        assert_eq!(watch.uncorrected(Some(22.0)), Some(21.0));
        for clearing in [Some("812 0 0"), None] {
            watch.update(clearing);
            assert_eq!(watch.uncorrected(Some(22.0)), Some(21.0), "the bucket still has the offset");
        }
        assert_eq!(watch.uncorrected(Some(21.0)), None);
        assert_eq!(watch.uncorrected(Some(22.0)), None, "a later reading is the backplate's own");
    }
}
