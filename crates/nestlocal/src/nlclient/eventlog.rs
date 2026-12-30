//! Shared reader for nlclient's line-oriented event log.

use std::fs::File;
use std::io::{BufRead, BufReader, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::logf;

pub const EVENT_LOG: &str = "/nestlabs/var/log/nlevent";
pub const POLL: Duration = Duration::from_secs(2);

pub trait Reader: Send + Sync {
    fn line(&self, line: &str);
    fn tick(&self, now: i64);
}

fn tick(readers: &[Arc<dyn Reader>]) {
    let now = chrono::Utc::now().timestamp();
    for reader in readers {
        reader.tick(now);
    }
}

/// Follows the event log on a thread of its own, from the start of the
/// current file (its detections set the state at start), into each new one.
pub fn watch(readers: Vec<Arc<dyn Reader>>, path: PathBuf) {
    std::thread::spawn(move || {
        let mut missing = false;
        loop {
            let file = match File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    if !missing {
                        logf!("event log: {}: {e}", path.display());
                        missing = true;
                    }
                    tick(&readers);
                    std::thread::sleep(POLL);
                    continue;
                }
            };
            missing = false;
            follow(&readers, file, &path);
        }
    });
}

/// Reads one file of the log until it is no longer the one at path.
fn follow(readers: &[Arc<dyn Reader>], file: File, path: &PathBuf) {
    let Ok(inode) = file.metadata().map(|m| m.ino()) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut rotated = false;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(_) if line.ends_with('\n') => {
                for reader in readers {
                    reader.line(&line);
                }
            }
            // After rotation, read the old file to its last complete line.
            Ok(_) if rotated => return,
            Ok(n) => {
                let position = reader.stream_position().unwrap_or(0);
                if n > 0 {
                    // Half a line: nlclient is still writing it.
                    let _ = reader.seek_relative(-(n as i64));
                }
                tick(readers);
                std::thread::sleep(POLL);
                match std::fs::metadata(path) {
                    Ok(m) if m.ino() == inode => {
                        if m.len() < position {
                            return; // cut short: reopen
                        }
                    }
                    _ => rotated = true,
                }
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::sync::Mutex;

    struct Log {
        path: PathBuf,
        lines: Mutex<String>,
    }

    impl Reader for Log {
        fn line(&self, line: &str) {
            self.lines.lock().unwrap().push_str(line);
        }

        fn tick(&self, _: i64) {
            let mut file = fs::OpenOptions::new().append(true).open(&self.path).unwrap();
            file.write_all(b"last\npartial").unwrap();
            fs::rename(&self.path, self.path.with_extension("old")).unwrap();
            fs::write(&self.path, "new\n").unwrap();
        }
    }

    #[test]
    fn rotation_keeps_the_last_complete_line_written_between_polls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nlevent");
        fs::write(&path, "first\n").unwrap();
        let log = Arc::new(Log { path, lines: Mutex::default() });
        let readers: [Arc<dyn Reader>; 1] = [log.clone()];
        follow(&readers, File::open(&log.path).unwrap(), &log.path);
        assert_eq!(*log.lines.lock().unwrap(), "first\nlast\n");
    }
}
