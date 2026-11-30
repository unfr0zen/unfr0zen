//! The settings menu's entries: Zigbee, Matter, Themes, SCHEDULE and Doom
//! after its first entry, each but SCHEDULE only with its feature on, and
//! UNFR0ZEN in Legal Info's place. UNFR0ZEN takes Legal Info's factory,
//! which builds the other entries' screens too and adds them to nlclient's
//! screen table under names of their own; a validated native insertion
//! puts them in the menu at runtime. No other stock screen is replaced. The
//! entries that need Nest's service leave the menu ([`HIDDEN`]).
//!
//! The menu is a static list of screen names, between two "temperature"
//! entries, that nlclient reads in a loop of fixed length: the list is
//! rewritten in place and the loop's bound, an `add Rend, Rbase, #4*count`
//! after the list's address is loaded, shortened to match. The slots past the
//! bound keep valid names, since nlclient's lookup of a screen by name walks
//! the whole list. The runtime insertion retains every stock slot and both
//! sentinels without relocating the pointer table.
use super::{
    arm::Arm,
    discovery,
    elf::{word, Elf},
};
use crate::{device, Result};

/// The stock entries the menu leaves out, those of them a build lists:
/// Nest app, Software, Nest Pro, Nest Protect and Rush Hour Rewards, which
/// need Nest's service. They leave room in the fixed name arrays of older
/// builds for every entry.
const HIDDEN: [&str; 5] = ["account", "update", "proinfoscreen", "topaz", "utility"];

/// The stock factory the screen object replaces: Legal Info's, UNFR0ZEN's.
pub(super) const HOST: &str = "legalinfo";

/// A native menu insertion site. Modern clients use a non-owning pointer
/// vector; older ones use bounded inline name and screen arrays.
#[derive(serde::Serialize)]
pub(super) struct Insertion {
    pub call: u32,
    pub lookup: u32,
    pub grow: u32,
    pub object_register: u32,
    pub names_register: u32,
    pub screens_register: u32,
    pub next_register: u32,
    /// The function that adds a screen to the table `lookup` reads.
    pub add: u32,
    /// The optional entries shown: [`Section::bit`]s.
    pub sections: u32,
    /// Whether `grow` appends (an older libstdc++'s `_M_emplace_back_aux`,
    /// taking the value's address) rather than inserting at a position.
    pub appends: bool,
}

pub(super) fn insertion(elf: &Elf, sections: &[Section]) -> Result<Insertion> {
    let (list, names) = discovery::settings(elf)?;
    if names.len() < 3 || names[names.len() - 3..] != ["legalinfo", "reset", "temperature"] {
        return device("settings menu insertion requires Legal Info before Reset and Temperature");
    }
    let arm = Arm::new(elf)?;
    let (_, mut found) = menu_loop(elf, &arm, list, names.len())?;
    if found.len() != 1 {
        return device(format!("settings menu insertion: expected one safe shape, found {}", found.len()));
    }
    let mut found = found.pop().unwrap();
    let legacy = super::legacy_abi(elf.data);
    if legacy && sections.contains(&Section::Themes) {
        return device("5.6-7 has no reviewed theme preload");
    }
    found.sections = sections.iter().fold(0, |bits, s| bits | s.bit());
    // The fixed arrays' names: the list, SCHEDULE and the optional entries.
    let capacity = if legacy { 27 } else { 32 };
    let shown = arranged(&names)?.len() + 1 + found.sections.count_ones() as usize;
    if found.grow == 0 && shown > capacity {
        return device(format!("settings menu of {shown} entries exceeds its {capacity} name slots"));
    }
    if !(4..12).contains(&found.object_register) {
        return device("settings menu object is not in a preserved register");
    }
    // A successful lookup returns the hash table's borrowed pointer directly.
    let lookup = arm.code(found.lookup, None)?;
    let imports = discovery::imported(elf)?;
    let first = lookup
        .iter()
        .position(|i| i.name == "bl")
        .ok_or_else(|| crate::Error::Device("menu lookup has no call".into()))?;
    if lookup[first].ops[0].imm() != imports.get("PL_HashTableLookupConst").copied()
        || lookup.get(first + 1).map(|i| i.word) != Some(0xe2504000)
        || lookup.get(first + 2).map(|i| i.word >> 24) != Some(0x0a)
        || lookup.get(first + 3).map(|i| i.word) != Some(0xe1a00004)
        || !lookup.get(first + 4).is_some_and(|i| [0xe8bd8070, 0xe89da830, 0xe8bd8038].contains(&i.word))
    {
        return device("settings menu lookup does not return a borrowed screen");
    }
    found.add = screen_add(&arm, &imports, &lookup[..first])?;
    if found.grow != 0 {
        let grow = arm.code(found.grow, None)?;
        let calls = arm.calls(found.grow)?;
        // Allocates, moves the old elements, frees them and stores the new
        // buffer's begin, end and capacity: inserting the value at the
        // position, or (appending) reading it from the second argument.
        let shapes: &[&[u32]] = if found.appends {
            // The gen E's build stores the three words one at a time.
            &[&[0xe5993000, 0x17873004, 0xe5867000, 0xe9860030], &[0xe890000c, 0xe5867000, 0xe5864004, 0xe5865008]]
        } else {
            &[&[0xe8900180, 0xe585b000, 0xe5858004, 0xe5854008]]
        };
        if !shapes.iter().any(|shape| shape.iter().all(|w| grow.iter().any(|i| i.word == *w)))
            || !imports.get("_Znwj").is_some_and(|address| calls.contains(address))
            || !["_ZdlPv", "_ZdlPvj"]
                .iter()
                .any(|name| imports.get(*name).is_some_and(|address| calls.contains(address)))
        {
            return device("settings menu growth does not have the native pointer-vector ABI");
        }
    }
    Ok(found)
}

/// The function that adds a screen to the table the lookup reads: the one
/// short function that loads that table from its first argument, as the
/// lookup does, and passes it to PL_HashTableAdd.
fn screen_add(arm: &Arm, imports: &std::collections::BTreeMap<String, u32>, lookup: &[super::arm::Ins]) -> Result<u32> {
    let table = lookup
        .iter()
        .find(|i| i.word & 0xffff_f000 == 0xe590_0000)
        .map(|i| i.word & 0xfff)
        .ok_or_else(|| crate::Error::Device("menu lookup does not read its table from the globals".into()))?;
    let add = *imports
        .get("PL_HashTableAdd")
        .ok_or_else(|| crate::Error::Device("nlclient does not import PL_HashTableAdd".into()))?;
    let mut found = std::collections::BTreeSet::new();
    for section in arm.elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        let words: Vec<u32> =
            arm.elf.contents(section).as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
        for (i, &w) in words.iter().enumerate() {
            let address = section.address + i as u32 * 4;
            // bl PL_HashTableAdd
            if w >> 24 != 0xeb || address.wrapping_add(8).wrapping_add(((w << 8) as i32 >> 6) as u32) != add {
                continue;
            }
            // Back to the function's push, a few instructions before.
            let Some(push) = (i.saturating_sub(10)..i).rev().find(|&j| words[j] >> 16 == 0xe92d) else {
                continue;
            };
            // ldr Rt, [r0, #table], Rt not r0
            if words[push..i].iter().any(|w| w & 0xffff_0fff == 0xe590_0000 | table && (w >> 12) & 15 != 0) {
                // A frame-pointer build's function starts at the `mov r12, sp`
                // its push saves.
                let start = if push > 0 && words[push - 1] == 0xe1a0_c00d { push - 1 } else { push };
                found.insert(section.address + start as u32 * 4);
            }
        }
    }
    if found.len() != 1 {
        return device(format!("screen table addition: expected one function, found {}", found.len()));
    }
    Ok(found.pop_first().unwrap())
}

/// The native insertion sites in the code at `at`: the menu's loop calls
/// the screen lookup once per name and keeps each screen it finds.
fn sites(arm: &Arm, at: u32) -> Result<Vec<Insertion>> {
    let code = arm.code(at, None)?;
    let words: Vec<u32> = code.iter().map(|i| i.word).collect();
    let mut found = Vec::new();
    for (i, ins) in code.iter().enumerate() {
        if ins.name != "bl" || i < 7 {
            continue;
        }
        let Some(lookup) = ins.ops.first().and_then(|o| o.imm()) else { continue };
        let after = &words[i + 1..];
        let before = &words[i - 7..i];
        if after.len() >= 9
            && ((after[0] == 0xe3500000 && after[1] == 0xe58d0008)
                || (after[0] == 0xe58d0008 && after[1] == 0xe3500000))
        {
            let object = (after[3] >> 16) & 15;
            if after[2] >> 24 != 0x0a
                || after[3] != 0xe5901074 | (object << 16)
                || after[4] != 0xe5903078 | (object << 16)
                || after[5] != 0xe1510003
                || after[6] >> 24 != 0x0a
                || after[7] != 0xe4810004
                || after[8] != 0xe5801074 | (object << 16)
            {
                continue;
            }
            let target = code[i + 7].ops[0].imm().unwrap();
            let grow = arm.code(target, Some(12))?;
            if grow.len() != 3 || grow[0].word != 0xe59d0004 || grow[1].word != 0xe28d2008 || grow[2].name != "bl" {
                continue;
            }
            found.push(Insertion {
                call: ins.address,
                lookup,
                grow: grow[2].ops[0].imm().unwrap(),
                object_register: object,
                names_register: 0,
                screens_register: 0,
                next_register: 0,
                add: 0,
                sections: 0,
                appends: false,
            });
        } else if after.len() >= 12
            && ((after[0] == 0xe3500000 && after[1] == 0xe58d0000)
                || (after[0] == 0xe58d0000 && after[1] == 0xe3500000))
        {
            // An older libstdc++'s push_back: the screen stored at the end
            // when there is room (and the end is not null), appended by
            // _M_emplace_back_aux(vector, &screen) when there is not.
            let object = (after[3] >> 16) & 15;
            if after[2] >> 24 != 0x0a
                || after[3] != 0xe5903074 | (object << 16)
                || after[4] != 0xe5902078 | (object << 16)
                || after[5] != 0xe1530002
                || after[6] >> 24 != 0x0a
                || after[7] != 0xe3530000
                || after[8] != 0x15830000
                || after[9] != 0x15903074 | (object << 16)
                || after[10] != 0xe2833004
                || after[11] != 0xe5803074 | (object << 16)
            {
                continue;
            }
            let target = code[i + 7].ops[0].imm().unwrap();
            let grow = arm.code(target, Some(12))?;
            if grow.len() != 3
                || grow[0].word != 0xe1a0100d
                || grow[1].word != 0xe2800070 | (object << 16)
                || grow[2].name != "bl"
            {
                continue;
            }
            found.push(Insertion {
                call: ins.address,
                lookup,
                grow: grow[2].ops[0].imm().unwrap(),
                object_register: object,
                names_register: 0,
                screens_register: 0,
                next_register: 0,
                add: 0,
                sections: 0,
                appends: true,
            });
        } else {
            // Fixed inline arrays. The compact ABI computes the screen
            // address first and stores after comparing the loop bound.
            let (object, screens, move_index, names_index) =
                if after.len() >= 3 && after[0] & 0xfff0ffff == 0xe280303c && after[2] & 0xfff0ffff == 0xe7800103 {
                    ((after[2] >> 16) & 15, (after[0] >> 16) & 15, 1, 0x1c)
                } else if after.len() >= 4
                    && after[0] & 0xfff0fff0 == 0xe0803100
                    && after[1] & 0xfff0fff0 == 0xe1500000
                    && after[3] == 0xe58300d4
                    && super::legacy_abi(arm.elf.data)
                {
                    ((after[0] >> 16) & 15, after[0] & 15, 2, 0x1a)
                } else {
                    continue;
                };
            let next = after[move_index] & 15;
            if after[move_index] != 0xe1a00000 | (screens << 12) | next
                || !before.contains(&(0xe2800001 | (screens << 16) | (next << 12)))
                || !before.contains(&(0xe5900060 | (object << 16)))
            {
                continue;
            }
            for names in 4..12 {
                if before.contains(&(0xe2800001 | (names << 16) | (names << 12)))
                    && before.contains(&(0xe2803000 | names_index | (names << 16)))
                {
                    found.push(Insertion {
                        call: ins.address,
                        lookup,
                        grow: 0,
                        object_register: object,
                        names_register: names,
                        screens_register: screens,
                        next_register: next,
                        add: 0,
                        sections: 0,
                        appends: false,
                    });
                }
            }
        }
    }
    Ok(found)
}

/// The menu's loop: of the loops bounded by the list's end, the one holding
/// an insertion site, and its sites. Others (6.0-6 also asks each listed
/// screen in turn) walk the whole list and keep their bound.
fn menu_loop(elf: &Elf, arm: &Arm, list: u32, count: usize) -> Result<(u32, Vec<Insertion>)> {
    let mut found = Vec::new();
    for at in bounds(elf, list, count) {
        let sites = sites(arm, at)?;
        if !sites.is_empty() {
            found.push((at, sites));
        }
    }
    match found.len() {
        1 => Ok(found.pop().unwrap()),
        n => device(format!("settings menu loop bound: expected one, found {n}")),
    }
}

/// An entry shown only with its feature on, in the menu's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Zigbee,
    Matter,
    Themes,
    Doom,
}

impl Section {
    /// Every section, in the menu's order.
    pub const ALL: [Section; 4] = [Section::Zigbee, Section::Matter, Section::Themes, Section::Doom];

    /// The 5.6-7 ABI has no reviewed theme preload.
    pub const LEGACY: [Section; 3] = [Section::Zigbee, Section::Matter, Section::Doom];

    /// Its bit in the screen object's SECTIONS (custom_flow.h).
    fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// The menu's names as nlclient reads them: the stock list without the
/// entries it leaves out ([`HIDDEN`]), Legal Info's name (UNFR0ZEN) where it
/// was. The entries' own screens are inserted at runtime.
pub fn arranged(stock: &[String]) -> Result<Vec<String>> {
    if stock.first().map(String::as_str) != Some("temperature")
        || stock.last().map(String::as_str) != Some("temperature")
    {
        return device("settings menu does not run between temperature entries");
    }
    if stock.iter().filter(|n| *n == HOST).count() != 1 {
        return device(format!("settings menu does not hold {HOST} once"));
    }
    for name in HIDDEN {
        if stock.iter().filter(|n| *n == name).count() > 1 {
            return device(format!("settings menu holds {name} more than once"));
        }
    }
    Ok(stock.iter().filter(|n| !HIDDEN.contains(&n.as_str())).cloned().collect())
}

/// Rewrites `output`'s settings menu, read from `source`: the list's
/// address, its loop bound's and the names it shows.
pub fn arrange(source: &[u8], output: &mut [u8]) -> Result<serde_json::Value> {
    let elf = Elf::parse(source)?;
    let (address, stock) = discovery::settings(&elf)?;
    let names = arranged(&stock)?;
    let at = elf.offset(address)?;
    let words: Vec<u32> = (0..stock.len()).map(|i| word(source, at + i * 4)).collect::<Result<_>>()?;
    let (bound, _) = menu_loop(&elf, &Arm::new(&elf)?, address, stock.len())?;
    let bound_at = elf.offset(bound)?;
    for (offset, length) in [(at, stock.len() * 4), (bound_at, 4)] {
        if output.get(offset..offset + length) != source.get(offset..offset + length) {
            return device("settings menu already changed");
        }
    }
    let pointer = |name: &str| words[stock.iter().position(|n| n == name).unwrap()];
    for i in 0..stock.len() {
        // Past the new end: the last entry's name again.
        let name = names.get(i).unwrap_or(&stock[stock.len() - 1]);
        output[at + i * 4..at + i * 4 + 4].copy_from_slice(&pointer(name).to_le_bytes());
    }
    let add = word(source, bound_at)?;
    let shorter = (add & !0xfff) | (names.len() as u32 * 4);
    output[bound_at..bound_at + 4].copy_from_slice(&shorter.to_le_bytes());
    Ok(serde_json::json!({"address": address, "bound": bound, "names": names}))
}

/// The loops' bounds: each `add Rd, Rn, #4*count` (AL, unrotated) whose Rn
/// holds the list's address, or the word before it, loaded from a literal
/// (and on a position-independent build, added to pc) a few instructions
/// before.
fn bounds(elf: &Elf, list: u32, count: usize) -> Vec<u32> {
    let mut found = Vec::new();
    for section in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        let code = elf.contents(section);
        let at = |i: usize| code.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        for i in 0..code.len() / 4 {
            let w = at(i).unwrap();
            // LDR Rt, [pc, #±imm12]
            if w & 0xff7f_0000 != 0xe51f_0000 {
                continue;
            }
            let pc = section.address + i as u32 * 4 + 8;
            let literal = if w & (1 << 23) != 0 { pc.wrapping_add(w & 0xfff) } else { pc.wrapping_sub(w & 0xfff) };
            let Ok(value) = elf.read(literal) else { continue };
            let (mut register, mut base) = ((w >> 12) & 0xf, value);
            for j in i + 1..(i + 32).min(code.len() / 4) {
                let x = at(j).unwrap();
                let address = section.address + j as u32 * 4;
                // ADD Rd, pc, Rm
                if x & 0xffff_0ff0 == 0xe08f_0000 && x & 0xf == register {
                    (register, base) = ((x >> 12) & 0xf, value.wrapping_add(address + 8));
                    continue;
                }
                // ADD Rd, Rn, #imm8 (no rotation)
                if x & 0xfff0_0f00 == 0xe280_0000
                    && (x >> 16) & 0xf == register
                    && x & 0xff == count as u32 * 4
                    && (base == list || base == list.wrapping_sub(4))
                {
                    found.push(address);
                    break;
                }
                // The register written by anything else: no longer the base.
                if (x >> 12) & 0xf == register && x >> 28 == 0xe {
                    break;
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn the_menu_leaves_out_the_nest_service_entries() {
        let stock = names(&[
            "temperature",
            "schedule",
            "account",
            "wifi",
            "templock",
            "topaz",
            "proinfoscreen",
            "update",
            "utility",
            "systeminfo",
            "legalinfo",
            "reset",
            "temperature",
        ]);
        assert_eq!(
            arranged(&stock).unwrap(),
            names(&["temperature", "schedule", "wifi", "templock", "systeminfo", "legalinfo", "reset", "temperature"])
        );
        let mut missing = stock.clone();
        missing.retain(|n| n != "update");
        assert_eq!(arranged(&missing).unwrap(), arranged(&stock).unwrap());
        missing.retain(|n| n != "legalinfo");
        assert!(arranged(&missing).is_err());
    }

    #[test]
    fn section_bits_match_the_screen_objects() {
        let bits: Vec<_> = Section::ALL.iter().map(|s| s.bit()).collect();
        assert_eq!(bits, [1, 2, 4, 8]);
    }
}
