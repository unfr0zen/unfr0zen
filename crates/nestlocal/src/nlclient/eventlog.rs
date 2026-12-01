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
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                tick(readers);
                std::thread::sleep(POLL);
                let position = reader.stream_position().unwrap_or(0);
                match std::fs::metadata(path) {
                    Ok(m) if m.ino() == inode && m.len() >= position => {}
                    _ => return, // rotated, or cut short: reopen
                }
            }
            Ok(_) if line.ends_with('\n') => {
                for reader in readers {
                    reader.line(&line);
                }
            }
            // Half a line: nlclient is still writing it.
            Ok(n) => {
                let _ = reader.seek_relative(-(n as i64));
                tick(readers);
                std::thread::sleep(POLL);
                let position = reader.stream_position().unwrap_or(0);
                match std::fs::metadata(path) {
                    Ok(m) if m.ino() == inode && m.len() >= position + n as u64 => {}
                    _ => return,
                }
            }
            Err(_) => return,
        }
    }
}
