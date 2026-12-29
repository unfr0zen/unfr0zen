//! The Display-5 switch to Phoenix. Every start, right after it logs
//! "client globals: Paired to Phoenix", a Thermostat E's nlclient checks
//! whether the unit is a Display-5.x (the model sold with a Heat Link) and,
//! if it is, moves it to Nest's newer service, Phoenix, whatever
//! product.config's usephoenix says (nestlocal::edit_product_config). It
//! then waits for Phoenix's Weave tunnel and never asks the transport
//! nestlocal serves for the unit's buckets. The check is `cmp r0, #0` on the
//! model test, then either `beq` past the switch that follows it (6.1-9) or
//! `bne` to it (6.3-5, 6.5-14): `mov r1, #1`, `mov r0, rN`, `bl` to the
//! setter storing isonphoenix. A second 6.1-9 build has the model test
//! inlined, `cmp rN, #4` on the model's index and `beq` to the switch; it
//! first branches to the virtual test instead for a class overriding it, and
//! that goes to the same switch. The setup makes the check never switch: the
//! `beq` past the switch becomes `b`, the `bne` a no-op, and so does the `bl`
//! of the switch both tests of the second 6.1-9 build share. Only the
//! Thermostat E is ever a Display-5.x: the gen 3 builds from 6.0-6 test the
//! same model, which a gen 3 never is.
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
/// The index nlclient gives the Display-5.x among its models.
const DISPLAY_5: u32 = 4;
/// `mov r0, r0`.
const NOP: u32 = 0xe1a0_0000;

fn fail<T>(what: &str) -> Result<T> {
    device(format!("Phoenix switch: {what}"))
}

/// The setter `code` (three instructions) calls if it switches to Phoenix: r1
/// set to 1 and r0 to a register, in either order, then a call to a function
/// loading isonphoenix's address (`setting`, where that load completes) at its
/// start.
fn switches(code: &[Ins], setting: &[u32]) -> Option<u32> {
    let [a, b, call] = code else { return None };
    let one = |i: &Ins| i.name == "mov" && i.text == "r1, #1";
    let this = |i: &Ins| i.name == "mov" && i.text.starts_with("r0, r") && i.ops.get(1).and_then(|o| o.reg()).is_some();
    let setter = |target: u32| setting.iter().any(|&at| (target..target + SETTER_HEAD).contains(&at));
    let target = call.ops.first().and_then(|o| o.imm()).filter(|&target| call.name == "bl" && setter(target));
    target.filter(|_| (one(a) && this(b)) || (this(a) && one(b)))
}

/// A conditional branch's word taken always.
fn always(branch: u32) -> u32 {
    branch & 0x0fff_ffff | 0xe000_0000
}

/// The check in a build that has it.
pub(super) struct Check {
    /// Its branch, or its switch's call, and the word that makes it never switch.
    pub address: u32,
    pub replacement: u32,
    /// The function storing isonphoenix, which the switch calls.
    pub setter: u32,
}

/// The check's branch, or its switch's call (the offset in the file), and the
/// word that makes it never switch, if the build has the check.
pub fn site(stock: &[u8]) -> Result<Option<(usize, u32)>> {
    let elf = &Elf::parse(stock)?;
    let Some(check) = check(stock, elf)? else { return Ok(None) };
    Ok(Some((elf.offset(check.address)?, check.replacement)))
}

pub(super) fn check(stock: &[u8], elf: &Elf) -> Result<Option<Check>> {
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
        if compare.name != "cmp" {
            continue;
        }
        let tested = compare.text == "r0, #0";
        let inlined = compare.ops.get(1).and_then(|o| o.imm()) == Some(DISPLAY_5);
        let Some(target) = branch.ops.first().and_then(|o| o.imm()) else { continue };
        let (switch, address, replacement) = match branch.name.as_str() {
            "beq" if tested => (branch.address + 4, branch.address, always(branch.word)),
            "bne" if tested => (target, branch.address, NOP),
            "beq" if inlined => (target, target.wrapping_add(8), NOP),
            _ => continue,
        };
        if let Some(setter) = switches(&decode(switch, 3)?, &setting) {
            found.push((address, replacement, setter));
        }
    }
    match found[..] {
        [(address, replacement, setter)] => Ok(Some(Check { address, replacement, setter })),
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
pub(super) mod tests {
    use super::*;

    #[test]
    fn unknown_firmware_is_rejected_without_changing_output() {
        let mut output = b"linked screen".to_vec();
        assert!(patch(b"unknown firmware", &mut output).is_err());
        assert_eq!(output, b"linked screen");
    }

    #[test]
    fn a_build_without_the_log_or_unwind_table_has_no_check() {
        let mut stock = inlined(DISPLAY_5);
        for (text, other) in [(PAIRED, b'x'), (b".ARM.exidx", b'x')] {
            let at = occurrences(&stock, text).next().unwrap();
            stock[at + 1] = other;
        }
        assert_eq!(site(&stock).unwrap(), None);
    }

    #[test]
    fn a_conditional_branch_becomes_unconditional() {
        // beq 0x73640 at 0x70ec8 (6.1-9): b 0x73640.
        assert_eq!(always(0x0a00_09dc), 0xea00_09dc);
        // bne back: same offset, always taken.
        assert_eq!(always(0x1aff_fff0), 0xeaff_fff0);
    }

    const TEXT: u32 = 0x1_0000;
    /// The virtual test's word index in `inlined`: past the instructions searched.
    const VIRTUAL: u32 = WINDOW as u32;
    /// The switch's call in `inlined`, as a word index.
    const CALL: u32 = VIRTUAL + 6;

    /// An executable whose check goes to the virtual test for a class
    /// overriding it, and else compares the model's index with `model` inline.
    pub fn inlined(model: u32) -> Vec<u8> {
        let rodata = [PAIRED, ON_PHOENIX].concat();
        let (log, setting) = (TEXT + 0x1001, TEXT + 0x1001 + PAIRED.len() as u32);
        let to = |op: u32, from: u32, target: u32| op | (target.wrapping_sub(from + 2) & 0xff_ffff);
        let mut code = vec![
            0xe59f_0000 | 2 << 12 | (4 * (CALL + 3 - 2)), // ldr r2, =log
            0xe152_0003,                                  // cmp r2, r3
            to(0x1a00_0000, 2, VIRTUAL),                  // bne to the virtual test
            0xe594_31dc,                                  // ldr r3, [r4, #0x1dc]
            0xe353_0000 | model,                          // cmp r3, #model
            to(0x0a00_0000, 5, CALL - 2),                 // beq to the switch
            0xe12f_ff1e,                                  // bx lr
        ];
        code.resize(VIRTUAL as usize, NOP);
        code.extend([
            0xe1a0_0004,                     // mov r0, r4
            0xe12f_ff32,                     // blx r2
            0xe350_0000,                     // cmp r0, #0
            to(0x0a00_0000, VIRTUAL + 3, 6), // beq back
            0xe3a0_1001,                     // mov r1, #1
            0xe1a0_0004,                     // mov r0, r4
            to(0xeb00_0000, CALL, CALL + 4), // bl to the setter
            to(0xea00_0000, CALL + 1, 6),    // b back
            setting,
            log,
            0xe51f_1010, // ldr r1, =isonphoenix
            0xe12f_ff1e, // bx lr
        ]);
        let text = code.iter().flat_map(|w: &u32| w.to_le_bytes()).collect::<Vec<_>>();
        // One unwind entry: the text's start, relative to the table.
        let exidx = [TEXT.wrapping_sub(TEXT + 0x2000) & 0x7fff_ffff, 1].map(u32::to_le_bytes).concat();
        let names = b"\0.text\0.rodata\0.ARM.exidx\0.names\0".to_vec();
        let mut elf = vec![0; 52];
        let mut table = vec![0; 40];
        for (name, kind, flags, address, data) in [
            (1, 1, 6, TEXT, text),
            (7, 1, 2, TEXT + 0x1000, rodata),
            (15, 0x7000_0001, 2, TEXT + 0x2000, exidx),
            (26, 3, 0, 0, names),
        ] {
            let header = [name, kind, flags, address, elf.len() as u32, data.len() as u32, 0, 0, 4, 0];
            table.extend(header.iter().flat_map(|w: &u32| w.to_le_bytes()));
            elf.extend(data);
            elf.resize(elf.len().next_multiple_of(4), 0);
        }
        let sections = elf.len() as u32;
        elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        elf[18] = 40;
        elf[32..36].copy_from_slice(&sections.to_le_bytes());
        (elf[46], elf[48], elf[50]) = (40, 5, 4);
        elf.extend(table);
        elf
    }

    #[test]
    fn an_inlined_model_test_loses_the_call_the_virtual_one_shares() {
        let stock = inlined(4);
        let mut output = stock.clone();
        patch(&stock, &mut output).unwrap();
        let at = 52 + 4 * CALL as usize;
        assert_eq!(output[at..at + 4], NOP.to_le_bytes());
        assert_eq!(output[..at], stock[..at]);
        assert_eq!(output[at + 4..], stock[at + 4..]);
    }

    #[test]
    fn an_inlined_test_for_another_model_is_refused() {
        assert!(site(&inlined(3)).is_err());
    }
}
