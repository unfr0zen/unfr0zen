//! Whether the room and backplate temperatures go out as the unit's screen
//! shows them (bridge::on_screen), the default, or as the unit measures
//! them, to the hundredth of a degree: MQTT's stock_temperature_rounding.
//! Without it, the external thermometer's reading also goes out as given
//! rather than to the tenth; a Nest Temperature Sensor sends only tenths.
//! The choice is kept through restarts in its store, which holds "off"
//! while rounding is off.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

type Watcher = Box<dyn Fn() + Send + Sync>;

pub struct Rounding {
    rounded: AtomicBool,
    store: Mutex<Option<PathBuf>>,
    watchers: Mutex<Vec<Watcher>>,
}

impl Default for Rounding {
    fn default() -> Self {
        Rounding { rounded: AtomicBool::new(true), store: Mutex::default(), watchers: Mutex::default() }
    }
}

impl Rounding {
    /// Whether temperatures go out as the screen shows them.
    pub fn rounded(&self) -> bool {
        self.rounded.load(Ordering::Relaxed)
    }

    /// Takes the choice kept at `path`, and keeps the next ones there.
    pub fn keep(&self, path: &Path) {
        let kept = std::fs::read_to_string(path).ok();
        self.rounded.store(kept.as_deref().map(str::trim) != Some("off"), Ordering::Relaxed);
        *self.store.lock().unwrap() = Some(path.into());
    }

    /// Rounds temperatures, or not, from now on and after a restart.
    pub fn set(&self, rounded: bool) -> Result<(), String> {
        let store = self.store.lock().unwrap();
        if let Some(path) = store.as_deref() {
            let text: &[u8] = if rounded { b"on" } else { b"off" };
            crate::system::durable::replace(path, text, 0o644).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let changed = self.rounded.swap(rounded, Ordering::Relaxed) != rounded;
        drop(store);
        if changed {
            for w in self.watchers.lock().unwrap().iter() {
                w();
            }
        }
        Ok(())
    }

    /// Calls f whenever the choice changes.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[test]
    fn rounding_is_on_until_turned_off_and_the_choice_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("nestlocal-rounding-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rounding");
        let _ = std::fs::remove_file(&path);

        let rounding = Rounding::default();
        rounding.keep(&path);
        assert!(rounding.rounded(), "no store: rounded");
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        rounding.on_change(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        rounding.set(false).unwrap();
        rounding.set(false).unwrap();
        assert!(!rounding.rounded());
        assert_eq!(told.load(Ordering::Relaxed), 1, "told of a change alone");

        let restarted = Rounding::default();
        restarted.keep(&path);
        assert!(!restarted.rounded());
        restarted.set(true).unwrap();
        let again = Rounding::default();
        again.keep(&path);
        assert!(again.rounded());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
