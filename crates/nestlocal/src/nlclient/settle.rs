//! The backplate's last reading, over the unit's restart. nlclient resets the
//! backplate as it starts, whose readings are then off for ten minutes; its
//! patched screen code (platform/common/nlclient/src/settle.h) carries the last
//! reading before the start over them, from the first two numbers of
//! /var/run/unfr0zen/backplate.reading: when it was taken, and the reading. A
//! restart of the unit clears that, so nestlocal keeps them on the data volume
//! and puts them back before nlclient starts.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::nlclient::settings_ui;
use crate::sensor::boot_time;
use crate::system::durable;
use crate::thermostat::schedule_control::clock_ready;

const FILE: &str = "backplate.reading";
/// The reading kept, beside the update's store.
const KEPT_FILE: &str = "nestlocal-backplate-reading";
/// The copy is written when this has passed, or its reading is this much older
/// than the new one: NAND wears. nlclient takes a reading up to ten minutes
/// old, which leaves the unit time to restart.
const SPACING: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(30);

/// Gives nlclient the reading kept, unless it has one since the unit started,
/// then keeps its readings. `store` is the update's file.
pub fn start(store: &Path) {
    let mut kept = Kept::new(store.with_file_name(KEPT_FILE));
    kept.restore(&Path::new(settings_ui::DIR).join(FILE));
    settings_ui::follow(FILE, POLL, move |text| kept.update(text.unwrap_or_default(), boot_time()));
}

/// The file's first two numbers, when its reading was taken and the reading,
/// if there is a time. A unit whose clock was never set starts in 2000 each
/// time: its readings would look recent after any restart.
fn reading(text: &str) -> Option<(i64, u32)> {
    let mut numbers = text.split_whitespace();
    let (time, reading) = (numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?);
    clock_ready(time).then_some((time, reading))
}

fn write(path: &Path, (time, reading): (i64, u32)) {
    if let Err(e) = durable::replace(path, format!("{time} {reading}\n").as_bytes(), 0o644) {
        crate::logf!("backplate reading: {}: {e}", path.display());
    }
}

struct Kept {
    path: PathBuf,
    reading: Option<(i64, u32)>,
    /// When its last write was tried, since boot.
    written: Option<Duration>,
}

impl Kept {
    fn new(path: PathBuf) -> Kept {
        Kept { reading: std::fs::read_to_string(&path).ok().as_deref().and_then(reading), path, written: None }
    }

    fn restore(&self, file: &Path) {
        if let Some(reading) = self.reading.filter(|_| !file.exists()) {
            write(file, reading);
        }
    }

    /// Takes the file's `text` as it is at `now`, since boot.
    fn update(&mut self, text: &str, now: Duration) {
        let Some(new) = reading(text).filter(|new| Some(*new) != self.reading) else { return };
        let newer = self.reading.is_some_and(|(time, _)| new.0 >= time + SPACING.as_secs() as i64);
        if !newer && self.written.is_some_and(|at| now < at + SPACING) {
            return;
        }
        (self.reading, self.written) = (Some(new), Some(now));
        write(&self.path, new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: Duration = Duration::from_secs(40);

    /// nestlocal's start on the unit whose volumes are `dir`.
    fn start(dir: &Path) -> Kept {
        let kept = Kept::new(dir.join(KEPT_FILE));
        kept.restore(&dir.join(FILE));
        kept
    }

    fn text(dir: &Path, name: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(name)).ok()
    }

    #[test]
    fn a_reading_outlives_the_units_restart_without_the_nlclient_it_was_for() {
        let unit = tempfile::tempdir().unwrap();
        let mut kept = start(unit.path());
        assert_eq!(text(unit.path(), FILE), None, "there is none to give");
        kept.update("1798416168 1515192 4200 42 0\n", START);
        start(unit.path());
        assert_eq!(text(unit.path(), FILE).as_deref(), Some("1798416168 1515192\n"));
    }

    #[test]
    fn nlclients_own_reading_stays_when_nestlocal_restarts() {
        let unit = tempfile::tempdir().unwrap();
        start(unit.path()).update("1798416168 1515192 4200 42 0\n", START);
        std::fs::write(unit.path().join(FILE), "1798416198 1520000 4200 42 0\n").unwrap();
        start(unit.path());
        assert_eq!(text(unit.path(), FILE).as_deref(), Some("1798416198 1520000 4200 42 0\n"));
    }

    #[test]
    fn readings_are_kept_two_minutes_apart_whatever_their_time() {
        let unit = tempfile::tempdir().unwrap();
        let mut kept = start(unit.path());
        kept.update("1798416168 1 4200 42 0\n", START);
        // One that carries over keeps its time.
        kept.update("1798416168 2 4200 42 0\n", START + SPACING / 2);
        assert_eq!(text(unit.path(), KEPT_FILE).as_deref(), Some("1798416168 1\n"));
        kept.update("1798416168 3 4200 42 0\n", START + SPACING);
        assert_eq!(text(unit.path(), KEPT_FILE).as_deref(), Some("1798416168 3\n"));
        // The clock was ahead, and is set back.
        kept.update("1798410000 4 4200 42 0\n", START + SPACING * 3 / 2);
        assert_eq!(text(unit.path(), KEPT_FILE).as_deref(), Some("1798416168 3\n"));
    }

    #[test]
    fn a_reading_two_minutes_newer_is_kept_at_once() {
        let unit = tempfile::tempdir().unwrap();
        let mut kept = start(unit.path());
        // The unit wakes, and the reading from before it slept is kept late.
        kept.update("1798423593 1 4200 42 0\n", START);
        kept.update("1798424375 2 4200 42 0\n", START + Duration::from_millis(100));
        assert_eq!(text(unit.path(), KEPT_FILE).as_deref(), Some("1798424375 2\n"));
        kept.update("1798424376 3 4200 42 0\n", START + Duration::from_secs(1));
        assert_eq!(text(unit.path(), KEPT_FILE).as_deref(), Some("1798424375 2\n"));
    }

    #[test]
    fn a_reading_with_no_time_or_an_unset_clocks_is_not_kept() {
        let unit = tempfile::tempdir().unwrap();
        let mut kept = start(unit.path());
        for text in ["", "1798416168", "x 1", "0 1515192 4200 42 0\n", "946695630 1515192 4200 42 0\n"] {
            kept.update(text, START);
        }
        assert_eq!(text(unit.path(), KEPT_FILE), None);
    }
}
