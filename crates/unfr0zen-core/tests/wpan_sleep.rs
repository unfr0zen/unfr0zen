//! Private firmware checks for the WPAN sleep controller's patch.
use std::path::{Path, PathBuf};
use unfr0zen_core::nlclient::{wpan_sleep, Patch};

#[test]
fn every_executable_has_one_wpan_sleep_controller_made_to_answer() {
    let root = Path::new(env!("UNFR0ZEN_ROOT"));
    let firmware =
        std::env::var_os("NLCLIENT_FIRMWARE_DIR").map(PathBuf::from).unwrap_or_else(|| root.join(".work/firmware"));
    let Ok(entries) = std::fs::read_dir(&firmware) else {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "strict checks need the private samples");
        eprintln!("No private samples; skipping the WPAN sleep controller");
        return;
    };
    let mut checked = 0;
    for path in entries.map(|entry| entry.unwrap().path()).filter(|path| {
        path.is_file() && path.file_name().and_then(|name| name.to_str()).is_some_and(|n| n.starts_with("nlclient-"))
    }) {
        let name = path.display();
        let stock = std::fs::read(&path).unwrap();
        let sites = wpan_sleep::sites(&stock).unwrap_or_else(|error| panic!("{name}: {error}"));
        let mut output = stock.clone();
        wpan_sleep::patch(&stock, &mut output).unwrap();
        // Five words, the two stubs.
        let changed = (0..stock.len() / 4).filter(|i| stock[4 * i..4 * i + 4] != output[4 * i..4 * i + 4]).count();
        assert_eq!(changed, sites.iter().map(|(_, words)| words.len()).sum::<usize>(), "{name}");
        // Applied twice nothing is written; the journal takes it back.
        let before = output.clone();
        assert!(wpan_sleep::patch(&stock, &mut output).is_err(), "{name}");
        assert_eq!(output, before);
        let journal = Patch::parse(&Patch::journal(&stock, &output).unwrap()).unwrap();
        assert_eq!(journal.apply(&output, true).unwrap(), stock, "{name}");
        eprintln!("{name}: {:x?}", sites);
        checked += 1;
    }
    assert!(checked > 0 || std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "no samples checked");
}
