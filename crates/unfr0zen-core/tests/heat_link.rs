//! Private firmware checks for the Heat Link wiring check's patch.
use std::path::{Path, PathBuf};
use unfr0zen_core::nlclient::{heat_link, Patch};

#[test]
fn every_executable_has_one_heat_link_check_made_to_return() {
    let root = Path::new(env!("UNFR0ZEN_ROOT"));
    let firmware =
        std::env::var_os("NLCLIENT_FIRMWARE_DIR").map(PathBuf::from).unwrap_or_else(|| root.join(".work/firmware"));
    let Ok(entries) = std::fs::read_dir(&firmware) else {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "strict checks need the private samples");
        eprintln!("No private samples; skipping the Heat Link check");
        return;
    };
    let mut checked = 0;
    for path in entries.map(|entry| entry.unwrap().path()).filter(|path| {
        path.is_file() && path.file_name().and_then(|name| name.to_str()).is_some_and(|n| n.starts_with("nlclient-"))
    }) {
        let name = path.display();
        let stock = std::fs::read(&path).unwrap();
        let (_, ret) = heat_link::site(&stock).unwrap_or_else(|error| panic!("{name}: {error}"));
        let mut output = stock.clone();
        heat_link::patch(&stock, &mut output).unwrap();
        // One word, the function's return.
        let changed: Vec<_> =
            (0..stock.len() / 4).filter(|i| stock[4 * i..4 * i + 4] != output[4 * i..4 * i + 4]).collect();
        assert_eq!(changed.len(), 1, "{name}");
        assert_eq!(output[4 * changed[0]..4 * changed[0] + 4], ret.to_le_bytes(), "{name}");
        // Applied twice nothing is written; the journal takes it back.
        let before = output.clone();
        assert!(heat_link::patch(&stock, &mut output).is_err(), "{name}");
        assert_eq!(output, before);
        let journal = Patch::parse(&Patch::journal(&stock, &output).unwrap()).unwrap();
        assert_eq!(journal.apply(&output, true).unwrap(), stock, "{name}");
        checked += 1;
    }
    assert!(checked > 0 || std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "no samples checked");
}
