//! Private firmware checks for the Display-5 Phoenix switch's patch.
use std::path::{Path, PathBuf};
use unfr0zen_core::nlclient::{phoenix, Patch};

/// The check's log, after its leading NUL.
const PAIRED: &[u8] = b"client globals: Paired to Phoenix: %d\0";
/// A longer log every Thermostat E build has once.
const OTHER: &[u8] = b"\0nlCZFetchFrontdoor: checking REGISTER software update parameters\0";
/// (sample, file offset, stock branch, replacement): `beq` made `b` on
/// 6.1-9, `bne` made `mov r0, r0` on 6.3-5 and 6.5-14, and so is the `bl` to
/// the setter on the 6.1-9 build with the model test inlined.
const KNOWN: [(&str, usize, u32, u32); 4] = [
    ("nlclient-genE-6.1-9", 0x60ec8, 0x0a00_09dc, 0xea00_09dc),
    ("nlclient-genE-6.1-9-2", 0x5eb38, 0xeb00_3bd0, 0xe1a0_0000),
    ("nlclient-genE-6.3-5", 0xc9520, 0x1a00_0d61, 0xe1a0_0000),
    ("nlclient-genE-6.5-14", 0xcc920, 0x1a00_0e0e, 0xe1a0_0000),
];

#[test]
fn every_thermostat_e_executable_has_its_display5_switch_made_to_stay() {
    let root = Path::new(env!("UNFR0ZEN_ROOT"));
    let firmware =
        std::env::var_os("NLCLIENT_FIRMWARE_DIR").map(PathBuf::from).unwrap_or_else(|| root.join(".work/firmware"));
    let Ok(entries) = std::fs::read_dir(&firmware) else {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "strict checks need the private samples");
        eprintln!("No private samples; skipping the Phoenix switch");
        return;
    };
    let mut checked = 0;
    for path in entries.map(|entry| entry.unwrap().path()).filter(|path| {
        // Only the Thermostat E is ever a Display-5.x.
        path.is_file()
            && path.file_name().and_then(|name| name.to_str()).is_some_and(|n| n.starts_with("nlclient-genE-"))
    }) {
        let name = path.display();
        let stock = std::fs::read(&path).unwrap();
        let site = phoenix::site(&stock).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(site.is_some(), "{name}: no Phoenix switch");
        // The sites read off each build's disassembly: the branch, its stock
        // word and the word that never switches.
        let file = path.file_name().unwrap().to_str().unwrap();
        if let Some(&(_, offset, branch, replacement)) = KNOWN.iter().find(|(known, ..)| *known == file) {
            assert_eq!(site, Some((offset, replacement)), "{name}");
            assert_eq!(stock[offset..offset + 4], branch.to_le_bytes(), "{name}");
        }
        // A second copy of its log makes the build ambiguous: refused, not skipped.
        let mut twice = stock.clone();
        let other = memchr::memmem::find(&twice, OTHER).unwrap_or_else(|| panic!("{name}: no frontdoor log")) + 1;
        twice[other..other + PAIRED.len()].copy_from_slice(PAIRED);
        assert!(phoenix::site(&twice).is_err(), "{name}");
        let mut output = stock.clone();
        phoenix::patch(&stock, &mut output).unwrap();
        // One word, the check's branch or its switch's call.
        let changed = (0..stock.len() / 4).filter(|i| stock[4 * i..4 * i + 4] != output[4 * i..4 * i + 4]).count();
        assert_eq!(changed, 1, "{name}");
        // Applied twice nothing is written; the journal takes it back.
        let before = output.clone();
        assert!(phoenix::patch(&stock, &mut output).is_err(), "{name}");
        assert_eq!(output, before);
        let journal = Patch::parse(&Patch::journal(&stock, &output).unwrap()).unwrap();
        assert_eq!(journal.apply(&output, true).unwrap(), stock, "{name}");
        eprintln!("{name}: {site:x?}");
        checked += 1;
    }
    assert!(checked > 0 || std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "no samples checked");
}
