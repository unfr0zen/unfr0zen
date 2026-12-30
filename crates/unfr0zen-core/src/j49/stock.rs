//! Nest's own software on a gen 1 or gen 2, from one of Google's update packages,
//! written by the flasher as Nest's updater (osm) installs it, but into both
//! slots and over any version: each package holds whole images, so none
//! needs the one before it. Each slot gets the package's U-Boot (spl0,
//! spl1), kernel (boot0, boot1) and root (root0, root1), every partition
//! erased whole (unfr0zen's kernel in the boot partitions' upper halves with
//! it) and written past its bad blocks, as nandwrite writes it. Of what the
//! package's triggers do, the software needs only the U-Boot environment's
//! console on ttyO0 (addtty); x-loader (x-loader-refresher) and the radio's
//! firmware (wpantund) are brought up to date by the software as it boots.
//!
//! The unit's provisioning stays: system-config and the environment's own
//! values (serial#, ethaddr, the credentials). A factory reset erases what
//! Nest's own reset clears (client_recovery: user-config, data, log) and
//! scratch, where unfr0zen and other tools keep their files.

use std::io::Read;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::flasher::Nand;
use super::jffs2;
use super::kernel::{check, edit_environment, holds, program};
use super::mtd::{self, Partition};
use super::nand::{self, Environment, BLOCK, BLOCK_RAW, PAGES_PER_BLOCK, PAGE_RAW};
use crate::{device, Device, Result, Slot};

/// The NAND's partitions as every package's kernel has them (the gen 2's
/// 4.0.1 to 5.9.4-5, the gen 1's 5.9.4-5): name, offset, size.
pub const LAYOUT: [(&str, usize, usize); 14] = [
    ("ipl", 0, 0x4_0000),
    ("spl0", 0x4_0000, 0x18_0000),
    ("spl1", 0x1c_0000, 0x18_0000),
    ("env0", 0x34_0000, 0x6_0000),
    ("env1", 0x3a_0000, 0x6_0000),
    ("boot0", 0x40_0000, 0x80_0000),
    ("root0", 0xc0_0000, 0x2e0_0000),
    ("boot1", 0x3a0_0000, 0x80_0000),
    ("root1", 0x420_0000, 0x2e0_0000),
    ("system-config", 0x700_0000, 0x40_0000),
    ("user-config", 0x740_0000, 0x80_0000),
    ("data", 0x7c0_0000, 0x140_0000),
    ("log", 0x900_0000, 0x140_0000),
    ("scratch", 0xa40_0000, 0x5c0_0000),
];

/// What a factory reset erases.
pub const USER_DATA: [&str; 4] = ["user-config", "data", "log", "scratch"];

/// The boards every gen 1 and gen 2 package applies to (its manifest's
/// WhiteList).
static DIAMOND_MODELS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Diamond-1\.([4-9]|[0-9]{2,})$").unwrap());
static J49_MODELS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Display-2\.([0-9]|1[0-9])$").unwrap());

const PREFIX: &str = "Nest-Learning-Thermostat-";
const INSTALLED: &str = "var/nestlabs/osm/images/current";
/// Below this, Nest's updater would not install 4.5 and later over the
/// software (their MinimumVersion, 4.5d1-a): its settings are not known to
/// carry over.
const SETTINGS_FROM: [u32; 2] = [4, 5];

/// The images of a gen 1 or gen 2 update package
/// (Nest-Learning-Thermostat-*-diamond.tgz, -j49.tgz).
pub struct Package {
    pub device: Device,
    pub version: String,
    pub uboot: Vec<u8>,
    pub kernel: Vec<u8>,
    pub root: Vec<u8>,
}

impl Package {
    pub fn read(tgz: &[u8]) -> Result<Package> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
        let (mut named, mut uboot, mut kernel, mut root) = (None, None, None, None);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            let Some((top, inside)) = path.split_once('/') else { continue };
            let file = match inside {
                "Contents/Installations/Stream/spl/u-boot.img" => &mut uboot,
                "Contents/Installations/Stream/boot/uImage" => &mut kernel,
                "Contents/Installations/Image/root/root.jffs2" => &mut root,
                _ => continue,
            };
            named = named.or_else(|| version_in(top).map(|(version, device)| (version.to_string(), device)));
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            *file = Some(data);
        }
        match (named, uboot, kernel, root) {
            (Some((version, device)), Some(uboot), Some(kernel), Some(root)) => {
                Ok(Package { device, version, uboot, kernel, root })
            }
            _ => device(
                "not a gen 1 or gen 2 update package: no U-Boot, kernel or root image under a *-diamond.nlsw or \
                 *-j49.nlsw folder",
            ),
        }
    }

    /// Refuses a package whose kernel lays the NAND out otherwise.
    pub fn check(&self) -> Result<()> {
        match mtd::table_of(&self.kernel) {
            Some(table) => {
                check_layout(&table).map_err(|e| crate::Error::Device(format!("{}'s kernel: {e}", self.version)))
            }
            None => device(format!("{}'s kernel has no partition table", self.version)),
        }
    }
}

/// The version and generation in a package's folder name, an installed one's
/// too (Nest-Learning-Thermostat-5.9.4-5-j49-0NXR.nlsw).
fn version_in(name: &str) -> Option<(&str, Device)> {
    let name = name.strip_prefix(PREFIX)?.strip_suffix(".nlsw")?;
    [("-diamond", Device::Diamond), ("-j49", Device::J49)].into_iter().find_map(|(board, device)| {
        let (version, rest) = name.split_once(board)?;
        (rest.is_empty() || rest.starts_with('-')).then_some((version, device))
    })
}

/// Refuses a partition table that is not [`LAYOUT`] (beside the whole-chip row).
pub fn check_layout(table: &[Partition]) -> Result<()> {
    let rows: Vec<(&str, usize, usize)> = table
        .iter()
        .filter(|p| p.size.is_some())
        .map(|p| (p.name.as_str(), p.offset, p.size.unwrap_or_default()))
        .collect();
    if rows != LAYOUT {
        return device(format!("the NAND's partitions are not Nest's: {rows:x?}"));
    }
    Ok(())
}

/// The generation whose packages apply to the board; refuses one none does.
pub fn check_model(env: &Environment) -> Result<Device> {
    match env.get("nlmodel") {
        Some(model) if DIAMOND_MODELS.is_match(model) => Ok(Device::Diamond),
        Some(model) if J49_MODELS.is_match(model) => Ok(Device::J49),
        model => device(format!(
            "Nest's software is for Diamond-1.4 and later (gen 1) and Display-2.0 to 2.19 (gen 2); this board is \
             {model:?}"
        )),
    }
}

/// The version of the software in a root slot's raw pages, as Nest's
/// updater records it; None where it recorded none. Sectors past
/// correction are left out: each JFFS2 node carries its own CRC.
pub fn installed_version(mut slot: Vec<u8>) -> Result<Option<String>> {
    for page in slot.as_chunks_mut::<PAGE_RAW>().0 {
        if !nand::erased(page) && nand::correct_page(page).is_err() {
            nand::blank_uncorrectable(page);
        }
    }
    let names = jffs2::Slot::load(slot)?.entries(INSTALLED)?.unwrap_or_default();
    Ok(names.iter().find_map(|name| version_in(name).map(|(version, _)| version.to_string())))
}

fn numbers(version: &str) -> Vec<u32> {
    version.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
}

/// Whether `installed` is older than `version`, or unknown.
pub fn older(installed: Option<&str>, version: &str) -> bool {
    installed.is_none_or(|installed| numbers(installed) < numbers(version))
}

/// Whether the unit's settings carry over from `installed` to `version`: an
/// update from 4.5 on, as Nest's updater offered. Software that is older,
/// unknown or newer (a downgrade) needs a factory reset.
pub fn settings_carry_over(installed: Option<&str>, version: &str) -> bool {
    let Some(installed) = installed.map(numbers) else { return false };
    let version = numbers(version);
    installed[..] >= SETTINGS_FROM[..] && installed <= version
}

/// The environment the software boots with: unfr0zen's kernels no longer
/// tried first (kernel::boot_first), the console named as the 2.6.37
/// kernel names it (the packages' postinstall).
pub fn stock_environment(env: &Environment) -> Environment {
    let mut new = env.clone();
    new.values.retain(|(key, _)| !matches!(key.as_str(), "nandboot0acm" | "nandboot1acm"));
    if let Some(bootcmd) = new.get("bootcmd") {
        let bootcmd = bootcmd.replace("run nandboot0acm || ", "").replace("run nandboot1acm || ", "");
        new.set("bootcmd", bootcmd);
    }
    if let Some(addtty) = new.get("addtty") {
        let addtty = addtty.replace("ttyS0", "ttyO0");
        new.set("addtty", addtty);
    }
    new
}

/// [`stock_environment`] with `slot` booted ahead of the other, as Nest's
/// updater leaves the slot it has written.
fn booting_first(env: &Environment, slot: Slot) -> Result<Environment> {
    static RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"run nandboot([01])\b").unwrap());
    let mut new = stock_environment(env);
    if new.boot_order()?[0] != slot {
        for key in ["bootcmd", "altbootcmd"] {
            let Some(command) = new.get(key) else { continue };
            let swapped = RUN
                .replace_all(command, |run: &Captures| format!("run nandboot{}", if &run[1] == "0" { 1 } else { 0 }));
            new.set(key, swapped.into_owned());
        }
    }
    Ok(new)
}

/// Writes the environment the software boots with from `slot`; false when it
/// is already.
pub fn boot_first(nand: &mut dyn Nand, slot: Slot) -> Result<bool> {
    edit_environment(nand, |env| booting_first(env, slot))
}

/// The partition's blocks: (first, count).
fn blocks(name: &str) -> Result<(usize, usize)> {
    match LAYOUT.iter().find(|(n, ..)| *n == name) {
        Some(&(_, offset, size)) => Ok((offset / BLOCK, size / BLOCK)),
        None => device(format!("no partition {name}")),
    }
}

fn bad(nand: &mut dyn Nand, block: usize) -> Result<bool> {
    Ok(nand::factory_bad(&nand.read(block * PAGES_PER_BLOCK, 2)?))
}

fn good_blocks(nand: &mut dyn Nand, name: &str) -> Result<Vec<usize>> {
    let (first, count) = blocks(name)?;
    let mut good = Vec::with_capacity(count);
    for block in first..first + count {
        if !bad(nand, block)? {
            good.push(block);
        }
    }
    Ok(good)
}

/// Erases the partition's good blocks; `tick` gets each one's index and
/// their count.
pub fn erase(nand: &mut dyn Nand, name: &str, tick: &mut dyn FnMut(usize, usize)) -> Result<()> {
    let good = good_blocks(nand, name)?;
    for (index, &block) in good.iter().enumerate() {
        tick(index, good.len());
        check(nand.erase(block)?, format!("{name}: erasing block {block}"))?;
    }
    Ok(())
}

/// Writes `data` over the whole partition as nandwrite does: every good
/// block erased, the data's blocks into the good ones in order, then each
/// read back. `tick` gets the steps done and their count.
pub fn write(nand: &mut dyn Nand, name: &str, data: &[u8], tick: &mut dyn FnMut(usize, usize)) -> Result<()> {
    let good = good_blocks(nand, name)?;
    let pages = nand::encode(data);
    let chunks: Vec<&[u8]> = pages.chunks(BLOCK_RAW).collect();
    if chunks.len() > good.len() {
        return device(format!("{name}: {} bytes need {} blocks; {} are good", data.len(), chunks.len(), good.len()));
    }
    let steps = good.len() + chunks.len();
    for (index, &block) in good.iter().enumerate() {
        tick(index, steps);
        check(nand.erase(block)?, format!("{name}: erasing block {block}"))?;
        if let Some(chunk) = chunks.get(index) {
            program(nand, block * PAGES_PER_BLOCK, chunk)?;
        }
    }
    for (index, (&block, chunk)) in good.iter().zip(&chunks).enumerate() {
        tick(good.len() + index, steps);
        if !holds(&nand.read(block * PAGES_PER_BLOCK, PAGES_PER_BLOCK)?, chunk)? {
            return device(format!("{name}: block {block} reads back wrong"));
        }
    }
    log::info!("{name}: {} bytes in {} of its {} good blocks", data.len(), chunks.len(), good.len());
    Ok(())
}

/// The partition's data as nandwrite put it there: its good blocks' pages,
/// in order.
pub fn read(nand: &mut dyn Nand, name: &str) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    for block in good_blocks(nand, name)? {
        for page in nand.read(block * PAGES_PER_BLOCK, PAGES_PER_BLOCK)?.chunks(PAGE_RAW) {
            match nand::erased(page) {
                true => data.extend([0xff; nand::PAGE]),
                false => data.extend(nand::correct_page(page)?.0),
            }
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::j49::flasher::Image;
    use crate::shell::Volume;

    /// The first `blocks` blocks of a NAND, erased; unlocked as a run unlocks the flasher.
    fn nand(blocks: usize) -> Image {
        let mut image = Image::new(vec![0xff; blocks * BLOCK_RAW], "test").unwrap();
        image.unlock().unwrap();
        image
    }

    fn mark_bad(image: &mut Image, block: usize) {
        image.raw[block * BLOCK_RAW + nand::PAGE] = 0;
    }

    #[test]
    fn versions_come_from_package_and_installed_folder_names() {
        assert_eq!(version_in("Nest-Learning-Thermostat-5.9.4-5-j49.nlsw"), Some(("5.9.4-5", Device::J49)));
        assert_eq!(version_in("Nest-Learning-Thermostat-5.9.4-5-j49-0NXR.nlsw"), Some(("5.9.4-5", Device::J49)));
        assert_eq!(version_in("Nest-Learning-Thermostat-4.0.1-j49.nlsw"), Some(("4.0.1", Device::J49)));
        assert_eq!(version_in("Nest-Learning-Thermostat-4.3.3-diamond.nlsw"), Some(("4.3.3", Device::Diamond)));
        assert_eq!(
            version_in("Nest-Learning-Thermostat-5.9.4-5-diamond-0NXR.nlsw"),
            Some(("5.9.4-5", Device::Diamond))
        );
        assert_eq!(version_in("Nest-Learning-Thermostat-5.6-7-diamond3.nlsw"), None);
        assert_eq!(version_in("something.nlsw"), None);
    }

    #[test]
    fn a_package_is_of_the_generation_its_folder_names() {
        let tgz = |board: &str| {
            let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), Default::default()));
            for inside in ["Stream/spl/u-boot.img", "Stream/boot/uImage", "Image/root/root.jffs2"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(4);
                header.set_mode(0o644);
                let path = format!("Nest-Learning-Thermostat-5.9.4-5-{board}.nlsw/Contents/Installations/{inside}");
                archive.append_data(&mut header, path, &b"data"[..]).unwrap();
            }
            archive.into_inner().unwrap().finish().unwrap()
        };
        for (board, device) in [("diamond", Device::Diamond), ("j49", Device::J49)] {
            let package = Package::read(&tgz(board)).unwrap();
            assert_eq!((package.device, package.version.as_str()), (device, "5.9.4-5"));
        }
        assert!(Package::read(&tgz("diamond3")).is_err());
    }

    #[test]
    fn a_sector_past_correction_hides_only_what_it_held() {
        let mut slot = jffs2::Slot::load(vec![0xff; 20 * BLOCK_RAW]).unwrap();
        slot.make_directory(&format!("{INSTALLED}/Nest-Learning-Thermostat-4.3.3-diamond.nlsw"), 0o755).unwrap();
        let raw = slot.programmed().unwrap().raw;
        let name = b"4.3.3-diamond.nlsw";
        let at = raw.windows(name.len()).position(|bytes| bytes == name).unwrap();
        let (page, sector) = (at / PAGE_RAW * PAGE_RAW, at % PAGE_RAW / nand::SECTOR);
        let damaged = |sector: usize| {
            let mut raw = raw.clone();
            raw[page + sector * nand::SECTOR..][..64].iter_mut().for_each(|byte| *byte ^= 0xff);
            assert!(nand::correct_page(&raw[page..page + PAGE_RAW]).is_err());
            installed_version(raw).unwrap()
        };
        assert_eq!(installed_version(raw.clone()).unwrap().as_deref(), Some("4.3.3"));
        assert_eq!(damaged(3).as_deref(), Some("4.3.3"), "the name is in sector {sector}");
        assert_eq!(damaged(0), None, "the path's first directories");
    }

    #[test]
    fn settings_carry_over_only_on_an_update_from_4_5() {
        assert!(settings_carry_over(Some("4.5.1"), "5.9.4-5"));
        assert!(settings_carry_over(Some("5.8-8"), "5.9.4-5"));
        assert!(settings_carry_over(Some("5.9.4-5"), "5.9.4-5"));
        assert!(!settings_carry_over(Some("4.0.7"), "5.9.4-5"), "older than Nest updated from");
        assert!(!settings_carry_over(None, "5.9.4-5"), "unknown");
        assert!(!settings_carry_over(Some("5.9.4-5"), "4.0.1"), "a downgrade");
        assert!(!settings_carry_over(Some("5.9.4-5"), "5.8-8"), "a downgrade");
    }

    #[test]
    fn unknown_software_counts_as_older() {
        assert!(older(Some("5.9.1-6"), "5.9.4-5"));
        assert!(older(Some("4.0.1"), "5.9.4-5"));
        assert!(older(None, "5.9.4-5"));
        assert!(!older(Some("5.9.4-5"), "5.9.4-5"));
    }

    #[test]
    fn each_generations_boards_take_its_packages() {
        let env = |model: &str| Environment { generation: 0, values: vec![("nlmodel".into(), model.into())] };
        for model in ["Display-2.0", "Display-2.6", "Display-2.14", "Display-2.19"] {
            assert_eq!(check_model(&env(model)).unwrap(), Device::J49, "{model}");
        }
        for model in ["Diamond-1.4", "Diamond-1.9", "Diamond-1.10", "Diamond-1.12"] {
            assert_eq!(check_model(&env(model)).unwrap(), Device::Diamond, "{model}");
        }
        for model in ["Display-2.20", "Diamond-1.3", "Diamond-1", "Display-3.1"] {
            assert!(check_model(&env(model)).is_err(), "{model}");
        }
        assert!(check_model(&Environment { generation: 0, values: vec![] }).is_err(), "unset");
    }

    #[test]
    fn the_stock_environment_drops_unfr0zens_kernels_and_keeps_the_rest() {
        let env = Environment {
            generation: 7,
            values: vec![
                ("serial#".into(), "02AA01AB00000001".into()),
                ("addtty".into(), "setenv bootargs ${bootargs} console=ttyS0,${baudrate}".into()),
                ("bootcmd".into(), "run nandboot0acm || run nandboot0 || run nandboot1 || reset".into()),
                ("nandboot0acm".into(), "nboot.i ${loadaddr} 0 0x800000 && bootm".into()),
                ("nandboot0".into(), "nboot.i ${loadaddr} 0 0x400000 && bootm".into()),
            ],
        };
        let stock = stock_environment(&env);
        assert_eq!(
            stock.values,
            [
                ("serial#".into(), "02AA01AB00000001".into()),
                ("addtty".into(), "setenv bootargs ${bootargs} console=ttyO0,${baudrate}".into()),
                ("bootcmd".into(), "run nandboot0 || run nandboot1 || reset".into()),
                ("nandboot0".into(), "nboot.i ${loadaddr} 0 0x400000 && bootm".into()),
            ]
        );
        assert_eq!(stock_environment(&stock), stock, "stock stays");
    }

    #[test]
    fn the_slot_written_is_booted_ahead_of_the_other() {
        let env = |bootcmd: &str| Environment {
            generation: 7,
            values: vec![
                ("bootcmd".into(), bootcmd.into()),
                ("altbootcmd".into(), "run nandboot1 || run nandboot0 || run mmcboot || reset".into()),
            ],
        };
        let unit = env("run nandboot1acm || run nandboot1 || run nandboot0");
        let swapped = booting_first(&unit, Slot::Root0).unwrap();
        assert_eq!(swapped.get("bootcmd"), Some("run nandboot0 || run nandboot1"));
        assert_eq!(swapped.get("altbootcmd"), Some("run nandboot0 || run nandboot1 || run mmcboot || reset"));
        assert_eq!(booting_first(&swapped, Slot::Root0).unwrap(), swapped, "already first");
        assert_eq!(booting_first(&unit, Slot::Root1).unwrap(), stock_environment(&unit));
        assert!(booting_first(&env("run nandboot1 || reset"), Slot::Root0).is_err());
    }

    #[test]
    fn a_partition_is_written_past_its_bad_blocks_and_erased_after_the_data() {
        // spl0: blocks 2 to 13, 3 bad.
        let mut image = nand(14);
        mark_bad(&mut image, 3);
        image.raw[10 * BLOCK_RAW + 5] = 0; // an old copy's page, past the new data
        let data: Vec<u8> = (0..BLOCK + 100).map(|i| (i % 251) as u8).collect();
        let mut ticks = 0;
        write(&mut image, "spl0", &data, &mut |_, _| ticks += 1).unwrap();
        assert_eq!(ticks, 11 + 2, "11 good blocks erased and the 2 data blocks read back");
        assert!(nand::factory_bad(&image.raw[3 * BLOCK_RAW..4 * BLOCK_RAW]), "the bad block keeps its marker");
        let written = read(&mut image, "spl0").unwrap();
        assert_eq!(written[..data.len()], data[..]);
        assert!(written[data.len()..].iter().all(|&b| b == 0xff), "the rest erased");
        let block = |b: usize| nand::correct_page(&image.raw[b * BLOCK_RAW..][..PAGE_RAW]).unwrap().0;
        assert_eq!(block(2)[..8], data[..8]);
        assert_eq!(block(4)[..8], data[BLOCK..BLOCK + 8], "block 3 skipped");
        assert!(write(&mut image, "spl0", &vec![1; 12 * BLOCK], &mut |_, _| ()).is_err(), "more than fits");
        assert!(write(&mut image, "nothing", &data, &mut |_, _| ()).is_err());
    }

    #[test]
    fn erasing_leaves_bad_blocks_marked() {
        let mut image = nand(14);
        image.raw[2 * BLOCK_RAW + 9] = 0;
        mark_bad(&mut image, 5);
        erase(&mut image, "spl0", &mut |_, _| ()).unwrap();
        assert!(image.raw[2 * BLOCK_RAW..3 * BLOCK_RAW].iter().all(|&b| b == 0xff));
        assert!(nand::factory_bad(&image.raw[5 * BLOCK_RAW..6 * BLOCK_RAW]));
    }

    #[test]
    fn the_layout_must_be_nests() {
        let mut table: Vec<Partition> = std::iter::once(Partition { name: "nand0".into(), offset: 0, size: None })
            .chain(LAYOUT.iter().map(|&(name, offset, size)| Partition { name: name.into(), offset, size: Some(size) }))
            .collect();
        check_layout(&table).unwrap();
        table[10].offset += BLOCK;
        assert!(check_layout(&table).is_err());
    }

    /// The package tgz under .work/j49-packages, when there.
    fn package(version: &str) -> Option<Vec<u8>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work/j49-packages")
            .join(format!("Nest-Learning-Thermostat-{version}-j49.tgz"));
        std::fs::read(path).ok()
    }

    #[test]
    fn googles_packages_read_with_nests_layout() {
        for version in ["4.0.1", "5.9.4-5"] {
            let Some(tgz) = package(version) else {
                eprintln!("No {version} package in .work/j49-packages; skipping");
                continue;
            };
            let package = Package::read(&tgz).unwrap();
            assert_eq!(package.version, version);
            package.check().unwrap();
            assert!(package.uboot.starts_with(&[0x27, 0x05, 0x19, 0x56]) && package.root.starts_with(&[0x85, 0x19]));
        }
    }

    #[test]
    fn a_tgz_without_the_images_is_refused() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_cksum();
        builder
            .append_data(&mut header, "Nest-Learning-Thermostat-5.9.4-5-j49.nlsw/Manifest.plist", &b"abc"[..])
            .unwrap();
        let tar = builder.into_inner().unwrap();
        let mut zip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut zip, &tar).unwrap();
        assert!(Package::read(&zip.finish().unwrap()).is_err());
    }
}
