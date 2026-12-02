//! Private firmware checks for the opt-in gen 1 and gen 2 RCS input patch.
use super::*;
use crate::nlclient::{self, Patch};
use std::path::{Path, PathBuf};

/// The 5.9.4-5 builds the patch was reviewed on: Nest's 2019 build, and its
/// 2024 rebuild (0NXR), whose read-only data sits 12 to 16 bytes further on.
const BUILDS: [&str; 2] = ["nlclient-gen2-5.9.4-5", "nlclient-gen2-5.9.4-5-0nxr"];

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn offset(bytes: &[u8], address: u32) -> usize {
    let phoff = word(bytes, 28) as usize;
    let count = u16::from_le_bytes(bytes[44..46].try_into().unwrap());
    for i in 0..count as usize {
        let h = phoff + i * 32;
        let base = word(bytes, h + 8);
        if word(bytes, h) == 1 && address >= base && address - base < word(bytes, h + 16) {
            return (word(bytes, h + 4) + address - base) as usize;
        }
    }
    panic!("unmapped address {address:#x}");
}

fn target(instruction: u32, address: u32) -> u32 {
    let relative = ((instruction << 8) as i32) >> 6;
    address.wrapping_add(8).wrapping_add(relative as u32)
}

fn firmware() -> PathBuf {
    let root = Path::new(env!("UNFR0ZEN_ROOT"));
    std::env::var_os("NLCLIENT_FIRMWARE_DIR").map(PathBuf::from).unwrap_or_else(|| root.join(".work/firmware"))
}

/// Every stock executable in the reference corpus, by name.
fn samples() -> Vec<(String, Vec<u8>)> {
    let dir = firmware();
    let Ok(paths) = std::fs::read_dir(&dir) else {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "{} is missing", dir.display());
        eprintln!("No private nlclient samples; skipping");
        return Vec::new();
    };
    let mut found: Vec<_> = paths
        .map(|p| p.unwrap().path())
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_owned();
            (name.starts_with("nlclient-") && p.is_file()).then(|| (name, std::fs::read(&p).unwrap()))
        })
        .collect();
    found.sort();
    if std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_some() {
        assert!(BUILDS.iter().all(|b| found.iter().any(|(n, _)| n == b)), "the reviewed builds are missing");
    }
    found
}

/// The gen 1's and gen 2's executables, which the patch applies to.
fn local_input(name: &str) -> bool {
    name.starts_with("nlclient-gen1-") || name.starts_with("nlclient-gen2-")
}

fn sample(name: &str) -> Option<Vec<u8>> {
    let stock = std::fs::read(firmware().join(name)).ok();
    if stock.is_none() {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "strict checks need the {name} sample");
        eprintln!("No private {name} sample; skipping");
    }
    stock
}

/// Discovery finds what the reviewed patch fixed by hand on the 2019 build;
/// on the 2024 rebuild only the two read-only data addresses move.
#[test]
fn discovers_the_reviewed_sites() {
    let reference = tests::reference();
    for (name, hook_word, done_reply) in [(BUILDS[0], 0xe3051140, 0x3dfa1c), (BUILDS[1], 0xe305114c, 0x3dfa2c)] {
        let Some(stock) = sample(name) else { continue };
        let mut found = discover(&stock).unwrap_or_else(|e| panic!("{name}: {e}"));
        let imports = imported(&Elf::parse(&stock).unwrap()).unwrap();
        for (symbol, import) in [
            ("strcmp", "strcmp"),
            ("rcs_string_find", "_ZNK8nlString4FindERKS_6nlBOOL"),
            ("rcs_native_read", "PR_Read"),
            ("rcs_interval", "PR_MillisecondsToInterval"),
            ("rcs_string_clear", "_ZN8nlString5ClearEv"),
            ("rcs_poll", "PR_Poll"),
        ] {
            assert_eq!(found.screen.remove(symbol), Some(imports[import]), "{name}: {symbol}");
        }
        let expected = Sites { hook_word, done_reply, ..reference.clone() };
        assert_eq!(found, expected, "{name}");
    }
}

/// Every gen 1 and gen 2 executable in the corpus is patched and reversed;
/// every gen 3 and Thermostat E executable is refused, its output untouched.
#[test]
fn every_reference_executable_is_patched_or_refused() {
    let root = Path::new(env!("UNFR0ZEN_ROOT"));
    let object =
        std::env::var_os("NLCLIENT_OBJECT").map(PathBuf::from).unwrap_or_else(|| root.join("build/custom-screen.o"));
    let Ok(object) = std::fs::read(object) else {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "strict checks need the screen object");
        eprintln!("No screen object; skipping RCS input check");
        return;
    };
    let rcs_object = std::fs::read(
        std::env::var_os("NLCLIENT_RCS_OBJECT")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("build/j49-rcs-screen.o")),
    )
    .expect("build the j49 RCS screen object");
    for (name, stock) in samples() {
        if local_input(&name) {
            eprintln!("{name}: patched");
            check(&stock, &object, &rcs_object);
        } else {
            let mut output = stock.clone();
            let error = super::patch(&stock, &mut output, &rcs_object).expect_err(&name);
            eprintln!("{name}: refused, {error}");
            assert_eq!(output, stock, "{name}");
        }
    }
}

fn check(stock: &[u8], object: &[u8], rcs_object: &[u8]) {
    let s = discover(stock).unwrap();
    let screen = nlclient::builder::build(stock, object, &[]).unwrap().output;
    let mut output = screen.clone();
    super::patch(stock, &mut output, rcs_object).unwrap();
    assert_eq!(word(&output, offset(stock, s.command_count)), (s.command_count_word & 0xffff_f000) | 1);
    let table = offset(stock, s.command_table);
    assert_eq!(word(&output, table + 4), s.handler);
    let command = offset(&output, word(&output, table));
    assert_eq!(&output[command..command + COMMAND.len()], COMMAND);
    let hook = word(&output, offset(stock, s.hook));
    assert_eq!(hook >> 24, 0xea);
    let entry = target(hook, s.hook);
    let code = offset(&output, entry);
    assert!(code >= screen.len());
    assert_eq!(word(&output, code), 0xe92d500f);
    assert_eq!(target(word(&output, code + 6 * 4), entry + 6 * 4), s.operator_new);
    assert_eq!(word(&output, code + 10 * 4), 0xe5941000 | s.client_globals);
    assert_eq!(target(word(&output, code + 25 * 4), entry + 25 * 4), s.create_thread);
    assert_eq!(word(&output, code + 29 * 4), word(stock, offset(stock, s.hook)));
    assert_eq!(target(word(&output, code + 30 * 4), entry + 30 * 4), s.hook + 4);
    assert_eq!(word(&output, offset(stock, s.run_flag)), 0xe1a00000);
    assert_eq!(target(word(&output, offset(stock, s.read_call)), s.read_call), entry + 31 * 4);
    // Branch destinations are in the appended segment. Each machine helper
    // starts by testing the argument or saving the registers it needs.
    for (site, opcode) in [
        (s.configure, 0xe3500000),
        (s.post_reply, 0xe3500000),
        (s.temperature_call, 0xe92d4010),
        (s.temperature_result, 0xe3510000),
    ] {
        let destination = target(word(&output, offset(stock, site)), site);
        let at = offset(&output, destination);
        assert!((code..command).contains(&at));
        assert_eq!(word(&output, at), opcode);
    }
    let ui_address = (word(&output, table) + COMMAND.len() as u32 + RETRY_REPLY.len() as u32).next_multiple_of(4);
    let ui = nlclient::linker::link(rcs_object, ui_address, &s.screen).unwrap();
    assert_eq!(&output[offset(&output, ui_address)..], ui.bytes);
    for (site, name) in [(s.sensor_menu, "custom_factory"), (s.post_reading, "rcs_post_reading")] {
        let call = word(&output, offset(stock, site));
        assert_eq!(call >> 24, 0xeb);
        assert_eq!(target(call, site), ui.symbols[name]);
    }
    assert_eq!(word(&output, offset(stock, s.mock_sensors)), 0xe3a00000);
    let entry_branch = word(&output, offset(stock, s.settings_entry));
    assert_eq!(entry_branch, (s.settings_entry_word & 0x0fff_ffff) | 0xe000_0000);
    let mut restored = output[..screen.len()].to_vec();
    for site in s.edited() {
        let at = offset(stock, site);
        assert_ne!(word(&screen, at), word(&output, at));
        restored[at..at + 4].copy_from_slice(&screen[at..at + 4]);
    }
    // Only the executable payload segment grows. All other bytes, including
    // the loopback socket setup, teardown and original menu hooks, survive.
    let headers = word(&screen, 28) as usize;
    let count = u16::from_le_bytes(screen[44..46].try_into().unwrap()) as usize;
    let segment = (0..count)
        .map(|i| headers + i * 32)
        .find(|&h| {
            word(&screen, h) == 1 && word(&screen, h + 4) as usize + word(&screen, h + 16) as usize == screen.len()
        })
        .unwrap();
    for field in [16, 20] {
        let at = segment + field;
        assert_eq!(word(&output, at) as usize, output.len() - word(&screen, segment + 4) as usize);
        restored[at..at + 4].copy_from_slice(&screen[at..at + 4]);
    }
    assert_eq!(restored, screen);
    let mut missing_payload = screen.clone();
    assert!(super::patch(stock, &mut missing_payload, b"").is_err());
    assert_eq!(missing_payload, screen);
    let journal = Patch::journal(stock, &output).unwrap();
    let patch = Patch::parse(&journal).unwrap();
    assert_eq!(patch.apply(stock, false).unwrap(), output);
    assert_eq!(patch.apply(&output, true).unwrap(), stock);
    // Deselecting the option rebuilds the ordinary screen, undoing this input.
    let off = Patch::parse(&Patch::journal(stock, &screen).unwrap()).unwrap();
    let downgrade = Patch::upgrade(&patch, off).unwrap();
    assert_eq!(downgrade.apply(&output, false).unwrap(), screen);
    assert!(super::patch(stock, &mut output, rcs_object).is_err());
    for address in s.edited() {
        let mut changed = screen.clone();
        changed[offset(stock, address)] ^= 1;
        let before = changed.clone();
        assert!(super::patch(stock, &mut changed, rcs_object).is_err());
        assert_eq!(changed, before);
    }
    assert!(super::patch(stock, &mut stock.to_vec(), rcs_object).is_err());
}
