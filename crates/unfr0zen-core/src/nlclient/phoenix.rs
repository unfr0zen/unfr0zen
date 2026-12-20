//! The Display-5 switch to Phoenix. Every start, right after it logs
//! "client globals: Paired to Phoenix", a Thermostat E's nlclient checks
//! whether the unit is a Display-5.x (the model sold with a Heat Link) and,
//! if it is, moves it to Nest's newer service, Phoenix, whatever
//! product.config's usephoenix says (nestlocal::edit_product_config). It
//! then waits for Phoenix's Weave tunnel and never asks the transport
//! nestlocal serves for the unit's buckets. The check is `cmp r0, #0` on the
//! model test, then either `beq` past the switch that follows it (6.1-9) or
//! `bne` to it (6.3-5, 6.5-14): `mov r1, #1`, `mov r0, rN`, `bl` to the
//! setter storing isonphoenix. The setup makes the check never switch: the
//! `beq` becomes `b`, the `bne` a no-op. Only the Thermostat E is ever a
//! Display-5.x: the gen 3 builds from 6.0-6 test the same model, which a gen 3
//! never is.
use super::{
    arm::{Arm, Ins},
    discovery::{occurrences, referencing_instructions, string_address},
    elf::{word, Elf},
};
use crate::{device, Result};

const PAIRED: &[u8] = b"\0client globals: Paired to Phoenix: %d\0";
const ON_PHOENIX: &[u8] = b"\0isonphoenix\0";
/// The check follows the log within this many instructions.
const WINDOW: usize = 48;
/// The setter loads isonphoenix's address within this many bytes of its start.
const SETTER_HEAD: u32 = 48;
/// `mov r0, r0`.
const NOP: u32 = 0xe1a0_0000;

fn fail<T>(what: &str) -> Result<T> {
    device(format!("Phoenix switch: {what}"))
}

/// Whether `code` (three instructions) switches to Phoenix: r1 set to 1 and
/// r0 to a register, in either order, then a call to a function loading
/// isonphoenix's address (`setting`, where that load completes) at its start.
fn switches(code: &[Ins], setting: &[u32]) -> bool {
    let [a, b, call] = code else { return false };
    let one = |i: &Ins| i.name == "mov" && i.text == "r1, #1";
    let this = |i: &Ins| i.name == "mov" && i.text.starts_with("r0, r") && i.ops.get(1).and_then(|o| o.reg()).is_some();
    let setter = |target: u32| setting.iter().any(|&at| (target..target + SETTER_HEAD).contains(&at));
    call.name == "bl"
        && call.ops.first().and_then(|o| o.imm()).is_some_and(setter)
        && ((one(a) && this(b)) || (this(a) && one(b)))
}

/// A conditional branch's word taken always.
fn always(branch: u32) -> u32 {
    branch & 0x0fff_ffff | 0xe000_0000
}

/// The check's branch (its offset in the file) and the word that makes it
/// never switch, if the build has the check.
pub fn site(stock: &[u8]) -> Result<Option<(usize, u32)>> {
    let elf = &Elf::parse(stock)?;
    let Some(log) = string_address(elf, PAIRED) else {
        // A build that logs it more than once, or elsewhere, may have the
        // check all the same.
        if occurrences(stock, PAIRED).next().is_some() {
            return fail("its log is not one string in the read-only data");
        }
        return Ok(None);
    };
    let arm = &Arm::new(elf)?;
    let Some(setting) = string_address(elf, ON_PHOENIX) else {
        return fail("no isonphoenix setting");
    };
    let setting = referencing_instructions(elf, setting + 1);
    let at = match referencing_instructions(elf, log + 1)[..] {
        [one] => one,
        ref found => return fail(&format!("{} references to its log, expected one", found.len())),
    };
    let decode = |address: u32, count: usize| -> Result<Vec<Ins>> {
        let section = elf.at(address).filter(|_| elf.text(address));
        let Some(section) = section else { return fail("code outside the text") };
        let start = (address - section.address) as usize;
        let data = elf.contents(section);
        arm.decode(address, &data[start..(start + 4 * count).min(data.len())])
    };
    let after = decode(at, WINDOW)?;
    let mut found = Vec::new();
    for pair in after.windows(2) {
        let (compare, branch) = (&pair[0], &pair[1]);
        if compare.name != "cmp" || compare.text != "r0, #0" {
            continue;
        }
        let Some(target) = branch.ops.first().and_then(|o| o.imm()) else { continue };
        match branch.name.as_str() {
            "beq" if switches(&decode(branch.address + 4, 3)?, &setting) => {
                found.push((branch.address, always(branch.word)))
            }
            "bne" if switches(&decode(target, 3)?, &setting) => found.push((branch.address, NOP)),
            _ => {}
        }
    }
    match found[..] {
        [(address, replacement)] => Ok(Some((elf.offset(address)?, replacement))),
        _ => fail(&format!("{} model checks after its log, expected one", found.len())),
    }
}

/// Makes the Display-5 check in `output` (`stock`, patched) never switch
/// to Phoenix. A build without the check is left as it is.
pub fn patch(stock: &[u8], output: &mut [u8]) -> Result<()> {
    let Some((offset, replacement)) = site(stock)? else {
        return Ok(());
    };
    if word(output, offset)? != word(stock, offset)? {
        return fail("its patch site changed");
    }
    output[offset..offset + 4].copy_from_slice(&replacement.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_firmware_is_rejected_without_changing_output() {
        let mut output = b"linked screen".to_vec();
        assert!(patch(b"unknown firmware", &mut output).is_err());
        assert_eq!(output, b"linked screen");
    }

    #[test]
    fn a_conditional_branch_becomes_unconditional() {
        // beq 0x73640 at 0x70ec8 (6.1-9): b 0x73640.
        assert_eq!(always(0x0a00_09dc), 0xea00_09dc);
        // bne back: same offset, always taken.
        assert_eq!(always(0x1aff_fff0), 0xeaff_fff0);
    }
}
