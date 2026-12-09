//! Gathers what the unfr0zen binary carries, so it needs nothing on the host,
//! first running utils/build-firmware.sh when build/ lacks any of it:
//!
//! - diamond3's and onyx's recovery firmware utils/build-firmware.sh makes in
//!   build/, checked against its pinned and recorded hashes;
//! - the gen 1's and gen 2's NAND flasher, dropbear, initramfs busybox and
//!   kernels, and each one's x-loader its boot ROM takes over USB, built there too;
//! - Debian's static ARMv7 busybox for the initramfs (busybox-static
//!   1.37.0-6+b9 armhf, by SHA-256; the same .deb unfr0zen.py caches in
//!   .work/initramfs, fetched with curl when absent);
//! - nestlocal for --mqtt, the ARMv7 build utils/build-firmware.sh makes in build/,
//!   made again (`utils/build-firmware.sh nestlocal`) when its sources are newer;
//! - unfr0zen-apply for the setup bundle, built there too, and made again
//!   (`utils/build-firmware.sh apply`) when its or unfr0zen-core's sources are newer;
//! - Doom for --doom, built there too, and the shareware DOOM1.WAD v1.9 from
//!   Debian's doom-wad-shareware 1.9.fixed-5 (by SHA-256, cached the same way),
//!   with the title for the DOOM settings entry's page made from it.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

const OFFICIAL_LOADER_SHA256: &str = "abbde0ce71d8764067ddc982b8ac4f49d27ad3d2587b44d92c55c8a73a5fe826";
const BUSYBOX_DEB: &str = "busybox-static_1.37.0-6+b9_armhf.deb";
const BUSYBOX_URL: &str = "https://snapshot.debian.org/file/188a1b20b6150354ee95a5a6405d826e3e6fdaa5";
const BUSYBOX_SHA256: &str = "8b35210e08d559ecc0ddb660dd96f6f9694f69eb27f1dc608f5eeda56d94509e";
const DOOM_WAD_DEB: &str = "doom-wad-shareware_1.9.fixed-5_all.deb";
const DOOM_WAD_URL: &str = "https://snapshot.debian.org/file/732562ea15f0a6623611bdb739a03af72d8dbaf1";
const DOOM_WAD_DEB_SHA256: &str = "5802f176c0303e228095b5312def53de602781cf4c53e79842257484a0d9e938";
const DOOM_WAD_SHA256: &str = "1d7d43be501e67d927e415e0b8f3e29c3bf33075e859721816f652a526cac771";

/// What the app cannot be built without. The kernel and x-loader are left out:
/// without Docker the firmware build goes on without them.
const REQUIRED: [&str; 27] = [
    "u-boot-recovery.bin",
    "u-boot-recovery.json",
    "u-boot-recovery-onyx.bin",
    "u-boot-recovery-onyx.json",
    "u-boot-sdp-official.hab",
    "u-boot-sdp-onyx.hab",
    "j49/nand-flasher.bin",
    "j49/dropbearmulti",
    "j49/busybox",
    "nestlocal-armv7",
    "doom-armv7",
    "custom-screen.o",
    "custom-screen-legacy.o",
    "j49-rcs-screen.o",
    "radio/radio.bin",
    "radio/radio.identity",
    "radio-em357-thread/radio.bin",
    "radio-em357-thread/radio.identity",
    "thread/thread-rcp",
    "thread/ot-daemon",
    "thread/ot-ctl",
    "wakefilter/libwakefilter.so",
    "unfr0zen-apply-armv7",
    "localcloud/liblocalcloud.so",
    "onyx/recovery-logo.bgrx.gz",
    "theme/libunfr0zen-theme.so",
    "theme/libnestlocal_theme.so",
];

fn firmware_missing(root: &Path) -> Vec<&'static str> {
    REQUIRED.into_iter().filter(|name| !root.join("build").join(name).is_file()).collect()
}

/// Runs the firmware build when build/ lacks anything, and nestlocal's or
/// unfr0zen-apply's alone when its sources are newer than its build. Cargo may run this script
/// several times at once, for several targets, so one builds and the others
/// wait for it. CI brings build/ along, and Windows cannot build it.
fn build_firmware(root: &Path) {
    let nestlocal = [
        root.join("crates/nestlocal"),
        root.join("crates/nestlocal-theme"),
        root.join("platform/common/theme"),
        root.join("utils/themes/release.pub"),
        root.join("platform/common/zbwake"),
        root.join("platform/diamond3/zbwake"),
        root.join("platform/onyx/zbwake"),
        root.join("build/zbwake"),
        root.join("Cargo.lock"),
    ];
    let apply = [root.join("crates/unfr0zen-apply"), root.join("crates/unfr0zen-core"), root.join("Cargo.lock")];
    for path in nestlocal.iter().chain(&apply) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let nestlocal_stale = || stale(root, "build/nestlocal-armv7", &nestlocal);
    let apply_stale = || stale(root, "build/unfr0zen-apply-armv7", &apply);
    if firmware_missing(root).is_empty()
        && (cfg!(windows) || env::var_os("CI").is_some() || !(nestlocal_stale() || apply_stale()))
    {
        return;
    }
    let missing = firmware_missing(root);
    assert!(
        !cfg!(windows) && env::var_os("CI").is_none(),
        "build/ lacks {missing:?}: build it first with utils/build-firmware.sh, on macOS or Linux"
    );
    let work = root.join(".work");
    fs::create_dir_all(&work).unwrap();
    let lock = fs::File::create(work.join("firmware.lock")).unwrap();
    lock.lock().unwrap();
    if !firmware_missing(root).is_empty() {
        run_firmware_build(root, None);
        let missing = firmware_missing(root);
        assert!(missing.is_empty(), "utils/build-firmware.sh left build/ without {missing:?}");
    } else {
        // Cargo would take what the rebuilds write, after this script started,
        // for a change, and run it again on the next build: it is dated instead
        // to the newest source it was built from, which came before.
        let started = SystemTime::now();
        let mut built_from = None;
        if nestlocal_stale() {
            built_from = built_from.max(nestlocal.iter().filter_map(|path| newest(path)).max());
            run_firmware_build(root, Some("nestlocal"));
            assert!(
                !nestlocal_stale(),
                "utils/build-firmware.sh nestlocal left build/nestlocal-armv7 older than its sources"
            );
        }
        if apply_stale() {
            built_from = built_from.max(apply.iter().filter_map(|path| newest(path)).max());
            run_firmware_build(root, Some("apply"));
            assert!(
                !apply_stale(),
                "utils/build-firmware.sh apply left build/unfr0zen-apply-armv7 older than its sources"
            );
        }
        if let Some(time) = built_from {
            backdate(&root.join("build"), started, time);
        }
    }
}

/// Sets the modification time of what under path changed since `since`.
fn backdate(path: &Path, since: SystemTime, time: SystemTime) {
    let Ok(metadata) = fs::metadata(path) else { return };
    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap().flatten() {
            backdate(&entry.path(), since, time);
        }
    }
    if metadata.modified().is_ok_and(|modified| modified >= since) {
        fs::File::open(path).and_then(|file| file.set_modified(time)).unwrap();
    }
}

/// The newest modification time under path.
fn newest(path: &Path) -> Option<SystemTime> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_dir() {
        return metadata.modified().ok();
    }
    fs::read_dir(path).ok()?.flatten().filter_map(|entry| newest(&entry.path())).max()
}

fn run_firmware_build(root: &Path, only: Option<&str>) {
    let mut script = Command::new("sh");
    script
        .arg(root.join("utils/build-firmware.sh"))
        .args(only)
        .current_dir(root)
        .stdout(Stdio::from(std::io::stderr()));
    // What cargo sets for this script is not for the cargo the firmware runs.
    for (name, _) in env::vars_os() {
        let name = name.to_string_lossy();
        if (name.starts_with("CARGO") && name != "CARGO_HOME")
            || name.starts_with("RUSTC")
            || name.starts_with("RUSTDOC")
            || ["TARGET", "HOST", "PROFILE", "OPT_LEVEL", "DEBUG", "NUM_JOBS", "OUT_DIR"].contains(&&*name)
        {
            script.env_remove(&*name);
        }
    }
    let status = script.status().expect("sh runs utils/build-firmware.sh");
    assert!(status.success(), "utils/build-firmware.sh failed, as above; step logs are in .work/");
}

/// Whether any of the sources changed after the build/ output was made.
fn stale(root: &Path, output: &str, sources: &[PathBuf]) -> bool {
    let Some(built) = fs::metadata(root.join(output)).and_then(|m| m.modified()).ok() else {
        return true;
    };
    sources.iter().filter_map(|path| newest(path)).any(|changed| changed > built)
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn gzip(data: &[u8], path: &Path) {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(data).unwrap();
    fs::write(path, encoder.finish().unwrap()).unwrap();
}

fn firmware(root: &Path, out: &Path) {
    let build = root.join("build");
    let read = |name: &str| {
        println!("cargo:rerun-if-changed={}", build.join(name).display());
        fs::read(build.join(name)).unwrap_or_else(|_| {
            panic!("build/{name} is missing: build the recovery firmware first (utils/build-firmware.sh)")
        })
    };
    for name in ["u-boot-recovery", "u-boot-recovery-onyx"] {
        let recovery = read(&format!("{name}.bin"));
        let record = String::from_utf8(read(&format!("{name}.json"))).unwrap();
        let recorded: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(
            recorded["image_sha256"].as_str(),
            Some(sha256(&recovery).as_str()),
            "build/{name}.bin does not match its build record"
        );
        assert!(
            recovery.windows(25).any(|w| w == b"usb_recovery_acm_fastboot"),
            "build/{name}.bin is not the ACM+fastboot recovery build"
        );
        fs::write(out.join(format!("{name}.bin")), recovery).unwrap();
    }
    let official = read("u-boot-sdp-official.hab");
    assert_eq!(
        sha256(&official),
        OFFICIAL_LOADER_SHA256,
        "build/u-boot-sdp-official.hab is not the pinned official SDP loader"
    );
    fs::write(out.join("u-boot-sdp-official.hab"), official).unwrap();
    let onyx = read("u-boot-sdp-onyx.hab");
    assert_eq!(sha256(&onyx), "1c204314ed1e536979e5512217e5baa386796500d6c0aca9460862aabb13b033");
    fs::write(out.join("u-boot-sdp-onyx.hab"), onyx).unwrap();
    fs::write(out.join("onyx-recovery-logo.bgrx.gz"), read("onyx/recovery-logo.bgrx.gz")).unwrap();
}

/// The member of an ar archive (a .deb) whose name starts with prefix.
fn ar_member<'a>(data: &'a [u8], prefix: &str) -> &'a [u8] {
    assert_eq!(&data[..8], b"!<arch>\n", "not an ar archive");
    let mut offset = 8;
    while offset + 60 <= data.len() {
        let name = String::from_utf8_lossy(&data[offset..offset + 16]).trim().trim_end_matches('/').to_string();
        let size: usize = String::from_utf8_lossy(&data[offset + 48..offset + 58]).trim().parse().unwrap();
        if name.starts_with(prefix) {
            return &data[offset + 60..offset + 60 + size];
        }
        offset += 60 + size + size % 2;
    }
    panic!("no {prefix} in the archive");
}

/// A pinned .deb: from .work/initramfs, else fetched with curl.
fn deb(root: &Path, out: &Path, name: &str, url: &str, sha: &str) -> Vec<u8> {
    pinned(&root.join(".work/initramfs"), out, name, url, sha)
}

/// A pinned download: from the cache directory, else fetched with curl.
fn pinned(cache: &Path, out: &Path, name: &str, url: &str, sha: &str) -> Vec<u8> {
    let path = [cache.join(name), out.join(name)].into_iter().find(|path| path.is_file()).unwrap_or_else(|| {
        // A read-only checkout keeps the download in OUT_DIR.
        let target = if fs::create_dir_all(cache).is_ok() { cache.join(name) } else { out.join(name) };
        // Per process: building several targets at once runs this concurrently.
        let partial = target.with_extension(format!("part.{}", std::process::id()));
        let status = Command::new("curl")
            .args([
                "-fsSL",
                "--retry",
                "3",
                "--retry-all-errors",
                "--connect-timeout",
                "20",
                "--max-time",
                "120",
                "--retry-max-time",
                "300",
                "-o",
            ])
            .arg(&partial)
            .arg(url)
            .status()
            .unwrap_or_else(|_| panic!("curl is needed once to fetch {name}"));
        assert!(status.success(), "downloading {url} failed");
        fs::rename(&partial, &target).unwrap();
        target
    });
    let data = fs::read(&path).unwrap();
    assert_eq!(sha256(&data), sha, "{} is not the pinned {name}", path.display());
    data
}

/// A file of a .deb's data.tar.xz.
fn deb_file(deb: &[u8], path: &str) -> Vec<u8> {
    let mut tar = Vec::new();
    lzma_rs::xz_decompress(&mut &ar_member(deb, "data.tar")[..], &mut tar).expect("data.tar.xz");
    let mut archive = tar::Archive::new(&tar[..]);
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.path().unwrap().to_str() == Some(path) {
            let mut file = Vec::new();
            entry.read_to_end(&mut file).unwrap();
            return file;
        }
    }
    panic!("no {path} in the package");
}

fn busybox(root: &Path, out: &Path) {
    let deb = deb(root, out, BUSYBOX_DEB, BUSYBOX_URL, BUSYBOX_SHA256);
    gzip(&deb_file(&deb, "./usr/bin/busybox"), &out.join("busybox.gz"));
}

fn doom(root: &Path, out: &Path) {
    let binary = root.join("build/doom-armv7");
    println!("cargo:rerun-if-changed={}", binary.display());
    let data = fs::read(&binary)
        .unwrap_or_else(|_| panic!("build/doom-armv7 is missing: build it first (utils/build-firmware.sh)"));
    assert_eq!((&data[..4], data[18]), (&b"\x7fELF"[..], 40), "build/doom-armv7 is not an ARM ELF binary");
    gzip(&data, &out.join("doom.gz"));
    let deb = deb(root, out, DOOM_WAD_DEB, DOOM_WAD_URL, DOOM_WAD_DEB_SHA256);
    let wad = deb_file(&deb, "./usr/share/games/doom/doom1.wad");
    assert_eq!(sha256(&wad), DOOM_WAD_SHA256, "{DOOM_WAD_DEB} does not hold the v1.9 shareware DOOM1.WAD");
    fs::write(out.join("doom-logo.png"), doom_logo(&wad)).unwrap();
    gzip(&wad, &out.join("doom1.wad.gz"));
}

/// Doom's title (the WAD's M_DOOM patch, in PLAYPAL's colours, transparent
/// around it) at twice its size, 246x120, as an RGBA PNG. The art stays in
/// the WAD, which is never committed.
fn doom_logo(wad: &[u8]) -> Vec<u8> {
    let i32_at = |at: usize| i32::from_le_bytes(wad[at..at + 4].try_into().unwrap()) as usize;
    let (count, directory) = (i32_at(4), i32_at(8));
    let lump = |name: &str| {
        (0..count)
            .map(|i| directory + i * 16)
            .find(|&e| wad[e + 8..e + 16].split(|&b| b == 0).next() == Some(name.as_bytes()))
            .map(|e| &wad[i32_at(e)..i32_at(e) + i32_at(e + 4)])
            .unwrap_or_else(|| panic!("the WAD has no {name}"))
    };
    let (palette, patch) = (lump("PLAYPAL"), lump("M_DOOM"));
    let half = |at: usize| u16::from_le_bytes([patch[at], patch[at + 1]]) as usize;
    let (w, h) = (half(0), half(2));
    let mut rgba = vec![0u8; w * h * 4];
    for x in 0..w {
        let mut at = u32::from_le_bytes(patch[8 + x * 4..12 + x * 4].try_into().unwrap()) as usize;
        while patch[at] != 0xff {
            let (top, n) = (patch[at] as usize, patch[at + 1] as usize);
            for i in 0..n {
                let c = patch[at + 3 + i] as usize * 3;
                let o = ((top + i) * w + x) * 4;
                rgba[o..o + 4].copy_from_slice(&[palette[c], palette[c + 1], palette[c + 2], 0xff]);
            }
            at += n + 4;
        }
    }
    let mut raw = Vec::new();
    for y in 0..h * 2 {
        raw.push(0);
        for x in 0..w * 2 {
            let o = ((y / 2) * w + x / 2) * 4;
            raw.extend_from_slice(&rgba[o..o + 4]);
        }
    }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    zlib.write_all(&raw).unwrap();
    let mut header = Vec::new();
    header.extend_from_slice(&(w as u32 * 2).to_be_bytes());
    header.extend_from_slice(&(h as u32 * 2).to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(&b"IHDR"[..], header), (b"IDAT", zlib.finish().unwrap()), (b"IEND", Vec::new())] {
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(&data);
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(&data);
        png.extend_from_slice(&crc.sum().to_be_bytes());
    }
    png
}

fn j49(root: &Path, out: &Path) {
    let flasher = root.join("build/j49/nand-flasher.bin");
    println!("cargo:rerun-if-changed={}", flasher.display());
    let data = fs::read(&flasher)
        .unwrap_or_else(|_| panic!("build/j49/nand-flasher.bin is missing: build it first (utils/build-firmware.sh)"));
    // Its entry: ldr sp, =... (ldr sp, [pc, #imm12]).
    let entry = u32::from_le_bytes(data[..4].try_into().unwrap());
    assert_eq!(entry & 0xffff_f000, 0xe59f_d000, "build/j49/nand-flasher.bin does not start at its entry");
    fs::write(out.join("nand-flasher.bin"), data).unwrap();
    // The kernel with a USB serial port needs Docker to build; without it the
    // app has none, and refuses --usb-shell on a j49.
    let kernel = root.join("build/j49/uImage");
    println!("cargo:rerun-if-changed={}", kernel.display());
    let kernel = fs::read(&kernel).unwrap_or_default();
    assert!(kernel.is_empty() || kernel[..4] == [0x27, 0x05, 0x19, 0x56], "build/j49/uImage is not a U-Boot image");
    fs::write(out.join("j49-uImage"), kernel).unwrap();
    let dropbear = root.join("build/j49/dropbearmulti");
    println!("cargo:rerun-if-changed={}", dropbear.display());
    let data = fs::read(&dropbear)
        .unwrap_or_else(|_| panic!("build/j49/dropbearmulti is missing: build it first (utils/build-firmware.sh)"));
    assert_eq!((&data[..4], data[18]), (&b"\x7fELF"[..], 40), "build/j49/dropbearmulti is not an ARM ELF binary");
    gzip(&data, &out.join("dropbearmulti.gz"));
    let busybox = root.join("build/j49/busybox");
    println!("cargo:rerun-if-changed={}", busybox.display());
    let data = fs::read(&busybox)
        .unwrap_or_else(|_| panic!("build/j49/busybox is missing: build it first (utils/build-firmware.sh)"));
    assert_eq!((&data[..4], data[18]), (&b"\x7fELF"[..], 40), "build/j49/busybox is not an ARM ELF binary");
    gzip(&data, &out.join("j49-busybox.gz"));
    // x-loader builds in Docker too; without it the app reaches no OMAP unit.
    let xloader = root.join("build/j49/x-load.bin");
    println!("cargo:rerun-if-changed={}", xloader.display());
    let xloader = fs::read(&xloader).unwrap_or_default();
    // Its reset vector: b reset.
    assert!(xloader.is_empty() || xloader[3] == 0xea, "build/j49/x-load.bin does not start with its vectors");
    fs::write(out.join("x-load.bin"), xloader).unwrap();
}

/// The gen 1's x-loader, built in Docker as the j49's is; without it the app
/// reaches no gen 1.
fn diamond(root: &Path, out: &Path) {
    let xloader = root.join("build/diamond/x-load.bin");
    println!("cargo:rerun-if-changed={}", xloader.display());
    let xloader = fs::read(&xloader).unwrap_or_default();
    // Its reset vector: b reset.
    assert!(xloader.is_empty() || xloader[3] == 0xea, "build/diamond/x-load.bin does not start with its vectors");
    fs::write(out.join("diamond-x-load.bin"), xloader).unwrap();
    // Its kernel with a USB serial port, for its initramfs; Docker too.
    let kernel = root.join("build/diamond/uImage");
    println!("cargo:rerun-if-changed={}", kernel.display());
    let kernel = fs::read(&kernel).unwrap_or_default();
    assert!(kernel.is_empty() || kernel[..4] == [0x27, 0x05, 0x19, 0x56], "build/diamond/uImage is not a U-Boot image");
    fs::write(out.join("diamond-uImage"), kernel).unwrap();
}

fn nestlocal(root: &Path, out: &Path) {
    let binary = root.join("build/nestlocal-armv7");
    println!("cargo:rerun-if-changed={}", binary.display());
    let data = fs::read(&binary)
        .unwrap_or_else(|_| panic!("build/nestlocal-armv7 is missing: build it first (utils/build-firmware.sh)"));
    assert_eq!(&data[..4], b"\x7fELF", "nestlocal is not an ELF binary");
    assert_eq!(data[18], 40, "nestlocal is not an ARM binary");
    gzip(&data, &out.join("nestlocal.gz"));
    let binary = root.join("build/unfr0zen-apply-armv7");
    println!("cargo:rerun-if-changed={}", binary.display());
    let data = fs::read(&binary)
        .unwrap_or_else(|_| panic!("build/unfr0zen-apply-armv7 is missing: build it first (utils/build-firmware.sh)"));
    assert_eq!((&data[..4], data[18]), (&b"\x7fELF"[..], 40), "build/unfr0zen-apply-armv7 is not an ARM ELF binary");
    gzip(&data, &out.join("unfr0zen-apply.gz"));
}

/// The libraries nlsleepd preloads for Matter and the gen 1's and gen 2's
/// SSH (platform/common/wakefilter) and nlclient beside nestlocal
/// (platform/common/localcloud).
fn preloads(root: &Path, out: &Path) {
    let library = root.join("build/wakefilter/libwakefilter.so");
    println!("cargo:rerun-if-changed={}", library.display());
    let data = fs::read(&library).unwrap_or_else(|_| {
        panic!("build/wakefilter/libwakefilter.so is missing: build it first (utils/build-firmware.sh)")
    });
    assert_eq!(
        (&data[..6], data[16], data[18]),
        (&b"\x7fELF\x01\x01"[..], 3, 40),
        "libwakefilter.so is not an ARM shared library"
    );
    fs::write(out.join("libwakefilter.so"), data).unwrap();
    let library = root.join("build/localcloud/liblocalcloud.so");
    println!("cargo:rerun-if-changed={}", library.display());
    let data = fs::read(&library).unwrap_or_else(|_| {
        panic!("build/localcloud/liblocalcloud.so is missing: build it first (utils/build-firmware.sh)")
    });
    assert_eq!(
        (&data[..6], data[16], data[18]),
        (&b"\x7fELF\x01\x01"[..], 3, 40),
        "liblocalcloud.so is not an ARM shared library"
    );
    fs::write(out.join("liblocalcloud.so"), data).unwrap();
}

/// What draws customizable themes on the gen 3 (platform/common/theme): the
/// library preloaded into nlclient and nestlocal's theme library it loads;
/// and the shared Lua helpers listed in themes.rs.
fn theme(root: &Path, out: &Path) {
    let themes = root.join("crates/nestlocal/themes");
    let common = themes.join("common");
    println!("cargo:rerun-if-changed={}", common.display());
    let (mut files, mut dirs) = (Vec::new(), vec![common]);
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.unwrap().path();
            println!("cargo:rerun-if-changed={}", path.display());
            if path.is_dir() {
                dirs.push(path)
            } else {
                files.push(path)
            }
        }
    }
    files.sort();
    let list: String = files
        .iter()
        .map(|path| {
            // The name on the unit, whatever the build host's separator.
            let name = path
                .strip_prefix(&themes)
                .unwrap()
                .components()
                .map(|part| part.as_os_str().to_str().unwrap())
                .collect::<Vec<_>>()
                .join("/");
            format!("({name:?}, include_bytes!({:?}).as_slice()),", path.display().to_string())
        })
        .collect();
    fs::write(out.join("themes.rs"), format!("&[{list}]")).unwrap();
    for name in ["libunfr0zen-theme.so", "libnestlocal_theme.so"] {
        let library = root.join("build/theme").join(name);
        println!("cargo:rerun-if-changed={}", library.display());
        let data = fs::read(&library)
            .unwrap_or_else(|_| panic!("build/theme/{name} is missing: build it first (utils/build-firmware.sh)"));
        assert_eq!(
            (&data[..6], data[16], data[18]),
            (&b"\x7fELF\x01\x01"[..], 3, 40),
            "{name} is not an ARM shared library"
        );
        gzip(&data, &out.join(format!("{name}.gz")));
    }
}

fn custom_screen(root: &Path, out: &Path) {
    for name in ["custom-screen.o", "custom-screen-legacy.o", "j49-rcs-screen.o"] {
        let object = root.join("build").join(name);
        println!("cargo:rerun-if-changed={}", object.display());
        let data = fs::read(&object)
            .unwrap_or_else(|_| panic!("build/{name} is missing: build it first (utils/build-firmware.sh)"));
        assert_eq!(&data[..6], b"\x7fELF\x01\x01", "{name} is not a 32-bit little-endian ELF");
        assert_eq!((data[16], data[18]), (1, 40), "{name} is not an ARM relocatable object");
        fs::write(out.join(name), data).unwrap();
    }
}

fn main() {
    let root = PathBuf::from(env!("UNFR0ZEN_ROOT")).canonicalize().unwrap();
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    build_firmware(&root);
    firmware(&root, &out);
    j49(&root, &out);
    diamond(&root, &out);
    busybox(&root, &out);
    nestlocal(&root, &out);
    doom(&root, &out);
    custom_screen(&root, &out);
    preloads(&root, &out);
    theme(&root, &out);
    // The gen3's radio image serves Thread and Zigbee alike, the gen2's
    // Thread image Thread alone; the Thread host tools beside them.
    for (dir, name, embedded) in [
        ("build/radio", "radio.bin", "radio.bin"),
        ("build/radio", "radio.identity", "radio.identity"),
        ("build/radio-em357-thread", "radio.bin", "radio-em357.bin"),
        ("build/radio-em357-thread", "radio.identity", "radio-em357.identity"),
        ("build/thread", "thread-rcp", "thread-rcp"),
        ("build/thread", "ot-daemon", "ot-daemon"),
        ("build/thread", "ot-ctl", "ot-ctl"),
    ] {
        let source = root.join(dir).join(name);
        println!("cargo:rerun-if-changed={}", source.display());
        let data = fs::read(&source)
            .unwrap_or_else(|e| panic!("{}: {e}; run platform/common/radio/thread/build.sh", source.display()));
        gzip(&data, &out.join(format!("thread-{embedded}.gz")));
    }
    println!("cargo:rerun-if-changed=build.rs");
}
