//! Onyx (Thermostat E) recovery boot over USB SDP.
//!
//! The i.MX6UL boot ROM sends three reply frames per SDP command (HAB,
//! status, terminator). Leaving the terminator unread stalls the ROM's
//! control endpoint for the rest of the session. Every SDP call in this
//! module drains the terminator with `sdp::drain`.
//!
//! Two delivery paths, both proven on HAB-closed hardware:
//!
//! **Cold** (DDR not up): single session — DCD_WRITE initializes DDR
//! through the ROM, then WRITE_FILE uploads the loader, FIT, and IVT
//! head with zeroed DCD pointer, then JUMP.
//!
//! **Warm** (DDR up, e.g. from app-mode button hold): `uuu` applies
//! DCD_WRITE on the current session (reinitializing MMDC regardless of
//! state), uploads the loader, and jumps. The loader's watchdog fires
//! after 64 s. On the subsequent warm session, the Python-style upload
//! + DCD-pointer-zeroed head + JUMP delivers the recovery FIT.

use std::time::{Duration, Instant};

use unfr0zen_core::diamond3::sdp;
use unfr0zen_core::onyx::{fit, imx};
use unfr0zen_core::{Error, Result};

use crate::progress::{stage, Progress};

pub const RECOVERY_BASE: u32 = 0x8200_0000;

pub(crate) struct LoaderLog;

impl Progress for LoaderLog {
    fn begin(&mut self, label: &str) {
        log::info!("{label}");
    }
    fn end(&mut self, _: &str, _: Duration, _: bool) {}
    fn status(&mut self, message: &str) {
        log::info!("{message}");
    }
    fn waiting(&mut self, message: &str) {
        log::info!("{message}");
    }
}

/// Drain the i.MX6UL ROM's terminator frame after an SDP operation.
fn drain(rom: &mut impl sdp::Hid) {
    sdp::drain(rom, 200);
}

fn expect_write(outcome: sdp::WriteOutcome, label: &str) -> Result<()> {
    match outcome {
        sdp::WriteOutcome::Completed => Ok(()),
        sdp::WriteOutcome::Rejected => Err(Error::Device(format!("{label} rejected by the ROM"))),
        sdp::WriteOutcome::Silent => Err(Error::Device(format!("{label} not acknowledged"))),
    }
}

const DCD_STAGING: u32 = 0x0091_0000;
/// The boot ROM's record of the DCD it accepted, its address then its
/// length. The ROM clears it only on entering USB download, and on a
/// HAB-closed unit refuses DCD_WRITE while it is set (ROM 0x12, handler
/// at 0x2340), so a second load in one power-on finds the first one's here.
const ROM_DCD_RECORD: u32 = 0x0090_0A08;
/// The only ROM version whose record address is known, from its 0x80 word.
const ROM_VERSION: u32 = 0x12;

fn read_word(rom: &mut impl sdp::Hid, address: u32) -> Result<u32> {
    let word = sdp::read_word(rom, address);
    drain(rom);
    word
}

/// The ROM's DCD record, when this ROM version has one where we look.
fn dcd_record(rom: &mut impl sdp::Hid) -> Option<(u32, u32)> {
    let mut record = || -> Result<Option<(u32, u32)>> {
        let version = read_word(rom, 0x80)?;
        if version != ROM_VERSION {
            log::info!("Boot ROM version {version:#x} has no known DCD record; applying the DCD");
            return Ok(None);
        }
        Ok(Some((read_word(rom, ROM_DCD_RECORD)?, read_word(rom, ROM_DCD_RECORD + 4)?)))
    };
    record().unwrap_or_else(|error| {
        log::warn!("The ROM's DCD record at {ROM_DCD_RECORD:#x} not read: {error}");
        None
    })
}

/// DCD_WRITE: sends the DCD block to the ROM which applies it internally.
/// The acknowledgement may take 30 s while DDR training completes.
pub fn apply_dcd(rom: &mut impl sdp::Hid, loader: &[u8], progress: &mut dyn Progress) -> Result<()> {
    let ivt = imx::parse_ivt(loader)?;
    let dcd_offset =
        ivt.dcd.checked_sub(ivt.self_addr).ok_or_else(|| Error::Device("DCD below the image start".into()))? as usize;
    let dcd_len = u16::from_be_bytes(loader[dcd_offset + 1..dcd_offset + 3].try_into().unwrap()) as usize;
    let dcd_block = &loader[dcd_offset..dcd_offset + dcd_len];

    match dcd_record(rom) {
        Some(record) if record == (DCD_STAGING, dcd_len as u32) => {
            progress.status(&format!("DCD already applied in this power-on: {dcd_len} bytes"));
            return Ok(());
        }
        Some((at, len)) if at != 0 => {
            return Err(Error::Device(format!(
                "The boot ROM already took a DCD of {len} bytes at {at:#x} in this power-on and takes \
                 no other; power-cycle the unit"
            )))
        }
        _ => {}
    }

    stage(progress, "Apply DCD through the ROM", || {
        sdp::command(rom, 0x0A0A, DCD_STAGING, dcd_block.len() as u32)?;
        let mut packet = vec![0u8; 1 + sdp::HID_DATA_SIZE];
        packet[0] = 2;
        packet[1..1 + dcd_block.len()].copy_from_slice(dcd_block);
        rom.write(&packet)?;
        for _ in 0..10 {
            let reply = rom.read(30_000)?;
            if reply.first() == Some(&3) {
                continue;
            }
            if reply.len() >= 5 && reply[0] == 4 {
                if reply[1..5] == [0x12, 0x8a, 0x8a, 0x12] {
                    drain(rom);
                    return Ok(());
                }
                return Err(Error::Device(format!("DCD_WRITE rejected: {:02x?}", &reply[1..5])));
            }
        }
        Err(Error::Timeout("DCD_WRITE not acknowledged".into()))
    })?;
    progress.status(&format!("DCD applied: {} bytes", dcd_len));
    Ok(())
}

/// Uploads the loader, FIT, and IVT head with zeroed DCD pointer, then
/// jumps. DDR must already be initialized.
fn upload_and_jump(
    rom: &mut impl sdp::Hid,
    loader: &[u8],
    built_fit: &[u8],
    progress: &mut dyn Progress,
) -> Result<String> {
    let ivt = imx::parse_ivt(loader)?;

    stage(progress, "Upload the signed loader", || {
        let r = expect_write(sdp::write_file(rom, ivt.self_addr, loader)?, "loader upload");
        drain(rom);
        r
    })?;

    stage(progress, "Upload the recovery FIT", || {
        let r = expect_write(sdp::write_file(rom, imx::FIT_BASE, built_fit)?, "FIT upload");
        drain(rom);
        r
    })?;

    let mut head = loader[..sdp::HID_DATA_SIZE].to_vec();
    head[12..16].copy_from_slice(&[0; 4]);
    stage(progress, "Zero the IVT DCD pointer", || {
        let r = expect_write(sdp::write_file(rom, ivt.self_addr, &head)?, "IVT head upload");
        drain(rom);
        r
    })?;

    let replies = stage(progress, "Enter the signed loader", || sdp::jump(rom, ivt.self_addr))?;

    match sdp::hab_state(&replies) {
        Some(state) => {
            progress.status(&format!("HAB {state}"));
            if let Some(refusal) = sdp::jump_refusal(&replies) {
                let word: [u8; 4] = refusal[1..5].try_into().unwrap();
                return Err(Error::Device(format!("the ROM refused the jump: {}", sdp::hab_word_description(word))));
            }
            Ok(format!("recovery FIT entered through the signed loader; HAB {state}"))
        }
        None => Err(Error::Device("the ROM sent no HAB report for the jump".into())),
    }
}

/// Cold path: DCD_WRITE + upload + jump in a single session.
pub fn load_recovery_cold(
    rom: &mut impl sdp::Hid,
    loader: &[u8],
    built_fit: &[u8],
    progress: &mut dyn Progress,
) -> Result<String> {
    apply_dcd(rom, loader, progress)?;
    upload_and_jump(rom, loader, built_fit, progress)
}

/// Warm delivery: upload + DCD-pointer-zeroed head + jump.
pub fn load_recovery_warm(
    rom: &mut impl sdp::Hid,
    loader: &[u8],
    built_fit: &[u8],
    progress: &mut dyn Progress,
) -> Result<String> {
    upload_and_jump(rom, loader, built_fit, progress)
}

/// Single-session recovery load for QEMU (where HAB is unlocked and the
/// DCD does not destroy DDR). Applies the DCD through WRITE_REGISTER,
/// uploads the FIT and loader, and jumps.
pub fn load_recovery(
    rom: &mut impl sdp::Hid,
    loader: &[u8],
    donor: &[u8],
    kernel: &[u8],
    fdt: &[u8],
    progress: &mut dyn Progress,
) -> Result<String> {
    let ivt = imx::parse_ivt(loader)?;
    let commands = imx::dcd_commands(loader, &ivt)?;
    let count = commands.len();
    stage(progress, "Apply the signed loader's register program", || {
        for command in &commands {
            match command {
                imx::DcdCommand::Write(write) => {
                    let value = match write.mask {
                        Some(mask) => {
                            let current = sdp::read_word(rom, write.address)?;
                            (current & !mask) | (write.value & mask)
                        }
                        None => write.value,
                    };
                    sdp::write_register(rom, write.address, value)?;
                }
                imx::DcdCommand::Check { address, mask, set } => {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    loop {
                        let value = sdp::read_word(rom, *address)? & mask;
                        if value == if *set { *mask } else { 0 } {
                            break;
                        }
                        if Instant::now() >= deadline {
                            return Err(Error::Timeout(format!("DCD check at {address:#x} did not settle")));
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        Ok(())
    })?;
    progress.status(&format!("loader enters at {:#x}, {count} DCD operations", ivt.entry));

    let built = stage(progress, "Build the recovery FIT", || {
        fit::build_recovery_fit(
            donor,
            &fit::RecoveryImage { kernel, fdt, load: RECOVERY_BASE, entry: RECOVERY_BASE },
            fit::TARGET_CONFIG,
        )
    })?;
    progress.status(&format!("recovery FIT: {} bytes at {:#x}", built.len(), imx::FIT_BASE));

    stage(progress, "Upload the recovery FIT", || sdp::write_checked(rom, imx::FIT_BASE, &built))?;
    stage(progress, "Upload the signed loader", || sdp::write_checked(rom, ivt.self_addr, loader))?;

    let replies = stage(progress, "Enter the signed loader", || sdp::jump(rom, ivt.self_addr))?;
    match sdp::hab_state(&replies) {
        Some(state) => {
            progress.status(&format!("HAB {state}"));
            if let Some(refusal) = sdp::jump_refusal(&replies) {
                let word: [u8; 4] = refusal[1..5].try_into().unwrap();
                return Err(Error::Device(format!("the ROM refused the jump: {}", sdp::hab_word_description(word))));
            }
            Ok(format!("recovery FIT entered through the signed loader; HAB {state}"))
        }
        None => Err(Error::Device("the ROM sent no HAB report for the jump".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ivt_dcd_pointer_is_at_byte_twelve() {
        let loader = std::fs::read(concat!(env!("OUT_DIR"), "/u-boot-sdp-onyx.hab")).unwrap();
        let ivt = imx::parse_ivt(&loader).unwrap();
        assert_eq!(
            u32::from_le_bytes(loader[12..16].try_into().unwrap()),
            ivt.dcd,
            "the DCD pointer is at IVT bytes [12,16)"
        );
    }

    /// The HAB-closed ROM's DCD_WRITE over USB as disassembled: refused
    /// while its record is set, recorded when accepted.
    #[derive(Default)]
    struct Rom {
        version: u32,
        record: (u32, u32),
        replies: std::collections::VecDeque<Vec<u8>>,
        dcd_writes: usize,
    }

    impl sdp::Hid for Rom {
        fn write(&mut self, report: &[u8]) -> Result<usize> {
            let word = |at: usize| u32::from_be_bytes(report[at..at + 4].try_into().unwrap());
            match (report[0], u16::from_be_bytes([report[1], report[2]])) {
                (1, 0x0101) => {
                    let value = match word(3) {
                        ROM_DCD_RECORD => self.record.0,
                        at if at == ROM_DCD_RECORD + 4 => self.record.1,
                        0x80 => self.version,
                        _ => 0,
                    };
                    self.replies.push_back(vec![3, 0x12, 0x34, 0x34, 0x12]);
                    self.replies.push_back([&[4][..], &value.to_le_bytes()].concat());
                }
                (1, 0x0A0A) => {
                    self.dcd_writes += 1;
                    if self.version == ROM_VERSION && self.record.0 != 0 {
                        self.replies.push_back(vec![3, 0x12, 0x34, 0x34, 0x12]);
                        self.replies.push_back(vec![4, 0xf0, 0, 0, 0]);
                    } else {
                        self.record = (word(3), word(8));
                    }
                }
                (2, _) => {
                    self.replies.push_back(vec![3, 0x12, 0x34, 0x34, 0x12]);
                    self.replies.push_back(vec![4, 0x12, 0x8a, 0x8a, 0x12]);
                }
                (_, kind) => panic!("unexpected SDP command {kind:#06x}"),
            }
            Ok(report.len())
        }

        fn read(&mut self, _: i32) -> Result<Vec<u8>> {
            Ok(self.replies.pop_front().unwrap_or_default())
        }
    }

    fn loader_and_dcd_len() -> (Vec<u8>, u32) {
        let loader = std::fs::read(concat!(env!("OUT_DIR"), "/u-boot-sdp-onyx.hab")).unwrap();
        let ivt = imx::parse_ivt(&loader).unwrap();
        let at = (ivt.dcd - ivt.self_addr) as usize;
        let len = u16::from_be_bytes(loader[at + 1..at + 3].try_into().unwrap()) as u32;
        (loader, len)
    }

    #[test]
    fn a_first_load_applies_the_dcd() {
        let (loader, len) = loader_and_dcd_len();
        let mut rom = Rom { version: ROM_VERSION, ..Rom::default() };
        apply_dcd(&mut rom, &loader, &mut LoaderLog).unwrap();
        assert_eq!((rom.dcd_writes, rom.record), (1, (DCD_STAGING, len)));
    }

    #[test]
    fn a_load_after_a_failed_one_in_the_same_power_on_reuses_its_dcd() {
        let (loader, len) = loader_and_dcd_len();
        let mut rom = Rom { version: ROM_VERSION, record: (DCD_STAGING, len), ..Rom::default() };
        apply_dcd(&mut rom, &loader, &mut LoaderLog).unwrap();
        assert_eq!(rom.dcd_writes, 0);
    }

    #[test]
    fn another_dcd_taken_in_this_power_on_asks_for_a_power_cycle() {
        let (loader, _) = loader_and_dcd_len();
        let mut rom = Rom { version: ROM_VERSION, record: (0x0090_7000, 0x100), ..Rom::default() };
        let error = apply_dcd(&mut rom, &loader, &mut LoaderLog).unwrap_err().to_string();
        assert!(error.contains("power-cycle"), "{error}");
        assert_eq!(rom.dcd_writes, 0);
    }

    #[test]
    fn another_rom_version_applies_the_dcd_whatever_the_record_address_holds() {
        let (loader, len) = loader_and_dcd_len();
        let mut rom = Rom { version: 0x13, record: (0x1234_5678, 9), ..Rom::default() };
        apply_dcd(&mut rom, &loader, &mut LoaderLog).unwrap();
        assert_eq!((rom.dcd_writes, rom.record), (1, (DCD_STAGING, len)));
    }
}
