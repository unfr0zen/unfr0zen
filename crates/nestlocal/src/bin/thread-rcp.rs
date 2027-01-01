//! Nest SPI to OpenThread HDLC bridge. Requires exclusive radio access.
use std::time::Duration;

use nestlocal::{
    boot_time, device,
    radio::{spi, wakeup},
};

/// In an answer's marker: a sleepy end device's radio, which sleeps soon after.
const SLEEPS: u8 = 8;
/// How long after its answer the radio takes the next command without a wake:
/// it stays awake for 50 ms (rcp.c's HOST_MS).
const AWAKE: Duration = Duration::from_millis(25);

struct Radio {
    spi: spi::Spi,
    wake: device::NcpWake,
    /// When the radio, one that sleeps, last answered, since boot.
    answered: Option<Duration>,
}

impl Radio {
    fn command(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        // It does not sleep either while nHOST_INT is low, before it is read.
        let awake = self.answered.is_none_or(|at| boot_time() < at + AWAKE) || self.spi.host_int();
        let answer = match awake.then(|| self.spi.ezsp(frame)) {
            Some(Err(e)) if self.answered.is_some() && e == spi::NO_ANSWER => None,
            answer => answer,
        };
        let (answer, sleeps) = unmarked(answer.unwrap_or_else(|| self.spi.ezsp_waking(frame, self.wake))?);
        self.answered = sleeps.then(boot_time);
        Ok(answer)
    }
}

/// An answer without SLEEPS, and whether it had it.
fn unmarked(mut answer: Vec<u8>) -> (Vec<u8>, bool) {
    let sleeps = answer.first().is_some_and(|marker| marker & SLEEPS != 0);
    if let Some(marker) = answer.first_mut() {
        *marker &= !SLEEPS;
    }
    (answer, sleeps)
}

fn payload(response: &[u8]) -> Result<&[u8], String> {
    match response.split_first() {
        Some((0x52 | 0x54, data)) => Ok(data),
        Some((0x53, fault)) => Err(format!("RCP fault: {fault:02x?}")),
        _ => Err("invalid RCP response marker".into()),
    }
}

fn verify_identity(response: &[u8], expected: &str) -> Result<(), String> {
    let expected = expected.trim();
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err("invalid RCP firmware identity file".into());
    }
    if response.first() != Some(&0x52) || response.get(1..) != Some(expected.as_bytes()) {
        return Err("RCP firmware identity mismatch; radio needs flashing".into());
    }
    Ok(())
}

/// The RCP's command for the board's transmit power mode, and its answer: the
/// mode the radio is then in.
fn tx_power_mode(mode: u16) -> ([u8; 3], [u8; 3]) {
    let [low, high] = mode.to_le_bytes();
    ([7, low, high], [0x52, low, high])
}

/// The RCP's command for the daemon's request (host-sleep.cpp: three words, its
/// number, when to wake it, the channel for the radio's own polls).
fn alarm_command(request: &[u8; 12]) -> [u8; 6] {
    [3, request[4], request[5], request[6], request[7], request[8]]
}

/// The daemon's reply: its request's number, and whether it is to poll.
fn alarm_reply(request: &[u8; 12], answer: &[u8]) -> Result<[u8; 8], String> {
    let &[0x52, poll] = answer else {
        return Err(format!("RCP rejected host alarm: {answer:02x?}"));
    };
    Ok([request[0], request[1], request[2], request[3], poll, 0, 0, 0])
}

fn main() -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{fs::PermissionsExt, net::UnixDatagram};
    let trace = std::env::args().any(|arg| arg == "--trace");
    let mut spi = spi::Spi::open()?;
    wakeup::arm()?;
    spi.reset().map_err(|e| format!("resetting the radio: {e}"))?;
    let mut radio = Radio { spi, wake: device::radio()?.ncp_wake, answered: None };
    let status = radio.command(&[0]).map_err(|e| format!("RCP status: {e}"))?;
    if status != [0x52, 2, 0] {
        return Err(format!("unsupported RCP: {status:02x?}"));
    }
    let args: Vec<_> = std::env::args().collect();
    let identity_path = match args.iter().position(|arg| arg == "--identity") {
        Some(index) => args.get(index + 1).ok_or("--identity requires a file")?.as_str(),
        None => "/usr/share/nestlocal/thread-rcp.identity",
    };
    let expected = std::fs::read_to_string(identity_path).map_err(|e| format!("{identity_path}: {e}"))?;
    verify_identity(&radio.command(&[4]).map_err(|e| format!("RCP identity: {e}"))?, &expected)?;
    if std::env::args().any(|arg| arg == "--probe") {
        return Ok(());
    }
    let (command, expected) = tx_power_mode(device::radio()?.tx_power_mode);
    let answer = radio.command(&command)?;
    if answer != expected {
        return Err(format!("RCP transmit power mode: {answer:02x?}, not {expected:02x?}"));
    }
    let mut master = -1;
    let mut slave = -1;
    let mut name = [0 as libc::c_char; 128];
    unsafe {
        if libc::openpty(&mut master, &mut slave, name.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut termios = std::mem::zeroed();
        if libc::tcgetattr(slave, &mut termios) != 0 {
            return Err("tcgetattr failed".into());
        }
        libc::cfmakeraw(&mut termios);
        if libc::tcsetattr(slave, libc::TCSANOW, &termios) != 0 {
            return Err("tcsetattr failed".into());
        }
        println!("{}", std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy());
    }
    let mut master = unsafe { std::fs::File::from_raw_fd(master) };
    let _slave = unsafe { std::fs::File::from_raw_fd(slave) };
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let mut buffer = [0u8; 116];
    let alarm_path = "/run/nestlocal-thread-wake.sock";
    let _ = std::fs::remove_file(alarm_path);
    let alarm = UnixDatagram::bind(alarm_path).map_err(|e| e.to_string())?;
    std::fs::set_permissions(alarm_path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    alarm.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut alarm_peer = None;
    let mut started = false;
    loop {
        let mut request = [0; 12];
        match alarm.recv_from(&mut request) {
            Ok((12, peer)) => {
                let peer = peer.as_pathname().ok_or("unnamed alarm peer")?.to_path_buf();
                let reply = alarm_reply(&request, &radio.command(&alarm_command(&request))?)?;
                alarm.send_to(&reply, &peer).map_err(|e| e.to_string())?;
                alarm_peer = Some(peer);
            }
            Ok(_) => return Err("invalid host alarm".into()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error.to_string()),
        }
        match master.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(length) => {
                started = true;
                if trace {
                    eprintln!("TX {:02x?}", &buffer[..length]);
                }
                let mut command = vec![1];
                command.extend_from_slice(&buffer[..length]);
                radio.command(&command)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error.to_string()),
        }
        if started && radio.spi.host_int() {
            let response = radio.command(&[2])?;
            let data = payload(&response)?;
            if trace {
                eprintln!("RX {data:02x?}");
            }
            master.write_all(data).map_err(|e| e.to_string())?;
            if response.first() == Some(&0x54) {
                if let Some(peer) = &alarm_peer {
                    alarm.send_to(&[], peer).map_err(|e| e.to_string())?;
                }
            }
            continue;
        }
        // The PTY carries host commands; POLLPRI signals a radio interrupt.
        let mut fds = [
            libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: radio.spi.host_int_fd(), events: libc::POLLPRI | libc::POLLERR, revents: 0 },
            libc::pollfd { fd: alarm.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if result < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // Reading the level also acknowledges the sysfs edge notification.
        radio.spi.host_int();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_identity_requires_exact_build_and_rejects_protocol_only_probes() {
        let expected = "0123456789abcdef".repeat(4);
        let mut response = vec![0x52];
        response.extend_from_slice(expected.as_bytes());
        assert!(verify_identity(&response, &format!("{expected}\n")).is_ok());
        assert!(verify_identity(&[0x52, 2, 0], &expected).is_err());
        response[64] = b'0';
        assert!(verify_identity(&response, &expected).is_err());
        assert!(verify_identity(&response, "invalid").is_err());
    }

    #[test]
    fn the_transmit_power_mode_is_sent_and_read_back_low_byte_first() {
        assert_eq!(tx_power_mode(0), ([7, 0, 0], [0x52, 0, 0]));
        assert_eq!(tx_power_mode(0x8002), ([7, 0x02, 0x80], [0x52, 0x02, 0x80]));
    }

    #[test]
    fn the_daemons_alarm_goes_to_the_radio_and_its_wish_for_a_poll_comes_back() {
        let request = [0xaa, 0xbb, 0, 0, 0x10, 0x27, 1, 0, 25, 0, 0, 0];
        assert_eq!(alarm_command(&request), [3, 0x10, 0x27, 1, 0, 25]);
        assert_eq!(alarm_reply(&request, &[0x52, 0]), Ok([0xaa, 0xbb, 0, 0, 0, 0, 0, 0]));
        assert_eq!(alarm_reply(&request, &[0x52, 1]), Ok([0xaa, 0xbb, 0, 0, 1, 0, 0, 0]));
        assert!(alarm_reply(&request, &[0x52, 2, 0]).is_err());
    }

    #[test]
    fn an_answer_says_whether_the_radio_sleeps_before_the_next_command() {
        assert_eq!(unmarked(vec![0x5a, 0x7e]), (vec![0x52, 0x7e], true));
        assert_eq!(unmarked(vec![0x5c, 0x08]), (vec![0x54, 0x08], true));
        for marker in [0x52, 0x53, 0x54] {
            assert_eq!(unmarked(vec![marker, 0x08]), (vec![marker, 0x08], false));
        }
        assert_eq!(unmarked(vec![]), (vec![], false));
    }

    #[test]
    fn every_hdlc_payload_byte_is_distinct_from_fault_reporting() {
        for byte in 0..=255 {
            assert_eq!(payload(&[0x52, byte]).unwrap(), &[byte]);
        }
        assert!(payload(&[0x52]).unwrap().is_empty());
        assert!(payload(&[0x54]).unwrap().is_empty());
        assert_eq!(payload(&[0x54, 0x7e]).unwrap(), &[0x7e]);
        assert!(payload(&[0x53, 0xee, 1, 0]).unwrap_err().starts_with("RCP fault:"));
        assert!(payload(&[]).is_err());
    }
}
