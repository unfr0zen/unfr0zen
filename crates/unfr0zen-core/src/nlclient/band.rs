//! The maintenance band: how far the room may drift past the setpoint before
//! heating or cooling runs again. From firmware 6.2 on, nlclient learns it
//! for each side (nlElasticBand): a selector picks 0.17, 0.28, 0.39 or
//! 0.50 °C from the side's means of how far and how long its cycles move the
//! room, and a window, as nlclient loads them and as each cycle ends; the
//! band object keeps the result, which the controller reads as it runs.
//! Older firmware keeps fixed bands and has no selector.
//!
//! The selector is the one function loading its first threshold,
//! 0.0113333 °C a minute. The function loading the band object makes its
//! two selections in turn, the heating side's then the cooling side's,
//! each from that side's means, with the side's window in s2: the band comes
//! back in s0, which it stores in the object, or (6.2-27) the selector
//! stores it through r1, which points into the object. The setup makes
//! every branch to the selector, those and the one at a cycle's end, branch
//! to the screen code's instead (platform/common/nlclient/src/band.h).
//!
//! nlclient saves the bands in force with their means, and loads them only
//! while each band is under 0.51 °C, the function the load calls first
//! checking it against a literal of its own: else it drops the means and
//! makes no selection, until a cycle ends. The setup raises that literal to
//! LOAD_LIMIT, so that the widest band the screen code sets loads too.
//!
//! Older firmware builds its fixed bands into each rethink of its control,
//! in 16.16 fixed point: cooling's 0.56 °C and heating's 0.39 °C, each side's
//! far end a `movw` and its near end, less an adjustment, an `rsb` of the
//! value's high byte then an `add` of its low byte, all stored to the
//! rethink's frame. The screen code rewrites those immediates in place.
use super::{arm::Arm, elf::Elf};
use crate::{device, Result};
use serde::{Deserialize, Serialize};

/// The selector's first threshold, a float literal.
const THRESHOLD: u32 = 0x3c39_af72;
/// The widest band nlclient loads from its settings, 0.51 °C, and the one
/// the setup makes it load, 0.84 °C: past the widest the screen code sets.
const STOCK_LOAD_LIMIT: u32 = 0x3f02_8f5c;
pub const LOAD_LIMIT: u32 = 0x3f57_0a3d;

/// One side of the band object: the band's offset, its means' (the room's
/// change and the cycle's length), and the window its selections take (the
/// float's bits).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Side {
    pub band: u32,
    pub change: u32,
    pub duration: u32,
    pub window: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Band {
    pub select: u32,
    /// The selector stores the band through r1 rather than returning it in s0.
    pub stores: bool,
    /// The branches to the selector, each `b` or `bl` and unconditional.
    pub sites: Vec<u32>,
    pub heat: Side,
    pub cool: Side,
    /// The literal holding the widest band the load takes, its check's own.
    pub limit: u32,
}

/// The fixed bands of older firmware: the instructions making them, by address.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fixed {
    pub cool_high: u32,
    pub cool_low: u32,
    pub cool_low_add: u32,
    pub heat_low: u32,
    pub heat_low_add: u32,
    pub heat_high: u32,
}

/// The fixed bands, 16.16 fixed point: 0.56 °C cooling, 0.39 °C heating.
pub const FIXED_COOL: u32 = 0x8f5c;
pub const FIXED_HEAT: u32 = 0x63d7;

fn fail<T>(what: &str) -> Result<T> {
    device(format!("maintenance band: {what}"))
}

/// The single-precision literal `vldr sN, [pc, #±imm]` at `at` loads, if it is one.
fn literal(at: u32, w: u32) -> Option<u32> {
    if w >> 28 == 0xf || w & 0x0f3f_0f00 != 0x0d1f_0a00 {
        return None;
    }
    let pc = (at + 8) & !3;
    let offset = (w & 0xff) * 4;
    Some(if w & (1 << 23) != 0 { pc.wrapping_add(offset) } else { pc.wrapping_sub(offset) })
}

/// The target of `b` or `bl` at `at`, under any condition but 0xf.
pub(super) fn branch(at: u32, w: u32) -> Option<u32> {
    if w >> 28 == 0xf || (w >> 25) & 7 != 5 {
        return None;
    }
    let offset = ((w & 0xff_ffff) << 8) as i32 >> 6;
    Some(at.wrapping_add(8).wrapping_add(offset as u32))
}

/// The bits of the float `vmov.f32 s2, #imm` at `w` moves, if it is that.
fn window(w: u32) -> Option<u32> {
    // cond 1110 1D11 imm4H Vd 1010 0000 imm4L, s2: Vd 1, D 0.
    if w >> 28 == 0xf || w & 0x0fb0_0ff0 != 0x0eb0_0a00 || (w >> 12) & 0xf != 1 || w & (1 << 22) != 0 {
        return None;
    }
    let imm = ((w >> 16) & 0xf) << 4 | (w & 0xf);
    let b6 = (imm >> 6) & 1;
    let exponent = (b6 ^ 1) << 7 | if b6 != 0 { 0x7c } else { 0 } | (imm >> 4) & 3;
    Some((imm >> 7) << 31 | exponent << 23 | (imm & 0xf) << 19)
}

/// `vldr sD, [rN, #+imm]` or `vstr`: (load, D, N, imm).
fn float_access(w: u32) -> Option<(bool, u32, u32, u32)> {
    if w >> 28 == 0xf || w & 0x0f20_0f00 != 0x0d00_0a00 || w & (1 << 23) == 0 {
        return None;
    }
    let single = ((w >> 12) & 0xf) << 1 | (w >> 22) & 1;
    Some((w & (1 << 20) != 0, single, (w >> 16) & 0xf, (w & 0xff) * 4))
}

/// `add r1, rN, #imm`: (N, imm).
fn pointer(w: u32) -> Option<(u32, u32)> {
    if w >> 28 == 0xf || w & 0x0fe0_f000 != 0x0280_1000 {
        return None;
    }
    let imm = (w & 0xff).rotate_right(((w >> 8) & 0xf) * 2);
    Some(((w >> 16) & 0xf, imm))
}

/// A selection in the load function as it is made: its window and means, and
/// where its band goes.
#[derive(Default)]
struct Selection {
    window: Option<u32>,
    change: Option<u32>,
    duration: Option<u32>,
    into: Option<u32>,
    stored: Option<u32>,
}

/// The selector and its branches, and the band object's layout, in a build
/// that learns the band; none in one that does not.
pub(super) fn discover(elf: &Elf, arm: &Arm) -> Result<Option<Band>> {
    let code: Vec<_> = elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0).collect();
    let words = || {
        code.iter().flat_map(|s| {
            elf.contents(s)
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .map(move |(i, w)| (s.address + 4 * i as u32, u32::from_le_bytes(*w)))
        })
    };
    let mut selectors: Vec<u32> = words()
        .filter(|&(at, w)| literal(at, w).and_then(|l| elf.read(l).ok()) == Some(THRESHOLD))
        .filter_map(|(at, _)| arm.enclosing(at))
        .collect();
    selectors.sort();
    selectors.dedup();
    let select = match selectors[..] {
        [] => return Ok(None),
        [one] => one,
        _ => return fail("more than one selector"),
    };
    let sites: Vec<u32> = words().filter(|&(at, w)| branch(at, w) == Some(select)).map(|(at, _)| at).collect();
    if sites.iter().any(|&at| elf.read(at).is_ok_and(|w| w >> 28 != 0xe)) {
        return fail("a conditional branch to the selector");
    }
    let pointers = elf
        .sections
        .iter()
        .filter(|s| s.kind == 1 && s.flags & 2 != 0 && s.flags & 4 == 0)
        .any(|s| elf.contents(s).as_chunks::<4>().0.iter().any(|w| u32::from_le_bytes(*w) == select));
    if pointers {
        return fail("the selector's address is stored");
    }
    // The load function: the one making two of the selections.
    let mut loads: Vec<u32> = sites.iter().filter_map(|&at| arm.enclosing(at)).collect();
    loads.sort();
    let load = match loads.windows(2).filter(|p| p[0] == p[1]).map(|p| p[0]).collect::<Vec<_>>()[..] {
        [one] if sites.len() == 3 => one,
        _ => return fail("unknown branches to the selector"),
    };
    let mut made: Vec<Selection> = Vec::new();
    let mut next = Selection::default();
    let mut base = None;
    for ins in arm.code(load, None)? {
        let w = ins.word;
        if sites.contains(&ins.address) {
            made.push(std::mem::take(&mut next));
            continue;
        }
        if let Some(bits) = window(w) {
            next.window = Some(bits);
        } else if let Some((n, imm)) = pointer(w) {
            if base.is_some_and(|b| b != n) {
                return fail("selections into different objects");
            }
            (base, next.into) = (Some(n), Some(imm));
        } else if let Some((load, single, n, imm)) = float_access(w) {
            if base.is_some_and(|b| b != n) {
                continue;
            }
            match (load, single) {
                (true, 0) => (base, next.change) = (Some(n), Some(imm)),
                (true, 1) => (base, next.duration) = (Some(n), Some(imm)),
                (false, 0) => {
                    if let Some(last) = made.last_mut().filter(|s| s.stored.is_none() && s.into.is_none()) {
                        last.stored = Some(imm);
                    }
                }
                _ => {}
            }
        }
    }
    let side = |s: &Selection, stores: bool| -> Option<Side> {
        let band = if stores { s.into.filter(|_| s.stored.is_none()) } else { s.stored.filter(|_| s.into.is_none()) }?;
        Some(Side { band, change: s.change?, duration: s.duration?, window: s.window? })
    };
    let [heating, cooling] = &made[..] else { return fail("unknown band loading") };
    let stores = heating.into.is_some();
    let (Some(heat), Some(cool)) = (side(heating, stores), side(cooling, stores)) else {
        return fail("unknown band loading");
    };
    let fields = [heat.band, heat.change, heat.duration, cool.band, cool.change, cool.duration];
    let distinct = fields.iter().enumerate().all(|(i, a)| fields[i + 1..].iter().all(|b| a != b));
    if heat.window == cool.window || !distinct || fields.iter().any(|f| f % 4 != 0 || *f >= 0x100) {
        return fail("unknown band object");
    }
    // The load's check, its first call: the one literal it loads 0.51 °C
    // from, which nothing else loads.
    let code = arm.code(load, None)?;
    let Some(check) = code.iter().find(|i| i.name == "bl").and_then(|i| branch(i.address, i.word)) else {
        return fail("no check in the band loading");
    };
    let mut limits: Vec<u32> = arm
        .code(check, None)?
        .iter()
        .filter_map(|i| literal(i.address, i.word))
        .filter(|&l| elf.read(l).ok() == Some(STOCK_LOAD_LIMIT))
        .collect();
    limits.dedup();
    let [limit] = limits[..] else { return fail("unknown check of the loaded bands") };
    if words().any(|(at, w)| literal(at, w) == Some(limit) && arm.enclosing(at) != Some(check)) {
        return fail("the loaded bands' limit is shared");
    }
    Ok(Some(Band { select, stores, sites, heat, cool, limit }))
}

/// `rsb rd, rd, #imm` or `add rd, rd, #imm` (`op` 3 or 4), unconditional,
/// with the encoded immediate `imm12`: its register.
fn same_register(w: u32, op: u32, imm12: u32) -> Option<u32> {
    let rd = (w >> 12) & 0xf;
    (w & 0xfff0_0fff == 0xe200_0000 | op << 21 | imm12 && (w >> 16) & 0xf == rd).then_some(rd)
}

/// `movw rd, #value`, unconditional.
fn moves(w: u32, value: u32) -> bool {
    w & 0xfff0_0000 == 0xe300_0000 && ((w >> 4) & 0xf000 | w & 0xfff) == value
}

/// `str rt, [fp|sp, #±imm]`: rt.
fn frame_store(w: u32) -> Option<u32> {
    let rn = (w >> 16) & 0xf;
    (w >> 28 == 0xe && w & 0x0f50_0000 == 0x0500_0000 && (rn == 11 || rn == 13)).then_some((w >> 12) & 0xf)
}

/// The rethink's fixed bands, in a build that has them; none in one that
/// learns the band. Another function makes the same bands for its caller,
/// through r0: only the one storing them to its frame is the rethink's.
pub(super) fn discover_fixed(elf: &Elf, arm: &Arm) -> Result<Option<Fixed>> {
    let mut found = Vec::new();
    for s in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        let words: Vec<u32> = elf.contents(s).as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
        let at = |i: usize| s.address + 4 * i as u32;
        for (i, &w) in words.iter().enumerate() {
            let Some(a) = same_register(w, 3, 0xc8f) else { continue };
            let window = i.saturating_sub(16)..(i + 16).min(words.len());
            let function = arm.enclosing(at(i));
            let find = |test: &dyn Fn(usize, u32) -> bool| {
                window.clone().find(|&j| test(j, words[j]) && arm.enclosing(at(j)) == function)
            };
            let Some(cool_low_add) = find(&|j, x| j > i && same_register(x, 4, 0x05c) == Some(a)) else { continue };
            let Some(heat_low) = find(&|_, x| same_register(x, 3, 0xc63).is_some()) else { continue };
            let b = (words[heat_low] >> 12) & 0xf;
            let Some(heat_low_add) = find(&|j, x| j > heat_low && same_register(x, 4, 0x0d7) == Some(b)) else {
                continue;
            };
            let (Some(cool_high), Some(heat_high)) =
                (find(&|_, x| moves(x, FIXED_COOL)), find(&|_, x| moves(x, FIXED_HEAT)))
            else {
                continue;
            };
            if find(&|j, x| j > cool_low_add && frame_store(x) == Some(a)).is_none() {
                continue;
            }
            found.push(Fixed {
                cool_high: at(cool_high),
                cool_low: at(i),
                cool_low_add: at(cool_low_add),
                heat_low: at(heat_low),
                heat_low_add: at(heat_low_add),
                heat_high: at(heat_high),
            });
        }
    }
    match found[..] {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        _ => fail("more than one rethink making the fixed bands"),
    }
}

/// Whether the screen code takes nestlocal's bands in the stock nlclient
/// `stock`: it learns the band, or has the fixed bands.
pub fn takes(stock: &[u8]) -> bool {
    let Ok(elf) = Elf::parse(stock) else { return false };
    let Ok(arm) = Arm::new(&elf) else { return false };
    discover(&elf, &arm).is_ok_and(|band| band.is_some()) || discover_fixed(&elf, &arm).is_ok_and(|f| f.is_some())
}

/// The screen code's layouts for `band` and `fixed`: all 0 without either.
pub(super) fn layout(band: Option<&Band>, fixed: Option<&Fixed>) -> [(&'static str, u32); 12] {
    let side = |f: fn(&Band) -> Side| band.map(f);
    let (heat, cool) = (side(|b| b.heat), side(|b| b.cool));
    [
        ("BAND_SELECT", band.map_or(0, |b| if b.stores { 2 } else { 1 })),
        ("BAND_HEAT_OFFSET", heat.map_or(0, |s| s.band)),
        ("BAND_HEAT_CHANGE_OFFSET", heat.map_or(0, |s| s.change)),
        ("BAND_HEAT_DURATION_OFFSET", heat.map_or(0, |s| s.duration)),
        ("BAND_HEAT_WINDOW", heat.map_or(0, |s| s.window)),
        ("BAND_COOL_OFFSET", cool.map_or(0, |s| s.band)),
        ("BAND_COOL_CHANGE_OFFSET", cool.map_or(0, |s| s.change)),
        ("BAND_COOL_DURATION_OFFSET", cool.map_or(0, |s| s.duration)),
        ("BAND_COOL_WINDOW", cool.map_or(0, |s| s.window)),
        ("BAND_FIXED", u32::from(fixed.is_some())),
        ("BAND_FIXED_HEAT", FIXED_HEAT),
        ("BAND_FIXED_COOL", FIXED_COOL),
    ]
}

/// The screen code's natives for the fixed bands' instructions, `unused`
/// without them.
pub(super) fn natives(fixed: Option<&Fixed>, unused: u32) -> [(&'static str, u32); 6] {
    let at = |f: fn(&Fixed) -> u32| fixed.map_or(unused, f);
    [
        ("native_band_cool_high", at(|f| f.cool_high)),
        ("native_band_cool_low", at(|f| f.cool_low)),
        ("native_band_cool_low_add", at(|f| f.cool_low_add)),
        ("native_band_heat_low", at(|f| f.heat_low)),
        ("native_band_heat_low_add", at(|f| f.heat_low_add)),
        ("native_band_heat_high", at(|f| f.heat_high)),
    ]
}

/// `site`'s branch made to reach `target`, its condition and link kept.
pub(super) fn redirect(site: u32, old: u32, target: u32) -> Result<u32> {
    let delta = i64::from(target) - i64::from(site) - 8;
    if delta % 4 != 0 || !(-(1 << 25)..(1 << 25)).contains(&delta) {
        return fail("branch to the screen code out of range");
    }
    Ok(old & 0xff00_0000 | (delta >> 2) as u32 & 0xff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private nlclient sample, when this checkout has one.
    fn sample(name: &str) -> Option<Vec<u8>> {
        let dir = std::env::var_os("NLCLIENT_FIRMWARE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("UNFR0ZEN_ROOT")).join(".work/firmware"));
        std::fs::read(dir.join(name)).ok()
    }

    #[test]
    fn decodes_the_selections_instructions() {
        // vmov.f32 s2, #3.0 and #5.0.
        assert_eq!(window(0xeeb0_1a08), Some(3.0f32.to_bits()));
        assert_eq!(window(0xeeb1_1a04), Some(5.0f32.to_bits()));
        // vmov.f32 s1, #3.0 moves no window.
        assert_eq!(window(0xeef0_0a08), None);
        // vldr s1, [r5, #4]; vstr s0, [r5, #0x14].
        assert_eq!(float_access(0xedd5_0a01), Some((true, 1, 5, 4)));
        assert_eq!(float_access(0xed85_0a05), Some((false, 0, 5, 0x14)));
        // add r1, r5, #8.
        assert_eq!(pointer(0xe285_1008), Some((5, 8)));
        // bl and b, back to 0x4d6e98 from 0x4d6fcc and 0x4fa61c's offsets.
        assert_eq!(branch(0x4d6fcc, 0xebff_ffb1), Some(0x4d6e98));
        assert_eq!(redirect(0x1000, 0xeb00_0000, 0x2000).unwrap(), 0xeb00_03fe);
        assert_eq!(redirect(0x1000, 0xea00_0000, 0x0ff8).unwrap(), 0xeaff_fffc);
    }

    /// Each build's fixed bands: the rethink's instructions, the far ends'
    /// movw then each near end's rsb and add; none where the band is learned.
    #[test]
    fn discovers_the_fixed_bands_of_each_build_that_has_them() {
        for (name, found) in [
            ("nlclient-gen1-5.9.4-5", Some([0x23a364, 0x23a34c, 0x23a354, 0x23a350, 0x23a358, 0x23a370])),
            ("nlclient-gen2-5.9.1-6", Some([0x23262c, 0x232614, 0x23261c, 0x232618, 0x232620, 0x232638])),
            ("nlclient-gen2-5.9.4-5", Some([0x23ab4c, 0x23ab34, 0x23ab3c, 0x23ab38, 0x23ab40, 0x23ab58])),
            ("nlclient-gen2-5.9.4-5-0nxr", Some([0x23ab4c, 0x23ab34, 0x23ab3c, 0x23ab38, 0x23ab40, 0x23ab58])),
            ("nlclient-gen3-5.6-7", Some([0x224ac0, 0x224acc, 0x224ad4, 0x224ad0, 0x224ad8, 0x224ae4])),
            ("nlclient-gen3-5.9.1-6", Some([0x22a250, 0x22a268, 0x22a270, 0x22a26c, 0x22a274, 0x22a258])),
            ("nlclient-gen3-5.9.4-5", Some([0x230d4c, 0x230d64, 0x230d6c, 0x230d68, 0x230d70, 0x230d54])),
            ("nlclient-gen3-6.0-6", Some([0x2c4cdc, 0x2c4cf4, 0x2c4cfc, 0x2c4cf8, 0x2c4d00, 0x2c4ce4])),
            ("nlclient-genE-6.1-9", Some([0x2faaac, 0x2faab8, 0x2faac8, 0x2faac0, 0x2faad0, 0x2faaa4])),
            ("nlclient-gen3-6.2-27", None),
            ("nlclient-gen3-6.5-14", None),
            ("nlclient-genE-6.5-14", None),
        ] {
            let Some(data) = sample(name) else {
                eprintln!("No private sample {name}");
                continue;
            };
            let elf = Elf::parse(&data).unwrap();
            let fixed = discover_fixed(&elf, &Arm::new(&elf).unwrap()).unwrap();
            let expected = found.map(|[cool_high, cool_low, cool_low_add, heat_low, heat_low_add, heat_high]| Fixed {
                cool_high,
                cool_low,
                cool_low_add,
                heat_low,
                heat_low_add,
                heat_high,
            });
            assert_eq!(fixed, expected, "{name}");
            assert!(takes(&data), "{name}");
        }
    }

    /// Each build's selector, its branches and the band object, as the
    /// builds that learn the band have them; none in the others.
    #[test]
    fn discovers_the_selector_of_each_build_that_learns_the_band() {
        let (three, five) = (3.0f32.to_bits(), 5.0f32.to_bits());
        let heat = Side { band: 8, change: 0, duration: 4, window: three };
        let cool = Side { band: 0x14, change: 0xc, duration: 0x10, window: five };
        for (name, found) in [
            ("nlclient-gen3-6.2-27", Some((0x4fa4b4, true, [0x4fa600, 0x4fa61c, 0x4fa6ac], 0x4fa404))),
            ("nlclient-gen3-6.3-5", Some((0x51f6c4, false, [0x51f7f8, 0x51f810, 0x51f8b0], 0x51f614))),
            ("nlclient-gen3-6.4-8", Some((0x509774, false, [0x5098a8, 0x5098c0, 0x509960], 0x5096c4))),
            ("nlclient-gen3-6.5-14", Some((0x4d6e98, false, [0x4d6fcc, 0x4d6fe4, 0x4d7088], 0x4d6d9c))),
            ("nlclient-gen3-6.5-14-2", Some((0x4f1f68, false, [0x4f209c, 0x4f20b4, 0x4f2158], 0x4f1e6c))),
            ("nlclient-genE-6.3-5", Some((0x4f9b4c, false, [0x4f9c80, 0x4f9c98, 0x4f9d38], 0x4f9a9c))),
            ("nlclient-genE-6.5-14", Some((0x4b52a0, false, [0x4b53d4, 0x4b53ec, 0x4b5494], 0x4b51a4))),
            ("nlclient-genE-6.1-9", None),
            ("nlclient-gen3-6.0-6", None),
            ("nlclient-gen3-5.9.4-5", None),
            ("nlclient-gen3-5.6-7", None),
            ("nlclient-gen2-5.9.4-5", None),
            ("nlclient-gen1-5.9.4-5", None),
        ] {
            let Some(data) = sample(name) else {
                eprintln!("No private sample {name}");
                continue;
            };
            let elf = Elf::parse(&data).unwrap();
            let band = discover(&elf, &Arm::new(&elf).unwrap()).unwrap();
            let expected = found.map(|(select, stores, sites, limit)| Band {
                select,
                stores,
                sites: sites.to_vec(),
                heat,
                cool,
                limit,
            });
            assert!(takes(&data), "{name}");
            assert_eq!(band, expected, "{name}");
        }
    }
}
