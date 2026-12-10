//! nlclient's WPAN sleep controller, answering for itself while nestlocal holds
//! the radio and wpantund is not running: its low-power request reports done
//! and its IsOkToSleep query allows sleep, as wpantund's replies would.
use super::{
    arm::Arm,
    discovery::{imported, referencing_functions, referencing_instructions, string_address},
    elf::{word, Elf},
};
use crate::{device, Result};
use std::collections::BTreeSet;

const BEGIN_LOW_POWER: &str = "_ZN9nlWPANCtl9Interface19BeginLowPower_Async";
const GET_PROPERTY: &str = "_ZN9nlWPANCtl9Interface17GetProperty_Async";
const ALLOW_SLEEP: &str = "_ZN19nlSleepAwareFeature10AllowSleepEv";
/// Logged where the low-power request gives up, and where the IsOkToSleep query does.
const NO_LOW_POWER: &[u8] =
    b"\0nlWPANSleepController: wpan failed to go to low-power mode in too many attempts, allowing sleep now\0";
/// 5.6-7 words the IsOkToSleep one with the attempts' count.
const NO_REPLY: [&[u8]; 2] = [
    b"\0nlWPANSleepController: wpan failed to reply to GetProperty(\"IsOkToSleep\") in too many attempts, allowing sleep now\0",
    b"\0nlWPANSleepController: wpan failed to reply to GetProperty(\"IsOkToSleep\") in too many attempts (%d), allowing sleep now\0",
];
/// The controller's low-power state once done.
const DONE: u32 = 2;

fn fail<T>(what: &str) -> Result<T> {
    device(format!("WPAN sleep controller: {what}"))
}

fn one<T: Ord>(found: impl IntoIterator<Item = T>, what: &str) -> Result<T> {
    let mut found: BTreeSet<T> = found.into_iter().collect();
    match found.len() {
        1 => Ok(found.pop_first().unwrap()),
        n => fail(&format!("{n} candidates for {what}, expected one")),
    }
}

/// The functions with a `bl callee`.
fn callers(elf: &Elf, arm: &Arm, callee: u32) -> BTreeSet<u32> {
    let mut found = BTreeSet::new();
    for s in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        for (i, w) in elf.contents(s).as_chunks::<4>().0.iter().enumerate() {
            let (at, w) = (s.address + 4 * i as u32, u32::from_le_bytes(*w));
            let offset = ((w & 0xff_ffff) << 8) as i32 >> 6;
            if w >> 24 == 0xeb && at.wrapping_add(8).wrapping_add(offset as u32) == callee {
                found.extend(arm.enclosing(at));
            }
        }
    }
    found
}

/// The function logging one of `texts`, and where it refers to it.
fn user(elf: &Elf, arm: &Arm, texts: &[&[u8]], what: &str) -> Result<(u32, u32)> {
    let Some(string) = texts.iter().find_map(|text| string_address(elf, text)).map(|a| a + 1) else {
        return fail(&format!("no {what} message"));
    };
    let function = one(referencing_functions(elf, arm, string), what)?;
    let site = one(referencing_instructions(elf, string), what)?;
    Ok((function, site))
}

/// What `function` calls or tail-calls.
fn reaches(arm: &Arm, function: u32) -> Result<BTreeSet<u32>> {
    Ok(arm.calls(function)?.into_iter().chain(arm.tails(function)?).collect())
}

/// `b target` at `at`.
fn branch(at: u32, target: u32) -> u32 {
    0xea00_0000 | (target.wrapping_sub(at + 8) >> 2 & 0xff_ffff)
}

/// The two stubs: each function's address and the words it starts with.
pub fn sites(stock: &[u8]) -> Result<[(u32, Vec<u32>); 2]> {
    let elf = &Elf::parse(stock)?;
    let arm = &Arm::new(elf)?;
    let imports = imported(elf)?;
    let import = |prefix: &str| one(imports.iter().filter(|(n, _)| n.starts_with(prefix)).map(|(_, &a)| a), prefix);
    let (begin_low_power, get_property, allow_sleep) =
        (import(BEGIN_LOW_POWER)?, import(GET_PROPERTY)?, import(ALLOW_SLEEP)?);

    let low_power = one(callers(elf, arm, begin_low_power), "the low-power request")?;
    let (gave_up, site) = user(elf, arm, &[NO_LOW_POWER], "the low-power request's reply")?;
    if !reaches(arm, gave_up)?.contains(&low_power) {
        return fail("the low-power reply does not retry the request");
    }
    // The state its give-up sets: `mov rX, #2` then `str rX, [rY, #state]` beside the message.
    let code = arm.code(gave_up, None)?;
    let near: Vec<_> = code.iter().filter(|i| i.address.abs_diff(site) <= 32).collect();
    let state = one(
        near.iter().enumerate().filter_map(|(k, i)| {
            let (reg, (base, disp, indexed)) = (i.ops.first()?.reg()?, i.ops.get(1)?.mem()?);
            let set = near[..k].iter().any(|m| m.name == "mov" && m.text == format!("{reg}, #{DONE}"));
            (i.name == "str" && set && base != "sp" && !indexed && (1..4096).contains(&disp)).then_some(disp as u32)
        }),
        "the low-power state",
    )?;

    let (handler, _) = user(elf, arm, &NO_REPLY, "the IsOkToSleep reply")?;
    let called = reaches(arm, handler)?;
    let query =
        one(called.iter().copied().filter(|&f| reaches(arm, f).is_ok_and(|r| r.contains(&get_property))), "the query")?;
    // The handler's allow: AllowSleep, then the low-power request; a reason in r1 where it takes one.
    let allow = one(
        called
            .iter()
            .copied()
            .filter(|&f| reaches(arm, f).is_ok_and(|r| r.contains(&allow_sleep) && r.contains(&low_power))),
        "the controller's allow",
    )?;

    Ok([
        // mov r1, #2; str r1, [r0, #state]; bx lr
        (low_power, vec![0xe3a0_1000 | DONE, 0xe580_1000 | state, 0xe12f_ff1e]),
        // mov r1, #0 (WpantundAllowsSleep); b allow
        (query, vec![0xe3a0_1000, branch(query + 4, allow)]),
    ])
}

/// Makes the WPAN sleep controller in `output` (`stock`, patched) answer for itself.
pub fn patch(stock: &[u8], output: &mut [u8]) -> Result<()> {
    let sites = sites(stock)?;
    let elf = Elf::parse(stock)?;
    let mut writes = Vec::new();
    for (address, words) in &sites {
        for (k, w) in words.iter().enumerate() {
            let offset = elf.offset(address + 4 * k as u32)?;
            if word(output, offset)? != word(stock, offset)? {
                return fail("its patch site changed");
            }
            writes.push((offset, *w));
        }
    }
    for (offset, w) in writes {
        output[offset..offset + 4].copy_from_slice(&w.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branches_reach_their_target() {
        // b 0x4461a0 at 0x446388.
        assert_eq!(branch(0x446388, 0x4461a0), 0xeaff_ff84);
        assert_eq!(branch(0x1000, 0x1008), 0xea00_0000);
    }

    #[test]
    fn unknown_firmware_is_rejected_without_changing_output() {
        let mut output = b"linked screen".to_vec();
        assert!(patch(b"unknown firmware", &mut output).is_err());
        assert_eq!(output, b"linked screen");
    }
}
