//! Private firmware checks for the patch keeping a Display-5's Heat Link off Phoenix.
use std::path::{Path, PathBuf};
use unfr0zen_core::nlclient::{phoenix, weave, Patch};

/// `mov r0, #0` and `bx lr`.
const RETURNS_0: [u32; 2] = [0xe3a0_0000, 0xe12f_ff1e];

/// Read off each build's disassembly, addresses as file offsets.
struct Known {
    sample: &'static str,
    /// The client table's slots: on Phoenix, and a Display-5.x.
    on_phoenix: u32,
    display_5: u32,
    /// How many checks change.
    checks: usize,
    /// The one starting the thread, the one passing the Heat Link its
    /// commands, and Check Again's.
    changed: [usize; 3],
    /// The one subscribing to Nest's service.
    service: usize,
    /// The functions opening the tunnel to it.
    tunnels: [usize; 2],
}

const KNOWN: [Known; 4] = [
    Known {
        sample: "nlclient-genE-6.1-9",
        on_phoenix: 0x4d8,
        display_5: 0x46c,
        checks: 58,
        changed: [0x7379c, 0x3e31e4, 0x1a777c],
        service: 0x3ea150,
        tunnels: [0x22eb84, 0x22ea7c],
    },
    Known {
        sample: "nlclient-genE-6.1-9-2",
        on_phoenix: 0x4d8,
        display_5: 0x46c,
        checks: 58,
        changed: [0x6d9ec, 0x3afadc, 0x1a0284],
        service: 0x3b67f8,
        tunnels: [0x40e38c, 0x40e284],
    },
    Known {
        sample: "nlclient-genE-6.3-5",
        on_phoenix: 0x4f8,
        display_5: 0x4a4,
        checks: 74,
        changed: [0xb4ed8, 0x46da64, 0x218f58],
        service: 0x471980,
        tunnels: [0x2b99cc, 0x2b9878],
    },
    Known {
        sample: "nlclient-genE-6.5-14",
        on_phoenix: 0x518,
        display_5: 0x4d0,
        checks: 74,
        changed: [0xb5870, 0x41be64, 0x230738],
        service: 0x41fe28,
        tunnels: [0x54c2e4, 0x54c16c],
    },
];

fn at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[test]
fn every_thermostat_e_executable_keeps_its_heat_link_off_phoenix() {
    let root = Path::new(env!("UNFR0ZEN_ROOT"));
    let firmware =
        std::env::var_os("NLCLIENT_FIRMWARE_DIR").map(PathBuf::from).unwrap_or_else(|| root.join(".work/firmware"));
    let Ok(entries) = std::fs::read_dir(&firmware) else {
        assert!(std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "strict checks need the private samples");
        eprintln!("No private samples; skipping the Heat Link off Phoenix");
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
        let mut output = stock.clone();
        weave::patch(&stock, &mut output).unwrap_or_else(|error| panic!("{name}: {error}"));
        let changed: Vec<usize> =
            (0..stock.len() / 4).map(|i| 4 * i).filter(|&i| at(&stock, i) != at(&output, i)).collect();
        let file = path.file_name().unwrap().to_str().unwrap();
        if let Some(known) = KNOWN.iter().find(|known| known.sample == file) {
            // The tunnel's functions return 0 at once; every other word asks
            // for the model where it asked for Phoenix.
            for function in known.tunnels {
                assert_eq!([at(&output, function), at(&output, function + 4)], RETURNS_0, "{name}");
            }
            let asks: Vec<usize> = changed
                .iter()
                .copied()
                .filter(|i| !known.tunnels.iter().any(|function| (*function..function + 8).contains(i)))
                .collect();
            assert_eq!(asks.len(), known.checks, "{name}");
            for &i in &asks {
                assert_eq!(at(&stock, i) & 0xfff, known.on_phoenix, "{name}: {i:#x}");
                assert_eq!(at(&output, i), at(&stock, i) & !0xfff | known.display_5, "{name}: {i:#x}");
            }
            for site in known.changed {
                assert!(asks.contains(&site), "{name}: {site:#x} stays");
            }
            assert_eq!(at(&stock, known.service) & 0xfff, known.on_phoenix, "{name}");
            assert!(!changed.contains(&known.service), "{name}: subscribes to Nest's service");
        }
        // It stands beside the switch's patch, whichever comes first.
        let mut both = output.clone();
        phoenix::patch(&stock, &mut both).unwrap();
        let mut reversed = stock.clone();
        phoenix::patch(&stock, &mut reversed).unwrap();
        weave::patch(&stock, &mut reversed).unwrap();
        assert!(both == reversed, "{name}");
        // One site already changed, the last, and nothing is written.
        let (last, _) = *weave::sites(&stock).unwrap().last().unwrap();
        let mut other = stock.clone();
        other[last] ^= 1;
        let before = other.clone();
        assert!(weave::patch(&stock, &mut other).is_err(), "{name}");
        assert!(other == before, "{name}");
        // The journal takes it back.
        let journal = Patch::parse(&Patch::journal(&stock, &output).unwrap()).unwrap();
        assert!(journal.apply(&output, true).unwrap() == stock, "{name}");
        eprintln!("{name}: {} words", changed.len());
        checked += 1;
    }
    assert!(checked > 0 || std::env::var_os("NLCLIENT_REQUIRE_FIRMWARE").is_none(), "no samples checked");
}
