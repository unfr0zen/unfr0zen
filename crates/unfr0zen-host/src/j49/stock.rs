//! Nest's own software onto a gen 1 or gen 2 (unfr0zen_core::j49::stock), from a
//! unit's boot ROM: Google's package for the version, downloaded once into
//! the data directory and checked against the SHA-256 it is known by, then
//! through the flasher the whole NAND backed up, always, both slots written,
//! the user partitions erased on a factory reset (forced when the unit's
//! settings cannot carry over), the environment made stock, and the unit
//! restarted into the software. A NAND image takes the same writes.

use std::fs;
use std::path::{Path, PathBuf};

use unfr0zen_core::j49::flasher::{self, Nand};
use unfr0zen_core::j49::kernel;
use unfr0zen_core::j49::mtd::TableFinder;
use unfr0zen_core::j49::nand::{self as layout, Environment, BLOCK, KERNEL_TAIL, PAGES_PER_BLOCK};
use unfr0zen_core::j49::stock::{self, Package};
use unfr0zen_core::shell::sha256_hex;
use unfr0zen_core::{Device, Result, Slot};

use super::{find_unit, load_flasher_from, note, read_environment};
use crate::device::{self, CancelFlag};
use crate::flow::{failure, start_log, Config, HandBack};
use crate::nand::checksum_path;
use crate::progress::{stage, stage_with, Phase, Progress};

/// One of Google's gen 1 and gen 2 packages, as updates.nest.com still
/// serves it.
pub struct Release {
    pub device: Device,
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
}

/// The newest software, of both generations.
pub const LATEST: &str = "5.9.4-5";
/// The oldest software the setup is verified on; before it, a setup
/// installs the newest first or stops.
pub const OLDEST_SUPPORTED: &str = "5.9.1-6";

/// Each package's kernel (Stream/boot/uImage) by its SHA-256: the version of
/// a slot whose root records none, as one written from a package does. Nest
/// built the gen 1's 5.9.4-5 twice: units it updated can run the earlier one.
const KERNELS: [(Device, &str, &str); 11] = [
    (Device::Diamond, "5.9.4-5", "f4e0c03ad501ebc2c4ec39416a1b8d56a26a110fe7439776b98e6449ce736938"),
    (Device::Diamond, "5.9.4-5", "3354a6207f873783e5200b45f7ad549e98ed2b1b881595574e88a34b11feba9f"),
    (Device::J49, "5.9.4-5", "bb5f1f92a9eaa336c6543ce210ef85423baf1dd16578808a8c9bfaf489b8e779"),
    (Device::J49, "5.8-8", "3ecdbdc7f0ce9458dd65520d0f58dc5e380b55b1c6228b73ac15dc982d30b042"),
    (Device::J49, "5.6.6-4", "5d4f6208337c1f2a1241e71224d3717f5bb66ee782c771933a19f4ebfdb160e3"),
    (Device::J49, "5.5-5", "9ab5e7fb8beb05aaf9393da769c86dc4fcafe8bb40d75650aedf680a459ca7a8"),
    (Device::J49, "5.2-6", "44d9f5ea08446e6c49e733f336aafd081df4fbfe4ab4146618fd77a18935a2da"),
    (Device::J49, "5.1.8-3", "3c41b09821bd87ed77e5648ca138f3b1ef0e48f710266a4e476e30d8eea5ff38"),
    (Device::J49, "4.5.1", "276bccdd385b832ea8e15a4033ef726b5f24bded38545ec549d56f81676289ed"),
    (Device::J49, "4.0.7", "9f98cd7593a3dc24fe3b95eecb8e956853d1dfc74a108ec2a0ca74a792bc019b"),
    (Device::J49, "4.0.1", "d6ecc2b7407ec20223b674f106b6df687f79b04427a133499e419784c16c137c"),
];

/// The packages, each generation's newest first.
pub const RELEASES: [Release; 10] = [
    Release {
        device: Device::Diamond,
        version: "5.9.4-5",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.9.4-5-diamond.tgz/9da9264cbe73396ed0b1d92146d2c2dd/Nest-Learning-Thermostat-5.9.4-5-diamond.tgz",
        sha256: "3e917a8bf4dee34fb79d35917cb8ad07602957ad92a1b7c2b170e4f5a8d2ba6e",
    },
    Release {
        device: Device::J49,
        version: "5.9.4-5",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.9.4-5-j49.tgz/ece235c251860db8810e5e755e6dd319/Nest-Learning-Thermostat-5.9.4-5-j49.tgz",
        sha256: "96be4f2e6d4109c46bc9d29034ceb71ceda6aa1df1030c213dded108e93a0929",
    },
    Release {
        device: Device::J49,
        version: "5.8-8",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.8-8-j49.tgz/e421b89809f5ba03b51d5fab979180e1/Nest-Learning-Thermostat-5.8-8-j49.tgz",
        sha256: "48ba8cedb51b6e6945e1e3286b8742038f7f531c4596b45859cc3b63e69ff901",
    },
    Release {
        device: Device::J49,
        version: "5.6.6-4",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.6.6-4-j49.tgz/54f503140cf7fd9dacb9a81dcd9b7ee2170af745/Nest-Learning-Thermostat-5.6.6-4-j49.tgz",
        sha256: "8ee6cd41452af01cb8a3df470fcd673275021176d6d108ea817e01ac9fb8ef94",
    },
    Release {
        device: Device::J49,
        version: "5.5-5",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.5-5-j49.tgz/8b88b55d4c02e3c6cbe865d7cd3efcd1/Nest-Learning-Thermostat-5.5-5-j49.tgz",
        sha256: "9586c8e45e5bdbe07fdd1c7e577e6cb20392efcc77ba2fd34379e072f22fe3f1",
    },
    Release {
        device: Device::J49,
        version: "5.2-6",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.2-6-j49.tgz/99d22bd3bf3cbe2bf17f72b02cf6067dbafc2b93/Nest-Learning-Thermostat-5.2-6-j49.tgz",
        sha256: "3e9e69d85803a7b4d2e3a6965cec08cf2780a3907a8ee2c898fc9b4cf175fb40",
    },
    Release {
        device: Device::J49,
        version: "5.1.8-3",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-5.1.8-3-j49.tgz/5fdcb746baab8fe833b35f8c38e61882/Nest-Learning-Thermostat-5.1.8-3-j49.tgz",
        sha256: "d482c2b2cfb89e0558c26a04e1ac36ccc77bdd5dcf235cdb05a0bafaf38bf405",
    },
    Release {
        device: Device::J49,
        version: "4.5.1",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-4.5.1-j49.tgz/bef33d835cb717ca820fa018ce2b7ed5/Nest-Learning-Thermostat-4.5.1-j49.tgz",
        sha256: "51e7ea2c71f86a0f2d68827f80f1a20791fb859f6fac445dd4fde4d650a4bf11",
    },
    Release {
        device: Device::J49,
        version: "4.0.7",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-4.0.7-j49.tgz/f51150d94a1ce5fbec15299b8b4b529a/Nest-Learning-Thermostat-4.0.7-j49.tgz",
        sha256: "24cdc651c4dd3966e09f976464dc36071c56e97837e250af12f65aafb95bde4e",
    },
    Release {
        device: Device::J49,
        version: "4.0.1",
        url: "http://updates.nest.com/system/Nest-Learning-Thermostat-4.0.1-j49.tgz/2d98a26c4f90f45e58bc0c5860a65200/Nest-Learning-Thermostat-4.0.1-j49.tgz",
        sha256: "b79a9394525e37b2aaf15a3a8531e154cca18b3b24fc739e00295b60350ae4ff",
    },
];

/// What a setup tells the person before it offers the newest software first.
#[derive(Clone, Debug)]
pub struct Outdated {
    /// The unit's software, as Nest's updater recorded it; None when it did not.
    pub installed: Option<String>,
    pub latest: &'static str,
    /// The update erases the unit's settings: they do not carry over.
    pub factory_reset: bool,
}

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

fn release(device: Device, version: &str) -> Result<&'static Release> {
    let of_device = || RELEASES.iter().filter(|r| r.device == device);
    of_device().find(|r| r.version == version).ok_or_else(|| {
        let known: Vec<&str> = of_device().map(|r| r.version).collect();
        failure(format!("no {} package {version}; known: {}", device.name(), known.join(", ")))
    })
}

/// The generation's package, from the data directory's nest-software folder,
/// downloaded there first when it is not.
fn package(data_dir: &Path, device: Device, version: &str) -> Result<Package> {
    let release = release(device, version)?;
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

/// The board the environment names, which one of Nest's packages applies to;
/// refuses one that is not the generation the run was asked for.
fn board(config: &Config, env: &Environment) -> Result<Device> {
    let device = stock::check_model(env)?;
    match config.omap {
        Some(wanted) if wanted != device => Err(failure(format!(
            "--device is {}, but the NAND's nlmodel is {}'s; nothing was written",
            wanted.name(),
            device.name()
        ))),
        _ => Ok(device),
    }
}

/// The request's package, for the board the NAND's environment names.
fn requested(progress: &mut dyn Progress, config: &Config, request: &Request, nand: &mut dyn Nand) -> Result<Package> {
    let device = board(config, &read_environment(nand)?)?;
    stage(progress, &format!("Get Nest software {}", request.version), || {
        package(&config.data_dir, device, &request.version)
    })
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

/// The installed version in the slot of `source` (the unit, or its
/// backup): as its root records it, else by its kernel.
fn installed(source: &mut dyn Nand, slot: Slot) -> Result<Option<String>> {
    let (offset, length) = layout::slot_partition(slot);
    if let Some(version) = stock::installed_version(source.read(offset / layout::PAGE, length / layout::PAGE)?)? {
        return Ok(Some(version));
    }
    let Some(kernel) = kernel::read(source, slot, false)? else { return Ok(None) };
    let sha = sha256_hex(&kernel);
    Ok(KERNELS.iter().find(|(.., known)| *known == sha).map(|(_, version, _)| version.to_string()))
}

/// The version in the slot of `source`: the unit, or its backup.
fn slot_version(progress: &mut dyn Progress, source: &mut dyn Nand, slot: Slot) -> Result<Option<String>> {
    stage(progress, &format!("Read the software version in {slot}"), || installed(source, slot))
}

/// The slot the unit boots: its version decides whether the settings are
/// kept, and it is the last one written.
fn booted(env: &Environment) -> Result<Slot> {
    match env.boot_order() {
        Ok(order) => Ok(order[0]),
        Err(error) => Err(failure(format!("{error}; nothing was written"))),
    }
}

/// A step's ticks as the transfer of its blocks.
fn ticker(progress: &mut dyn Progress) -> impl FnMut(usize, usize) + '_ {
    move |done, total| progress.transfer((done * BLOCK) as u64, BLOCK as u64, (total * BLOCK) as u64)
}

/// Everything the unit's NAND takes; `version` is the installed one,
/// None when unknown. `standalone`:
/// its own run, with its own phases; else inside a setup's Upgrade. The
/// status line.
fn install(
    progress: &mut dyn Progress,
    nand: &mut dyn Nand,
    version: Option<String>,
    package: &Package,
    factory_reset: bool,
    standalone: bool,
) -> Result<String> {
    if standalone {
        progress.phase(Phase::Check);
    }
    let env = stage(progress, "Read the U-Boot environment", || read_environment(nand))?;
    let device = stock::check_model(&env)?;
    if package.device != device {
        return Err(failure(format!(
            "the package is for a {}; the unit is a {}",
            package.device.name(),
            device.name()
        )));
    }
    note(progress, &format!("Board: {}", env.get("nlmodel").unwrap_or_default()));
    let booted = booted(&env)?;
    let table =
        stage(progress, &format!("Read the partition table of {booted}'s kernel"), || unit_table(nand, booted))?;
    match table {
        Some(table) => stock::check_layout(&table)?,
        None => return Err(failure(format!("{booted}'s kernel has no partition table to check the NAND's against"))),
    }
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
    kernel::check_switch(nand).map_err(|error| failure(format!("{error}; nothing was written")))?;
    if standalone {
        progress.phase(Phase::SetUp);
    }
    nand.unlock()?;
    // An interrupted run leaves a unit that boots: the slot it boots is not
    // written until the other holds the software and is booted in its place.
    let other = if booted == Slot::Root0 { Slot::Root1 } else { Slot::Root0 };
    let write_slot = |nand: &mut dyn Nand, progress: &mut dyn Progress, slot: Slot| -> Result<()> {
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
        Ok(())
    };
    write_slot(nand, progress, other)?;
    // Before the software boots with settings it cannot take.
    if reset {
        for name in stock::USER_DATA {
            stage_with(progress, &format!("Erase {name}"), |progress| stock::erase(nand, name, &mut ticker(progress)))?;
        }
    }
    stage(progress, &format!("Have U-Boot boot {other} first"), || stock::boot_first(nand, other))?;
    write_slot(nand, progress, booted)?;
    Ok(format!("Nest {} installed{}", package.version, if reset { ", factory reset" } else { "" }))
}

/// In a setup's flasher session, before the setup: when the unit's software
/// is older than the setup supports, or unknown, the newest written first if
/// `offer` takes it, with no backup of its own (the setup's is the one);
/// refused, the run stops.
/// Whether it was written.
pub(super) fn update_first(
    config: &Config,
    progress: &mut dyn Progress,
    flasher: &mut dyn Nand,
    backup: Option<&Path>,
    offer: &mut dyn FnMut(&Outdated) -> bool,
) -> Result<bool> {
    let env = read_environment(flasher)?;
    if stock::check_model(&env).is_err() {
        return Ok(false);
    }
    // The setup refuses such an order later: before the update, not after.
    let slot = booted(&env)?;
    let installed = match backup {
        Some(path) => slot_version(progress, &mut flasher::Image::new(fs::read(path)?, "backup")?, slot)?,
        None => slot_version(progress, flasher, slot)?,
    };
    if !stock::older(installed.as_deref(), OLDEST_SUPPORTED) {
        return Ok(false);
    }
    let device = board(config, &env)?;
    let factory_reset = !stock::settings_carry_over(installed.as_deref(), LATEST);
    let outdated = Outdated { installed, latest: LATEST, factory_reset };
    let shown = outdated.installed.clone().unwrap_or_else(|| "unknown".into());
    if !offer(&outdated) {
        return Err(failure(format!(
            "Nest software {shown} is too old for the setup (it needs {OLDEST_SUPPORTED} or later); nothing was written"
        )));
    }
    note(progress, &format!("Nest software {shown}: updating to {LATEST} first"));
    let package =
        stage(progress, &format!("Get Nest software {LATEST}"), || package(&config.data_dir, device, LATEST))?;
    progress.phase(Phase::Upgrade);
    let line = install(progress, flasher, outdated.installed, &package, false, false)?;
    progress.status(&line);
    Ok(true)
}

/// Installs the request's software on the unit on USB. The status line.
pub fn run(config: &Config, request: &Request, progress: &mut dyn Progress, cancel: &CancelFlag) -> Result<String> {
    if request.backup.exists() {
        return Err(failure(format!("{} exists", request.backup.display())));
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut hand_back = HandBack(vec![start_log(progress, &stamp)?]);
    progress.phase(Phase::DownloadMode);
    let unit = device::detect(progress, config.wait_usb, config.omap, cancel)?;
    if !matches!(unit.device, Device::Diamond | Device::J49) {
        return Err(failure(format!(
            "this installs Nest's gen 1 and gen 2 software; the unit is a {}",
            unit.device.name()
        )));
    }
    let usb = unit.device;
    let (port, _) = find_unit(progress, config.wait_usb, unit, cancel)?;
    progress.phase(Phase::Recovery);
    let (_, mut flasher) =
        load_flasher_from(progress, "Load the NAND flasher over USB", usb, &port, &[], config.wait_usb, cancel)?;
    note(progress, &format!("NAND: {}", flasher.chip()));
    let result = (|| -> Result<String> {
        let package = requested(progress, config, request, &mut flasher)?;
        let slot = booted(&read_environment(&mut flasher)?)?;
        progress.phase(Phase::Backup);
        let line = super::nand::back_up_whole(&mut flasher, progress, &request.backup, &mut hand_back)?;
        progress.status(&line);
        let version = slot_version(progress, &mut flasher::Image::new(fs::read(&request.backup)?, "backup")?, slot)?;
        install(progress, &mut flasher, version, &package, request.factory_reset, true)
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
    let name = image.display().to_string();
    let mut nand = flasher::Image::new(fs::read(image).map_err(|e| failure(format!("{name}: {e}")))?, &name)?;
    let package = requested(progress, config, request, &mut nand)?;
    let version = {
        let slot = booted(&read_environment(&mut nand)?)?;
        slot_version(progress, &mut nand, slot)?
    };
    let line = install(progress, &mut nand, version, &package, request.factory_reset, true)?;
    fs::write(image, &nand.raw).map_err(|e| failure(format!("{name}: {e}")))?;
    let file_name = image.file_name().unwrap_or_default().to_string_lossy();
    fs::write(checksum_path(image), format!("{}  {file_name}\n", sha256_hex(&nand.raw)))?;
    Ok(format!("{line}, in {name}"))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::Duration;

    use unfr0zen_core::j49::jffs2;
    use unfr0zen_core::shell::Volume;

    use super::*;

    struct Silent;
    impl Progress for Silent {
        fn begin(&mut self, _: &str) {}
        fn end(&mut self, _: &str, _: Duration, _: bool) {}
        fn status(&mut self, _: &str) {}
        fn waiting(&mut self, _: &str) {}
    }

    fn config(omap: Option<Device>) -> Config {
        Config {
            options: Default::default(),
            omap,
            wait_usb: Duration::ZERO,
            wait_shell: Duration::ZERO,
            work_dir: PathBuf::new(),
            data_dir: PathBuf::new(),
        }
    }

    /// A NAND through root0, which it boots first, holding the installed
    /// image Nest's updater names `image`.
    fn unit(nlmodel: &str, bootcmd: &str, image: &str) -> flasher::Image {
        let raw = |offset: usize| offset / layout::PAGE * layout::PAGE_RAW;
        let (root, size) = layout::slot_partition(Slot::Root0);
        let mut nand = vec![0xff; raw(root + size)];
        let values = vec![
            ("nlmodel".into(), nlmodel.into()),
            ("bootcmd".into(), bootcmd.into()),
            ("nandboot0".into(), "nboot.i ${loadaddr} 0 0x400000 && bootm ${loadaddr}".into()),
            ("nandboot1".into(), "nboot.i ${loadaddr} 0 0x3A00000 && bootm ${loadaddr}".into()),
        ];
        let env = layout::encode(&Environment { generation: 1, values }.to_bytes().unwrap());
        for offset in layout::ENV_COPIES {
            nand[raw(offset)..][..env.len()].copy_from_slice(&env);
        }
        let mut slot = jffs2::Slot::load(vec![0xff; raw(size)]).unwrap();
        slot.make_directory(&format!("var/nestlabs/osm/images/current/{image}.nlsw"), 0o755).unwrap();
        nand[raw(root)..].copy_from_slice(&slot.programmed().unwrap().raw);
        flasher::Image::new(nand, "test").unwrap()
    }

    const BOOTCMD: &str = "run nandboot0 || run nandboot1";

    /// What a refused offer said, or None without one; the NAND is unchanged.
    fn offered(mut nand: flasher::Image, omap: Option<Device>) -> (Option<Outdated>, Result<bool>) {
        let before = nand.raw.clone();
        let mut said = None;
        let result = update_first(&config(omap), &mut Silent, &mut nand, None, &mut |outdated| {
            said = Some(outdated.clone());
            false
        });
        assert!(nand.raw == before, "nothing is written unless the offer is taken");
        (said, result)
    }

    #[test]
    fn an_outdated_unit_of_either_generation_is_offered_the_newest_and_stops_when_refused() {
        for (nlmodel, image, version, factory_reset) in [
            ("Diamond-1.10", "Nest-Learning-Thermostat-4.3.3-diamond", "4.3.3", true),
            ("Diamond-1.10", "Nest-Learning-Thermostat-5.6-7-diamond-0NXR", "5.6-7", false),
            ("Display-2.6", "Nest-Learning-Thermostat-4.0.7-j49", "4.0.7", true),
            ("Display-2.6", "Nest-Learning-Thermostat-5.8-8-j49", "5.8-8", false),
        ] {
            let (said, result) = offered(unit(nlmodel, BOOTCMD, image), None);
            let said = said.unwrap();
            assert_eq!((said.installed.as_deref(), said.factory_reset), (Some(version), factory_reset), "{image}");
            assert!(result.unwrap_err().to_string().contains("too old"), "{image}");
        }
        let (said, result) = offered(unit("Diamond-1.10", BOOTCMD, "another-image"), None);
        assert!(said.is_some_and(|said| said.installed.is_none() && said.factory_reset) && result.is_err());
    }

    #[test]
    fn software_the_setup_takes_and_boards_without_a_package_get_no_offer() {
        for (nlmodel, image) in [
            ("Diamond-1.10", "Nest-Learning-Thermostat-5.9.4-5-diamond-0NXR"),
            ("Diamond-1.10", "Nest-Learning-Thermostat-5.9.1-6-diamond"),
            ("Display-2.6", "Nest-Learning-Thermostat-5.9.1-6-j49"),
            ("Diamond-1.3", "Nest-Learning-Thermostat-4.0.1-diamond"),
        ] {
            let (said, result) = offered(unit(nlmodel, BOOTCMD, image), None);
            assert!(said.is_none() && !result.unwrap(), "{nlmodel} {image}");
        }
    }

    /// A kernel's uImage with Nest's partition table.
    fn uimage() -> Vec<u8> {
        const LOAD: u32 = 0x8000_8000;
        const LINKED: u32 = 0xc000_8000;
        let (table, row) = (4096, 32);
        let names = table + (stock::LAYOUT.len() + 1) * row;
        let (mut kernel, mut text) = (vec![0x11u8; table], Vec::new());
        for (name, offset, size) in stock::LAYOUT {
            kernel.extend((LINKED + (names + text.len()) as u32).to_le_bytes());
            kernel.extend([0; 4]);
            kernel.extend((size as u64).to_le_bytes());
            kernel.extend((offset as u64).to_le_bytes());
            kernel.extend([0; 8]);
            text.extend(name.bytes().chain([0]));
        }
        kernel.extend(vec![0; row]);
        kernel.extend(text);
        let mut zip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        zip.write_all(&kernel).unwrap();
        let kernel = zip.finish().unwrap();
        let mut image = vec![0; 64];
        image[..4].copy_from_slice(&[0x27, 0x05, 0x19, 0x56]);
        image[12..16].copy_from_slice(&(kernel.len() as u32).to_be_bytes());
        image[16..20].copy_from_slice(&LOAD.to_be_bytes());
        image.extend(kernel);
        image
    }

    /// A NAND that refuses writes to the slot its environment boots first,
    /// and has the unit's user data erased by the time that slot changes.
    struct Watched {
        image: flasher::Image,
        first: Slot,
        environment_written: bool,
        user_data_erased: usize,
        erased_when_changed: Option<usize>,
    }

    impl Watched {
        fn touch(&mut self, block: usize, erase: bool) {
            let at = block * BLOCK;
            let (name, ..) =
                stock::LAYOUT.iter().find(|(_, start, size)| (*start..start + size).contains(&at)).unwrap();
            if name.starts_with("env") {
                self.environment_written = true;
                return;
            }
            if std::mem::take(&mut self.environment_written) {
                let first = read_environment(&mut self.image).unwrap().boot_order().unwrap()[0];
                if first != self.first {
                    self.erased_when_changed = Some(self.user_data_erased);
                }
                self.first = first;
            }
            let n = self.first.number();
            assert!(*name != format!("boot{n}") && *name != format!("root{n}"), "{name} is booted first");
            self.user_data_erased += usize::from(erase && stock::USER_DATA.contains(name));
        }
    }

    impl Nand for Watched {
        fn read(&mut self, first: usize, count: usize) -> unfr0zen_core::Result<Vec<u8>> {
            self.image.read(first, count)
        }
        fn program(&mut self, page: usize, raw: &[u8]) -> unfr0zen_core::Result<u32> {
            self.touch(page / PAGES_PER_BLOCK, false);
            self.image.program(page, raw)
        }
        fn erase(&mut self, block: usize) -> unfr0zen_core::Result<u32> {
            self.touch(block, true);
            self.image.erase(block)
        }
        fn unlock(&mut self) -> unfr0zen_core::Result<()> {
            self.image.unlock()
        }
        fn reset(&mut self) -> unfr0zen_core::Result<()> {
            Ok(())
        }
        fn chip(&self) -> &str {
            "watched"
        }
        fn size(&self) -> u64 {
            self.image.size()
        }
    }

    #[test]
    fn an_install_never_writes_the_slot_the_unit_would_boot() {
        let raw = |offset: usize| offset / layout::PAGE * layout::PAGE_RAW;
        let mut image = unit("Diamond-1.10", BOOTCMD, "Nest-Learning-Thermostat-4.3.3-diamond");
        let &(_, start, size) = stock::LAYOUT.last().unwrap();
        image.raw.resize(raw(start + size), 0xff);
        let pages = layout::encode(&uimage());
        image.raw[raw(layout::boot_partition(Slot::Root0).0)..][..pages.len()].copy_from_slice(&pages);
        let package = Package {
            device: Device::Diamond,
            version: LATEST.into(),
            uboot: vec![1; 5000],
            kernel: uimage(),
            root: vec![2; 5000],
        };
        let mut nand = Watched {
            image,
            first: Slot::Root0,
            environment_written: false,
            user_data_erased: 0,
            erased_when_changed: None,
        };
        let user_data: usize = stock::LAYOUT
            .iter()
            .filter(|(name, ..)| stock::USER_DATA.contains(name))
            .map(|(.., size)| size / BLOCK)
            .sum();
        // A copy that cannot be written stops the install, not the switch.
        let marker = raw(layout::ENV_COPIES[0]) + layout::PAGE;
        let before = nand.image.raw[marker];
        nand.image.raw[marker] = 0;
        let bad = raw(layout::ENV_COPIES[1]) + layout::PAGE;
        nand.image.raw[bad] = 0;
        let error = install(&mut Silent, &mut nand, None, &package, true, false).unwrap_err().to_string();
        assert!(error.contains("nothing was written") && nand.user_data_erased == 0, "{error}");
        nand.image.raw[marker] = before;
        nand.image.raw[bad] = 0xff;
        for (version, first, erased) in [("4.3.3", Slot::Root1, user_data), (LATEST, Slot::Root0, 0)] {
            nand.user_data_erased = 0;
            install(&mut Silent, &mut nand, Some(version.into()), &package, false, false).unwrap();
            assert_eq!(nand.first, first, "over {version}");
            assert_eq!(nand.erased_when_changed, Some(erased), "over {version}");
            for n in [0, 1] {
                assert!(stock::read(&mut nand, &format!("boot{n}")).unwrap().starts_with(&package.kernel));
                assert!(stock::read(&mut nand, &format!("root{n}")).unwrap().starts_with(&package.root));
            }
        }
    }

    #[test]
    fn a_bootcmd_that_does_not_boot_both_slots_is_refused() {
        let env = |bootcmd: &str| Environment { generation: 1, values: vec![("bootcmd".into(), bootcmd.into())] };
        assert_eq!(booted(&env("run nandboot1 || run nandboot0")).unwrap(), Slot::Root1);
        assert!(booted(&env("run nandboot1 || reset")).unwrap_err().to_string().contains("nothing was written"));
    }

    #[test]
    fn a_backup_gives_the_version_of_the_slot_the_unit_boots() {
        let image = "Nest-Learning-Thermostat-5.9.4-5-diamond";
        let path = std::env::temp_dir().join(format!("unfr0zen-j49-stale-{}.bin", std::process::id()));
        fs::write(&path, unit("Diamond-1.10", "run nandboot1 || run nandboot0", image).raw).unwrap();
        let mut nand = unit("Diamond-1.10", BOOTCMD, image);
        let result = update_first(&config(None), &mut Silent, &mut nand, Some(&path), &mut |_| panic!("offered"));
        fs::remove_file(&path).unwrap();
        assert!(!result.unwrap());
    }

    #[test]
    fn another_generation_asked_for_or_one_slot_booted_stops_before_the_offer() {
        let image = "Nest-Learning-Thermostat-4.3.3-diamond";
        let (said, result) = offered(unit("Diamond-1.10", BOOTCMD, image), Some(Device::J49));
        assert!(said.is_none() && result.unwrap_err().to_string().contains("--device is j49"));
        let (said, _) = offered(unit("Diamond-1.10", BOOTCMD, image), Some(Device::Diamond));
        assert!(said.is_some());
        let (said, result) = offered(unit("Diamond-1.10", "run nandboot1 || reset", image), None);
        assert!(said.is_none() && result.is_err());
    }

    #[test]
    fn every_release_has_its_kernel_known() {
        for release in &RELEASES {
            assert!(KERNELS
                .iter()
                .any(|(device, version, _)| (*device, *version) == (release.device, release.version)));
        }
    }

    #[test]
    fn every_release_is_its_generations_package_with_a_sha256() {
        for release in &RELEASES {
            let board = if release.device == Device::Diamond { "diamond" } else { "j49" };
            assert!(release.url.ends_with(&format!("Nest-Learning-Thermostat-{}-{board}.tgz", release.version)));
            assert!(release.sha256.len() == 64 && release.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        for device in [Device::Diamond, Device::J49] {
            assert_eq!(super::release(device, LATEST).unwrap().device, device);
            assert!(super::release(device, "3.0").is_err());
        }
    }
}
