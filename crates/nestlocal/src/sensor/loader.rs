//! A da-loader run putting firmware on the real BLE chip. It holds the chip's
//! UART until it exits, so whoever takes the chip next stops it first, and one
//! that hangs is stopped past LIMIT.

use std::process::Child;
use std::time::{Duration, Instant};

use crate::logf;

/// Matter's own firmware upload gives up after as long.
const LIMIT: Duration = Duration::from_secs(20);

pub struct Loader {
    child: Child,
    started: Instant,
}

impl Loader {
    pub fn new(child: Child) -> Self {
        Loader { child, started: Instant::now() }
    }

    /// Whether the upload is over: it exited, or it ran past LIMIT and was
    /// stopped. Logs how it ended.
    pub fn done(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(Some(status)) if status.success() => logf!("BLE stand-in: the BLE chip sleeps"),
            Ok(Some(status)) => logf!("BLE stand-in: BLE chip's sleep firmware: {status}"),
            Ok(None) if self.started.elapsed() < LIMIT => return false,
            Ok(None) => logf!("BLE stand-in: BLE chip's sleep firmware: timed out"),
            Err(e) => logf!("BLE stand-in: BLE chip's sleep firmware: {e}"),
        }
        true
    }
}

/// Dropped, the loader is stopped and reaped: the UART is free once it returns.
impl Drop for Loader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(script: &str) -> Child {
        Command::new("sh").args(["-c", script]).spawn().unwrap()
    }

    #[test]
    fn an_upload_is_done_once_it_exits() {
        let mut loader = Loader::new(sh("exit 0"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !loader.done() {
            assert!(Instant::now() < deadline, "the exit was never seen");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_hung_upload_is_done_past_the_limit_and_stopped_when_dropped() {
        let mut loader = Loader::new(sh("sleep 60"));
        assert!(!loader.done(), "still running");
        loader.started -= LIMIT;
        assert!(loader.done());
        let pid = loader.child.id();
        drop(loader);
        // Reaped: no process, not even a zombie, has its id.
        assert!(Command::new("kill").args(["-0", &pid.to_string()]).status().is_ok_and(|s| !s.success()));
    }
}
