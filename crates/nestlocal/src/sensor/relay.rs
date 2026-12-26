//! Relay the DA14580 ROM upload, then multiplex complete GTL messages on the PTY.
use super::chip::{self, Scan, ACK, SOH, STX, TO_CHIP};

const NAK: u8 = 0x15;
/// The boot ROM's STX, sent at 57600 Bd, as the UART reads it at the
/// firmware's 115200 Bd.
const STX_AT_FIRMWARE_SPEED: u8 = 0x18;

fn gtl_frame(input: &mut Vec<u8>) -> Option<Vec<u8>> {
    chip::take_frame(input, &[0x05], 0..=usize::from(u16::MAX))
}

// The DA14580 ROM subtracts the six-byte advertiser address without checking the length.
// nlclient uses nl_ble_app_firmware.bin for scanning. Only hook the handlers if the guard was written.
const GUARDED_IMAGE: usize = 31520;
const PATCHES: [(usize, &[u8], &[u8]); 3] = [
    (
        // In unused space, mark lengths outside 6..=37 with a type the ROM drops.
        0x3e8,
        &[0xff; 52],
        &[
            0x0a, 0x4b, 0x00, 0xe0, 0x0a, 0x4b, 0x08, 0xb4, 0x07, 0x48, 0x00, 0x68, 0x08, 0x21, 0x82, 0x88, 0x93, 0x04,
            0x9b, 0x0e, 0x06, 0x3b, 0x1f, 0x2b, 0x02, 0xd9, 0x0f, 0x23, 0x1a, 0x43, 0x82, 0x80, 0x2e, 0x30, 0x01, 0x39,
            0xf3, 0xd1, 0x00, 0xbd, 0x40, 0x03, 0x08, 0x00, 0x3b, 0x66, 0x02, 0x00, 0x2b, 0x66, 0x02, 0x00,
        ],
    ),
    // Every fourth packet: bl lld_evt_rx_isr -> bl 0x200003e8
    (0x2d4c, &[0x04, 0xf0, 0x06, 0xf9], &[0xfd, 0xf7, 0x4c, 0xfb]),
    // Those left when a scan window ends: bl lld_evt_end_isr -> bl 0x200003ec
    (0x2d82, &[0x04, 0xf0, 0xf1, 0xf8], &[0xfd, 0xf7, 0x33, 0xfb]),
];

enum Phase {
    Header,
    Upload { left: usize, xor: u8, xor_delta: u8, next_patch: usize },
    Checksum { want: u8, xor_delta: u8 },
    Running,
}
struct Relay {
    phase: Phase,
    host: Vec<u8>,
    radio: Vec<u8>,
    scan: Scan,
    header_acked: bool,
}

impl Relay {
    fn new() -> Self {
        Self { phase: Phase::Header, host: Vec::new(), radio: Vec::new(), scan: Scan::default(), header_acked: false }
    }

    fn host_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.host.extend_from_slice(bytes);
        let mut send = Vec::new();
        loop {
            match &mut self.phase {
                Phase::Header => {
                    let start = self.host.iter().position(|&b| b == SOH).unwrap_or(self.host.len());
                    self.host.drain(..start);
                    if self.host.len() < 3 {
                        break;
                    }
                    let length = u16::from_le_bytes([self.host[1], self.host[2]]);
                    send.extend(self.host.drain(..3));
                    // Nest's bootloader version query uses a reserved length.
                    if length != 0xff7f {
                        let left = usize::from(length);
                        let next_patch = if left == GUARDED_IMAGE { 0 } else { PATCHES.len() };
                        self.phase = Phase::Upload { left, xor: 0, xor_delta: 0, next_patch };
                    }
                }
                Phase::Upload { left, xor, xor_delta, next_patch } => {
                    let mut count = (*left).min(self.host.len());
                    let mut patch = None;
                    if let Some(&(at, from, to)) = PATCHES.get(*next_patch) {
                        let offset = GUARDED_IMAGE - *left;
                        if offset < at {
                            count = count.min(at - offset);
                        } else if self.host.len() < from.len() {
                            break;
                        } else {
                            count = from.len();
                            if self.host[..count] == *from {
                                patch = Some(to);
                                *next_patch += 1;
                                if *next_patch == PATCHES.len() {
                                    crate::logf!("BLE relay: guarded the chip firmware against short adverts");
                                }
                            } else {
                                *next_patch = PATCHES.len();
                            }
                        }
                    }
                    for (i, b) in self.host.drain(..count).enumerate() {
                        let out = patch.map_or(b, |to| to[i]);
                        *xor ^= out;
                        *xor_delta ^= b ^ out;
                        send.push(out);
                    }
                    *left -= count;
                    if *left == 0 {
                        self.phase = Phase::Checksum { want: *xor, xor_delta: *xor_delta };
                    } else if count == 0 {
                        break;
                    }
                }
                Phase::Checksum { .. } => {
                    // The loader waits for the XOR before sending its final ACK.
                    self.host.clear();
                    break;
                }
                Phase::Running => {
                    let Some(frame) = gtl_frame(&mut self.host) else { break };
                    if frame.starts_with(&TO_CHIP) && frame.len() >= 11 {
                        self.scan.observe(u16::from_le_bytes([frame[9], frame[10]]), &frame[11..]);
                    }
                    send.extend(frame);
                }
            }
        }
        send
    }

    /// The chip is back in its boot ROM: an STX where the next message would start.
    fn chip_restarted(&self, bytes: &[u8]) -> bool {
        matches!(self.phase, Phase::Running)
            && self.radio.is_empty()
            && matches!(bytes.first(), Some(&(STX | STX_AT_FIRMWARE_SPEED)))
    }

    /// The checksum follows the ROM's header ACK, even if both arrive in one read.
    fn radio_bytes(&mut self, bytes: &[u8]) -> (Vec<u8>, Option<u8>) {
        let mut reply = None;
        let mut send = Vec::new();
        for &byte in bytes {
            match self.phase {
                Phase::Header => send.push(byte),
                Phase::Upload { .. } | Phase::Checksum { .. } if !self.header_acked => {
                    if byte == NAK {
                        // Boot ROM NAK: the loader can retry the header.
                        self.phase = Phase::Header;
                        self.host.clear();
                    }
                    self.header_acked = byte == ACK;
                    send.push(byte);
                }
                Phase::Checksum { want, xor_delta } => {
                    // nlclient checks the chip's XOR against the image it sent.
                    send.push(byte ^ xor_delta);
                    if byte == want {
                        self.phase = Phase::Running;
                        reply = Some(ACK);
                    } else {
                        self.phase = Phase::Header;
                        self.header_acked = false;
                        reply = Some(NAK);
                    }
                }
                Phase::Running => self.radio.push(byte),
                Phase::Upload { .. } => send.push(byte),
            }
        }
        while let Some(frame) = gtl_frame(&mut self.radio) {
            send.extend(frame);
        }
        (send, reply)
    }
}

#[cfg(target_os = "linux")]
pub(super) mod uart {
    use super::*;
    use crate::sensor::Sensor;
    use std::collections::VecDeque;
    use std::fs::{self, File};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn line(uart: &File, firmware: bool) -> io::Result<()> {
        let fd = uart.as_raw_fd();
        // SAFETY: tcgetattr initializes termios for the open UART.
        unsafe {
            let mut options = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut options) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut options);
            options.c_cflag |= libc::CLOCAL | libc::CREAD;
            options.c_cflag &= !libc::CRTSCTS;
            if firmware {
                options.c_cflag |= libc::CRTSCTS;
            }
            let speed = if firmware { libc::B115200 } else { libc::B57600 };
            libc::cfsetispeed(&mut options, speed);
            libc::cfsetospeed(&mut options, speed);
            if libc::tcsetattr(fd, libc::TCSADRAIN, &options) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn write(mut file: &File, mut data: &[u8]) -> io::Result<()> {
        let until = Instant::now() + Duration::from_secs(2);
        while !data.is_empty() {
            match file.write(data) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < until => {
                    let mut poll = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                    // SAFETY: poll points to a live descriptor.
                    unsafe {
                        libc::poll(&mut poll, 1, 25);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn reset_chip(radio: &File, reset: &Path) -> io::Result<Relay> {
        fs::write(reset, b"1\n")?;
        std::thread::sleep(Duration::from_millis(1));
        // SAFETY: radio owns the UART's descriptor.
        unsafe {
            libc::tcflush(radio.as_raw_fd(), libc::TCIOFLUSH);
        }
        line(radio, false)?;
        fs::write(reset, b"0\n")?;
        unsafe {
            libc::ioctl(radio.as_raw_fd(), libc::TIOCSBRK);
        }
        // Hold TX low while the boot ROM samples its UART pads.
        std::thread::sleep(Duration::from_millis(250));
        unsafe {
            libc::ioctl(radio.as_raw_fd(), libc::TIOCCBRK);
        }
        Ok(Relay::new())
    }

    fn session(
        node: &Path,
        reset: &Path,
        mut host: &File,
        mut events: &File,
        value: &Path,
        sensor: Option<&Sensor>,
        relay_wanted: &impl Fn() -> bool,
    ) -> io::Result<Scan> {
        let mut radio =
            fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK).open(node)?;
        let mut relay = reset_chip(&radio, reset)?;
        let mut buffer = [0; 512];
        let mut pending = VecDeque::<u8>::new();
        let mut frame_wait = Duration::ZERO;
        loop {
            if !relay_wanted() {
                return Ok(std::mem::take(&mut relay.scan));
            }
            let mut polls = [events.as_raw_fd(), host.as_raw_fd(), radio.as_raw_fd()].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            if !pending.is_empty() {
                polls[1].events |= libc::POLLOUT;
                polls[2].events = 0;
            }
            let polled_at = Instant::now();
            // SAFETY: polls holds three initialized descriptors throughout the call.
            if unsafe { libc::poll(polls.as_mut_ptr(), 3, 250) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if pending.is_empty() && !relay.radio.is_empty() {
                // Count only time spent listening. A full 65535-byte payload takes under six seconds at 115200 baud.
                frame_wait += polled_at.elapsed();
            }
            if polls.iter().any(|p| p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if polls[0].revents != 0 {
                if events.read(&mut buffer)? == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                if fs::read(value)?.first() == Some(&b'0') {
                    pending.clear();
                    frame_wait = Duration::ZERO;
                    relay = reset_chip(&radio, reset)?;
                    continue;
                }
            }
            if polls[1].revents & libc::POLLOUT != 0 {
                match host.write(pending.as_slices().0) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        pending.drain(..n);
                    }
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                    Err(e) => return Err(e),
                }
            }
            if polls[1].revents & libc::POLLIN != 0 {
                let count = host.read(&mut buffer)?;
                let bytes = relay.host_bytes(&buffer[..count]);
                write(&radio, &bytes)?;
            }
            if polls[2].revents != 0 {
                let count = radio.read(&mut buffer)?;
                if relay.chip_restarted(&buffer[..count]) {
                    return Err(io::Error::other("BLE chip restarted"));
                }
                let (bytes, reply) = relay.radio_bytes(&buffer[..count]);
                if let Some(byte) = reply {
                    write(&radio, &[byte])?;
                }
                if reply == Some(ACK) {
                    line(&radio, true)?;
                    std::thread::sleep(Duration::from_millis(20));
                }
                if relay.radio.is_empty() || !bytes.is_empty() {
                    frame_wait = Duration::ZERO;
                }
                pending.extend(bytes);
            }
            if frame_wait >= Duration::from_secs(8) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "incomplete BLE radio frame"));
            }
            if !pending.is_empty() {
                continue;
            }
            let Some(sensor) = sensor else { continue };
            if relay.scan.listening(sensor.id()) {
                if let Some(report) = sensor.due() {
                    pending.extend(chip::Chip::advertisement(&report));
                }
            } else {
                sensor.quiet_tick();
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn pty_relay_transfers_firmware_and_interleaves_complete_reports() {
        use std::os::unix::net::UnixStream;
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("radio");
        let (radio_master, _slave) = crate::sensor::port::open_pty(&node).unwrap();
        let radio = File::from(radio_master);
        let link = dir.path().join("nlclient-pty");
        let (peer, _holder_slave) = crate::sensor::port::open_pty(&link).unwrap();
        let open_client =
            || fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&link).unwrap();
        let mut client = open_client();
        let (mut trigger, events) = UnixStream::pair().unwrap();
        let reset = dir.path().join("reset");
        let value = dir.path().join("value");
        fs::write(&value, b"0").unwrap();
        let sensor =
            Sensor::open(&dir.path().join("identity"), "S", &dir.path().join("settings"), Duration::from_secs(600))
                .unwrap();
        sensor.set(19.5).unwrap();
        let short_id = (sensor.id() as u16).to_le_bytes();
        let reset_file = reset.clone();
        let session = std::thread::spawn(move || {
            session(
                &node,
                &reset,
                &File::from(peer),
                &File::from(std::os::fd::OwnedFd::from(events)),
                &value,
                Some(&sensor),
                &|| true,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while fs::read(&reset_file).unwrap_or_default() != b"0\n" {
            assert!(Instant::now() < deadline, "relay did not reset the radio");
            std::thread::sleep(Duration::from_millis(5));
        }
        fn read_bytes(mut file: &File, len: usize) -> Vec<u8> {
            let mut bytes = vec![0; len];
            let mut n = 0;
            let deadline = Instant::now() + Duration::from_secs(3);
            while n < len {
                match file.read(&mut bytes[n..]) {
                    Ok(count) => n += count,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("{e}"),
                }
                assert!(Instant::now() < deadline, "UART read timeout");
            }
            bytes
        }
        let radio_read = |expected: &[u8]| assert_eq!(read_bytes(&radio, expected.len()), expected);
        write(&radio, &[STX]).unwrap();
        assert_eq!(read_bytes(&client, 1), [STX]);
        client.write_all(&[SOH, 1, 0, 0x11]).unwrap();
        radio_read(&[SOH, 1, 0, 0x11]);
        write(&radio, &[ACK, 0x12]).unwrap();
        radio_read(&[NAK]);
        assert_eq!(read_bytes(&client, 2), [ACK, 0x12]);
        client.write_all(&[NAK]).unwrap();
        client.write_all(&[SOH, 2, 0]).unwrap();
        radio_read(&[SOH, 2, 0]);
        write(&radio, &[ACK]).unwrap();
        assert_eq!(read_bytes(&client, 1), [ACK]);
        client.write_all(&[0x11, 0x22]).unwrap();
        radio_read(&[0x11, 0x22]);
        write(&radio, &[0x33]).unwrap();
        radio_read(&[ACK]);
        assert_eq!(read_bytes(&client, 1), [0x33]);
        client.write_all(&[ACK]).unwrap();
        drop(client);
        client = open_client();
        let foreign = [5, 7, 1, 2, 3, 4, 5, 0, 0];
        client.write_all(&foreign).unwrap();
        radio_read(&foreign);
        write(&radio, &foreign).unwrap();
        assert_eq!(read_bytes(&client, foreign.len()), foreign);
        let mut large = vec![5, 7, 1, 2, 3, 4, 5, 0, 128];
        large.extend((0..32768).map(|i| i as u8));
        write(&radio, &large).unwrap();
        std::thread::sleep(Duration::from_millis(2200));
        assert_eq!(read_bytes(&client, large.len()), large);
        let real = chip::Chip::advertisement(&[1, 2, 3]);
        write(&radio, &real[..7]).unwrap();
        for (op, body) in [(1u16, vec![]), (0x3c, vec![1, short_id[0], short_id[1]]), (9, vec![])] {
            let mut frame = TO_CHIP.to_vec();
            frame.extend_from_slice(&((body.len() + 2) as u16).to_le_bytes());
            frame.extend_from_slice(&op.to_le_bytes());
            frame.extend(body);
            client.write_all(&frame).unwrap();
            radio_read(&frame);
        }
        let report = read_bytes(&client, 11 + crate::sensor::beacon::REPORT_LEN);
        assert_eq!(&report[..7], &chip::TO_HOST);
        assert_eq!(&report[9..11], &0x11u16.to_le_bytes());
        write(&radio, &real[7..]).unwrap();
        assert_eq!(read_bytes(&client, real.len()), real);
        fs::write(&reset_file, b"pending").unwrap();
        trigger.write_all(b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while fs::read(&reset_file).unwrap() != b"0\n" {
            assert!(Instant::now() < deadline, "nlclient reset did not reach the radio");
            std::thread::sleep(Duration::from_millis(5));
        }
        client.write_all(&[SOH, 1, 0, 17]).unwrap();
        radio_read(&[SOH, 1, 0, 17]);
        write(&radio, &[ACK, 17]).unwrap();
        radio_read(&[ACK]);
        assert_eq!(read_bytes(&client, 2), [ACK, 17]);
        write(&radio, &[5, 0, 0, 0, 0, 0, 0, 255, 255]).unwrap();
        write(&radio, &foreign).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session.is_finished() {
            assert!(Instant::now() < deadline, "incomplete frame held the relay");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(session.join().unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[cfg(test)]
    #[test]
    fn withdrawing_the_last_sensor_releases_the_uart() {
        use crate::sensor::paired::Keys;
        use crate::sensor::port::open_pty;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("radio");
        let (_radio, _slave) = open_pty(&node).unwrap();
        let (host, _client) = open_pty(&dir.path().join("client")).unwrap();
        let (_trigger, events) = UnixStream::pair().unwrap();
        let reset = dir.path().join("reset");
        let keys = Keys::default();
        keys.write().unwrap().insert("sensor".into(), "key".into());
        let relay_keys = keys.clone();
        let (done, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                run(&node, &reset, &host.into(), &OwnedFd::from(events).into(), &reset, None, &|| {
                    !relay_keys.read().unwrap().is_empty()
                });
                done.send(()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while fs::read(&reset).unwrap_or_default() != b"0\n" {
                if Instant::now() >= deadline {
                    keys.write().unwrap().clear();
                    panic!("relay did not open the UART");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            keys.write().unwrap().clear();
            released.recv_timeout(Duration::from_secs(3)).unwrap();
        });
    }

    fn retry_delay(previous: Duration, session: Duration) -> Duration {
        let maximum = Duration::from_secs(60);
        if session >= maximum {
            Duration::from_secs(1)
        } else {
            (previous * 2).clamp(Duration::from_secs(1), maximum)
        }
    }

    #[cfg(test)]
    #[test]
    fn retries_back_off_until_a_session_has_been_stable() {
        let mut delay = Duration::ZERO;
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            delay = retry_delay(delay, Duration::from_millis(300));
            assert_eq!(delay, Duration::from_secs(seconds));
        }
        assert_eq!(retry_delay(delay, Duration::from_secs(60)), Duration::from_secs(1));
    }

    pub fn run(
        node: &Path,
        reset: &Path,
        host: &File,
        events: &File,
        value: &Path,
        sensor: Option<&Sensor>,
        relay_wanted: &impl Fn() -> bool,
    ) -> Scan {
        let mut delay = Duration::ZERO;
        while relay_wanted() {
            let started = Instant::now();
            match session(node, reset, host, events, value, sensor, relay_wanted) {
                Ok(scan) => return scan,
                Err(e) => {
                    delay = retry_delay(delay, started.elapsed());
                    crate::logf!("BLE relay: {e}; retrying in {} s", delay.as_secs());
                    let until = Instant::now() + delay;
                    while Instant::now() < until && relay_wanted() {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }
        }
        Scan::default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejected_header_can_be_retried_without_a_reset() {
        let mut relay = Relay::new();
        assert_eq!(relay.host_bytes(&[SOH, 4, 0]), [SOH, 4, 0]);
        assert_eq!(relay.radio_bytes(&[NAK]), (vec![NAK], None));
        assert_eq!(relay.host_bytes(&[SOH, 1, 0]), [SOH, 1, 0]);
        assert_eq!(relay.radio_bytes(&[ACK]), (vec![ACK], None));
        assert_eq!(relay.host_bytes(&[0x15]), [0x15]);
        assert_eq!(relay.radio_bytes(&[0x15]), (vec![0x15], Some(ACK)));
    }

    #[test]
    fn relay_preserves_unknown_gtl_messages_in_both_directions() {
        let mut relay = Relay::new();
        relay.host_bytes(&[SOH, 1, 0, 17]);
        let mut frames = vec![5, 2, 3, 4, 5, 6, 7, 0, 0];
        frames.extend_from_slice(&TO_CHIP);
        frames.extend_from_slice(&[1, 0, 5]);
        frames.extend_from_slice(&[5, 9, 8, 7, 6, 5, 4, 1, 4]);
        frames.extend([5; 1025]);
        let mut start = vec![ACK, 17];
        start.extend_from_slice(&frames[..4]);
        assert_eq!(relay.radio_bytes(&start), (vec![ACK, 17], Some(ACK)));
        assert_eq!(relay.radio_bytes(&frames[4..]), (frames.clone(), None));
        assert!(relay.host_bytes(&frames[..5]).is_empty());
        assert_eq!(relay.host_bytes(&frames[5..]), frames);
    }

    #[test]
    fn a_rom_stx_between_messages_at_either_speed_is_a_restart() {
        let mut relay = Relay::new();
        assert!(!relay.chip_restarted(&[STX]), "the ROM offers firmware before the upload");
        relay.host_bytes(&[SOH, 1, 0, 17]);
        relay.radio_bytes(&[ACK, 17]);
        for stx in [STX, STX_AT_FIRMWARE_SPEED] {
            assert!(relay.chip_restarted(&[stx, 0]));
        }
        assert!(!relay.chip_restarted(&chip::Chip::advertisement(&[1])));
        relay.radio_bytes(&chip::Chip::advertisement(&[1])[..5]);
        assert!(!relay.chip_restarted(&[STX_AT_FIRMWARE_SPEED]), "a byte inside a message");
    }

    #[test]
    fn relay_guards_only_the_central_firmware() {
        let xor = |b: &[u8]| b.iter().fold(0, |x, b| x ^ b);
        let upload = |image: &[u8], error: u8| {
            let mut relay = Relay::new();
            relay.host_bytes(&[SOH, image.len() as u8, (image.len() >> 8) as u8]);
            relay.radio_bytes(&[ACK]);
            let sent: Vec<u8> = image.chunks(7).flat_map(|chunk| relay.host_bytes(chunk)).collect();
            let reply = if error == 0 { ACK } else { NAK };
            assert_eq!(relay.radio_bytes(&[xor(&sent) ^ error]), (vec![xor(image) ^ error], Some(reply)));
            sent
        };
        let [(at, space, guard), hooks @ ..] = PATCHES;
        let mut image = vec![0; GUARDED_IMAGE];
        image[at..at + space.len()].copy_from_slice(space);
        for (hook, original, _) in hooks {
            image[hook..hook + original.len()].copy_from_slice(original);
        }
        let mut expected = image.clone();
        for (at, _, patch) in PATCHES {
            expected[at..at + patch.len()].copy_from_slice(patch);
        }
        assert!(upload(&image, 0) == expected);
        assert!(upload(&image, 1) == expected);
        let shorter = &image[..image.len() - 1];
        assert!(upload(shorter, 0) == shorter);

        image[at] = 0;
        assert!(upload(&image, 0) == image);
        // A mismatched hook leaves the guard in place but never calls it.
        image[at] = space[0];
        image[hooks[0].0] ^= 1;
        expected.copy_from_slice(&image);
        expected[at..at + guard.len()].copy_from_slice(guard);
        assert!(upload(&image, 0) == expected);
    }

    #[test]
    fn upload_checks_the_radio_before_starting_the_application() {
        let mut relay = Relay::new();
        assert!(relay.host_bytes(&[SOH, 2]).is_empty());
        assert_eq!(relay.host_bytes(&[0, 17, 34]), [SOH, 2, 0, 17, 34]);
        assert_eq!(relay.radio_bytes(&[ACK, 51]), (vec![ACK, 51], Some(ACK)));
        let frame = chip::Chip::advertisement(&[7; chip::MAX_PAYLOAD - 2]);
        for byte in &frame[..frame.len() - 1] {
            assert!(relay.radio_bytes(&[*byte]).0.is_empty())
        }
        assert_eq!(relay.radio_bytes(&frame[frame.len() - 1..]).0, frame);
    }
}
