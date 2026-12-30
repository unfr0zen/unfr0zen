//! How the flow reports: a stage begins, ends with its elapsed time and
//! outcome, or a one-line status. A terminal renders it as spinner lines, a
//! window as a list. The run log, timestamped, is separate, and opens when a
//! run first acts on the unit.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::Result;

/// What the flow tells its front end as it runs.
/// The parts of a setup run a person follows, in order; the steps inside
/// each are for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Until the unit is in its boot ROM's USB download mode.
    DownloadMode,
    /// Recovery U-Boot, or the NAND flasher, loaded and answering.
    Recovery,
    /// The whole NAND read and hashed, when a backup comes first.
    Backup,
    /// A gen 1 or gen 2's Nest software, too old for the setup, replaced by the
    /// newest, when the person takes the offer.
    Upgrade,
    /// The boot order, the root volume and its firmware read.
    Check,
    /// What the setup writes made ready: the initramfs booted, or the
    /// set-up volume built in memory.
    Prepare,
    /// The changes written to the unit.
    SetUp,
    /// The unit restarted into its application and confirmed.
    Restart,
}

pub trait Progress: Send {
    /// A high-level step started.
    fn begin(&mut self, label: &str);
    /// The step from the matching `begin` finished.
    fn end(&mut self, label: &str, elapsed: Duration, ok: bool);
    /// A fact worth showing, such as the slot chosen.
    fn status(&mut self, message: &str);
    /// Something the run is waiting on the person or the unit for.
    fn waiting(&mut self, message: &str);
    /// The unit, as far as it is identified: its device, then its silicon.
    /// Each call replaces the last.
    fn device(&mut self, description: &str) {
        self.status(&format!("Device: {description}"));
    }
    /// The running step moves `total` bytes: `done` so far, and the next
    /// `next` under way with nothing more said until they land. A front end
    /// may draw a bar.
    fn transfer(&mut self, _done: u64, _next: u64, _total: u64) {}
    /// A setup run entered `phase`; the one before it is done.
    fn phase(&mut self, _phase: Phase) {}
}

/// Runs one step, reporting its start, elapsed time and outcome.
pub fn stage<T>(progress: &mut dyn Progress, label: &str, step: impl FnOnce() -> Result<T>) -> Result<T> {
    stage_with(progress, label, |_| step())
}

/// [`stage`] for a step that reports into the progress itself.
pub fn stage_with<T>(
    progress: &mut dyn Progress,
    label: &str,
    step: impl FnOnce(&mut dyn Progress) -> Result<T>,
) -> Result<T> {
    progress.begin(label);
    log::info!("{label}");
    let started = Instant::now();
    let result = step(progress);
    let secs = started.elapsed().as_secs_f64();
    match &result {
        Ok(_) => log::info!("{label}: done ({secs:.1}s)"),
        Err(error) => log::error!("{label}: failed ({secs:.1}s): {error}"),
    }
    progress.end(label, started.elapsed(), result.is_ok());
    result
}

/// A step name and how it ended, for a front end that keeps a list.
#[derive(Clone, Debug)]
pub struct Stage {
    pub label: String,
    pub elapsed: Duration,
    pub ok: bool,
}

/// The run log: every `log` record at or above info, and the flow's own
/// debug lines (console transcripts, USB changes), each with the seconds
/// since the log opened. File contents never reach it, nor the window
/// toolkit's own notes, which say nothing about the unit.
struct RunLog(Mutex<Option<(fs::File, Instant)>>);

impl log::Log for RunLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        let toolkit = ["egui", "eframe", "winit", "wgpu", "naga"].iter().any(|t| metadata.target().starts_with(t));
        !toolkit && (metadata.target().starts_with("unfr0zen") || metadata.level() <= log::Level::Info)
    }
    fn log(&self, record: &log::Record) {
        if let (true, Some((file, opened))) = (self.enabled(record.metadata()), self.0.lock().unwrap().as_mut()) {
            let _ = writeln!(file, "[{:8.3}] {}", opened.elapsed().as_secs_f64(), record.args().to_string().trim_end());
        }
    }
    fn flush(&self) {}
}

static RUN_LOG: RunLog = RunLog(Mutex::new(None));
static LOG_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

static APP_VERSION: OnceLock<&'static str> = OnceLock::new();
static SELECTION: Mutex<Option<String>> = Mutex::new(None);

/// What the person chose for the runs that follow, secrets already masked,
/// for the top of each run log.
pub fn set_selection(selection: String) {
    *SELECTION.lock().unwrap() = Some(selection);
}

/// Installs the run logger once, early, with the app's version for the top of
/// each run log. Later a run points it at its file.
pub fn init_logging(app_version: &'static str) {
    APP_VERSION.get_or_init(|| app_version);
    let _ = log::set_logger(&RUN_LOG).map(|()| log::set_max_level(log::LevelFilter::Debug));
}

/// The version init_logging was given.
pub(crate) fn app_version() -> &'static str {
    APP_VERSION.get().copied().unwrap_or("(version unknown)")
}

/// Sends the run log to `path` from now on.
pub(crate) fn set_log_file(path: &Path) -> Result<()> {
    *RUN_LOG.0.lock().unwrap() = Some((fs::File::create(path)?, Instant::now()));
    *LOG_PATH.lock().unwrap() = Some(path.to_path_buf());
    log::info!("unfr0zen {}, built for {} {}", app_version(), std::env::consts::OS, std::env::consts::ARCH);
    for line in crate::machine::describe() {
        log::info!("{line}");
    }
    if let Some(selection) = SELECTION.lock().unwrap().clone() {
        log::info!("{selection}");
    }
    Ok(())
}

/// The current run's log file, once a run has opened one.
pub fn log_path() -> Option<PathBuf> {
    LOG_PATH.lock().unwrap().clone()
}

/// Closes the run's log and forgets its path: before the next run, which may
/// never open one, and for a run called off, whose folder is then removed.
pub fn end_log() {
    *RUN_LOG.0.lock().unwrap() = None;
    *LOG_PATH.lock().unwrap() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_log_counts_from_when_it_opened() {
        let path = std::env::temp_dir().join(format!("unfr0zen-log-clock-{}.log", std::process::id()));
        init_logging("test");
        let waited = Duration::from_millis(300);
        std::thread::sleep(waited);
        set_log_file(&path).unwrap();
        end_log();
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let first = text.lines().next().unwrap();
        let seconds: f64 = first.trim_start_matches('[').split(']').next().unwrap().trim().parse().unwrap();
        assert!(seconds < waited.as_secs_f64(), "{first}");
    }
}
