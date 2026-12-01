//! The Lock page's gate. nlclient offers to lock the thermostat only while
//! it is connected and paired with Nest's service: the function choosing
//! the page logs why at each of its exits and then picks the page, the lock
//! question when connected and paired, an explanation otherwise. Newer
//! builds return the page (`mov r0, #page`); older ones pass it to a
//! virtual call that shows it (`mov r1, ...`, then `ldr r3, [r3, #slot]`
//! and `bx`/`blx r3`). The setup makes the other exits pick the lock
//! question too, so a unit locks with no account; the lock itself (PIN,
//! range, enforcement) is nlclient's own.
use super::{discovery, elf::Elf};
use crate::{device, Result};

/// The exit that offers to lock, as older and newer builds log it.
const GOOD: &[&[u8]] = &[
    b"temp lock layer: connected and paired: good to lock\0",
    b"temp lock layer: connected and paired: good for locking\0",
];
/// The exits that explain why not, those of them a build has.
const REFUSALS: &[&[u8]] = &[
    b"temp lock layer: we're not connected: no locking\0",
    b"temp lock layer: we're not paired: no locking\0",
    b"temp lock layer: we're not paired to phoenix: no locking\0",
];

/// `mov r<register>, #imm`, unrotated: the immediate.
fn moved_immediate(w: u32, register: u32) -> Option<u32> {
    (w & 0xffff_ff00 == 0xe3a0_0000 | register << 12).then_some(w & 0xff)
}

/// `mov r1, r<n>`: n.
fn moved_register(w: u32) -> Option<u32> {
    (w & 0xffff_fff0 == 0xe1a0_1000).then_some(w & 0xf)
}

/// An exit's page: the instruction that sets it, the register it goes in,
/// and its value.
#[derive(Clone, Copy)]
struct Exit {
    at: u32,
    register: u32,
    page: u32,
}

/// The exit after each log call that uses `text`. None when the build lacks
/// the text.
fn exits_logging(elf: &Elf, text: &[u8]) -> Result<Option<Vec<Exit>>> {
    let Some(string) = discovery::string_address(elf, text) else { return Ok(None) };
    let mut uses = discovery::referencing_instructions(elf, string);
    uses.sort_unstable();
    uses.dedup();
    if uses.is_empty() || uses.len() > 2 {
        return device(format!("lock gate: {} uses of a log line, expected one or two", uses.len()));
    }
    let mut exits = Vec::new();
    for at in uses {
        let exit = exit_after(elf, at)?;
        if !exits.iter().any(|e: &Exit| e.at == exit.at) {
            exits.push(exit);
        }
    }
    Ok(Some(exits))
}

/// The log call follows the string's load within a few instructions; the
/// page is set right after it returns.
fn exit_after(elf: &Elf, at: u32) -> Result<Exit> {
    let Some(call) = (at + 4..at + 24).step_by(4).find(|&a| elf.read(a).is_ok_and(|w| w >> 24 == 0xeb)) else {
        return device(format!("lock gate: no log call after {at:#x}"));
    };
    if let Some(page) = moved_immediate(elf.read(call + 4)?, 0) {
        return Ok(Exit { at: call + 4, register: 0, page });
    }
    // The page passed to the virtual call that shows it.
    let words: Vec<u32> = (1..=6).map(|i| elf.read(call + 4 * i)).collect::<Result<_>>()?;
    let shows = words.iter().any(|w| w & 0xffff_f000 == 0xe593_3000)
        && words.iter().any(|w| [0xe12f_ff13, 0xe12f_ff33].contains(w));
    if shows {
        for (i, &w) in words[..3].iter().enumerate() {
            let at = call + 4 * (i as u32 + 1);
            if let Some(page) = moved_immediate(w, 1) {
                return Ok(Exit { at, register: 1, page });
            }
            if let Some(n) = moved_register(w) {
                return Ok(Exit { at, register: 1, page: constant(elf, at, n)? });
            }
        }
    }
    device(format!("lock gate: no page set after the log call at {call:#x}"))
}

/// Whether `w` may write register `n`, under any condition: a conditional
/// write leaves the value in doubt.
fn writes(w: u32, n: u32) -> bool {
    w >> 28 != 0xf
        && match (w >> 25) & 7 {
            // Data processing, but the compares and tests.
            0 | 1 => !(8..=11).contains(&((w >> 21) & 15)) && (w >> 12) & 15 == n,
            // Loads.
            2 | 3 => w & (1 << 20) != 0 && (w >> 12) & 15 == n,
            // Load multiple, but from sp: another exit's epilogue, which
            // leaves the function.
            4 => w & (1 << 20) != 0 && w & (1 << n) != 0 && (w >> 16) & 15 != 13,
            _ => false,
        }
}

/// The value register `n` holds at `at`: the one `mov rn, #imm` before it in
/// the function, with nothing else writing rn in between (other exits'
/// epilogues restore it only on their way out).
fn constant(elf: &Elf, at: u32, n: u32) -> Result<u32> {
    for back in (1..=64).filter_map(|i| at.checked_sub(4 * i)) {
        let w = elf.read(back)?;
        if let Some(value) = moved_immediate(w, n) {
            return Ok(value);
        }
        if writes(w, n) || w >> 16 == 0xe92d {
            break;
        }
    }
    device(format!("lock gate: no constant page in r{n} before {at:#x}"))
}

/// The exits to change (address and the word they get): each refusal made
/// to set the lock question's page.
pub(super) fn exits(elf: &Elf) -> Result<Vec<(u32, u32)>> {
    let mut good = Vec::new();
    for text in GOOD {
        good.extend(exits_logging(elf, text)?.unwrap_or_default());
    }
    let [good] = good[..] else {
        return device(format!("lock gate: {} lock page exits, expected one", good.len()));
    };
    let mut changed = Vec::new();
    for text in REFUSALS {
        for exit in exits_logging(elf, text)?.unwrap_or_default() {
            if exit.register != good.register || exit.page == good.page {
                return device(format!("lock gate: the refusal at {:#x} does not set a page", exit.at));
            }
            if !changed.iter().any(|&(at, _)| at == exit.at) {
                changed.push((exit.at, 0xe3a0_0000 | good.register << 12 | good.page));
            }
        }
    }
    if changed.len() < 2 {
        return device(format!("lock gate: {} refusals found, expected two or more", changed.len()));
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_read_from_unrotated_moves_only() {
        assert_eq!(moved_immediate(0xe3a00000, 0), Some(0));
        assert_eq!(moved_immediate(0xe3a01002, 1), Some(2));
        assert_eq!(moved_immediate(0xe3a01002, 0), None);
        assert_eq!(moved_immediate(0xe3a00f02, 0), None);
        assert_eq!(moved_register(0xe1a01005), Some(5));
        assert_eq!(moved_register(0xe1a02005), None);
    }

    #[test]
    fn a_conditional_write_leaves_the_page_in_doubt() {
        // movne r5, #2: not the page, and the scan stops there.
        assert_eq!(moved_immediate(0x13a0_5002, 5), None);
        assert!(writes(0x13a0_5002, 5));
        assert!(writes(0xe3a0_5002, 5) && !writes(0xe3a0_4002, 5));
        // cmp r5, #2 reads it; ldmfd sp!, {r4, r5, pc} is another exit's way out.
        assert!(!writes(0xe355_0002, 5));
        assert!(!writes(0xe8bd_8030, 5));
        // ldr r5, [r3]
        assert!(writes(0xe593_5000, 5));
    }
}
