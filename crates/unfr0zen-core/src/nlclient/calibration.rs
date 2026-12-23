//! The backplate's temperature calibration: an offset nestlocal gives, which
//! nlclient has no setting for. One function takes the backplate's temperature
//! message, found by its log: it makes the reading 16.16 fixed point, from a
//! signed count of hundredths of a °C, and sets it in the sensor object every
//! reader of the backplate's temperature gets it from; the humidity, unsigned,
//! goes the same way through a setter of its own. The builder makes that one
//! call of the temperature's setter go to the screen code's instead
//! (platform/common/nlclient/src/calibration.h), which adds the offset. The
//! simulated backplate's calls stay: it sets readings made from the last one.
//!
//! The temperatures the backplate wakes the unit at go the other way: one
//! function, found by its log and called from one place, encodes each step of
//! them for it. That call goes to the screen code's too, which takes the
//! offset off them.
use super::{
    arm::{Arm, Op},
    band::branch,
    discovery::{referencing_instructions, string_address},
    elf::Elf,
};
use crate::{device, Result};
use serde::{Deserialize, Serialize};

const READING_LOG: &[u8] = b"\0backplate controller: temp message %g %g\0";
const THRESHOLDS_LOG: &[u8] = b"\0backplate controller: tuple out - low: %d high: %d duration: %u\0";
/// A setter's instructions up to its store: a frame pointer build's prologue first.
const SETTER: u32 = 4;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Calibration {
    /// The setter of the backplate's temperature, and the message's call of it.
    pub set: u32,
    pub set_site: u32,
    /// The encoder of a step of the wake thresholds, and its one call.
    pub thresholds: u32,
    pub thresholds_site: u32,
}

fn fail<T>(what: &str) -> Result<T> {
    device(format!("temperature calibration: {what}"))
}

/// The one function logging `log`.
fn logging(elf: &Elf, arm: &Arm, log: &[u8], what: &str) -> Result<u32> {
    let Some(at) = string_address(elf, log) else { return fail(&format!("no log of {what}")) };
    let one = match referencing_instructions(elf, at + 1)[..] {
        [one] => arm.enclosing(one),
        _ => None,
    };
    one.map_or_else(|| fail(&format!("no one function logging {what}")), Ok)
}

/// The field `target` stores r1 in, if it is a setter: `str r1, [r0, #imm]`.
fn setter(elf: &Elf, target: u32) -> Option<u32> {
    (0..SETTER)
        .filter_map(|i| elf.read(target + 4 * i).ok())
        .find(|w| w & 0xffff_f000 == 0xe580_1000)
        .map(|w| w & 0xfff)
}

/// The message's calls of the two setters, each told by the conversion before it.
fn reading(elf: &Elf, arm: &Arm) -> Result<(u32, u32)> {
    let function = logging(elf, arm, READING_LOG, "the backplate's temperature")?;
    let (mut temperature, mut humidity) = (Vec::new(), Vec::new());
    let mut signed = None;
    for i in arm.full_code(function)? {
        match i.name.as_str() {
            "vcvt.f32.s32" => signed = Some(true),
            "vcvt.f32.u32" => signed = Some(false),
            _ => {}
        }
        if i.word >> 24 != 0xeb {
            continue;
        }
        let Some(target) = branch(i.address, i.word) else { continue };
        let Some(field) = setter(elf, target) else { continue };
        match signed.take() {
            Some(true) => temperature.push((target, i.address, field)),
            Some(false) => humidity.push(field),
            None => return fail("a reading set as it came"),
        }
    }
    match (&temperature[..], &humidity[..]) {
        ([(set, site, field)], [other]) if field != other => Ok((*set, *site)),
        _ => fail("unknown handling of the backplate's temperature"),
    }
}

/// The encoder of a wake threshold and its one call, a plain `bl`. It takes
/// the step's duration, low and high in r1 to r3 and saves them at its start.
fn thresholds(elf: &Elf, arm: &Arm) -> Result<(u32, u32)> {
    let function = logging(elf, arm, THRESHOLDS_LOG, "the wake thresholds")?;
    let code = arm.full_code(function)?;
    let saves = code
        .iter()
        .any(|i| i.name.starts_with("stm") && i.ops.iter().skip(1).filter_map(Op::reg).eq(["r1", "r2", "r3"]));
    if !saves {
        return fail("unknown encoder of the wake thresholds");
    }
    let mut sites = Vec::new();
    for s in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        for (i, w) in elf.contents(s).as_chunks::<4>().0.iter().enumerate() {
            let (at, w) = (s.address + 4 * i as u32, u32::from_le_bytes(*w));
            if branch(at, w) == Some(function) {
                sites.push((at, w));
            }
        }
    }
    match sites[..] {
        [(site, w)] if w >> 24 == 0xeb => Ok((function, site)),
        _ => fail("no one call of the wake thresholds' encoder"),
    }
}

pub(super) fn discover(elf: &Elf, arm: &Arm) -> Result<Calibration> {
    let (set, set_site) = reading(elf, arm)?;
    let (thresholds, thresholds_site) = thresholds(elf, arm)?;
    Ok(Calibration { set, set_site, thresholds, thresholds_site })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each build's setter of the backplate's temperature and the message's
    /// call of it, then the wake thresholds' encoder and its call.
    #[test]
    fn every_build_has_one_call_for_the_reading_and_one_for_the_thresholds() {
        let dir = std::env::var_os("NLCLIENT_FIRMWARE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("UNFR0ZEN_ROOT")).join(".work/firmware"));
        for (name, [set, set_site, thresholds, thresholds_site]) in [
            ("nlclient-gen1-5.9.4-5", [0x1e8764, 0x1cac6c, 0x1c4ad4, 0x1c74f4]),
            ("nlclient-gen2-5.9.1-6", [0x1e4624, 0x1c6c9c, 0x1c0d48, 0x1c376c]),
            ("nlclient-gen2-5.9.4-5", [0x1e8f4c, 0x1cb454, 0x1c5294, 0x1c7cb4]),
            ("nlclient-gen2-5.9.4-5-0nxr", [0x1e8f4c, 0x1cb454, 0x1c5294, 0x1c7cb4]),
            ("nlclient-gen3-5.6-7", [0x1a8f5c, 0x18e050, 0x188784, 0x18b0b0]),
            ("nlclient-gen3-5.9.1-6", [0x1df360, 0x1c4004, 0x1bc258, 0x1bf12c]),
            ("nlclient-gen3-5.9.4-5", [0x1e3948, 0x1c851c, 0x1c0434, 0x1c330c]),
            ("nlclient-gen3-6.0-6", [0x276238, 0x25b88c, 0x2552f4, 0x2581cc]),
            ("nlclient-gen3-6.2-27", [0x338788, 0x31837c, 0x310b04, 0x3144b0]),
            ("nlclient-gen3-6.3-5", [0x33ea58, 0x31e9f4, 0x317100, 0x31aab8]),
            ("nlclient-gen3-6.4-8", [0x328cf8, 0x30889c, 0x300fa8, 0x304960]),
            ("nlclient-gen3-6.5-14", [0x33aa00, 0x317d18, 0x310ae4, 0x315120]),
            ("nlclient-gen3-6.5-14-2", [0x34db38, 0x32aa88, 0x323854, 0x327e90]),
            ("nlclient-genE-6.1-9", [0x2ab340, 0x29094c, 0x28a340, 0x28d21c]),
            ("nlclient-genE-6.3-5", [0x337f98, 0x31821c, 0x3108a0, 0x314274]),
            ("nlclient-genE-6.5-14", [0x3336a8, 0x3122f4, 0x309914, 0x30df6c]),
        ] {
            let Ok(data) = std::fs::read(dir.join(name)) else {
                eprintln!("No private sample {name}");
                continue;
            };
            let elf = Elf::parse(&data).unwrap();
            let found = discover(&elf, &Arm::new(&elf).unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(found, Calibration { set, set_site, thresholds, thresholds_site }, "{name}");
        }
    }
}
