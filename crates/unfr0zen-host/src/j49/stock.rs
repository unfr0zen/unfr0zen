//! Nest's own software onto a gen 2 (unfr0zen_core::j49::stock), from a
//! unit's boot ROM: Google's package for the version, downloaded once into
//! the data directory and checked against the SHA-256 it is known by, then
//! through the flasher the whole NAND backed up, always, both slots written,
//! the user partitions erased on a factory reset (forced when the unit's
//! settings cannot carry over), the environment made stock, and the unit
//! restarted into the software. A NAND image takes the same writes.

use std::fs;
use std::path::{Path, PathBuf};

use unfr0zen_core::j49::flasher::{self, Nand};
use unfr0zen_core::j49::mtd::TableFinder;
use unfr0zen_core::j49::nand::{self as layout, BLOCK, KERNEL_TAIL, PAGES_PER_BLOCK};
use unfr0zen_core::j49::stock::{self, Package};
use unfr0zen_core::shell::sha256_hex;
use unfr0zen_core::{Device, Result, Slot};

use super::{find_unit, load_flasher_from, note, read_environment};
use crate::device::{self, CancelFlag};
use crate::flow::{failure, start_log, Config, HandBack};
use crate::nand::checksum_path;
use crate::progress::{stage, stage_with, Phase, Progress};

/// One of Google's gen 2 packages, as updates.nest.com still serves it.
pub struct Release {
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
}

/// The newest gen 2 software.
pub const LATEST: &str = "5.9.4-5";

/// Every gen 2 package known, newest first.
pub const RELEASES: [Release; 9] = [
    Release {
        version: "5.9.4-5",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.9.4-5-j49.tgz/ece235c251860db8810e5e755e6dd319/Nest-Learning-Thermostat-5.9.4-5-j49.tgz",
        sha256: "96be4f2e6d4109c46bc9d29034ceb71ceda6aa1df1030c213dded108e93a0929",
    },
    Release {
        version: "5.8-8",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.8-8-j49.tgz/e421b89809f5ba03b51d5fab979180e1/Nest-Learning-Thermostat-5.8-8-j49.tgz",
        sha256: "48ba8cedb51b6e6945e1e3286b8742038f7f531c4596b45859cc3b63e69ff901",
    },
    Release {
        version: "5.6.6-4",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.6.6-4-j49.tgz/54f503140cf7fd9dacb9a81dcd9b7ee2170af745/Nest-Learning-Thermostat-5.6.6-4-j49.tgz",
        sha256: "8ee6cd41452af01cb8a3df470fcd673275021176d6d108ea817e01ac9fb8ef94",
    },
    Release {
        version: "5.5-5",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.5-5-j49.tgz/8b88b55d4c02e3c6cbe865d7cd3efcd1/Nest-Learning-Thermostat-5.5-5-j49.tgz",
        sha256: "9586c8e45e5bdbe07fdd1c7e577e6cb20392efcc77ba2fd34379e072f22fe3f1",
    },
    Release {
        version: "5.2-6",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.2-6-j49.tgz/99d22bd3bf3cbe2bf17f72b02cf6067dbafc2b93/Nest-Learning-Thermostat-5.2-6-j49.tgz",
        sha256: "3e9e69d85803a7b4d2e3a6965cec08cf2780a3907a8ee2c898fc9b4cf175fb40",
    },
    Release {
        version: "5.1.8-3",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.1.8-3-j49.tgz/5fdcb746baab8fe833b35f8c38e61882/Nest-Learning-Thermostat-5.1.8-3-j49.tgz",
        sha256: "d482c2b2cfb89e0558c26a04e1ac36ccc77bdd5dcf235cdb05a0bafaf38bf405",
    },
    Release {
        version: "4.5.1",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-4.5.1-j49.tgz/bef33d835cb717ca820fa018ce2b7ed5/Nest-Learning-Thermostat-4.5.1-j49.tgz",
        sha256: "51e7ea2c71f86a0f2d68827f80f1a20791fb859f6fac445dd4fde4d650a4bf11",
    },
    Release {
        version: "4.0.7",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-4.0.7-j49.tgz/f51150d94a1ce5fbec15299b8b4b529a/Nest-Learning-Thermostat-4.0.7-j49.tgz",
        sha256: "24cdc651c4dd3966e09f976464dc36071c56e97837e250af12f65aafb95bde4e",
    },
    Release {
        version: "4.0.1",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-4.0.1-j49.tgz/2d98a26c4f90f45e58bc0c5860a65200/Nest-Learning-Thermostat-4.0.1-j49.tgz",
        sha256: "b79a9394525e37b2aaf15a3a8531e154cca18b3b24fc739e00295b60350ae4ff",
    },
];

/// What to install, and how.
#[derive(Clone, Debug)]
pub struct Request {
    pub version: String,
    /// Erase the user's settings, schedule and logs; forced when they cannot
    /// carry over.
    pub factory_reset: bool,
    /// Where the whole NAND is backed up first.
    pub backup: PathBuf,
}

fn release(version: &str) -> Result<&'static Release> {
    RELEASES.iter().find(|r| r.version == version).ok_or_else(|| {
        let known: Vec<&str> = RELEASES.iter().map(|r| r.version).collect();
        failure(format!("no gen 2 package {version}; known: {}", known.join(", ")))
    })
}

/// The package, from the data directory's nest-software folder, downloaded
/// there first when it is not.
fn package(data_dir: &Path, version: &str) -> Result<Package> {
    let release = release(version)?;
    let dir = data_dir.join("nest-software");
    let path = dir.join(release.url.rsplit('/').next().unwrap_or("package.tgz"));
    let kept = fs::read(&path).ok().filter(|data| sha256_hex(data) == release.sha256);
    let data = match kept {
        Some(data) => data,
        None => {
            fs::create_dir_all(&dir).map_err(|e| failure(format!("{}: {e}", dir.display())))?;
            let partial = path.with_extension("part");
            let file = fs::File::create(&partial).map_err(|e| failure(format!("{}: {e}", partial.display())))?;
            self_update::Download::from_url(release.url)
                .download_to(file)
                .map_err(|e| failure(format!("downloading {version} from updates.nest.com: {e}")))?;
            let data = fs::read(&partial)?;
            if sha256_hex(&data) != release.sha256 {
                let _ = fs::remove_file(&partial);
                return Err(failure(format!("the {version} package downloaded is not Google's (SHA-256 differs)")));
            }
            fs::rename(&partial, &path)?;
            data
        }
    };
    let package = Package::read(&data)?;
    package.check()?;
    Ok(package)
}

/// The partition table of the kernel in the slot's boot partition.
fn unit_table(nand: &mut dyn Nand, slot: Slot) -> Result<Option<Vec<unfr0zen_core::j49::mtd::Partition>>> {
    let start = layout::boot_partition(slot).0 / BLOCK;
    let mut finder = TableFinder::default();
    for block in start..start + KERNEL_TAIL / BLOCK {
        finder.block(&nand.read(block * PAGES_PER_BLOCK, PAGES_PER_BLOCK)?);
    }
    Ok(finder.into_table())
}

/// The installed version, as the slot of `source` (the unit, or its backup) records it.
fn installed(source: &mut dyn Nand, slot: Slot) -> Result<Option<String>> {
    let (offset, length) = layout::slot_partition(slot);
    stock::installed_version(source.read(offset / layout::PAGE, length / layout::PAGE)?)
}

/// A step's ticks as the transfer of its blocks.
fn ticker(progress: &mut dyn Progress) -> impl FnMut(usize, usize) + '_ {
    move |done, total| progress.transfer((done * BLOCK) as u64, BLOCK as u64, (total * BLOCK) as u64)
}

/// Everything the unit's NAND takes; `source` is where the installed
/// version is read (the backup, for a unit). The status line.
fn install(
    progress: &mut dyn Progress,
    nand: &mut dyn Nand,
    source: &mut dyn Nand,
    package: &Package,
    factory_reset: bool,
) -> Result<String> {
    progress.phase(Phase::Check);
    let env = stage(progress, "Read the U-Boot environment", || read_environment(nand))?;
    stock::check_model(&env)?;
    note(progress, &format!("Board: {}", env.get("nlmodel").unwrap_or_default()));
    let booted = env.boot_order().map(|order| order[0]).unwrap_or(Slot::Root0);
    let table =
        stage(progress, &format!("Read the partition table of {booted}'s kernel"), || unit_table(nand, booted))?;
    match table {
        Some(table) => stock::check_layout(&table)?,
        None => return Err(failure(format!("{booted}'s kernel has no partition table to check the NAND's against"))),
    }
    let version = stage(progress, &format!("Read the software version in {booted}"), || installed(source, booted))?;
    note(progress, &format!("Installed software: {}", version.as_deref().unwrap_or("unknown")));
    let carry_over = stock::settings_carry_over(version.as_deref(), &package.version);
    let reset = factory_reset || !carry_over;
    if reset && !factory_reset {
        note(
            progress,
            &format!(
                "Factory reset: settings from {} do not carry over to {}",
                version.as_deref().unwrap_or("unknown software"),
                package.version
            ),
        );
    }
    progress.phase(Phase::SetUp);
    nand.unlock()?;
    // The slot not booted first: until the other is written, the unit still
    // boots one whole slot.
    let other = if booted == Slot::Root0 { Slot::Root1 } else { Slot::Root0 };
    for slot in [other, booted] {
        let n = slot.number();
        for (name, data, what) in [
            (format!("spl{n}"), &package.uboot, "U-Boot"),
            (format!("boot{n}"), &package.kernel, "kernel"),
            (format!("root{n}"), &package.root, "root"),
        ] {
            stage_with(progress, &format!("Write {} {what} to {name}", package.version), |progress| {
                stock::write(nand, &name, data, &mut ticker(progress))
            })?;
        }
    }
    if reset {
        for name in stock::USER_DATA {
            stage_with(progress, &format!("Erase {name}"), |progress| stock::erase(nand, name, &mut ticker(progress)))?;
        }
    }
    let changed = stage(progress, "Make the U-Boot environment stock", || stock::restore_environment(nand))?;
    note(progress, if changed { "U-Boot environment updated" } else { "U-Boot environment already stock" });
    Ok(format!("Nest {} installed{}", package.version, if reset { ", factory reset" } else { "" }))
}

/// Installs the request's software on the unit on USB. The status line.
pub fn run(config: &Config, request: &Request, progress: &mut dyn Progress, cancel: &CancelFlag) -> Result<String> {
    if request.backup.exists() {
        return Err(failure(format!("{} exists", request.backup.display())));
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut hand_back = HandBack(vec![start_log(progress, &stamp)?]);
    // Before the boot ROM is asked for: it waits on USB for seconds only.
    let package = stage(progress, &format!("Get Nest software {}", request.version), || {
        package(&config.data_dir, &request.version)
    })?;
    progress.phase(Phase::DownloadMode);
    let unit = device::detect(progress, config.wait_usb, config.omap.or(Some(Device::J49)), cancel)?;
    if unit.device != Device::J49 {
        return Err(failure(format!("Nest's gen 2 software is for a gen 2; the unit is a {}", unit.device.name())));
    }
    let usb = unit.device;
    let (port, _) = find_unit(progress, config.wait_usb, unit, cancel)?;
    progress.phase(Phase::Recovery);
    let (_, mut flasher) =
        load_flasher_from(progress, "Load the NAND flasher over USB", usb, &port, &[], config.wait_usb, cancel)?;
    note(progress, &format!("NAND: {}", flasher.chip()));
    let result = (|| -> Result<String> {
        progress.phase(Phase::Backup);
        let line = super::nand::back_up_whole(&mut flasher, progress, &request.backup, &mut hand_back)?;
        progress.status(&line);
        let mut backup = flasher::Image::new(fs::read(&request.backup)?, "backup")?;
        install(progress, &mut flasher, &mut backup, &package, request.factory_reset)
    })();
    progress.phase(Phase::Restart);
    let reset = stage(progress, "Restart the unit", || flasher.reset());
    let line = result?;
    reset?;
    Ok(line)
}

/// The same writes into a raw NAND image (2112-byte pages), in place, its
/// SHA-256 written beside it for a restore. The status line.
pub fn run_image(config: &Config, request: &Request, image: &Path, progress: &mut dyn Progress) -> Result<String> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let _hand_back = HandBack(vec![start_log(progress, &stamp)?]);
    let package = stage(progress, &format!("Get Nest software {}", request.version), || {
        package(&config.data_dir, &request.version)
    })?;
    let name = image.display().to_string();
    let mut nand = flasher::Image::new(fs::read(image).map_err(|e| failure(format!("{name}: {e}")))?, &name)?;
    let mut source = flasher::Image::new(nand.raw.clone(), &name)?;
    let line = install(progress, &mut nand, &mut source, &package, request.factory_reset)?;
    fs::write(image, &nand.raw).map_err(|e| failure(format!("{name}: {e}")))?;
    let file_name = image.file_name().unwrap_or_default().to_string_lossy();
    fs::write(checksum_path(image), format!("{}  {file_name}\n", sha256_hex(&nand.raw)))?;
    Ok(format!("{line}, in {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_release_is_a_gen_2_package_with_a_sha256() {
        assert_eq!(RELEASES[0].version, LATEST);
        for release in &RELEASES {
            assert!(release.url.ends_with(&format!("Nest-Learning-Thermostat-{}-j49.tgz", release.version)));
            assert!(release.sha256.len() == 64 && release.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        assert!(super::release("3.0").is_err());
    }
}
