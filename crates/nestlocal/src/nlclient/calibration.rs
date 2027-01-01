//! The backplate's temperature calibration, an offset of the owner's.
//! nlclient's patched screen code (platform/common/nlclient/src/calibration.h)
//! adds it to each reading it takes from the backplate, so the screen, the
//! regulation and the buckets have the corrected one. It takes the offset
//! from /var/run/unfr0zen/calibration (tenths of a °C, 0 for none) at the
//! backplate's next reading, and writes what that reading took to
//! calibration.state ("pid offset").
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

/// Whether nlclient takes an offset, and who is told once it does.
#[derive(Default)]
pub struct Watch {
    offered: AtomicBool,
    watchers: Mutex<Vec<Watcher>>,
}

impl Watch {
    /// nlclient takes an offset: tells the watchers the first time.
    pub fn offer(&self) {
        if !self.offered.swap(true, Ordering::Relaxed) {
            for w in self.watchers.lock().unwrap().iter() {
                w();
            }
        }
    }

    pub fn offered(&self) -> bool {
        self.offered.load(Ordering::Relaxed)
    }

    /// The offset of the device bucket `dev`, tenths of a °C, where nlclient
    /// takes one.
    pub fn offset(&self, dev: &Fields) -> Option<i8> {
        self.offered().then(|| stored(dev))
    }

    /// Calls f when the offset is first offered.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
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
        if text.is_some_and(current) {
            watch.offer();
        }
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
    fn watchers_hear_of_the_first_offer_only() {
        let watch = Watch::default();
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        watch.on_change(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert!(!watch.offered());
        for _ in 0..2 {
            watch.offer();
            assert!(watch.offered() && told.load(Ordering::Relaxed) == 1);
        }
    }
}
