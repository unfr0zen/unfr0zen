//! The Heat Link wiring check. A Heat Link model (gen 2, gen 3 and
//! Thermostat E) whose radio nestlocal holds for Zigbee or Thread never
//! reaches a wireless Heat Link, and nlclient's wiring check then stops it on a
//! Heat Link error (H71 "no heat" and its neighbours, the firmware's
//! errorheatlinkconnection* and errorheatlink* wiring errors). One function
//! raises them all: it first calls the error collector it is given (its
//! virtual slot 8, `ldr r3, [r3, #8]` then `blx r3`), then raises each error
//! by its index in nlclient's wiring error names (`mov r1, #index`; 5.6-7
//! numbers them from one past its table). Its first check is the
//! thermostat's power (errorheatlinkconnectionnopower), which stays: the
//! setup makes the function return where that check's paths meet, as
//! firmware 6.4-8 does there for a Works With Nest boiler, so it raises none
//! of the others. A remote thermostat's wiring is simulated and says nothing
//! of its power: there the function returns before that check too, right
//! after the collector call.
use super::{
    discovery,
    elf::{word, Elf},
};
use crate::{device, Result};

/// The first of nlclient's wiring error names: the table's index 0.
const FIRST: &[u8] = b"\0errornone\0";
/// Two of the Heat Link errors the check's function raises, by their place in
/// the table: H71, and the third after it, OpenTherm without a wireless Heat
/// Link (H74). The power warning (H72) is H71's next.
const NO_HEAT: &[u8] = b"\0errorheatlinkconnectionnoheat\0";
const WITHOUT_WIRELESS: &[u8] = b"\0errorheatlinkotwithoutwireless\0";

/// `ldr r3, [r3, #8]` and `blx r3`: the call to the collector.
const LOAD_SLOT: u32 = 0xe593_3008;
const CALL: u32 = 0xe12f_ff33;
/// `mov r12, sp`: a frame pointer function's first instruction, and its
/// frame, `sub r11, r12, #4`, after its push.
const FRAME: u32 = 0xe1a0_c00d;
const FRAME_POINTER: u32 = 0xe24c_b004;

/// The addresses of the data words holding `value`.
pub(super) fn data_words(elf: &Elf, value: u32) -> Vec<u32> {
    let mut found = Vec::new();
    for section in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 2 != 0 && s.flags & 4 == 0) {
        for (i, w) in elf.contents(section).as_chunks::<4>().0.iter().enumerate() {
            if u32::from_le_bytes(*w) == value {
                found.push(section.address + 4 * i as u32);
            }
        }
    }
    found
}

/// The index of `name` among nlclient's wiring error names.
fn index(elf: &Elf, name: &[u8]) -> Result<u32> {
    let pointer = |text: &[u8]| -> Result<u32> {
        let missing = || crate::Error::Device(format!("Heat Link check: no {}", String::from_utf8_lossy(text)));
        let string = discovery::string_address(elf, text).ok_or_else(missing)? + 1;
        match data_words(elf, string)[..] {
            [one] => Ok(one),
            _ => Err(missing()),
        }
    };
    let (first, at) = (pointer(FIRST)?, pointer(name)?);
    match at.checked_sub(first) {
        Some(offset) if offset % 4 == 0 && offset / 4 < 256 => Ok(offset / 4),
        _ => device("Heat Link check: the wiring error names are not one table"),
    }
}

/// The return that ends a function at the instruction after `push`: `pop
/// {..., pc}`, or for a frame pointer function (`mov r12, sp`, then `push
/// {..., r11, r12, lr, pc}`) `ldmdb r11, {..., r11, sp, pc}`.
fn return_for(frame: bool, push: u32) -> Option<u32> {
    let saved = push & 0xffff;
    if frame {
        let frame_registers = 1 << 11 | 1 << 12 | 1 << 14 | 1 << 15;
        (saved & frame_registers == frame_registers).then_some(0xe91b_0000 | (saved & !(1 << 12 | 1 << 14)) | 1 << 13)
    } else {
        (saved & (1 << 14 | 1 << 15 | 1 << 13) == 1 << 14).then_some(0xe8bd_0000 | (saved & !(1 << 14)) | 1 << 15)
    }
}

/// `mov r1, #imm`, unrotated, under any condition: the immediate.
fn moved_r1(w: u32) -> Option<u32> {
    (w >> 28 != 0xf && w & 0x0fff_ff00 == 0x03a0_1000).then_some(w & 0xff)
}

/// Whether `w` may write register `n`: as its destination, as a loaded
/// register, or as a base written back (a push, `str r0, [sp, #-4]!`, a vpush).
fn writes(w: u32, n: u32) -> bool {
    if w >> 28 == 0xf {
        return false;
    }
    let (base, rd) = ((w >> 16) & 15, (w >> 12) & 15);
    let load = w & (1 << 20) != 0;
    let written_back = w & (1 << 24) == 0 || w & (1 << 21) != 0;
    match (w >> 25) & 7 {
        // Multiplies (destination in the base field), then extra loads and stores.
        0 if w & 0x90 == 0x90 && w & 0x60 == 0 => base == n,
        0 if w & 0x90 == 0x90 => (base == n && written_back) || (load && (rd == n || rd + 1 == n)),
        // Data processing, but the compares and tests.
        0 | 1 => !(8..=11).contains(&((w >> 21) & 15)) && rd == n,
        2 | 3 => (base == n && written_back) || (load && rd == n),
        4 => (base == n && w & (1 << 21) != 0) || (load && w & (1 << n) != 0),
        // Coprocessor loads and stores: vpush, vpop.
        6 => base == n && written_back,
        _ => false,
    }
}

/// The target of the conditional branch `w` at index `at`, forward only.
fn forward_branch(at: usize, w: u32) -> Option<usize> {
    let offset = (((w & 0xff_ffff) << 8) as i32) >> 8;
    (w >> 28 < 0xe && (w >> 24) & 0xf == 0xa && offset >= 0).then(|| at + 2 + offset as usize)
}

/// The check's word to change and what it becomes: the instruction where the
/// power check's paths meet, or on a `remote` the one before that check, made
/// the function's return.
pub fn site(stock: &[u8], remote: bool) -> Result<(u32, u32)> {
    let elf = &Elf::parse(stock)?;
    let (no_heat, without_wireless) = (index(elf, NO_HEAT)?, index(elf, WITHOUT_WIRELESS)?);
    if without_wireless != no_heat + 3 {
        return device("Heat Link check: unexpected wiring error names");
    }
    let mut found = Vec::new();
    for section in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        // Read in place: a copy of the code would not fit beside a setup on the 64 MB units.
        let chunks = elf.contents(section).as_chunks::<4>().0;
        let words = |range: std::ops::Range<usize>| chunks[range].iter().map(|w| u32::from_le_bytes(*w));
        let word = |i: usize| u32::from_le_bytes(chunks[i]);
        for call in (4..chunks.len()).filter(|&i| word(i) == CALL && words(i - 4..i).any(|w| w == LOAD_SLOT)) {
            // The function starts within sixteen words: its push, with lr.
            let Some(push) = (call.saturating_sub(16)..call).rev().find(|&i| word(i) & 0xffff_4000 == 0xe92d_4000)
            else {
                continue;
            };
            // Where the power check's paths meet: the target of its branch
            // past the warning, right after the collector call.
            let Some(join) = (call + 1..(call + 6).min(chunks.len())).find_map(|i| forward_branch(i, word(i))) else {
                continue;
            };
            if join >= chunks.len() || join > call + 24 {
                continue;
            }
            // The return has to find what the prologue saved: a frame
            // pointer function through r11, which `sub r11, r12, #4` sets from
            // the sp `mov r12, sp` took; any other at sp as its push left it.
            let frame = push > 0 && word(push - 1) == FRAME;
            let valid = if frame {
                let set = (push + 1..call).find(|&i| word(i) == FRAME_POINTER);
                set.is_some_and(|set| {
                    words(push + 1..set).all(|w| !writes(w, 12))
                        && (push + 1..join).all(|i| i == set || !writes(word(i), 11))
                })
            } else {
                words(push + 1..join).all(|w| !writes(w, 13))
            };
            if !valid {
                continue;
            }
            // Its errors, up to the next function.
            let end = (call + 201).min(chunks.len());
            let raised: Vec<u32> =
                words(call + 1..end).take_while(|&w| w & 0xffff_0000 != 0xe92d_0000).filter_map(moved_r1).collect();
            // 5.6-7 numbers its errors one past its names. Before the join
            // only the power warning, no heat's next, may be raised.
            let Some(d) = (0..2).find(|d| raised.contains(&(no_heat + d)) && raised.contains(&(without_wireless + d)))
            else {
                continue;
            };
            let heat_link = no_heat + d..=without_wireless + d;
            if words(call + 1..join).filter_map(moved_r1).any(|k| heat_link.contains(&k) && k != no_heat + d + 1) {
                continue;
            }
            let Some(ret) = return_for(frame, word(push)) else {
                return device("Heat Link check: unexpected prologue");
            };
            let at = if remote { call + 1 } else { join };
            found.push((section.address + 4 * at as u32, ret));
        }
    }
    match found[..] {
        [one] => Ok(one),
        _ => device(format!("Heat Link check: {} candidates, expected one", found.len())),
    }
}

/// Makes the Heat Link check in `output` (`stock`, patched) raise nothing but
/// the power warning, nor that on a `remote`.
pub fn patch(stock: &[u8], output: &mut [u8], remote: bool) -> Result<()> {
    let (address, ret) = site(stock, remote)?;
    let offset = Elf::parse(stock)?.offset(address)?;
    if word(output, offset)? != word(stock, offset)? {
        return device("the Heat Link check's patch site changed");
    }
    output[offset..offset + 4].copy_from_slice(&ret.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_restore_what_the_prologue_saved() {
        // push {r4, r5, r6, lr}: pop {r4, r5, r6, pc}.
        assert_eq!(return_for(false, 0xe92d_4070), Some(0xe8bd_8070));
        // mov r12, sp; push {r4, r5, r11, r12, lr, pc}: ldmdb r11, {r4, r5, r11, sp, pc}.
        assert_eq!(return_for(true, 0xe92d_d830), Some(0xe91b_a830));
        // push {r4-r11, r12, lr, pc} after mov r12, sp.
        assert_eq!(return_for(true, 0xe92d_dff0), Some(0xe91b_aff0));
        // A frame pointer prologue without r11, or a push saving pc or sp.
        assert_eq!(return_for(true, 0xe92d_4070), None);
        assert_eq!(return_for(false, 0xe92d_c070), None);
    }

    #[test]
    fn only_unrotated_r1_moves_name_errors() {
        assert_eq!(moved_r1(0xe3a0_102f), Some(47));
        assert_eq!(moved_r1(0x13a0_102f), Some(47));
        assert_eq!(moved_r1(0xe3a0_202f), None);
        // mov r1, #0xc000000b: rotated, not an index.
        assert_eq!(moved_r1(0xe3a0_112f), None);
    }

    #[test]
    fn stack_and_frame_writes_are_seen() {
        // sub sp, sp, #64; push; str r0, [sp, #-4]!; ldr r0, [sp], #4; vpush {d8}.
        for w in [0xe24d_d040, 0xe92d_4010, 0xe52d_0004, 0xe49d_0004, 0xed2d_8b02] {
            assert!(writes(w, 13), "{w:#x}");
        }
        // sub r11, r12, #4; ldr r3, [r3, #8]; str r2, [r11, #-0x30]; cmp sp, #0; blx r3.
        assert!(writes(0xe24c_b004, 11) && !writes(0xe24c_b004, 13));
        for w in [0xe593_3008, 0xe50b_2030, 0xe35d_0000, 0xe12f_ff33, 0xe1a0_4001] {
            assert!(!writes(w, 13) && !writes(w, 11), "{w:#x}");
        }
        // ldm sp, {r4, r11, sp, pc}; ldr r11, [r0].
        assert!(writes(0xe89d_a810, 11) && writes(0xe590_b000, 11));
    }

    #[test]
    fn only_forward_conditional_branches_join() {
        // beq +0x10 at word 5: target word 11.
        assert_eq!(forward_branch(5, 0x0a00_0004), Some(11));
        assert_eq!(forward_branch(5, 0xea00_0004), None);
        assert_eq!(forward_branch(5, 0x0aff_fffe), None);
    }

    #[test]
    fn unknown_firmware_is_rejected_without_changing_output() {
        let mut output = b"linked screen".to_vec();
        assert!(patch(b"unknown firmware", &mut output, false).is_err());
        assert_eq!(output, b"linked screen");
    }
}
