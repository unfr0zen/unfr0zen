//! Motion seen by something else in the home, given to nlclient as its own
//! motion sensor's. The backplate reports the far-field PIR to nlclient over
//! a UART, in frames of
//!
//!   d5 aa 96 | type, u16 LE | length, u16 LE | payload | CRC-16/XMODEM, u16 LE
//!
//! the CRC over type, length and payload. A motion report is type 5 with two
//! u16 bitmaps of the samples that crossed the threshold; nlclient counts any
//! that is not zero as motion. It then does what it does for the backplate's
//! own: Home/Away Assist ends an Auto-Away (Eco by touched_by 1, the unit's
//! own), and the display lights as it does for someone seen from afar. The
//! event log gets no RealTimeOccupancy line or buffer bucket for it, so
//! occupancy.rs, and MQTT's occupancy, do not follow.
//!
//! The frame goes into the UART's receive queue with TIOCSTI, as if the
//! backplate had sent it: nothing is written to the backplate, which keeps
//! the heating wires. nlclient's UART is raw with echo off, so the bytes are
//! not sent on either. A frame that lands inside one the backplate is sending
//! fails its CRC, and nlclient drops it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::logf;

/// The backplate's motion report, as nlclient numbers it (read from 6.4-8,
/// where type 4 is MSG_WIRES: the numbering is nlclient's own).
const MSG_PIR: u16 = 5;
/// Two bitmaps the backplate sends for a walk past the unit.
const PATTERN: [u16; 2] = [0x7800, 0x0fff];
/// The backplate reports motion every 10 s at most; reports closer together
/// are taken, and dropped.
pub const SPACING: Duration = Duration::from_secs(10);

pub(crate) type Inject = Box<dyn Fn(&str, &[u8]) -> std::io::Result<()> + Send + Sync>;

pub struct Motion {
    uart: &'static str,
    inject: Inject,
    last: Mutex<Option<Instant>>,
}

impl Motion {
    /// Motion through the backplate UART nlclient reads.
    pub fn new(uart: &'static str) -> Motion {
        Motion::with(uart, Box::new(inject))
    }

    /// Motion handed to `inject` in place of the UART.
    pub(crate) fn with(uart: &'static str, inject: Inject) -> Motion {
        Motion { uart, inject, last: Mutex::new(None) }
    }

    /// Hands nlclient one motion report, unless one went less than SPACING
    /// ago. Whether it sent one.
    pub fn report(&self) -> Result<bool, String> {
        let mut last = self.last.lock().unwrap();
        if last.is_some_and(|at| at.elapsed() < SPACING) {
            return Ok(false);
        }
        (self.inject)(self.uart, &frame(MSG_PIR, &payload(PATTERN))).map_err(|e| format!("{}: {e}", self.uart))?;
        *last = Some(Instant::now());
        logf!("motion: reported to nlclient");
        Ok(true)
    }
}

fn payload(words: [u16; 2]) -> [u8; 4] {
    let [a, b] = words.map(u16::to_le_bytes);
    [a[0], a[1], b[0], b[1]]
}

/// A backplate frame of the type and payload.
pub fn frame(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0xd5, 0xaa, 0x96];
    f.extend_from_slice(&kind.to_le_bytes());
    f.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    f.extend_from_slice(payload);
    let crc = crc16_xmodem(&f[3..]);
    f.extend_from_slice(&crc.to_le_bytes());
    f
}

/// CRC-16/XMODEM (polynomial 0x1021, starting at 0), libnlappcore's crc16_ccitt.
fn crc16_xmodem(bytes: &[u8]) -> u16 {
    bytes.iter().fold(0u16, |crc, &b| {
        (0..8).fold(crc ^ (u16::from(b) << 8), |c, _| if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 })
    })
}

#[cfg(target_os = "linux")]
fn inject(uart: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(uart)?;
    for b in bytes {
        // SAFETY: TIOCSTI reads one byte through the pointer, which is valid.
        if unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSTI, b as *const u8) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn inject(_uart: &str, _bytes: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::other("TIOCSTI is Linux only"))
}

/// A Motion that counts its reports instead of sending them.
#[cfg(test)]
pub(crate) fn counting() -> (std::sync::Arc<Motion>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let sent = std::sync::Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let motion = Motion::with(
        "/dev/null",
        Box::new(move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }),
    );
    (std::sync::Arc::new(motion), sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_motion_frame_is_the_one_nlclient_took_as_motion() {
        // Injected on a gen 3 (6.4-8): "publishing pir msg true (0x7800 0x0fff)".
        assert_eq!(
            frame(MSG_PIR, &payload(PATTERN)),
            [0xd5, 0xaa, 0x96, 0x05, 0x00, 0x04, 0x00, 0x00, 0x78, 0xff, 0x0f, 0xa6, 0xcd]
        );
    }

    #[test]
    fn the_crc_is_xmodems() {
        assert_eq!(crc16_xmodem(b"123456789"), 0x31c3);
        assert_eq!(crc16_xmodem(&[]), 0);
    }

    #[test]
    fn reports_closer_than_the_spacing_are_dropped() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let m = Motion::with(
            "/dev/ttyBP",
            Box::new(move |uart, bytes| {
                log.lock().unwrap().push((uart.to_string(), bytes.to_vec()));
                Ok(())
            }),
        );
        assert_eq!(m.report(), Ok(true));
        assert_eq!(m.report(), Ok(false));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "/dev/ttyBP");
        assert_eq!(sent[0].1, frame(MSG_PIR, &payload(PATTERN)));
    }

    #[test]
    fn a_failed_report_is_an_error_and_the_next_is_tried() {
        let m = Motion::with("/dev/ttyBP", Box::new(|_, _| Err(std::io::Error::other("no"))));
        assert_eq!(m.report(), Err("/dev/ttyBP: no".into()));
        assert_eq!(m.report(), Err("/dev/ttyBP: no".into()), "a failure does not start the spacing");
    }
}
