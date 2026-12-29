//! The Heat Link of a Display-5.x (a Thermostat E) kept off Phoenix.
//!
//! That model reaches its Heat Link over Weave: a thread of nlclient's holds
//! the Heat Links the unit is paired with, subscribes to them and passes them
//! the heating and hot water commands. nlclient ties all of it to Phoenix,
//! Nest's service, which the setup keeps the unit off (nlclient::phoenix):
//! the thread starts for a unit on Phoenix or with an older Heat Link, its
//! start skips the Heat Link's parts off Phoenix, and it then drops every
//! command. The unit would show H158 (no Heat Link) and never heat.
//!
//! Each of these asks nlclient's client object, through its virtual table,
//! whether the unit is on Phoenix (`ldr rX, [rY, #slot]`, then `blx rX`). The
//! same table tells whether it is a Display-5.x, so the setup makes them ask
//! that: their loads take that slot instead. So does the Heat Link error
//! screen's Check Again. The one check left as it is subscribes to Nest's
//! service itself. The thread would also open its tunnel to that service, so
//! the two functions that do (one for each kind of connection) return at once.
//!
//! The rest of nlclient stays off Phoenix, on the service nestlocal serves.
use super::{
    arm::Arm,
    discovery::occurrences,
    elf::{word, Elf},
    heat_link::data_words,
    phoenix,
};
use crate::{device, Result};
use std::collections::BTreeMap;

/// Logs of the functions to tell apart: the thread's start, the check that
/// subscribes to Nest's service, and the error screen's Check Again.
const START: &[u8] = b"weave-thread: HeatLinkMegaMaster.Init() SUCCESS\0";
const SERVICE: &[u8] = b"Cannot subscribe: Device is not set to use Phoenix service.\n\0";
const CHECK_AGAIN: &[u8] = b"heat link layer: WEAVE: Check Again: send nlEventUnresponsivePeerTimeoutAll\0";

/// What the thread's other functions check: its shutdown three times, its
/// loop twice, and the one passing the Heat Link a command once.
const OTHERS: [usize; 3] = [1, 2, 3];
/// Those functions are linked together, from this far before its start.
const BEFORE_START: u32 = 0x1000;
/// The client object's virtual table is shorter than this.
const TABLE: u32 = 0x1000;
/// A model test, and a slot's call, within this many instructions.
const TEST: usize = 12;
const CALL: usize = 5;
/// The Weave check loads the older Heat Links' test within this many
/// instructions of Phoenix's.
const GATE: usize = 14;

/// `mov r0, #0` and `bx lr`: a function that does nothing, successfully.
const MOV_R0_0: u32 = 0xe3a0_0000;
const BX_LR: u32 = 0xe12f_ff1e;
/// `cmp r0, #0`.
const CMP_R0_0: u32 = 0xe350_0000;
/// `mov r3, r0`.
const MOV_R3_R0: u32 = 0xe1a0_3000;
/// `add r0, r0, #4096`, a getter's first, and `ldrb r0, [r0, #0]`, its next.
const ADD_R0_4096: u32 = 0xe280_0a01;
const LDRB: u32 = 0xe5d0_0000;
/// `sub r0, r0, #4`, then `clz r0, r0`: whether the model is the Display-5.x
/// (its index among nlclient's models).
const DISPLAY_5: [u32; 2] = [0xe240_0004, 0xe16f_0f10];

fn fail<T>(what: impl std::fmt::Display) -> Result<T> {
    device(format!("Heat Link off Phoenix: {what}"))
}

fn one<T: Copy>(found: &[T], what: &str) -> Result<T> {
    match found {
        [one] => Ok(*one),
        _ => fail(format_args!("{} {what}, expected one", found.len())),
    }
}

/// The register `ldr rX, [rY, #offset]` loads, pc no base.
fn loads(w: u32, offset: u32) -> Option<u32> {
    (w & 0x0ff0_0fff == 0x0590_0000 | offset && w >> 28 != 0xf && (w >> 16) & 15 != 15).then_some((w >> 12) & 15)
}

/// Whether `w` is `blx r<register>`.
fn calls(w: u32, register: u32) -> bool {
    w == 0xe12f_ff30 | register
}

/// The target of `w`, a branch with these top bits, at `at`.
fn target(at: u32, w: u32, top: u32) -> Option<u32> {
    (w >> 24 == top).then(|| at.wrapping_add(8).wrapping_add((((w << 8) as i32) >> 6) as u32))
}

/// The executable's code, read a word at a time.
struct Code<'a> {
    elf: &'a Elf<'a>,
    arm: &'a Arm<'a, 'a>,
}

impl Code<'_> {
    /// The words from `at` on, `count` at most.
    fn words(&self, at: u32, count: usize) -> Vec<u32> {
        (0..count as u32).map_while(|i| self.elf.read(at.checked_add(4 * i)?).ok()).collect()
    }

    /// The addresses of the code's words `keep` picks.
    fn find(&self, keep: impl Fn(u32) -> bool) -> Vec<u32> {
        let mut found = Vec::new();
        for section in self.elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
            for (i, w) in self.elf.contents(section).as_chunks::<4>().0.iter().enumerate() {
                if keep(u32::from_le_bytes(*w)) {
                    found.push(section.address + 4 * i as u32);
                }
            }
        }
        found
    }

    /// Whether the function at `start` takes the address of a string in
    /// `strings`: a literal, or movw and movt, with pc and constants added.
    fn mentions(&self, start: u32, strings: &[u32]) -> Result<bool> {
        let mut registers = [None; 16];
        for at in self.arm.extent(start)?.step_by(4) {
            let (w, pc) = (self.elf.read(at)?, at.wrapping_add(8));
            let (base, to) = (((w >> 16) & 15) as usize, ((w >> 12) & 15) as usize);
            let value = if w & 0x0f7f_0000 == 0x051f_0000 {
                let up = w & (1 << 23) != 0;
                self.elf.read(if up { pc.wrapping_add(w & 0xfff) } else { pc.wrapping_sub(w & 0xfff) }).ok()
            } else if w & 0x0ff0_0000 == 0x0300_0000 {
                Some((w >> 4) & 0xf000 | w & 0xfff)
            } else if w & 0x0ff0_0000 == 0x0340_0000 {
                registers[to].map(|low| low & 0xffff | ((w >> 4) & 0xf000 | w & 0xfff) << 16)
            } else if w & 0x0fff_0ff0 == 0x008f_0000 {
                registers[(w & 15) as usize].map(|offset: u32| offset.wrapping_add(pc))
            } else if w & 0x0ff0_0000 == 0x0280_0000 {
                registers[base].map(|v: u32| v.wrapping_add((w & 0xff).rotate_right((w >> 8 & 15) * 2)))
            } else {
                continue;
            };
            registers[to] = value;
            if value.is_some_and(|v| strings.contains(&v)) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The addresses `text` has in the data.
fn strings(elf: &Elf, text: &[u8]) -> Vec<u32> {
    let data = |s: &&super::elf::Section| s.kind == 1 && s.flags & 2 != 0 && s.flags & 4 == 0;
    let found = elf.sections.iter().filter(data);
    found.flat_map(|s| occurrences(elf.contents(s), text).map(|at| s.address + at as u32)).collect()
}

/// How to ask the client object about its unit.
struct Client {
    /// Its virtual table's slots telling whether the unit is on Phoenix, and
    /// whether it is a Display-5.x.
    on_phoenix: u32,
    display_5: u32,
    /// The field, past its first 4096 bytes, holding the first's answer.
    field: u32,
}

fn client(code: &Code, setter: u32) -> Result<Client> {
    let elf = code.elf;
    // The setter's `strb r1, [rN, #field]`; the getter loads that field.
    let store = code.words(setter, 24).into_iter().find(|w| w & 0xfff0_f000 == 0xe5c0_1000);
    let Some(field) = store.map(|w| w & 0xfff) else { return fail("no isonphoenix field") };
    let getter = [ADD_R0_4096, LDRB | field, BX_LR];
    let getters = code.find(|w| w == getter[1]).into_iter().filter_map(|at| at.checked_sub(4));
    let getters = getters.filter(|&at| code.words(at, 3) == getter);
    let getter = one(&getters.collect::<Vec<_>>(), "isonphoenix getters")?;
    let entry = one(&data_words(elf, getter), "tables with the isonphoenix getter")?;
    // The table starts after its object's offset, 0, and its type.
    let starts = |&at: &u32| at.checked_sub(8).is_some_and(|before| elf.read(before).is_ok_and(|w| w == 0));
    let start = (0..TABLE).step_by(4).filter_map(|back| entry.checked_sub(back)).find(starts);
    let Some(table) = start else { return fail("no client table") };
    let tests_model = |function: u32| {
        let body: Vec<u32> = code.words(function, TEST).into_iter().take_while(|&w| w != BX_LR).collect();
        elf.text(function) && body.windows(2).any(|w| w == DISPLAY_5)
    };
    // The older Heat Links' test comes before the Display-5's.
    let models: Vec<u32> = (4..TABLE)
        .step_by(4)
        .map_while(|slot| elf.read(table.checked_add(slot)?).ok().filter(|&f| elf.text(f)).map(|f| (slot, f)))
        .filter(|&(_, f)| tests_model(f))
        .map(|(slot, _)| slot)
        .collect();
    Ok(Client { on_phoenix: entry - table, display_5: one(&models, "Display-5 tests")?, field })
}

/// The two functions opening the tunnel to Nest's service, which the
/// thread's start calls: `cmp r0, #0`, `mov r0, rN`, `beq` to the second's
/// `bl`, then `bl` to the first, after which the second's branches back.
fn tunnels(code: &Code, start: u32) -> Result<[u32; 2]> {
    let mut found = Vec::new();
    for at in code.arm.extent(start)?.step_by(4) {
        let words = code.words(at, 5);
        let [CMP_R0_0, mov, beq, bl, next] = words[..] else { continue };
        let (Some(other), Some(first)) = (target(at + 8, beq, 0x0a), target(at + 12, bl, 0xeb)) else { continue };
        if mov & 0xffff_fff0 != 0xe1a0_0000 {
            continue;
        }
        // The newer builds copy each one's result first, `mov r3, r0`.
        let after = code.words(other, 3);
        let (bl, back, copied) = match after[..] {
            [bl, MOV_R3_R0, back] if next == MOV_R3_R0 => (bl, back, 4),
            [bl, back, _] => (bl, back, 0),
            _ => continue,
        };
        let returns = target(other + 4 + copied, back, 0xea) == Some(at + 16 + copied);
        if let Some(second) = target(other, bl, 0xeb).filter(|_| returns) {
            found.push([first, second]);
        }
    }
    let both = one(&found, "starts of the service tunnel")?;
    // Each begins as a function does, with a push that saves lr.
    let begins =
        |&f: &u32| code.elf.text(f) && code.words(f, 1).first().is_some_and(|w| w & 0xffff_4000 == 0xe92d_4000);
    if both[0] == both[1] || !both.iter().all(begins) {
        return fail("unexpected service tunnel functions");
    }
    Ok(both)
}

/// The words to change (their offsets in the file) and what they become, if
/// the build has the Display-5 check (nlclient::phoenix).
pub fn sites(stock: &[u8]) -> Result<Vec<(usize, u32)>> {
    let elf = &Elf::parse(stock)?;
    let Some(check) = phoenix::check(stock, elf)? else { return Ok(Vec::new()) };
    let arm = &Arm::new(elf)?;
    let code = &Code { elf, arm };
    let Client { on_phoenix, display_5, field } = client(code, check.setter)?;

    // The functions asking whether the unit is on Phoenix, and where.
    let mut asking = BTreeMap::<u32, Vec<u32>>::new();
    for at in code.find(|w| loads(w, on_phoenix).is_some()) {
        if let Some(function) = arm.enclosing(at) {
            asking.entry(function).or_default().push(at);
        }
    }
    // Every other function's loads may be another object's field of that offset.
    let called = |&at: &u32| {
        let register = elf.read(at).ok().and_then(|w| loads(w, on_phoenix));
        register.is_some_and(|r| code.words(at + 4, CALL).into_iter().any(|w| calls(w, r)))
    };
    let mentioning = |text: &[u8]| -> Result<u32> {
        let strings = strings(elf, text);
        let mut found = Vec::new();
        for &function in asking.keys() {
            if code.mentions(function, &strings)? {
                found.push(function);
            }
        }
        one(&found, &format!("functions logging {:?}", String::from_utf8_lossy(text).trim_end_matches('\0')))
    };

    let (start, service, check_again) = (mentioning(START)?, mentioning(SERVICE)?, mentioning(CHECK_AGAIN)?);
    let first = start.saturating_sub(BEFORE_START);
    if service <= start || (first..=service).contains(&check_again) {
        return fail("its functions are not where they are expected");
    }
    let mut sites = Vec::new();
    let mut others = Vec::new();
    for (&function, asked) in asking.range(first..service) {
        if !asked.iter().all(called) {
            return fail(format_args!("a check at {function:#x} makes no call"));
        }
        if function != start {
            others.push(asked.len());
        }
        sites.extend(asked);
    }
    others.sort_unstable();
    if others != OTHERS {
        return fail(format_args!("the Weave thread's checks are {others:?}, expected {OTHERS:?}"));
    }
    let retries: Vec<u32> = asking[&check_again].iter().copied().filter(called).collect();
    sites.push(one(&retries, "checks in Check Again")?);
    // Whether the thread starts: on Phoenix, or with an older Heat Link, the
    // slot before the Display-5's. The first is read in place where the slot
    // holds the client's own getter.
    let gates: Vec<u32> = asking
        .iter()
        .filter(|(&function, _)| !(first..service).contains(&function))
        .flat_map(|(_, asked)| asked.iter().copied())
        .filter(|&at| {
            let after = code.words(at + 4, GATE);
            let read = after.iter().position(|w| w & 0xfff0_0fff == LDRB | field).unwrap_or(GATE);
            after.iter().enumerate().skip(read).any(|(i, &w)| {
                loads(w, display_5 - 4).is_some_and(|r| after[i + 1..].iter().take(CALL).any(|&w| calls(w, r)))
            })
        })
        .collect();
    sites.push(one(&gates, "checks starting the Weave thread")?);

    let mut found = Vec::new();
    for at in sites {
        found.push((elf.offset(at)?, elf.read(at)? & !0xfff | display_5));
    }
    for function in tunnels(code, start)? {
        found.push((elf.offset(function)?, MOV_R0_0));
        found.push((elf.offset(function + 4)?, BX_LR));
    }
    Ok(found)
}

/// Makes `output` (`stock`, patched) reach a Display-5.x's Heat Link off
/// Phoenix. A build without the Display-5 check is left as it is.
pub fn patch(stock: &[u8], output: &mut [u8]) -> Result<()> {
    let sites = sites(stock)?;
    for &(offset, _) in &sites {
        if word(output, offset)? != word(stock, offset)? {
            return fail("a patch site changed");
        }
    }
    for (offset, replacement) in sites {
        output[offset..offset + 4].copy_from_slice(&replacement.to_le_bytes());
    }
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
    fn a_build_with_the_switch_but_no_client_table_is_rejected_without_changing_output() {
        let stock = phoenix::tests::inlined(4);
        assert!(phoenix::site(&stock).unwrap().is_some());
        let mut output = stock.clone();
        assert!(patch(&stock, &mut output).is_err());
        assert_eq!(output, stock);
    }

    #[test]
    fn a_slot_load_gives_its_register_and_a_literal_load_none() {
        // ldr r3, [r3, #0x4d8]; ldrne r1, [r2, #0x4d8]; ldr r3, [pc, #0x4d8]; ldrb r3, [r3, #0x4d8]
        assert_eq!(loads(0xe593_34d8, 0x4d8), Some(3));
        assert_eq!(loads(0x1592_14d8, 0x4d8), Some(1));
        assert_eq!(loads(0xe59f_34d8, 0x4d8), None);
        assert_eq!(loads(0xe5d3_34d8, 0x4d8), None);
        assert_eq!(loads(0xe593_34d8, 0x46c), None);
    }

    #[test]
    fn a_branch_gives_its_target_forward_and_back() {
        // bl 0x41e38c at 0x3b9788, and b 0x3b978c at 0x3b9a98.
        assert_eq!(target(0x3b_9788, 0xeb01_92ff, 0xeb), Some(0x41_e38c));
        assert_eq!(target(0x3b_9a98, 0xeaff_ff3b, 0xea), Some(0x3b_978c));
        assert_eq!(target(0x3b_9788, 0xeb01_92ff, 0xea), None);
    }
}
