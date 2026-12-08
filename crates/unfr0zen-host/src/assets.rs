//! What the binary carries (build.rs) for any device: the initramfs's busybox,
//! nestlocal for --mqtt, unfr0zen-apply for the setup bundle, Doom with its
//! WAD for --doom, and the customizable themes nestlocal installs with. Each device's own firmware is in its module.

use std::io::Read;

use unfr0zen_core::nestlocal::Overlay;

const BUSYBOX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/busybox.gz"));
const NESTLOCAL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nestlocal.gz"));
const APPLY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/unfr0zen-apply.gz"));
/// unfr0zen's settings screens, compiled once, for linking into the unit's nlclient.
pub const CUSTOM_SCREEN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/custom-screen.o"));
/// The settings screens for nlclient's legacy ABI.
pub const CUSTOM_SCREEN_LEGACY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/custom-screen-legacy.o"));
/// The gen 1's and gen 2's Sensors views' registration helper, compiled for in-memory linking.
pub const J49_RCS_SCREEN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/j49-rcs-screen.o"));
/// The library nlsleepd preloads for Matter, every generation's.
pub const WAKE_FILTER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libwakefilter.so"));
/// The library nlclient preloads beside nestlocal, so it reaches nestlocal without Wi-Fi.
pub const LOCAL_CLOUD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/liblocalcloud.so"));

fn gunzip(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    flate2::read::GzDecoder::new(data).read_to_end(&mut output).expect("embedded at build time");
    output
}

/// Debian busybox-static 1.37.0-6+b9, armhf.
pub fn busybox() -> Vec<u8> {
    gunzip(BUSYBOX)
}

/// The static ARMv7 nestlocal.
pub fn nestlocal() -> Vec<u8> {
    gunzip(NESTLOCAL)
}

/// The static ARMv7 unfr0zen-apply, for the setup bundle.
pub fn apply() -> Vec<u8> {
    gunzip(APPLY)
}

/// Doom for --doom: the game, its launcher, the shareware WAD and the title
/// the DOOM settings entry's page shows.
pub fn doom() -> Overlay {
    Overlay {
        directories: vec![("usr/share/doom".into(), 0o755)],
        files: vec![
            ("nestlabs/sbin/doom".into(), 0o755, gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/doom.gz")))),
            (
                "nestlabs/sbin/unfr0zen-doom".into(),
                0o755,
                include_bytes!(concat!(env!("UNFR0ZEN_ROOT"), "/crates/nestlocal/rootfs/doom.sh")).to_vec(),
            ),
            (
                "usr/share/doom/doom1.wad".into(),
                0o644,
                gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/doom1.wad.gz"))),
            ),
            (
                "nestlabs/share/images/G_unfr0zen_doom.png".into(),
                0o644,
                include_bytes!(concat!(env!("OUT_DIR"), "/doom-logo.png")).to_vec(),
            ),
        ],
    }
}

/// Shared Lua helpers, with paths relative to the theme installation directory.
const THEMES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/themes.rs"));

/// Customizable home screen themes: the library preloaded into
/// nlclient, nestlocal's theme library it draws the themes with, and the
/// shared helpers, which go on the scratch volume with the library.
pub fn theme() -> Overlay {
    let mut files = vec![
        (
            unfr0zen_core::setup::THEME_PRELOAD.into(),
            0o755,
            gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/libunfr0zen-theme.so.gz"))),
        ),
        (
            unfr0zen_core::setup::THEME_LIBRARY.into(),
            0o755,
            gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/libnestlocal_theme.so.gz"))),
        ),
    ];
    files.extend(
        THEMES
            .iter()
            .map(|(name, data)| (format!("{}/{name}", unfr0zen_core::common::scratch::THEMES), 0o644, data.to_vec())),
    );
    Overlay { directories: Vec::new(), files }
}

/// The onboard Thread transport's host side, installed only when selected;
/// each device's run adds its radio's Thread image (with_thread_radio).
pub fn thread() -> Overlay {
    Overlay {
        directories: vec![("usr/share/nestlocal".into(), 0o755)],
        files: vec![
            (
                "etc/init.d/nestlocal-thread".into(),
                0o755,
                include_bytes!(concat!(env!("UNFR0ZEN_ROOT"), "/crates/nestlocal/rootfs/thread.init")).to_vec(),
            ),
            (
                "nestlabs/sbin/thread-rcp".into(),
                0o755,
                gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/thread-thread-rcp.gz"))),
            ),
            (
                "nestlabs/sbin/ot-daemon".into(),
                0o755,
                gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/thread-ot-daemon.gz"))),
            ),
            (
                "nestlabs/sbin/ot-ctl".into(),
                0o755,
                gunzip(include_bytes!(concat!(env!("OUT_DIR"), "/thread-ot-ctl.gz"))),
            ),
        ],
    }
}

/// The Thread transport with a radio's Thread image and its identity, both gzipped.
pub(crate) fn with_thread_radio(thread: &Overlay, image: &[u8], identity: &[u8]) -> Overlay {
    let mut overlay = thread.clone();
    overlay.files.push(("usr/share/nestlocal/thread-rcp.bin".into(), 0o644, gunzip(image)));
    overlay.files.push(("usr/share/nestlocal/thread-rcp.identity".into(), 0o644, gunzip(identity)));
    overlay
}
