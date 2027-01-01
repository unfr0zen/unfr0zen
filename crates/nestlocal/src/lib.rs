//! What the nestlocal service and the thread-rcp bridge share: the units'
//! device tables, the radio's SPI, its wake line, and the time since boot.

use std::time::Duration;

pub mod device;
pub mod radio;

pub use radio::{spi, wakeup as radio_wakeup};

/// Time since boot, counting sleep.
pub fn boot_time() -> Duration {
    #[cfg(target_os = "linux")]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(not(target_os = "linux"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: now is a valid timespec for the call to fill.
    unsafe { libc::clock_gettime(CLOCK, &mut now) };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}
