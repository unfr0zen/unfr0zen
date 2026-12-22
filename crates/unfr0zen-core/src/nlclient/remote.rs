//! A remote thermostat's switches: what nlclient shows its equipment doing.
//! One function sets a switch's state (the fan, each stage of heating and
//! cooling: 19 of them), logging each change, and the control calls it for
//! every switch each time it decides. On a remote alone the builder makes every
//! branch to it go to the screen code's instead (platform/common/nlclient/src/remote.h),
//! which sets the states of the thermostat the remote follows; the setup
//! refuses a remote whose nlclient does not take it.
use super::{
    arm::Arm,
    band::branch,
    discovery::{referencing_instructions, string_address},
    elf::Elf,
};
use crate::{device, Result};
use serde::{Deserialize, Serialize};

const LOG: &[u8] = b"\0hvac control: %s state change (%d)->(%d)\0";
/// The setter's last switch, which it checks the number against.
const LAST_SWITCH: &str = "r1, #0x12";
/// The switches the control sets each time it decides, at the least.
const SITES: usize = 18;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Switches {
    pub set: u32,
    /// The branches to the setter, each `bl` and unconditional.
    pub sites: Vec<u32>,
}

fn fail<T>(what: &str) -> Result<T> {
    device(format!("remote thermostat: {what}"))
}

pub(super) fn discover(elf: &Elf, arm: &Arm) -> Result<Switches> {
    let Some(log) = string_address(elf, LOG) else { return fail("no log of a switch's change") };
    let set = match referencing_instructions(elf, log + 1)[..] {
        [one] => arm.enclosing(one),
        _ => None,
    };
    let Some(set) = set else { return fail("no one setter of a switch") };
    if !arm.code(set, None)?.iter().any(|i| i.name == "cmp" && i.text == LAST_SWITCH) {
        return fail("unknown setter of a switch");
    }
    let mut sites = Vec::new();
    for s in elf.sections.iter().filter(|s| s.kind == 1 && s.flags & 4 != 0) {
        for (i, w) in elf.contents(s).as_chunks::<4>().0.iter().enumerate() {
            let (at, w) = (s.address + 4 * i as u32, u32::from_le_bytes(*w));
            if branch(at, w) != Some(set) {
                continue;
            }
            if w >> 24 != 0xeb {
                return fail("a branch to the setter that is no plain call");
            }
            sites.push(at);
        }
    }
    if sites.len() < SITES {
        return fail("too few calls of the setter");
    }
    Ok(Switches { set, sites })
}

/// Checks that every call of the setter in a remote's executable goes to the
/// screen code's: one left would have its own control fire a paired Heat Link.
pub fn check(stock: &[u8], output: &[u8]) -> Result<()> {
    match changed_calls(stock, output)? {
        (changed, all) if changed == all => Ok(()),
        (changed, all) => fail(&format!("{changed} of {all} calls of a switch's setter patched")),
    }
}

/// How many of the setter's calls differ from the stock executable's, of all.
pub fn changed_calls(stock: &[u8], output: &[u8]) -> Result<(usize, usize)> {
    let elf = Elf::parse(stock)?;
    let sites = discover(&elf, &Arm::new(&elf)?)?.sites;
    let mut changed = 0;
    for &site in &sites {
        let at = elf.offset(site)?;
        changed += usize::from(output.get(at..at + 4) != stock.get(at..at + 4));
    }
    Ok((changed, sites.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_build_has_one_setter_the_control_calls_for_each_switch() {
        let dir = std::env::var_os("NLCLIENT_FIRMWARE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("UNFR0ZEN_ROOT")).join(".work/firmware"));
        for (name, set) in [
            ("nlclient-gen2-5.9.4-5", Some(0x1ef024)),
            ("nlclient-gen3-6.5-14", Some(0x3422f8)),
            ("nlclient-gen1-5.9.4-5", None),
            ("nlclient-gen2-5.9.1-6", None),
            ("nlclient-gen2-5.9.4-5-0nxr", None),
            ("nlclient-gen3-5.6-7", None),
            ("nlclient-gen3-5.9.1-6", None),
            ("nlclient-gen3-5.9.4-5", None),
            ("nlclient-gen3-6.0-6", None),
            ("nlclient-gen3-6.2-27", None),
            ("nlclient-gen3-6.3-5", None),
            ("nlclient-gen3-6.4-8", None),
            ("nlclient-gen3-6.5-14-2", None),
            ("nlclient-genE-6.1-9", None),
            ("nlclient-genE-6.3-5", None),
            ("nlclient-genE-6.5-14", None),
        ] {
            let Ok(data) = std::fs::read(dir.join(name)) else {
                eprintln!("No private sample {name}");
                continue;
            };
            let elf = Elf::parse(&data).unwrap();
            let found = discover(&elf, &Arm::new(&elf).unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(set.is_none_or(|set| set == found.set), "{name}: {:#x}", found.set);
        }
    }
}
