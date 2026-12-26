//! The OMAP boards' recovery flow: from their boot ROM, load x-loader, then
//! through it the NAND flasher, the kernels and the unfr0zen initramfs over
//! USB; read the unit's U-Boot environment and install the kernel booted
//! first through the flasher, then have it boot the initramfs, which sets up
//! the root slot on the unit as the gen 3's does (unfr0zen_core::j49::boot),
//! and restart the unit. A NAND image instead has its slot set up on the
//! host, by appending JFFS2 nodes into its erased blocks.
//!
//! Every step leaves the NAND bootable when it stops: the flasher programs
//! only erased pages, and a write cut short leaves nodes whose CRCs fail,
//! which JFFS2 skips. So after a failure the unit is reset rather than left
//! in the flasher or the initramfs.

pub mod assets;
pub mod nand;
pub mod stock;
pub mod usb;
#[cfg(windows)]
mod winusb;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use unfr0zen_core::bundle::Settings;
use unfr0zen_core::initramfs;
use unfr0zen_core::j49::flasher::{self, Flasher, Nand};
use unfr0zen_core::j49::nand::{self as layout, Environment, PAGES_PER_BLOCK, PAGE_RAW};
use unfr0zen_core::j49::omap;
use unfr0zen_core::j49::{
    boot, jffs2, kernel,
    logo::{self, Logo},
};
use unfr0zen_core::setup::{self, changes_text};
use unfr0zen_core::shell::InitramfsShell;
use unfr0zen_core::{Device, Result, Slot};

use crate::device::{CancelFlag, Unit, HOLD_BUTTON, WAIT_USB_BOOT_STAGE};
use crate::flow::{failure, private_dir, screen_builder, seconds, start_log, stored_pki, Config, HandBack};
use crate::progress::{stage, stage_with, Phase, Progress};
use crate::usb::{open_acm, verify_shell, Id, Pipe};
use usb::Mode;

/// Brings the unit to its boot ROM's USB mode: (port, identity).
pub(crate) fn find_unit(
    progress: &mut dyn Progress,
    wait_usb: Duration,
    unit: Unit,
    cancel: &CancelFlag,
) -> Result<(String, Id)> {
    let Unit { device, port, id } = unit;
    if !matches!(device, Device::Diamond | Device::J49) {
        return Err(failure(format!("this needs an OMAP Nest; the unit on USB is a {}", device.name())));
    }
    #[cfg(windows)]
    if !winusb::installed() {
        stage(progress, "Install the boot ROM's USB driver", winusb::install)?;
    }
    let app = app_id(device);
    if usb::mode_for(id, app) == Some(Mode::App) {
        progress.waiting(HOLD_BUTTON);
        return stage(progress, WAIT_USB_BOOT_STAGE, || {
            usb::wait_device_for(&[Mode::Rom], wait_usb, Some(&port), app, cancel)
        });
    }
    Ok((port, id))
}

/// The generation's application gadget identity.
fn app_id(device: Device) -> Id {
    if device == Device::Diamond {
        usb::DIAMOND_APP
    } else {
        usb::APP
    }
}

/// The generation a run is for: the one asked for, else the one the NAND's
/// U-Boot environment names (the boards share their boot ROM's USB identity;
/// Nest's U-Boot tells them apart the same way), else the USB identity's.
fn generation(wanted: Option<Device>, env: &Environment, usb: Device) -> Device {
    wanted.or_else(|| env.device()).unwrap_or(usb)
}

/// The x-loader for the unit's generation as known before the flasher runs:
/// the gen 1's own (crate::diamond) when its application gadget or
/// `--device` named it, else the j49's, which serves USB on either.
fn xloader(device: Device) -> &'static [u8] {
    if device == Device::Diamond {
        crate::diamond::XLOADER
    } else {
        assets::XLOADER
    }
}

/// [`load_flasher`] as the stage `label`, from the unit's boot ROM on `port`,
/// asked for first if it has left USB. A boot ROM can give up waiting as
/// x-loader goes in (one on USB before the run, or one passing through as a
/// unit that keeps restarting powers up): then it is asked for again, until
/// `wait_usb` is up.
pub(crate) fn load_flasher_from(
    progress: &mut dyn Progress,
    label: &str,
    device: Device,
    port: &str,
    beside: &[(&str, &[u8], u32)],
    wait_usb: Duration,
    cancel: &CancelFlag,
) -> Result<(Vec<u8>, Flasher<Pipe>)> {
    let until = std::time::Instant::now() + wait_usb;
    loop {
        if !rom_present()? {
            progress.waiting(HOLD_BUTTON);
            let left = until.saturating_duration_since(std::time::Instant::now());
            stage(progress, WAIT_USB_BOOT_STAGE, || {
                usb::wait_device_for(&[Mode::Rom], left, Some(port), app_id(device), cancel)
            })?;
        }
        let mut in_rom = true;
        match stage(progress, label, || load_flasher(device, beside, &mut in_rom)) {
            Err(error) if in_rom && std::time::Instant::now() < until && rom_gone(seconds(2))? => {
                log::info!("the boot ROM left USB before x-loader ran ({error}); asking for it again");
            }
            result => return result,
        }
    }
}

/// From the boot ROM to the flasher running from SDRAM: the ASIC ID,
/// x-loader into SRAM, then x-loader (re-enumerated) loads the flasher and
/// `beside` it (name, data, address: what the flasher boots later). Returns
/// the ASIC ID too. `in_rom` is cleared once x-loader is in.
fn load_flasher(device: Device, beside: &[(&str, &[u8], u32)], in_rom: &mut bool) -> Result<(Vec<u8>, Flasher<Pipe>)> {
    let xloader = xloader(device);
    if xloader.is_empty() {
        return Err(failure("this build has no x-loader (it needs Docker to build)"));
    }
    let (port, mut rom) = usb::open_rom(seconds(10))?;
    let asic = omap::probe(&mut rom)?;
    log::info!("OMAP boot ROM at {port}, ASIC ID {}", asic.iter().map(|b| format!("{b:02x}")).collect::<String>());
    omap::load_first_stage(&mut rom, xloader)?;
    *in_rom = false;
    drop(rom);
    std::thread::sleep(Duration::from_millis(20));
    let (_, mut xloader) = usb::open_rom(seconds(60))?;
    let files: Vec<omap::File> = [omap::File { name: "nand-flasher", data: assets::FLASHER, address: flasher::BASE }]
        .into_iter()
        .chain(beside.iter().map(|&(name, data, address)| omap::File { name, data, address }))
        .collect();
    omap::check_files(&files)?;
    for message in omap::upload_files(&mut xloader, &files)? {
        log::info!("x-loader: {message}");
    }
    // x-loader is already waiting for its next file request's answer: the
    // jump must be the next bytes on the wire.
    omap::jump(&mut xloader, flasher::BASE)?;
    Ok((asic, Flasher::connect(xloader)?))
}

/// The U-Boot environment the unit boots with.
pub(crate) fn read_environment(nand: &mut dyn Nand) -> Result<Environment> {
    let mut copies = Vec::new();
    for offset in layout::ENV_COPIES {
        let raw = nand.read(offset / layout::PAGE, layout::ENV_SIZE / layout::PAGE)?;
        let mut data = Vec::with_capacity(layout::ENV_SIZE);
        for page in raw.chunks(PAGE_RAW) {
            data.extend(layout::correct_page(page)?.0);
        }
        let copy = Environment::parse(&data);
        log::info!(
            "U-Boot environment at {offset:#x}: {}",
            copy.as_ref().map_or("invalid".into(), |c| {
                format!("generation {}, bootcmd {:?}", c.generation, c.get("bootcmd").unwrap_or(""))
            })
        );
        copies.push(copy);
    }
    Ok(layout::newest(&copies)?.1.clone())
}

/// The slot's raw pages, a block at a time.
fn read_slot(nand: &mut dyn Nand, progress: &mut dyn Progress, slot: Slot) -> Result<Vec<u8>> {
    let (offset, length) = layout::slot_partition(slot);
    let (first, pages) = (offset / layout::PAGE, length / layout::PAGE);
    let total = (pages * PAGE_RAW) as u64;
    let mut raw = Vec::with_capacity(pages * PAGE_RAW);
    for block in (0..pages).step_by(PAGES_PER_BLOCK) {
        progress.transfer(raw.len() as u64, layout::BLOCK_RAW as u64, total);
        raw.extend(nand.read(first + block, PAGES_PER_BLOCK)?);
    }
    progress.transfer(total, 0, total);
    Ok(raw)
}

/// Programs the set-up slot in its plan's order (the pages before the erase,
/// the erase, the pages after), then reads every block it touched back and
/// checks each page that holds data, and that the erased ones are.
fn write_slot(nand: &mut dyn Nand, progress: &mut dyn Progress, slot: Slot, plan: &jffs2::Programming) -> Result<()> {
    let start = layout::slot_partition(slot).0 / layout::PAGE;
    let set_up = &plan.raw;
    let pages = [&plan.before[..], &plan.after[..]].concat();
    let blocks: BTreeSet<usize> =
        pages.iter().map(|page| page / PAGES_PER_BLOCK).chain(plan.erase.iter().copied()).collect();
    let total = ((pages.len() + blocks.len() * PAGES_PER_BLOCK) * PAGE_RAW) as u64;
    let mut done = 0;
    let mut program = |nand: &mut dyn Nand, progress: &mut dyn Progress, pages: &[usize]| -> Result<()> {
        for &page in pages {
            progress.transfer(done, PAGE_RAW as u64, total);
            let status = nand.program(start + page, &set_up[page * PAGE_RAW..(page + 1) * PAGE_RAW])?;
            if status != 0 {
                return Err(failure(format!("page {}: {}", start + page, flasher::status_text(status))));
            }
            done += PAGE_RAW as u64;
        }
        Ok(())
    };
    program(nand, progress, &plan.before)?;
    if !plan.erase.is_empty() {
        nand.unlock()?;
        for &block in &plan.erase {
            let status = nand.erase(start / PAGES_PER_BLOCK + block)?;
            if status != 0 {
                return Err(failure(format!(
                    "erasing block {}: {}",
                    start / PAGES_PER_BLOCK + block,
                    flasher::status_text(status)
                )));
            }
        }
    }
    program(nand, progress, &plan.after)?;
    let mut corrected = 0;
    for &block in &blocks {
        progress.transfer(done, layout::BLOCK_RAW as u64, total);
        let first = block * PAGES_PER_BLOCK;
        let back = nand.read(start + first, PAGES_PER_BLOCK)?;
        for (index, got) in back.chunks(PAGE_RAW).enumerate() {
            let want = &set_up[(first + index) * PAGE_RAW..(first + index + 1) * PAGE_RAW];
            if layout::erased(want) {
                if plan.erase.contains(&block) && !layout::erased(got) {
                    return Err(failure(format!(
                        "page {} is not erased after its block's erase",
                        start + first + index
                    )));
                }
                continue;
            }
            let (data, bits) = layout::correct_page(got)?;
            if data[..] != want[..layout::PAGE] {
                return Err(failure(format!("page {} reads back wrong", start + first + index)));
            }
            corrected += bits;
        }
        done += layout::BLOCK_RAW as u64;
    }
    progress.transfer(total, 0, total);
    log::info!(
        "{slot}: {} pages programmed, {} blocks erased, read back ({corrected} bits corrected by ECC on readback)",
        pages.len(),
        plan.erase.len()
    );
    Ok(())
}

/// What a run did, for its final line.
struct Outcome {
    device: Device,
    slot: Slot,
    changed: bool,
}

/// What the unit's U-Boot environment settles before anything is written.
struct Checked {
    device: Device,
    slot: Slot,
    nlmodel: String,
    /// The backlight level Nest's U-Boot passes its kernel.
    brightness: Option<String>,
}

/// Reads the unit's U-Boot environment through the flasher or image: the
/// generation (`usb` is the one the USB identity gave, which the
/// environment's nlmodel settles), the root slot it boots, its nlmodel.
/// `silicon` names the SoC for the progress.
fn check_unit(
    progress: &mut dyn Progress,
    config: &Config,
    usb: Device,
    silicon: &str,
    nand: &mut dyn Nand,
    run_dir: &Path,
) -> Result<Checked> {
    progress.phase(Phase::Check);
    note(progress, &format!("NAND: {}", nand.chip()));
    let env = stage(progress, "Read installed boot order from NAND", || read_environment(nand))?;
    let device = generation(config.omap, &env, usb);
    let nlmodel = env.get("nlmodel").unwrap_or_default().to_string();
    let brightness = env.get("brightness").map(str::to_string);
    let described = format!("{}: {silicon}", device.description());
    log::info!("Device: {described}");
    progress.device(&described);
    note(
        progress,
        &format!(
            "Generation: {} (nlmodel {})",
            device.description(),
            if nlmodel.is_empty() { "unset" } else { &nlmodel }
        ),
    );
    unsupported(device, &config.options)?;
    let order = env.boot_order()?;
    note(progress, &format!("Installed boot order: {} then {}", order[0], order[1]));
    let slot = order[0];
    note(progress, &format!("Application root slot: {slot}"));
    fs::write(run_dir.join("selected-slot.txt"), format!("{slot}\n"))?;
    Ok(Checked { device, slot, nlmodel, brightness })
}

/// Sets up the slot on the host, in memory, by appending JFFS2 nodes, then
/// writes it: for a NAND image, which has no Linux to set itself up. Whether
/// anything was written.
fn set_up_in_memory(
    progress: &mut dyn Progress,
    config: &Config,
    device: Device,
    slot: Slot,
    nand: &mut dyn Nand,
    run_dir: &Path,
) -> Result<bool> {
    // The run's options with the files of the gen 1's and gen 2's bundle,
    // the same one a release publishes.
    let bundle = crate::bundle::assemble(Device::J49, &config.options.version)?;
    let options = &Settings::new(&config.options, None).options(&bundle)?;
    let raw = stage_with(progress, &format!("Read {slot} over USB"), |progress| read_slot(nand, progress, slot))?;
    let mut volume = stage(progress, &format!("Scan {slot}'s JFFS2"), || jffs2::Slot::load(raw.clone()))?;
    // Setup decides whether nestlocal is written: a run with no integration
    // still rewrites an installed one.
    let nestlocal_binary = bundle.file(unfr0zen_core::bundle::NESTLOCAL)?.to_vec();
    // The set-up volume is built in memory, then written.
    progress.phase(Phase::Prepare);
    let label = format!("Set up {slot}");
    let pki_dir = config.data_dir.join("nestlocal-pki");
    let set_up = |volume: &mut jffs2::Slot| {
        setup::set_up_on_device(
            volume,
            device,
            options,
            &nestlocal_binary,
            &mut || stored_pki(&pki_dir),
            false,
            &screen_builder(run_dir, options.remote),
        )
    };
    let mut whole = false;
    let changes = stage(progress, &label, || {
        match set_up(&mut volume) {
            // Too little room beside the old nestlocal or nlclient: again,
            // from the same read, with the old ones' blocks erased for the new.
            Err(error) if volume.out_of_room() => {
                log::info!("{slot}: {error}; setting up again with the old nestlocal's and nlclient's blocks erased to make room");
                volume = jffs2::Slot::load(raw.clone())?;
                volume.make_room_in_place();
            }
            other => return other,
        }
        match set_up(&mut volume) {
            // Still too little: the obsolete nodes the unit's JFFS2 spread
            // over shared blocks are reclaimed only by rewriting the slot.
            Err(error) if volume.out_of_room() => {
                log::info!("{slot}: {error}; setting up again with the whole slot rewritten from its live files");
                volume = jffs2::Slot::load(raw.clone())?;
                volume.rewrite_whole();
                whole = true;
                set_up(&mut volume)
            }
            other => other,
        }
    })?;
    fs::write(run_dir.join("changes.txt"), changes_text(&changes))?;
    progress.phase(Phase::SetUp);
    if changes.is_empty() {
        return Ok(false);
    }
    let plan = volume.programmed()?;
    let (free, used) = volume.usage();
    let pages = plan.before.len() + plan.after.len();
    if whole {
        progress.status(&format!(
            "{} changes: the whole slot rewritten, {pages} pages after erasing its {} good blocks",
            changes.len(),
            plan.erase.len()
        ));
    } else {
        let reclaimed = match plan.erase.len() {
            0 => String::new(),
            n => format!(" and {n} of old copies, erased to make room"),
        };
        progress
            .status(&format!("{} changes: {pages} pages in {used} blocks, of {free} erased{reclaimed}", changes.len()));
    }
    stage_with(progress, &format!("Write and verify {slot} in NAND"), |progress| {
        write_slot(nand, progress, slot, &plan)
    })?;
    Ok(true)
}

/// Installs the kernel the options have U-Boot boot first (upper_kernel),
/// and has U-Boot boot it first. Whether anything was written.
fn install_kernel(progress: &mut dyn Progress, config: &Config, slot: Slot, nand: &mut dyn Nand) -> Result<bool> {
    let Some((image, what)) =
        stage(progress, "Choose the kernel booted first", || upper_kernel(nand, slot, &config.options))?
    else {
        return Ok(false);
    };
    let written = stage(progress, &format!("Install {what}"), || kernel::install(nand, slot, &image))?;
    let line = format!("{what} {}", if written { "installed" } else { "already in place" });
    progress.status(&format!("{}{}", line[..1].to_uppercase(), &line[1..]));
    let first = stage(progress, "Have U-Boot boot it first", || kernel::boot_first(nand, slot))?;
    progress.status(if first { "U-Boot environment updated" } else { "U-Boot already boots it first" });
    Ok(written || first)
}

/// The image's run: its slot set up on the host, then the kernel. The slot
/// first: whatever stops after it leaves the unit booting the stock kernel,
/// until the environment names the new one.
fn route_image(progress: &mut dyn Progress, config: &Config, nand: &mut dyn Nand, run_dir: &Path) -> Result<Outcome> {
    let Checked { device, slot, .. } = check_unit(progress, config, Device::J49, "image", nand, run_dir)?;
    let mut changed = set_up_in_memory(progress, config, device, slot, nand, run_dir)?;
    changed |= install_kernel(progress, config, slot, nand)?;
    Ok(Outcome { device, slot, changed })
}

/// The initramfs a unit's run boots: the generations' shared bundle, the
/// run's options and the host's random bytes, with the OMAP busybox and
/// /init.
fn build_initramfs(config: &Config, run_dir: &Path) -> Result<Vec<u8>> {
    let options = &config.options;
    let nestlocal = options.mqtt.is_some()
        || options.matter.is_some()
        || options.zigbee
        || options.doom.is_some()
        || options.external_temperature;
    let pki = if nestlocal { Some(stored_pki(&config.data_dir.join("nestlocal-pki"))?) } else { None };
    let settings = serde_json::to_vec_pretty(&Settings::new(options, pki.as_ref())).expect("settings serialize");
    let files = crate::initramfs::files(Device::J49, &options.version, settings)?;
    let image = initramfs::build(&assets::busybox(), assets::INIT, &files);
    fs::write(run_dir.join("initramfs.cpio.gz"), &image)?;
    Ok(image)
}

/// The kernel x-loader loads for each generation's initramfs, empty in a
/// build without Docker.
fn initramfs_kernel(device: Device) -> &'static [u8] {
    if device == Device::Diamond {
        crate::diamond::KERNEL
    } else {
        assets::KERNEL
    }
}

/// What x-loader loads beside the flasher for a unit's run: each
/// generation's kernel this build has, and the initramfs.
fn payload(initramfs: &[u8]) -> Result<Vec<(&'static str, &[u8], u32)>> {
    let mut files = Vec::new();
    for (name, device) in [("kernel", Device::J49), ("gen 1 kernel", Device::Diamond)] {
        let image = initramfs_kernel(device);
        if !image.is_empty() {
            files.push((name, boot::zimage(image)?, boot::kernel(device)?));
        }
    }
    files.push(("initramfs", initramfs, boot::INITRAMFS));
    Ok(files)
}

/// The unit's run past the flasher: the kernel installed, then the unit
/// booted into the initramfs, which sets up the slot on the unit, and
/// restarted. `port` is where the unit is on USB.
#[allow(clippy::too_many_arguments)]
fn route_unit(
    progress: &mut dyn Progress,
    config: &Config,
    usb: Device,
    silicon: &str,
    mut flasher: Flasher<Pipe>,
    initramfs_len: usize,
    port: &str,
    run_dir: &Path,
) -> Result<Outcome> {
    // Everything that can refuse the run before anything is written: the
    // flasher restarts the unit into its NAND on any error.
    let prepared = check_unit(progress, config, usb, silicon, &mut flasher, run_dir).and_then(|checked| {
        let atags = boot::atags(&checked.nlmodel, checked.brightness.as_deref(), checked.slot, initramfs_len)?;
        let (entry, machine) = (boot::kernel(checked.device)?, boot::machine(checked.device)?);
        let changed = install_kernel(progress, config, checked.slot, &mut flasher)?;
        Ok((checked, atags, entry, machine, changed))
    });
    let (Checked { device, slot, nlmodel, .. }, atags, entry, machine, kernel_changed) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = flasher.reset();
            return Err(error);
        }
    };
    progress.phase(Phase::Prepare);
    stage(progress, &format!("Boot the initramfs to set up {slot}"), || flasher.boot(entry, machine, &atags))?;
    // The flasher leaves USB as it enters the kernel.
    stage(progress, "Wait for the kernel to start", || {
        wait_gone(port, usb::ROM, seconds(15)).map_err(|_| {
            failure(
                "the unit stayed on USB as the flasher: the kernel did not start. Hold the front panel button for \
                 10 seconds to restart the unit; the setup wrote nothing to its root slot",
            )
        })
    })?;
    let app = app_id(device);
    let mut shell = stage(progress, "Wait for the initramfs USB shell", || {
        InitramfsShell::connect(open_acm(app, seconds(120))?, seconds(30))
    })
    .map_err(|error| {
        // Still there: the host's port failed. Gone or another identity: the unit left or restarted.
        match crate::usb::list().map(|devices| devices.get(port).copied()) {
            Ok(Some((vendor, product))) => log::info!("USB at {port}: {vendor:04x}:{product:04x}"),
            Ok(None) => log::info!("USB at {port}: nothing"),
            Err(error) => log::info!("USB at {port}: {error}"),
        }
        failure(format!(
            "{error}. Hold the front panel button for 10 seconds to restart the unit; \
                                         the setup wrote nothing to its root slot"
        ))
    })?;
    progress.phase(Phase::SetUp);
    // The kernel is the initramfs's: the slot's firmware is named by its
    // installed image. Free RAM and room on the slot, before apply takes any.
    // /init's own lines (board, panel, LCD_ID) go out before the host opens
    // the port: the kernel log keeps them. The panel is checked before
    // anything reads the slot.
    let set_up = shell
        .run("uname -a; dmesg | grep -E 'Machine:|unfr0zen initramfs:'; cat /proc/cmdline")
        .and_then(|unit| {
            unit.lines().for_each(|line| log::info!("unit: {line}"));
            check_panel(&nlmodel, &unit)
        })
        .and_then(|()| {
            shell.run(
                "cat /proc/mtd; echo /mnt/var/nestlabs/osm/images/current/*.nlsw; free; df -k /mnt; \
                 grep \" /mnt \" /proc/mounts",
            )
        })
        .and_then(|probe| {
            probe.lines().for_each(|line| log::info!("unit: {line}"));
            // echo, not ls, whose colours on the tty would wrap the name; an
            // unmatched pattern comes back as itself.
            if let Some(image) = probe
                .lines()
                .find_map(|line| line.trim().strip_suffix(".nlsw"))
                .and_then(|path| path.rsplit('/').next())
                .filter(|image| !image.contains('*'))
            {
                log::info!("Firmware {image}");
                check_software(image)?;
            }
            stage(progress, &format!("Set up {slot} on the unit"), || {
                crate::initramfs::apply(&mut shell, run_dir, device)
            })
        });
    // On failure too: the slot keeps what was verified, and the unit boots
    // it. A failure stays the phase it happened in.
    if set_up.is_ok() {
        progress.phase(Phase::Restart);
    }
    if let Err(unfr0zen_core::Error::Io(_)) = &set_up {
        watch_port(port, seconds(30));
    }
    let restarted = shell.restart();
    let changes = set_up?;
    restarted?;
    fs::write(run_dir.join("initramfs-changes.txt"), &changes)?;
    // The initramfs's USB identity is the app's: it leaves USB first.
    stage(progress, "Wait for the unit to restart", || {
        wait_gone(port, app, seconds(60))?;
        usb::wait_device_for(&[Mode::App], seconds(180), Some(port), app, &Default::default()).map(|_| ())
    })?;
    Ok(Outcome { device, slot, changed: kernel_changed || !changes.is_empty() })
}

/// A status line about the unit that support reads in the run log too;
/// status lines alone reach only the window.
fn note(progress: &mut dyn Progress, line: &str) {
    log::info!("{line}");
    progress.status(line);
}

/// On the Display-2.11 and later the kernel picks the panel's driver from
/// LCD_ID (1 the Tianma, 0 the Renesas) before its own pin mux sets the
/// pin. A driver bound against what the pin reads once set (the line /init
/// reports) drives a panel the unit does not have, and the unit hangs.
fn check_panel(nlmodel: &str, unit: &str) -> Result<()> {
    if !nlmodel.starts_with("Display-") || boot::revision(nlmodel) < 0x020b {
        return Ok(());
    }
    let Some(line) = unit.lines().find(|line| line.contains("unfr0zen initramfs:") && line.contains(", panel ")) else {
        return Ok(());
    };
    let panel = line.split(", panel ").nth(1).and_then(|rest| rest.split(',').next()).unwrap_or_default();
    let lcd_id = line.rsplit("LCD_ID ").next().unwrap_or_default().trim();
    let expected = match lcd_id {
        "1" => "tianma_tm025zdz01",
        "0" => "renesas_r61529a1",
        _ => return Ok(()),
    };
    if panel != expected {
        return Err(failure(format!(
            "the unit's kernel drives the {panel} panel, but LCD_ID reads {lcd_id}, the {expected}'s. Hold the \
             front panel button for 10 seconds to restart the unit; the setup wrote nothing to its root slot"
        )));
    }
    Ok(())
}

/// Refuses Nest software older than the setup takes, by its installed
/// image's name (Nest-Learning-Thermostat-4.3.3-diamond): what is left of it
/// after stock::update_first, on a board none of Nest's packages is for.
fn check_software(image: &str) -> Result<()> {
    let version = image
        .strip_prefix("Nest-Learning-Thermostat-")
        .and_then(|name| name.split_once("-diamond").or_else(|| name.split_once("-j49")))
        .map(|(version, _)| version);
    match version {
        Some(version) if unfr0zen_core::j49::stock::older(Some(version), stock::OLDEST_SUPPORTED) => {
            Err(failure(format!(
                "Nest software {version} is too old for the setup (it needs {} or later); the setup wrote \
                 nothing to the unit's root slot",
                stock::OLDEST_SUPPORTED
            )))
        }
        _ => Ok(()),
    }
}

/// Logs what is at `port` for `period` after the unit's port failed, and
/// each change: nothing (unplugged, powered off or hung), the OMAP boot ROM
/// (restarted), or the unit's USB serial port again.
fn watch_port(port: &str, period: Duration) {
    let started = std::time::Instant::now();
    let mut last = None;
    while started.elapsed() < period {
        let now = crate::usb::list().map(|devices| devices.get(port).copied()).map_err(|e| e.to_string());
        if last.as_ref() != Some(&now) {
            let at = started.elapsed().as_secs_f32();
            match &now {
                Ok(Some((vendor, product))) => log::info!("USB at {port} after {at:.1}s: {vendor:04x}:{product:04x}"),
                Ok(None) => log::info!("USB at {port} after {at:.1}s: nothing"),
                Err(error) => log::info!("USB at {port} after {at:.1}s: {error}"),
            }
            last = Some(now);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Waits for the device with identity `id` at `port` to leave USB.
fn wait_gone(port: &str, id: Id, timeout: Duration) -> Result<()> {
    let until = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < until {
        if crate::usb::list()?.get(port) != Some(&id) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(failure(format!("{:04x}:{:04x} on {port} stayed on USB", id.0, id.1)))
}

/// The kernel for the upper half of the slot's boot partition, booted first,
/// and what it is: the one with the USB serial port, either kernel with the
/// dark boot logo for the dark theme, or without either option the stock
/// kernel in place of a dark one there. None when the upper half stays.
fn upper_kernel(nand: &mut dyn Nand, slot: Slot, options: &setup::Options) -> Result<Option<(Vec<u8>, String)>> {
    let usb = "the kernel with the USB serial port";
    let stock = |nand: &mut dyn Nand| {
        kernel::read(nand, slot, false)?.ok_or_else(|| failure(format!("no stock kernel in {slot}'s boot partition")))
    };
    if options.dark_theme {
        let source = if options.usb_shell { assets::KERNEL.to_vec() } else { stock(nand)? };
        if let Some(dark) = logo::darken(&source)? {
            let what = if options.usb_shell {
                format!("{usb} and the dark boot logo")
            } else {
                "the kernel with the dark boot logo".into()
            };
            return Ok(Some((dark, what)));
        }
        log::warn!("{slot}: the kernel's boot logo is not Nest's, or does not fit recoloured; left as it is");
    }
    if options.usb_shell {
        return Ok(Some((assets::KERNEL.to_vec(), usb.into())));
    }
    match kernel::read(nand, slot, true)? {
        Some(upper) if logo::logo(&upper)? == Some(Logo::Dark) => {
            Ok(Some((stock(nand)?, "the stock kernel's boot logo".into())))
        }
        _ => Ok(None),
    }
}

/// Refuses what a Diamond cannot run: its CC2530 radio uses UART, and it has
/// no kernel with a USB serial port.
fn unsupported(device: Device, options: &setup::Options) -> Result<()> {
    if device != Device::Diamond {
        return Ok(());
    }
    if options.thread.is_some() || options.zigbee {
        return Err(failure(
            "Diamond's CC2530 radio uses UART; --matter-thread and --zigbee need a separate radio implementation",
        ));
    }
    if options.usb_shell {
        return Err(failure("Diamond needs its own kernel for --usb-shell"));
    }
    Ok(())
}

/// Refuses a generation this run's options or this build cannot set up.
fn settable(device: Device, options: &setup::Options) -> Result<()> {
    unsupported(device, options)?;
    if initramfs_kernel(device).is_empty() {
        return Err(failure(format!(
            "this build has no {} kernel for the initramfs (it needs Docker to build)",
            device.description()
        )));
    }
    Ok(())
}

/// Boots the application firmware from whatever the unit was left in. On
/// 0451:d00e it is nearly always a flasher an interrupted run left behind,
/// idle or still sending a reply nobody read: the reply is drained and the
/// flasher told to reset, after which the unit boots its NAND. A hung
/// x-loader ignores that and stays; only the button resets it.
pub(crate) fn boot(unit: Unit, progress: &mut dyn Progress, cancel: &CancelFlag) -> Result<String> {
    let app = app_id(unit.device);
    if usb::mode_for(unit.id, app) == Some(Mode::App) {
        return Ok("The application firmware is running".into());
    }
    start_log(progress, &chrono::Local::now().format("%Y%m%d-%H%M%S").to_string())?;
    stage(progress, "Restart the unit", restart)?;
    stage(progress, "Wait for the application firmware", || {
        usb::wait_device_for(&[Mode::App], seconds(180), Some(&unit.port), app, cancel)
    })?;
    Ok("The application firmware is running".into())
}

/// Drains whatever the device on 0451:d00e is sending, sends the flasher's
/// reset, and waits for the device to leave USB.
fn restart() -> Result<()> {
    let (port, mut pipe) = match usb::open_rom(seconds(5)) {
        Ok(opened) => opened,
        // Gone already: it restarted by itself.
        Err(_) if !rom_present()? => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut drained = 0;
    loop {
        match omap::try_receive(&mut pipe, PAGES_PER_BLOCK * PAGE_RAW, Duration::from_millis(300)) {
            Ok(chunk) if !chunk.is_empty() => drained += chunk.len(),
            Ok(_) => break,
            Err(error) => {
                log::info!("draining {port}: {error}");
                break;
            }
        }
    }
    log::info!("{port}: drained {drained} bytes nobody read");
    if let Err(error) = flasher::reset_command(&mut pipe) {
        log::info!("{port}: reset: {error}");
    }
    drop(pipe);
    let until = std::time::Instant::now() + seconds(10);
    while std::time::Instant::now() < until {
        if !rom_present()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(failure(format!(
        "{} stayed on USB: an x-loader that hangs ignores the reset. Hold the front panel button for \
                         10 seconds to restart the unit",
        port
    )))
}

fn rom_present() -> Result<bool> {
    Ok(crate::usb::list()?.values().any(|&id| id == usb::ROM))
}

/// Whether the boot ROM leaves USB within `timeout`.
fn rom_gone(timeout: Duration) -> Result<bool> {
    let until = std::time::Instant::now() + timeout;
    while rom_present()? {
        if std::time::Instant::now() >= until {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(true)
}

/// Refuses a run this build cannot do, before the unit is touched.
fn check(config: &Config) -> Result<()> {
    if let Some(device) = config.omap {
        unsupported(device, &config.options)?;
    }
    if config.options.usb_shell && assets::KERNEL.is_empty() {
        return Err(failure(
            "this build has no j49 kernel with a USB serial port (it needs Docker to build); drop --usb-shell",
        ));
    }
    Ok(())
}

/// Runs the recovery from whatever mode the unit is in, as the diamond3's
/// does: run records under `work_dir`, the run log, the final status line.
/// With `backup`, the whole NAND is backed up there first, through the same
/// flasher. A unit whose Nest software is older than the setup takes is offered
/// the newest first (`offer`), from that backup.
pub(crate) fn run(
    config: &Config,
    progress: &mut dyn Progress,
    unit: Unit,
    cancel: &CancelFlag,
    backup: Option<&Path>,
    offer: &mut dyn FnMut(&stock::Outdated) -> bool,
) -> Result<String> {
    let usb = unit.device;
    check(config)?;
    unsupported(usb, &config.options)?;
    if assets::KERNEL.is_empty() {
        return Err(failure("this build has no j49 kernel for the initramfs (it needs Docker to build)"));
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let run_dir = config.work_dir.join(&stamp);
    private_dir(&run_dir)?;
    let log_dir = start_log(progress, &stamp)?;
    let mut hand_back = HandBack(vec![run_dir.clone(), log_dir]);
    // Built while the unit is brought to its boot ROM, which is asked for at
    // once; the ROM takes x-loader for a moment only, so it is built by then.
    let (port, initramfs) = std::thread::scope(|scope| {
        let building = scope.spawn(|| build_initramfs(config, &run_dir));
        let found = find_unit(progress, config.wait_usb, unit, cancel);
        let built = stage(progress, "Build the setup bundle and the initramfs", || {
            building.join().unwrap_or_else(|_| Err(failure("building the initramfs panicked")))
        });
        Ok::<_, unfr0zen_core::Error>((found?.0, built?))
    })?;
    let beside = payload(&initramfs)?;
    progress.phase(Phase::Recovery);
    let (asic, mut flasher) = load_flasher_from(
        progress,
        "Load the NAND flasher, kernel and initramfs over USB",
        usb,
        &port,
        &beside,
        config.wait_usb,
        cancel,
    )?;
    let silicon = omap::silicon(&asic, flasher.idcode);
    let before = (|| -> Result<()> {
        // Before the update writes anything: the USB identity may not have
        // told the generation.
        settable(generation(config.omap, &read_environment(&mut flasher)?, usb), &config.options)?;
        if let Some(out) = backup {
            progress.phase(Phase::Backup);
            let line = nand::back_up_whole(&mut flasher, progress, out, &mut hand_back)?;
            progress.status(&line);
        }
        stock::update_first(config, progress, &mut flasher, backup, offer)?;
        Ok(())
    })();
    if let Err(error) = before {
        let _ = stage(progress, "Restart the unit", || flasher.reset());
        return Err(error);
    }
    let outcome = route_unit(progress, config, usb, &silicon, flasher, initramfs.len(), &port, &run_dir)?;
    finish(progress, config, &run_dir, &outcome, Some(&port))
}

/// The same run against a raw NAND image (2112-byte pages) instead of a unit,
/// which it rewrites in place: for an emulator, or a backup.
pub fn run_image(config: &Config, image: &Path, progress: &mut dyn Progress) -> Result<String> {
    check(config)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let run_dir = config.work_dir.join(&stamp);
    private_dir(&run_dir)?;
    let log_dir = start_log(progress, &stamp)?;
    let _hand_back = HandBack(vec![run_dir.clone(), log_dir]);
    let name = image.display().to_string();
    let mut nand = flasher::Image::new(fs::read(image).map_err(|e| failure(format!("{name}: {e}")))?, &name)?;
    let outcome = route_image(progress, config, &mut nand, &run_dir)?;
    if outcome.changed {
        fs::write(image, &nand.raw).map_err(|e| failure(format!("{name}: {e}")))?;
    }
    finish(progress, config, &run_dir, &outcome, None)
}

fn finish(
    progress: &mut dyn Progress,
    config: &Config,
    run_dir: &Path,
    outcome: &Outcome,
    port: Option<&str>,
) -> Result<String> {
    let slot = outcome.slot;
    let shell = match port.filter(|_| config.options.usb_shell) {
        Some(port) => Some(stage(progress, "Wait for USB root shell", || {
            verify_shell(port, app_id(outcome.device), config.wait_shell)
        })?),
        None => None,
    };
    if let Some(matter) = &config.options.matter {
        let code = matter.pairing_code();
        fs::write(run_dir.join("matter-pairing-code.txt"), format!("{code}\n"))?;
    }
    Ok(match (shell, outcome.changed, port) {
        (Some(name), _, _) => format!("Root shell confirmed on {name} (UID 0)"),
        (None, false, _) => format!("{slot} has every change already; nothing written"),
        (None, true, Some(_)) => format!("Set up {slot}; the unit booted back to its app"),
        (None, true, None) => format!("Set up {slot} in the image"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use unfr0zen_core::j49::flasher::Image;

    #[test]
    fn a_display_2_11_or_later_whose_panel_disagrees_with_lcd_id_is_refused() {
        let line = |panel: &str, id: u8| {
            format!("unfr0zen initramfs: Nest Display D2D, Revision 12, panel {panel}, LCD_ID {id}\n")
        };
        assert!(check_panel("Display-2.12", &line("renesas_r61529a1", 1)).is_err());
        assert!(check_panel("Display-2.14", &line("tianma_tm025zdz01", 0)).is_err());
        assert!(check_panel("Display-2.12", &line("tianma_tm025zdz01", 1)).is_ok());
        assert!(check_panel("Display-2.14", &line("renesas_r61529a1", 0)).is_ok());
        // Older boards have one panel, whatever LCD_ID reads; no line, no check.
        assert!(check_panel("Display-2.6", &line("tianma_tm025zdz01", 0)).is_ok());
        assert!(check_panel("Diamond-1.10", &line("renesas_r61529a1", 1)).is_ok());
        assert!(check_panel("Display-2.12", "Machine: Nest J49\n").is_ok());
    }

    #[test]
    fn software_older_than_the_setup_takes_is_refused_by_name() {
        let error = check_software("Nest-Learning-Thermostat-4.3.3-diamond").unwrap_err().to_string();
        assert!(error.contains("Nest software 4.3.3 is too old") && error.contains(stock::OLDEST_SUPPORTED), "{error}");
        assert!(check_software("Nest-Learning-Thermostat-5.8-8-diamond-0NXR").is_err());
        for image in [
            "Nest-Learning-Thermostat-5.9.1-6-j49",
            "Nest-Learning-Thermostat-5.9.4-5-diamond",
            "Nest-Learning-Thermostat-5.9.4-5-diamond-0NXR",
            "another-image",
        ] {
            assert!(check_software(image).is_ok(), "{image}");
        }
    }

    /// boot0 with `stock` in its lower half, the upper half erased.
    fn boot0(stock: &[u8]) -> Image {
        let (start, size) = layout::boot_partition(Slot::Root0);
        let mut image = Image::new(vec![0xff; (start + size) / layout::PAGE * PAGE_RAW], "test").unwrap();
        let pages = layout::encode(stock);
        image.raw[start / layout::PAGE * PAGE_RAW..][..pages.len()].copy_from_slice(&pages);
        image
    }

    #[test]
    fn the_dark_logo_goes_first_and_without_the_option_comes_back_off() {
        let Ok(stock) = fs::read(Path::new(env!("UNFR0ZEN_ROOT")).join("build/j49/uImage")) else {
            eprintln!("No build/j49/uImage; skipping");
            return;
        };
        let mut nand = boot0(&stock);
        let neither = setup::Options::default();
        let dark = setup::Options { dark_theme: true, ..Default::default() };
        assert!(upper_kernel(&mut nand, Slot::Root0, &neither).unwrap().is_none(), "nothing to undo");
        let (image, what) = upper_kernel(&mut nand, Slot::Root0, &dark).unwrap().unwrap();
        assert_eq!(
            (logo::logo(&image).unwrap(), what.as_str()),
            (Some(Logo::Dark), "the kernel with the dark boot logo")
        );
        kernel::install(&mut nand, Slot::Root0, &image).unwrap();
        let (image, what) = upper_kernel(&mut nand, Slot::Root0, &neither).unwrap().unwrap();
        assert_eq!((image, what.as_str()), (stock, "the stock kernel's boot logo"));
    }

    #[test]
    fn a_gen_1_gets_its_own_x_loader_and_a_gen_2_the_j49s() {
        if crate::diamond::XLOADER.is_empty() || assets::XLOADER.is_empty() {
            eprintln!("No x-loaders in this build; skipping");
            return;
        }
        assert_ne!(crate::diamond::XLOADER, assets::XLOADER);
        assert_eq!(xloader(Device::Diamond), crate::diamond::XLOADER);
        assert_eq!(xloader(Device::J49), assets::XLOADER);
    }
}
