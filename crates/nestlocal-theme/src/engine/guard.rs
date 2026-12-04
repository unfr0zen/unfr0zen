//! The crash-loop guard: a theme that keeps taking nlclient down with it (a
//! hang no limit stops, a crash in the GPU's driver) is not started again.
//!
//! Each start of a theme is counted in a file that outlives a reboot, and
//! the count dropped once the theme has run for a while (the library's
//! GUARD_WINDOW) or failed in a way the library survived. A theme started
//! STRIKES times in a row without that is refused, and the dial says so,
//! until it is picked again.
//!
//! The run is timed from a thread of its own (watch), as nlclient draws only
//! while the display is lit: a unit nobody looks at would count every restart
//! as a crash. A frame that has not returned holds the count, as the theme
//! may never finish it.
//!
//! nlclient is stopped with SIGKILL, so a restart leaves no trace of its own.
//! While a start is timed, whether a frame is being drawn is kept in a file
//! on tmpfs: a start that ended with none drawing, earlier in this boot, was
//! stopped from outside, and is not counted against the theme. After a
//! reboot there is no telling, and it is.

use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// The starts in a row a theme may not survive.
pub const STRIKES: u32 = 3;

/// The theme the file counts starts of, and how many.
fn counted(file: &Path) -> Option<(String, u32)> {
    let text = std::fs::read_to_string(file).ok()?;
    let (name, strikes) = text.trim_end().split_once('\t')?;
    Some((name.to_string(), strikes.parse().ok()?))
}

/// Whether this boot's last start ended drawing a frame (b'1') or not (b'0'),
/// and the file this process tells it in.
static FRAME: OnceLock<std::fs::File> = OnceLock::new();

/// Counts a start of theme `name`, on the disk before it returns: the
/// start may be the last thing this process does. Refuses the theme at
/// STRIKES. A file that cannot be written guards nothing and stops nothing.
/// `frame` is the tmpfs file that says how this boot's previous start ended.
pub fn enter(file: &Path, frame: &Path, name: &str) -> Result<(), String> {
    let stopped_idle = std::fs::read(frame).is_ok_and(|bytes| bytes.first() == Some(&b'0'));
    let strikes =
        counted(file).filter(|(counted, _)| counted == name && !stopped_idle).map_or(0, |(_, strikes)| strikes);
    if strikes >= STRIKES {
        return Err(format!("Stopped the display {STRIKES} times in a row. Pick the theme again to retry."));
    }
    let _ = std::fs::File::create(file).and_then(|mut f| {
        f.write_all(format!("{name}\t{}\n", strikes + 1).as_bytes())?;
        f.sync_all()
    });
    // Loading counts as drawing, until watch times the start.
    if let Ok(marker) = std::fs::File::create(frame) {
        let _ = marker.write_at(b"1", 0);
        let _ = FRAME.set(marker);
    }
    Ok(())
}

/// Forgets the starts counted: the theme has run, or is picked again.
pub fn leave(file: &Path) {
    let _ = std::fs::remove_file(file);
}

/// The start watch times, 0 for none, and the starts so far.
static WATCHED: AtomicU64 = AtomicU64::new(0);
static STARTS: AtomicU64 = AtomicU64::new(0);
/// A frame is being drawn.
static DRAWING: AtomicBool = AtomicBool::new(false);
/// How often a frame still drawing once the window has passed is looked at.
const POLL: Duration = Duration::from_millis(250);

/// A frame starts (true) or returns (false).
pub fn drawing(now: bool) {
    DRAWING.store(now, Ordering::SeqCst);
    if WATCHED.load(Ordering::SeqCst) != 0 {
        if let Some(marker) = FRAME.get() {
            let _ = marker.write_at(if now { b"1" } else { b"0" }, 0);
        }
    }
}

/// Forgets the count once the start just entered has lasted `window` with no
/// frame left drawing, unless unwatch or another start comes first.
pub fn watch(file: &Path, window: Duration) {
    let start = STARTS.fetch_add(1, Ordering::SeqCst) + 1;
    WATCHED.store(start, Ordering::SeqCst);
    if let Some(marker) = FRAME.get() {
        let _ = marker.write_at(if DRAWING.load(Ordering::SeqCst) { b"1" } else { b"0" }, 0);
    }
    let file = file.to_path_buf();
    let spawned = std::thread::Builder::new().name("theme-guard".into()).spawn(move || {
        std::thread::sleep(window);
        while DRAWING.load(Ordering::SeqCst) {
            if WATCHED.load(Ordering::SeqCst) != start {
                return;
            }
            std::thread::sleep(POLL);
        }
        if WATCHED.compare_exchange(start, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            leave(&file);
        }
    });
    if let Err(error) = spawned {
        eprintln!("THEME guard: {error}");
    }
}

/// Stops timing the start watched: it failed, or another theme is picked.
pub fn unwatch() {
    WATCHED.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame file no start has written: as after a reboot.
    fn no_frame() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("nestlocal-theme-no-frame-{}", std::process::id()))
    }

    fn enter(file: &Path, name: &str) -> Result<(), String> {
        let frame = no_frame();
        let entered = super::enter(file, &frame, name);
        let _ = std::fs::remove_file(frame);
        entered
    }

    #[test]
    fn a_start_stopped_with_no_frame_drawing_is_not_held_against_the_theme() {
        let file = std::env::temp_dir().join(format!("nestlocal-theme-stopped-{}", std::process::id()));
        let frame = std::env::temp_dir().join(format!("nestlocal-theme-frame-{}", std::process::id()));
        leave(&file);
        for _ in 0..STRIKES {
            std::fs::write(&frame, b"0").unwrap();
            super::enter(&file, &frame, "mine").unwrap();
        }
        assert_eq!(counted(&file), Some(("mine".into(), 1)), "stopped idle: only this start counts");
        assert_eq!(std::fs::read(&frame).unwrap(), b"1", "loading counts as drawing");
        for _ in 1..STRIKES {
            std::fs::write(&frame, b"1").unwrap();
            super::enter(&file, &frame, "mine").unwrap();
        }
        std::fs::write(&frame, b"1").unwrap();
        assert!(super::enter(&file, &frame, "mine").is_err(), "died drawing: each start counts");
        leave(&file);
        let _ = std::fs::remove_file(frame);
    }

    #[test]
    fn a_theme_is_refused_after_three_starts_it_did_not_survive() {
        let file = std::env::temp_dir().join(format!("nestlocal-theme-guard-{}", std::process::id()));
        leave(&file);
        for _ in 0..STRIKES {
            enter(&file, "mine").unwrap();
        }
        assert!(enter(&file, "mine").unwrap_err().contains("3 times in a row"));
        assert!(enter(&file, "mine").is_err(), "a refusal counts no start");
        // Another theme starts from none, and takes the count over.
        enter(&file, "other").unwrap();
        enter(&file, "mine").unwrap();
        // One that ran, or is picked again, starts from none.
        enter(&file, "mine").unwrap();
        leave(&file);
        for _ in 0..STRIKES {
            enter(&file, "mine").unwrap();
        }
        std::fs::write(&file, "not a count").unwrap();
        enter(&file, "mine").unwrap();
        leave(&file);
        leave(&file);
        enter(Path::new("/nonexistent/unfr0zen/theme.guard"), "mine").unwrap();
    }

    #[test]
    fn a_start_that_lasts_its_window_with_no_frame_stuck_is_forgotten() {
        let file = std::env::temp_dir().join(format!("nestlocal-theme-watch-{}", std::process::id()));
        let window = Duration::from_millis(50);
        let counted = || file.exists();

        enter(&file, "mine").unwrap();
        drawing(true);
        watch(&file, window);
        std::thread::sleep(window * 6);
        assert!(counted(), "a frame that has not returned holds the count");
        drawing(false);
        std::thread::sleep(POLL * 3);
        assert!(!counted(), "the display asleep, nothing drawing: the start lasted");

        enter(&file, "mine").unwrap();
        watch(&file, window);
        unwatch();
        std::thread::sleep(window * 4);
        assert!(counted(), "a start no longer watched is not forgotten");
        leave(&file);
    }
}
