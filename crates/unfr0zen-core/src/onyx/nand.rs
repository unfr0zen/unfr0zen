//! The NAND ECC layout the Onyx recovery U-Boot uses: before registering
//! the NAND it tries the chip's reported layout and the other BCH strengths
//! against the UBI partition's erase counter headers, then against the U-Boot
//! copies, and keeps the one the unit's own system wrote with. Without one it
//! leaves the NAND read-only. The chip's ID is logged with it: units differ in
//! their NAND chip.

use crate::common::recovery::{md_words, seconds};
use crate::console::{Serial, UBoot};
use crate::{device, Result};

/// Fails unless the recovery verified its layout against the unit's NAND.
pub(crate) fn check_geometry<S: Serial>(console: &mut UBoot<S>) -> Result<()> {
    let output = console.command_allow_failure("printenv nand_geometry", seconds(5))?;
    match reported(&output) {
        Some(state) if state.starts_with("verified ") => {
            log::info!("onyx NAND ECC layout: {state}");
            Ok(())
        }
        Some(state) => device(format!(
            "the recovery could not match this unit's NAND ECC layout ({state}); stopped before any NAND access"
        )),
        None => device("the recovery does not report its NAND ECC layout; stopped before any NAND access"),
    }
}

/// The GPMI, the NAND controller.
const GPMI_CTRL0: u32 = 0x0180_6000;
const GPMI_ECCCTRL: u32 = 0x0180_6020;
const GPMI_DATA: u32 = 0x0180_60a0;

/// Logs the NAND chip's ID, which a run does without.
pub(crate) fn log_chip_id<S: Serial>(console: &mut UBoot<S>) {
    match chip_id(console) {
        Ok(id) => log::info!("onyx NAND chip ID: {}", id.map(|byte| format!("{byte:02x}")).join(" ")),
        Err(error) => log::warn!("NAND chip ID not read: {error}"),
    }
}

/// The answer to READ ID, the maker's byte first. No U-Boot command prints it,
/// so the GPMI sends the command byte 0x90 and the address byte 0 and takes
/// eight bytes in, all through its data register.
fn chip_id<S: Serial>(console: &mut UBoot<S>) -> Result<[u8; 8]> {
    for (register, value) in [
        (GPMI_ECCCTRL, 0),
        (GPMI_CTRL0, 0x2882_0001),
        (GPMI_DATA, 0x90),
        (GPMI_CTRL0, 0x2884_0001),
        (GPMI_DATA, 0),
        (GPMI_CTRL0, 0x2180_0008),
    ] {
        console.command(&format!("mw.l {register:#x} {value:#x}"), seconds(5))?;
    }
    let mut id = [0; 8];
    for word in id.chunks_mut(4) {
        let response = console.command(&format!("md.l {GPMI_DATA:#x} 1"), seconds(5))?;
        word.copy_from_slice(&md_words(&response, GPMI_DATA, 1)?[0].to_le_bytes());
    }
    Ok(id)
}

fn reported(output: &str) -> Option<&str> {
    output.lines().find_map(|line| line.trim().strip_prefix("nand_geometry=")).map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::recovery::tests::{board_for, Unit};
    use crate::console::fake::FakeSerial;
    use crate::Device;

    #[test]
    fn reads_the_chip_id_in_the_order_the_chip_sends_it() {
        let (mut board, unit) = board_for(Unit { dram: 0x0800_0000, ..Unit::default() }, Device::Onyx);
        unit.borrow_mut().nand_id = vec![0x1590_ac2c, 0x0000_0056];
        assert_eq!(chip_id(&mut board.console).unwrap(), [0x2c, 0xac, 0x90, 0x15, 0x56, 0, 0, 0]);
    }

    #[test]
    fn a_chip_id_the_recovery_does_not_print_is_an_error() {
        let mut console = UBoot::connect(FakeSerial::new(|_: &str| String::new()), seconds(1)).unwrap();
        assert!(chip_id(&mut console).is_err());
    }

    #[test]
    fn reads_the_layout_the_recovery_reports() {
        assert_eq!(
            reported("printenv nand_geometry\nnand_geometry=verified bch4/512 by UBI\n=> "),
            Some("verified bch4/512 by UBI")
        );
        assert_eq!(reported("nand_geometry=unverified\r\n=> "), Some("unverified"));
        assert_eq!(reported("## Error: \"nand_geometry\" not defined\n=> "), None);
    }
}
