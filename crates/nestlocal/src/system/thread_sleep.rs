//! The Linux Thread stack may suspend only while its next alarm is armed
//! and the radio interrupt is high. The daemon clears its deadline while busy.
//! Its record (platform/common/radio/thread/host-sleep.cpp) has its process
//! ID, whether the unit is a sleepy end device, and the deadline.

const RECORD: &str = "/run/nestlocal-thread-sleep";

#[cfg(any(target_os = "linux", test))]
fn deadline_ready(state: &[u8], now_us: u64) -> bool {
    state.len() == 16 && u64::from_le_bytes(state[8..16].try_into().unwrap()).saturating_sub(now_us) > 200_000
}

fn sleepy(state: &[u8]) -> bool {
    state.len() == 16 && state[4..8] != [0; 4]
}

fn thread() -> bool {
    std::path::Path::new("/sys/class/net/thread0").exists()
}

/// Whether the unit has Thread, and not as a sleepy end device: the stack then works every second.
pub fn router() -> bool {
    thread() && !std::fs::read(RECORD).is_ok_and(|state| sleepy(&state))
}

#[cfg(target_os = "linux")]
pub fn ready() -> bool {
    let Ok(state) = std::fs::read(RECORD) else {
        return false;
    };
    if state.len() != 16 {
        return false;
    }
    let pid = u32::from_le_bytes(state[..4].try_into().unwrap());
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // The record and OpenThread use CLOCK_BOOTTIME, which includes suspend.
    if pid == 0
        || pid > i32::MAX as u32
        || unsafe { libc::kill(pid as i32, 0) } != 0
        || unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0
    {
        return false;
    }
    deadline_ready(&state, now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000)
        && !crate::zigbee::wakeup::pending()
}

#[cfg(not(target_os = "linux"))]
pub fn ready() -> bool {
    false
}

pub fn blocked() -> bool {
    thread() && !ready()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_an_idle_daemon_with_time_to_suspend_and_resume() {
        let mut state = [0; 16];
        assert!(!deadline_ready(&[], 0));
        assert!(!deadline_ready(&state, 0));
        state[8..].copy_from_slice(&5_000_000u64.to_le_bytes());
        assert!(deadline_ready(&state, 4_799_999));
        assert!(!deadline_ready(&state, 4_800_000));
        assert!(!deadline_ready(&state, 6_000_000));
    }

    #[test]
    fn the_record_tells_a_sleepy_end_device_from_a_router() {
        let mut state = [0; 16];
        assert!(!sleepy(&state));
        state[4] = 1;
        assert!(sleepy(&state));
        assert!(!sleepy(&state[..12]), "a record being written");
    }
}
