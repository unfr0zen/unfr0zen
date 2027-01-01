//! The radio's SPI protocol (Silicon Labs' EZSP-SPI "SPIP"): the EM35x is an
//! SPI slave with three more lines, nRESET and nWAKE to it (nWAKE where the
//! device wires it), nHOST_INT from it; the device says where they are.
//!
//! A transaction is one chip select: the command and its terminator, then
//! 0xFF clocked until the radio answers (it pulls nHOST_INT low when it
//! has), then the answer and its terminator. Chip select is held across the
//! transaction's spidev messages: by the kernel with cs_change, or, where the
//! controller drops it after every message, as a GPIO driven here.
//! nHOST_INT low with no transaction under way means the radio has
//! something to tell (an EZSP callback, or that it has just reset).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::thread::sleep;
use std::time::{Duration, Instant};

const SPEED_HZ: u32 = 1_000_000;

const TERMINATOR: u8 = 0xA7;
const EZSP_FRAME: u8 = 0xFE;
const VERSION: u8 = 0x0A;
const ALIVE: u8 = 0x0B;
const VERSION_2: u8 = 0x82;
const ALIVE_OK: u8 = 0xC1;
/// The longest EZSP frame the radio takes or gives.
pub const MAX_FRAME: usize = 133;

/// How long the radio may take to answer, and to come out of reset.
const ANSWER: Duration = Duration::from_millis(300);
const STARTUP: Duration = Duration::from_millis(7500);
/// How long the wake handshake may take: the SDK's Linux host allows this.
const WAKE_HANDSHAKE: Duration = Duration::from_millis(300);
/// How long the line that wakes the NCP is held where no handshake answers
/// it (chip select, which nWAKE follows, or nHOST_INT low already): past its
/// wake from deep sleep and its stack's power-up, when it checks the line
/// and, finding it held, stays awake.
const WAKE_HOLD: Duration = Duration::from_millis(20);
/// The SPI protocol's report of a transaction cut short.
const ABORTED: u8 = 0x02;
/// How many wakes are tried. One can come as a poll of its own wakes the
/// NCP, asked to sleep: it then misses nWAKE falling, or stays awake only for
/// the chip select pulse, sleeps again, and the alive check after is lost.
/// The next one finds it asleep and keeps it awake.
const WAKE_TRIES: u32 = 3;
/// How many times a command that the NCP loses is sent. It answers the one
/// after a lost command with the protocol's report of that.
const SEND_TRIES: u32 = 4;

/// How the errors of a command that the NCP lost begin.
pub const NO_ANSWER: &str = "no answer from the radio";
const NOT_TAKEN: &str = "SPI protocol error";

#[repr(C)]
#[derive(Default)]
struct Transfer {
    tx_buf: u64,
    rx_buf: u64,
    len: u32,
    speed_hz: u32,
    delay_usecs: u16,
    bits_per_word: u8,
    cs_change: u8,
    tx_nbits: u8,
    rx_nbits: u8,
    word_delay_usecs: u8,
    pad: u8,
}

// spidev's ioctls: _IOW('k', n, size).
const SPI_IOC_MESSAGE_1: u32 = 0x4020_6b00;
const SPI_IOC_WR_MODE: u32 = 0x4001_6b01;
const SPI_IOC_WR_BITS_PER_WORD: u32 = 0x4001_6b03;
const SPI_IOC_WR_MAX_SPEED_HZ: u32 = 0x4004_6b04;

pub struct Spi {
    dev: File,
    host_int: File,
    reset: File,
    wake: Option<File>,
    /// nWAKE is low since a handshake: the NCP waits for its release.
    held: bool,
    chip_select: Option<ChipSelect>,
    /// Tests answer transactions from this script instead of the radio.
    #[cfg(test)]
    script: std::collections::VecDeque<Result<Vec<u8>, String>>,
}

fn gpio(line: &str, write: bool) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(write).open(format!("{line}/value"))
}

/// nHOST_INT is low, read without opening the radio.
pub fn host_int_low() -> bool {
    let mut level = *b"1";
    crate::device::radio().is_ok_and(|radio| gpio(radio.host_int, false).and_then(|mut f| f.read(&mut level)).is_ok())
        && level[0] == b'0'
}

/// nSSEL as a GPIO, its pad taken from the SPI controller while this lives.
struct ChipSelect {
    value: File,
    line: &'static crate::device::ChipSelect,
}

impl ChipSelect {
    fn take(line: &'static crate::device::ChipSelect) -> Result<ChipSelect, String> {
        let dir = format!("/sys/class/gpio/gpio{}", line.gpio);
        if !std::path::Path::new(&dir).exists() {
            std::fs::write("/sys/class/gpio/export", line.gpio.to_string()).map_err(io("nSSEL export"))?;
        }
        // An output, high (deselected), before the pad is the GPIO's.
        std::fs::write(format!("{dir}/direction"), "high").map_err(io("nSSEL direction"))?;
        std::fs::write(line.pad, "0x4").map_err(io(line.pad))?;
        Ok(ChipSelect { value: gpio(&dir, true).map_err(io("nSSEL"))?, line })
    }

    fn select(&mut self, selected: bool) -> Result<(), String> {
        self.value.write_all(if selected { b"0" } else { b"1" }).map_err(io("nSSEL"))
    }
}

impl Drop for ChipSelect {
    /// The pad back to the SPI controller (mode 0), and the GPIO released,
    /// as zb-loader expects to find them.
    fn drop(&mut self) {
        let _ = self.select(false);
        let _ = std::fs::write(self.line.pad, "0x0");
        let _ = std::fs::write("/sys/class/gpio/unexport", self.line.gpio.to_string());
    }
}

fn io(what: &str) -> impl FnOnce(std::io::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

impl Spi {
    pub fn host_int_fd(&self) -> i32 {
        self.host_int.as_raw_fd()
    }

    pub fn open() -> Result<Spi, String> {
        let radio = crate::device::radio()?;
        let dev = OpenOptions::new().read(true).write(true).open(radio.spi).map_err(io(radio.spi))?;
        let fd = dev.as_raw_fd();
        let (mode, bits, speed) = (0u8, 8u8, SPEED_HZ);
        // SAFETY: each ioctl reads one value of the size its number encodes.
        let ok = unsafe {
            libc::ioctl(fd, SPI_IOC_WR_MODE as _, &mode) >= 0
                && libc::ioctl(fd, SPI_IOC_WR_BITS_PER_WORD as _, &bits) >= 0
                && libc::ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) >= 0
        };
        if !ok {
            return Err(format!("{}: {}", radio.spi, std::io::Error::last_os_error()));
        }
        // Requests nHOST_INT's interrupt, which poll and waking the unit
        // need; Nest's /etc/init.d/ncp does it for wpantund.
        std::fs::write(format!("{}/edge", radio.host_int), "falling").map_err(io("nHOST_INT edge"))?;
        Ok(Spi {
            #[cfg(test)]
            script: Default::default(),
            dev,
            host_int: gpio(radio.host_int, false).map_err(io("nHOST_INT"))?,
            reset: gpio(radio.reset, true).map_err(io("nRESET"))?,
            wake: radio.wake.map(|line| gpio(line, true)).transpose().map_err(io("nWAKE"))?,
            held: false,
            chip_select: radio.chip_select.as_ref().map(ChipSelect::take).transpose()?,
        })
    }

    /// nHOST_INT is low: the radio has something to say.
    pub fn host_int(&mut self) -> bool {
        let mut level = *b"1";
        let _ = self.host_int.seek(SeekFrom::Start(0));
        let _ = self.host_int.read(&mut level);
        level[0] == b'0'
    }

    /// Waits for nHOST_INT, up to `timeout`, on its falling-edge interrupt.
    pub fn wait_host_int(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.host_int() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let mut fd = libc::pollfd { fd: self.host_int_fd(), events: libc::POLLPRI | libc::POLLERR, revents: 0 };
            // SAFETY: one pollfd, for the duration of the call.
            unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, 1000) as i32) };
        }
    }

    /// Resets the radio and runs the protocol's startup checks: the first
    /// answer is the reset report, then it must be alive and speak version 2.
    pub fn reset(&mut self) -> Result<(), String> {
        let line = |file: &mut File, high: bool| file.write_all(if high { b"1" } else { b"0" });
        if let Some(wake) = &mut self.wake {
            line(wake, true).map_err(io("nWAKE"))?;
            self.held = false;
        }
        line(&mut self.reset, false).map_err(io("nRESET"))?;
        // A host killed mid-transaction leaves chip select held, and the radio
        // would boot into a half transaction: release it while the radio is in reset.
        self.select(false)?;
        self.xfer(&[0xFF], false)?;
        sleep(Duration::from_millis(1));
        line(&mut self.reset, true).map_err(io("nRESET"))?;
        self.startup()
    }

    /// The radio boots as a Thread RCP; its command 6 is answered with a
    /// reboot into the Zigbee NCP, which then reports a reset as after nRESET.
    pub fn select_zigbee(&mut self) -> Result<(), String> {
        match self.ezsp(&[6])?.as_slice() {
            [0x52, 2, _] => {}
            other => return Err(format!("the radio did not take the Zigbee selection: {other:02x?}")),
        }
        // The RCP reboots within a millisecond of the answer leaving; until
        // then its own pending data can hold nHOST_INT low like the bootloader.
        sleep(Duration::from_millis(20));
        self.startup()
    }

    /// The protocol's startup checks: the first answer is the reset report,
    /// then the radio must be alive and speak version 2.
    fn startup(&mut self) -> Result<(), String> {
        // nHOST_INT reads high for about 430 ms after a reset, then low once
        // the firmware is ready; a line still low from before the reset is waited out.
        let deadline = Instant::now() + STARTUP;
        while self.host_int() {
            if Instant::now() > deadline {
                return Err("the radio did not start its firmware after reset".into());
            }
            sleep(Duration::from_millis(5));
        }
        // The radio's first answers can still be lost while it boots; the
        // handshake is retried, and a reset report lost with it is not required again.
        let mut retried = false;
        loop {
            if !self.wait_host_int(deadline.saturating_duration_since(Instant::now())) {
                return Err("the radio did not come up after reset".into());
            }
            let handshake = match self.transaction(&[ALIVE]) {
                Ok(answer) if matches!(answer.as_slice(), [0x00, _]) => self.alive(),
                Ok(answer) if retried && answer == [ALIVE_OK] => self.alive(),
                // The protocol's report of the attempt that failed: try again.
                Ok(answer) if retried && matches!(answer.first(), Some(0x01..=0x04)) => {
                    Err(format!("SPI protocol error {answer:02x?}"))
                }
                Ok(other) => return Err(format!("expected the radio's reset report, got {other:02x?}")),
                Err(e) => Err(e),
            };
            match handshake {
                Ok(()) => return Ok(()),
                Err(_) if Instant::now() < deadline => {
                    retried = true;
                    sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// After the reset report: the radio must be alive and speak version 2.
    fn alive(&mut self) -> Result<(), String> {
        if self.transaction(&[ALIVE])? != [ALIVE_OK] {
            return Err("the radio is not alive".into());
        }
        match self.transaction(&[VERSION])?.as_slice() {
            [VERSION_2] => Ok(()),
            other => Err(format!("the radio speaks SPI protocol {other:02x?}, not EZSP-SPI version 2")),
        }
    }

    /// Wakes an NCP that may be in deep sleep, so the next transaction
    /// reaches it; it stays awake until a command asks it to sleep again.
    pub fn wake(&mut self, how: crate::device::NcpWake) -> Result<(), String> {
        match how {
            crate::device::NcpWake::Handshake => {
                for _ in 0..WAKE_TRIES {
                    // Low already, nHOST_INT tells of something else, which
                    // the NCP leaves it at as it sleeps.
                    let low = self.host_int();
                    let wake = self.wake.as_mut().ok_or("no nWAKE line to wake the radio with")?;
                    wake.write_all(b"0").map_err(io("nWAKE"))?;
                    self.held = true;
                    if low {
                        sleep(WAKE_HOLD);
                    }
                    if self.wait_host_int(WAKE_HANDSHAKE) {
                        return Ok(());
                    }
                    self.release()?;
                }
                Err("the radio did not answer the wake handshake".into())
            }
            crate::device::NcpWake::ChipSelect => {
                if self.chip_select.is_none() {
                    return Err("no chip select line to wake the radio with".into());
                }
                let mut tries = 1;
                loop {
                    self.select(true)?;
                    sleep(WAKE_HOLD);
                    self.select(false)?;
                    sleep(Duration::from_millis(1));
                    match self.transaction(&[ALIVE]) {
                        Ok(answer) => return woken(&answer),
                        Err(_) if tries < WAKE_TRIES => tries += 1,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    /// Ends a handshake, once the NCP has the command: let go before, it can
    /// be asleep again when the command comes.
    fn release(&mut self) -> Result<(), String> {
        if let (true, Some(wake)) = (std::mem::take(&mut self.held), &mut self.wake) {
            wake.write_all(b"1").map_err(io("nWAKE"))?;
            // The NCP releases nHOST_INT once it sees nWAKE released: low
            // after, it tells of the answer.
            sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// One EZSP frame to a sleeping NCP, which it wakes, and its answer back.
    /// Sent again if the NCP lost it, asleep again when it came: after any
    /// other failure, it may have done what the frame says.
    pub fn ezsp_waking(&mut self, frame: &[u8], how: crate::device::NcpWake) -> Result<Vec<u8>, String> {
        let mut tries = 1;
        loop {
            self.wake(how)?;
            let answer = self.ezsp(frame);
            self.release()?;
            match answer {
                Err(e) if tries < SEND_TRIES && (e == NO_ANSWER || e.starts_with(NOT_TAKEN)) => tries += 1,
                answer => return answer,
            }
        }
    }

    /// One EZSP frame out, its answer back.
    pub fn ezsp(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        if frame.len() > MAX_FRAME {
            return Err(format!("EZSP frame of {} bytes", frame.len()));
        }
        let mut command = vec![EZSP_FRAME, frame.len() as u8];
        command.extend_from_slice(frame);
        let answer = self.transaction(&command)?;
        match answer.as_slice() {
            [EZSP_FRAME, _, rest @ ..] => Ok(rest.to_vec()),
            [0x00, cause] => Err(format!("the radio reset (cause {cause:#04x})")),
            [error, detail] if *error < 0x05 => Err(format!("{NOT_TAKEN} {error:#04x} ({detail:#04x})")),
            other => Err(format!("unexpected answer {other:02x?}")),
        }
    }

    /// A command, and the answer as the radio sends it (its terminator off).
    fn transaction(&mut self, command: &[u8]) -> Result<Vec<u8>, String> {
        #[cfg(test)]
        if let Some(answer) = self.script.pop_front() {
            self.release()?;
            return answer;
        }
        let mut out = command.to_vec();
        out.push(TERMINATOR);
        self.select(true)?;
        let sent = self.xfer(&out, true);
        let answer = self.release().and(sent).and_then(|_| self.answer());
        // Chip select back up, and the protocol's breathing space between
        // transactions.
        let end = self.xfer(&[0xFF], false);
        self.select(false)?;
        sleep(Duration::from_millis(1));
        let answer = answer?;
        if end? != [TERMINATOR] {
            return Err(format!("answer {answer:02x?} without its terminator"));
        }
        Ok(answer)
    }

    /// The answer, after the command: 0xFF until the radio has it ready.
    /// Where chip select is a GPIO (the gen2), the radio loses a transaction
    /// whose clock pauses for long, so it is clocked without a pause instead.
    fn answer(&mut self) -> Result<Vec<u8>, String> {
        let pause = self.chip_select.is_none();
        if pause && !self.wait_host_int(ANSWER) {
            return Err(NO_ANSWER.into());
        }
        let start = Instant::now();
        let first = loop {
            let byte = self.xfer(&[0xFF], true)?[0];
            if byte != 0xFF {
                break byte;
            }
            if start.elapsed() > ANSWER {
                return Err(NO_ANSWER.into());
            }
            if pause {
                sleep(Duration::from_millis(1));
            }
        };
        let mut answer = vec![first];
        match first {
            EZSP_FRAME => {
                let len = self.xfer(&[0xFF], true)?[0];
                if len as usize > MAX_FRAME {
                    return Err(format!("EZSP frame of {len} bytes"));
                }
                answer.push(len);
                answer.extend(self.xfer(&vec![0xFF; len as usize], true)?);
            }
            0x00..=0x04 => answer.push(self.xfer(&[0xFF], true)?[0]),
            _ => {}
        }
        Ok(answer)
    }

    /// Chip select, where it is a GPIO; the kernel drives it otherwise.
    fn select(&mut self, selected: bool) -> Result<(), String> {
        self.chip_select.as_mut().map_or(Ok(()), |line| line.select(selected))
    }

    /// One spidev message; `hold` keeps chip select down after it.
    fn xfer(&mut self, tx: &[u8], hold: bool) -> Result<Vec<u8>, String> {
        let mut rx = vec![0u8; tx.len()];
        let t = Transfer {
            tx_buf: tx.as_ptr() as u64,
            rx_buf: rx.as_mut_ptr() as u64,
            len: tx.len() as u32,
            speed_hz: SPEED_HZ,
            bits_per_word: 8,
            cs_change: hold as u8,
            ..Default::default()
        };
        // SAFETY: the transfer's buffers outlive the call and are len long.
        if unsafe { libc::ioctl(self.dev.as_raw_fd(), SPI_IOC_MESSAGE_1 as _, &t) } < 0 {
            return Err(format!(
                "{}: {}",
                crate::device::radio().map_or("radio", |radio| radio.spi),
                std::io::Error::last_os_error()
            ));
        }
        Ok(rx)
    }
}

/// The answer to the alive check after a chip select wake: the report of the
/// empty transaction the wake made, or alive where the NCP saw none.
fn woken(answer: &[u8]) -> Result<(), String> {
    match answer {
        [ALIVE_OK] | [ABORTED, _] => Ok(()),
        [0x00, cause] => Err(format!("the radio reset (cause {cause:#04x})")),
        other => Err(format!("the radio did not wake: {other:02x?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chip_select_wake_takes_the_aborted_report_or_alive() {
        assert_eq!(woken(&[ABORTED, 0x00]), Ok(()));
        assert_eq!(woken(&[ALIVE_OK]), Ok(()));
        assert!(woken(&[0x00, 0x09]).unwrap_err().contains("reset"));
        assert!(woken(&[0x03, 0x00]).is_err());
        assert!(woken(&[]).is_err());
    }

    #[test]
    fn a_chip_select_wake_needs_chip_select_as_a_gpio() {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-wake-{}", std::process::id()));
        std::fs::write(&path, "1\n").unwrap();
        let mut spi = fake(&path);
        assert!(spi.wake(crate::device::NcpWake::ChipSelect).unwrap_err().contains("chip select"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_wake_handshake_holds_nwake_until_the_ncp_has_the_command() {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-handshake-{}", std::process::id()));
        std::fs::write(&path, "1\n").unwrap();
        let mut spi = fake(&path);
        // nWAKE and nHOST_INT are one file here, each level written after the
        // last and the first one read: nWAKE low reads as the NCP's answer.
        let levels = || std::fs::read_to_string(&path).unwrap();
        assert_eq!(spi.wake(crate::device::NcpWake::Handshake), Ok(()));
        assert_eq!(levels(), "0\n");
        spi.script = [Ok(vec![EZSP_FRAME, 1, 0x42])].into();
        assert_eq!(spi.ezsp(&[0x42]), Ok(vec![0x42]));
        assert_eq!(levels(), "01");
        spi.wake = None;
        assert!(spi.wake(crate::device::NcpWake::Handshake).unwrap_err().contains("nWAKE"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_ncp_that_misses_nwake_falling_gets_it_again() {
        let path = |line: &str| std::env::temp_dir().join(format!("nestlocal-spi-{line}-{}", std::process::id()));
        let (host_int, wake) = (path("missed-host-int"), path("missed-wake"));
        std::fs::write(&host_int, "1\n").unwrap();
        let mut spi = fake(&host_int);
        spi.wake = Some(File::create(&wake).unwrap());
        spi.script = [Ok(vec![EZSP_FRAME, 1, 0x42])].into();
        let answers = host_int.clone();
        std::thread::spawn(move || {
            sleep(WAKE_HANDSHAKE + Duration::from_millis(50));
            std::fs::write(answers, "0\n").unwrap();
        });
        assert_eq!(spi.ezsp_waking(&[0x42], crate::device::NcpWake::Handshake), Ok(vec![0x42]));
        assert_eq!(std::fs::read_to_string(&wake).unwrap(), "0101");
        let _ = (std::fs::remove_file(host_int), std::fs::remove_file(wake));
    }

    #[test]
    fn a_wake_with_nhost_int_low_already_gives_the_ncp_its_time() {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-low-{}", std::process::id()));
        std::fs::write(&path, "0\n").unwrap();
        let began = Instant::now();
        assert_eq!(fake(&path).wake(crate::device::NcpWake::Handshake), Ok(()));
        assert!(began.elapsed() >= WAKE_HOLD);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_lost_command_is_sent_again_until_it_is_answered() {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-resend-{}", std::process::id()));
        std::fs::write(&path, "1\n").unwrap();
        let mut spi = fake(&path);
        let lost = || Err(NO_ANSWER.to_string());
        spi.script = [Ok(vec![ABORTED, 0x00]), lost(), Ok(vec![EZSP_FRAME, 1, 0x42])].into();
        assert_eq!(spi.ezsp_waking(&[0x42], crate::device::NcpWake::Handshake), Ok(vec![0x42]));
        spi.script = (0..=SEND_TRIES).map(|_| lost()).collect();
        assert!(spi.ezsp_waking(&[0x42], crate::device::NcpWake::Handshake).is_err());
        assert_eq!(spi.script.len(), 1, "it gives up");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_command_the_ncp_may_have_done_is_not_sent_again() {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-once-{}", std::process::id()));
        std::fs::write(&path, "1\n").unwrap();
        let mut spi = fake(&path);
        for answer in [Err("answer [fe, 01, 42] without its terminator".to_string()), Ok(vec![0x00, 0x09])] {
            spi.script = [answer, Ok(vec![EZSP_FRAME, 1, 0x42])].into();
            assert!(spi.ezsp_waking(&[0x42], crate::device::NcpWake::Handshake).is_err());
            assert_eq!(spi.script.len(), 1);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn each_ioctl_encodes_the_size_of_what_it_passes() {
        let size = |ioctl: u32| ((ioctl >> 16) & 0x3FFF) as usize;
        assert_eq!(size(SPI_IOC_MESSAGE_1), std::mem::size_of::<Transfer>());
        assert_eq!(size(SPI_IOC_WR_MODE), std::mem::size_of::<u8>());
        assert_eq!(size(SPI_IOC_WR_BITS_PER_WORD), std::mem::size_of::<u8>());
        assert_eq!(size(SPI_IOC_WR_MAX_SPEED_HZ), std::mem::size_of_val(&SPEED_HZ));
    }

    /// An Spi over plain files, nHOST_INT's value in `level`.
    fn fake(level: &std::path::Path) -> Spi {
        let file = || OpenOptions::new().read(true).write(true).open(level).unwrap();
        Spi {
            dev: file(),
            host_int: file(),
            reset: file(),
            wake: Some(file()),
            held: false,
            chip_select: None,
            script: Default::default(),
        }
    }

    /// A radio coming out of a boot: nHOST_INT high, then low once it is ready.
    fn booting(name: &str, answers: Vec<Result<Vec<u8>, String>>) -> (Spi, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-{name}-{}", std::process::id()));
        std::fs::write(&path, "1\n").unwrap();
        let mut spi = fake(&path);
        spi.script = answers.into();
        let ready = path.clone();
        std::thread::spawn(move || {
            sleep(Duration::from_millis(50));
            std::fs::write(ready, "0\n").unwrap();
        });
        (spi, path)
    }

    const REPORT: [u8; 2] = [0x00, 0x09];

    #[test]
    fn startup_takes_the_reset_report_then_checks_alive_and_version() {
        let (mut spi, path) = booting("report", vec![Ok(REPORT.to_vec()), Ok(vec![ALIVE_OK]), Ok(vec![VERSION_2])]);
        assert_eq!(spi.startup(), Ok(()));
        assert!(spi.script.is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn startup_retries_answers_lost_while_the_radio_boots() {
        // No answer, then the protocol's report of that aborted attempt, then
        // a radio whose reset report went with the first attempt.
        let (mut spi, path) = booting(
            "lost",
            vec![
                Err("no answer from the radio".into()),
                Ok(vec![0x02, 0x00]),
                Ok(vec![ALIVE_OK]),
                Ok(vec![ALIVE_OK]),
                Ok(vec![VERSION_2]),
            ],
        );
        assert_eq!(spi.startup(), Ok(()));
        assert!(spi.script.is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn startup_requires_a_reset_report_when_nothing_was_lost() {
        let (mut spi, path) = booting("noreport", vec![Ok(vec![ALIVE_OK])]);
        assert!(spi.startup().unwrap_err().contains("reset report"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn startup_gives_up_on_a_radio_on_another_spi_protocol_at_the_reset_deadline() {
        let (mut spi, path) = booting("version", vec![Ok(REPORT.to_vec()), Ok(vec![ALIVE_OK]), Ok(vec![0x81])]);
        // Every retry finds the radio alive but on SPI protocol version 1.
        for _ in 0..2000 {
            spi.script.extend([Ok(vec![ALIVE_OK]), Ok(vec![ALIVE_OK]), Ok(vec![0x81])]);
        }
        let start = Instant::now();
        assert!(spi.startup().unwrap_err().contains("SPI protocol [81]"));
        assert!(
            start.elapsed() >= STARTUP - Duration::from_millis(100)
                && start.elapsed() < STARTUP + Duration::from_secs(1)
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zigbee_is_selected_from_the_rcp_and_its_reboot_awaited() {
        // The RCP answers command 6 as an EZSP frame, then the NCP boots.
        let (mut spi, path) = booting(
            "select",
            vec![Ok(vec![EZSP_FRAME, 3, 0x52, 2, 0]), Ok(REPORT.to_vec()), Ok(vec![ALIVE_OK]), Ok(vec![VERSION_2])],
        );
        assert_eq!(spi.select_zigbee(), Ok(()));
        assert!(spi.script.is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_radio_that_refuses_the_selection_is_reported() {
        let (mut spi, path) = booting("refuse", vec![Ok(vec![EZSP_FRAME, 2, 0x00, 0x58])]);
        assert!(spi.select_zigbee().unwrap_err().contains("did not take the Zigbee selection"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn host_int_is_active_low_and_read_afresh_each_time() {
        let path = std::env::temp_dir().join(format!("nestlocal-spi-test-{}", std::process::id()));
        std::fs::write(&path, "1\n").unwrap();
        let mut spi = fake(&path);
        assert!(!spi.host_int());
        std::fs::write(&path, "0\n").unwrap();
        assert!(spi.host_int());
        assert!(spi.wait_host_int(Duration::from_secs(5)));
        std::fs::write(&path, "1\n").unwrap();
        let start = Instant::now();
        assert!(!spi.wait_host_int(Duration::from_millis(50)));
        assert!(start.elapsed() >= Duration::from_millis(50));
        let _ = std::fs::remove_file(&path);
    }
}
