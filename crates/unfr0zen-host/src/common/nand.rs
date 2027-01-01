//! The whole 512 MiB NAND backed up, verified or restored through recovery
//! U-Boot. Port of scripts/backup_nand.py.
//!
//! A backup reads every chunk into the fastboot buffer and pulls it over USB,
//! checked against U-Boot's CRC32. Chunks already read are kept in
//! OUT.parts/, so running the same command again resumes an interrupted
//! backup. Bad blocks are kept in the image as erased, at their own offsets.
//! A verify reads NAND again and compares it with an image (the boot-control
//! pages, whose bits flip between reads, are the only bytes allowed to
//! differ).
//!
//! A block with a page the ECC cannot correct does not stop a backup or a
//! verify: it is kept in the image as read, the rest of its pages intact, and
//! it reads differently each time, so a verify leaves it out. The .bad list
//! beside the image names these blocks and the bad ones. A verify reports the
//! ones it finds beyond the list, and a restore's read-back fails on any. An
//! image with more of them than a chip has bad blocks in its life is damaged:
//! its backup fails, ahead of any setup, and a restore warns of it.
//!
//! A restore writes such a backup back, beside its .sha256. Two areas are not
//! copied from the image: the FCB blocks, whose ROM encoding a BCH18 read
//! cannot capture, and the last four blocks, which hold this chip's own bad
//! block table. The current FCB is kept when it points at the image's U-Boot
//! copies; otherwise the FCB and DBBT are regenerated from the copies' IVTs.
//! This chip's bad blocks are skipped, those that fail under the restore
//! marked bad first, and what the image holds there goes elsewhere or is done
//! without: `unfr0zen_core::common::restore`. A verify then finds the moved
//! blocks differ. On the Thermostat E an image that does not fit around the
//! chip's bad blocks has those its list does not name, marked since the backup,
//! cleared and used again.

use std::fs::{self, File};
use std::io;
use std::path::Path;

use unfr0zen_core::common::restore::{ReadImage, Restore, MOST_BAD};
pub use unfr0zen_core::diamond3::nand::NAND_SIZE;
use unfr0zen_core::diamond3::nand::{
    chunks_with_limit, fcb_matches, image_firmware, restore_chunks, BBT_AREA, BLOCK, BOOT_CONTROL, BOOT_SIZE,
};
use unfr0zen_core::shell::sha256_hex;
use unfr0zen_core::{Device, Result};

use crate::common::recovery::{connect_recovery, find_unit, reach_recovery, report_silicon, start_firmware, Board};
use crate::common::usb::Target;
use crate::device;
use crate::flow::{failure, seconds, start_log, HandBack};
use crate::nand::{
    bad_blocks_path, checksum_path, file, read_at, read_bad_blocks, read_checked, recorded_sha256, unreadable_blocks,
    write_bad_blocks, Job,
};
use crate::progress::{stage, stage_with, Progress};

/// Whether a whole-NAND image of `len` bytes is a diamond3's: its
/// ECC-corrected logical image.
pub fn is_image(len: u64) -> bool {
    len == u64::from(NAND_SIZE)
}

const BLOCKS: u32 = NAND_SIZE / BLOCK;

/// Recovery U-Boot, its USB port, and the chip's bad blocks.
struct Unit {
    board: Board,
    port: String,
    bad: Vec<u32>,
}

/// Runs `step` on each chunk but those `kept` from an earlier run, as one
/// stage with its progress in bytes. A failed chunk ends the stage; verified
/// backup parts remain available for the next run.
fn each_chunk(
    progress: &mut dyn Progress,
    verb: &str,
    chunks: &[(u32, u32)],
    kept: impl Fn(u32, u32) -> bool,
    mut step: impl FnMut(u32, u32) -> Result<()>,
) -> Result<()> {
    let total: u64 = chunks.iter().map(|c| u64::from(c.1)).sum();
    stage_with(progress, &format!("{verb} NAND"), |progress| {
        let mut done = 0;
        for &(offset, size) in chunks {
            if kept(offset, size) {
                log::info!("NAND {offset:#x}+{size:#x} kept from an earlier run");
            } else {
                progress.transfer(done, size.into(), total);
                step(offset, size)?;
                log::info!("{verb} NAND {offset:#x}+{size:#x}: done");
            }
            done += u64::from(size);
        }
        progress.transfer(total, 0, total);
        Ok(())
    })
}

/// Runs the job from whatever mode the unit is in and boots it normally after.
/// `confirm` is asked before a restore writes anything. Returns the final
/// status line.
pub(crate) fn run(
    job: &Job,
    unit: device::Unit,
    wait_usb: std::time::Duration,
    progress: &mut dyn Progress,
    confirm: &mut dyn FnMut(&str) -> bool,
    cancel: &device::CancelFlag,
) -> Result<String> {
    let recorded = if let Job::Restore(image) = job { recorded_sha256(image)? } else { String::new() };
    let target = Target(unit.device);
    let (port, id) = find_unit(progress, wait_usb, false, unit, cancel)?;
    // Checked while the boot ROM waits, before anything is loaded into it.
    let mut copies = Vec::new();
    if let Job::Restore(image) = job {
        let data = read_checked(progress, image, &recorded)?;
        copies = image_firmware(&data[..BOOT_SIZE as usize])?;
    }
    // The run log opens here: nothing has been sent to the unit yet.
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut hand_back = HandBack(vec![start_log(progress, &stamp)?]);
    if let Job::Restore(image) = job {
        log::info!("{} matches its SHA-256 {recorded}", image.display());
    }
    let port = reach_recovery(progress, port, id, target)?;
    let mut board = connect_recovery(progress, &port, target)?;
    report_silicon(progress, &mut board);
    let bad = bad_blocks(progress, &mut board)?;
    let mut unit = Unit { board, port, bad };
    let mut checked = Ok(());
    let message = match job {
        Job::Backup(out) => {
            let line = back_up_whole(&mut unit, progress, out, &mut hand_back)?;
            // The unit goes back to its firmware all the same.
            checked = check_backup(progress, out);
            line
        }
        Job::Verify(image) => {
            let left_out = match verify(&mut unit, progress, image)?.len() {
                0 => String::new(),
                count => {
                    format!("; {count} blocks not listed beside it read uncorrectable and were left out of the check")
                }
            };
            format!("NAND matches {}{left_out}", image.display())
        }
        Job::Restore(image) => {
            let worn = restore(&mut unit, progress, image, &copies, confirm)?;
            format!("NAND restored from {}{worn}", image.display())
        }
    };
    let Unit { board, port, .. } = unit;
    let started = start_firmware(progress, board).and_then(|()| {
        stage(progress, "Wait for the application firmware", || target.wait_restored(seconds(120), &port)).map(drop)
    });
    outcome(checked, started)?;
    Ok(message)
}

/// How a run ends: a damaged backup is told of whether or not the unit
/// started again after it.
fn outcome(checked: Result<()>, started: Result<()>) -> Result<()> {
    match (checked, started) {
        (Err(damaged), Err(error)) => Err(failure(format!("{damaged}. It did not start again: {error}"))),
        (checked, started) => checked.and(started),
    }
}

/// Fails for a damaged backup, as the Backups page and a restore count it.
fn check_backup(progress: &mut dyn Progress, out: &Path) -> Result<()> {
    stage(progress, "Check the backup for damage", || refuse_damaged(unreadable_blocks(out)?))
}

fn refuse_damaged(unreadable: usize) -> Result<()> {
    if unreadable <= MOST_BAD {
        return Ok(());
    }
    Err(failure(format!(
        "{unreadable} of this thermostat's {BLOCKS} memory blocks could not be read; its flash memory may be failing. \
         The backup is damaged, and restoring it may not bring the thermostat back. Nothing was changed on the \
         thermostat"
    )))
}

/// What a restore of a damaged image says first.
fn damage_warning(unreadable: usize) -> String {
    if unreadable <= MOST_BAD {
        return String::new();
    }
    format!(
        "This backup is damaged: {unreadable} of its {BLOCKS} memory blocks could not be read when it was taken. The \
         thermostat may not start after this restore: continue only if you have no better backup. "
    )
}

/// The chip's bad blocks, as recovery U-Boot reads them, reported.
fn bad_blocks(progress: &mut dyn Progress, board: &mut Board) -> Result<Vec<u32>> {
    let bad = stage(progress, "Check for bad blocks", || board.bad_blocks())?;
    log::info!("Bad blocks, the bad block table's own among them: {bad:#x?}");
    match bad.iter().filter(|block| !table_blocks().any(|own| own == **block)).count() {
        0 => progress.status("NAND has no bad blocks"),
        count => progress.status(&format!("NAND has {count} bad blocks; they are skipped and kept as erased")),
    }
    Ok(bad)
}

/// Backs the whole NAND up to `out`, with its SHA-256 and bad block list
/// beside it, each listed in `kept` once written. Returns the status line.
fn back_up_whole(unit: &mut Unit, progress: &mut dyn Progress, out: &Path, kept: &mut HandBack) -> Result<String> {
    let parts = out.with_extension("parts");
    kept.0.push(parts.clone());
    let uncorrectable = backup(unit, progress, out, &parts)?;
    let checksum = checksum_path(out);
    let sha = stage(progress, "Hash the image", || file(out, fs::read(out)).map(|data| sha256_hex(&data)))?;
    let name = out.file_name().unwrap_or_default().to_string_lossy();
    file(&checksum, fs::write(&checksum, format!("{sha}  {name}\n")))?;
    file(&parts, fs::remove_dir_all(&parts))?;
    kept.0.pop();
    kept.0.extend([out.to_path_buf(), checksum, bad_blocks_path(out)]);
    let left = match uncorrectable {
        0 => String::new(),
        count => format!("; {count} blocks with uncorrectable pages kept as read"),
    };
    Ok(format!("NAND backup: {} ({NAND_SIZE} bytes, SHA-256 {sha}){left}", out.display()))
}

/// Backs the whole NAND up to `out` from recovery U-Boot on `port`, which
/// stays at its prompt for what follows. Returns the board and the status line,
/// or fails when the backup is too damaged for anything to follow.
pub(crate) fn back_up_then(
    board: Board,
    port: &str,
    progress: &mut dyn Progress,
    out: &Path,
    kept: &mut HandBack,
) -> Result<(Board, String)> {
    let mut board = board;
    let bad = bad_blocks(progress, &mut board)?;
    let mut unit = Unit { board, port: port.to_string(), bad };
    let line = back_up_whole(&mut unit, progress, out, kept)?;
    check_backup(progress, out)?;
    Ok((unit.board, line))
}

/// Writes the image and its bad block list. Returns how many blocks have
/// uncorrectable pages.
fn backup(unit: &mut Unit, progress: &mut dyn Progress, out: &Path, parts: &Path) -> Result<usize> {
    file(parts, fs::create_dir_all(parts))?;
    let part = |offset: u32| parts.join(format!("{offset:08x}.bin"));
    // Parts are renamed into place only once read and checked, each after its list.
    each_chunk(
        progress,
        "Back up",
        &chunks_with_limit(0, NAND_SIZE, unit.board.buffer_capacity().min(0x400_0000) as u32),
        |offset, size| fs::metadata(part(offset)).is_ok_and(|metadata| metadata.len() == u64::from(size)),
        |offset, size| {
            let part = part(offset);
            let (data, uncorrectable) = unit.board.read_nand(offset, size, &unit.bad)?;
            if !uncorrectable.is_empty() {
                log::warn!("NAND blocks {uncorrectable:#x?} have uncorrectable pages; kept as read");
            }
            write_bad_blocks(&part.with_extension("bad"), &uncorrectable)?;
            let partial = part.with_extension("tmp");
            file(&partial, fs::write(&partial, &data))?;
            file(&part, fs::rename(&partial, &part))
        },
    )?;
    let mut listed = unit.bad.clone();
    for (offset, _) in chunks_with_limit(0, NAND_SIZE, unit.board.buffer_capacity().min(0x400_0000) as u32) {
        listed.extend(read_bad_blocks(&part(offset).with_extension("bad"))?.unwrap_or_default());
    }
    let uncorrectable = listed.len() - unit.bad.len();
    listed.sort_unstable();
    write_bad_blocks(&bad_blocks_path(out), &listed)?;
    let partial = out.with_extension("tmp");
    file(
        &partial,
        File::create(&partial).and_then(|mut image| {
            for (offset, _) in chunks_with_limit(0, NAND_SIZE, unit.board.buffer_capacity().min(0x400_0000) as u32) {
                io::copy(&mut File::open(parts.join(format!("{offset:08x}.bin")))?, &mut image)?;
            }
            Ok(())
        }),
    )?;
    file(out, fs::rename(&partial, out))?;
    Ok(uncorrectable)
}

/// Erases `blocks` in `data`, the part of an image at `offset`, as a read that
/// skips them leaves the buffer.
fn erase_blocks(data: &mut [u8], offset: u32, blocks: &[u32]) {
    for &block in blocks {
        if block >= offset && ((block - offset) as usize) < data.len() {
            let start = (block - offset) as usize;
            let end = data.len().min(start + BLOCK as usize);
            data[start..end].fill(0xff);
        }
    }
}

/// The blocks that hold the chip's own bad block table, which U-Boot lists as
/// bad where it uses the table.
fn table_blocks() -> impl Iterator<Item = u32> {
    (NAND_SIZE - BBT_AREA..NAND_SIZE).step_by(BLOCK as usize)
}

/// The blocks of `bad` marked since the backup whose list is `listed`.
fn marked_since(bad: &[u32], listed: &[u32]) -> Vec<u32> {
    bad.iter().copied().filter(|block| !listed.contains(block) && !table_blocks().any(|own| own == *block)).collect()
}

/// The restore around the chip's `bad` blocks. When the image does not fit
/// around them, the one without those marked since the backup, and these, to
/// clear first. The gen 3 has none to clear: its recovery never makes the
/// chip's bad block table anew.
fn plan<'a>(
    read: &'a ReadImage<'a>,
    copies: &'a [(u32, u32)],
    list: Option<&'a [u32]>,
    bad: &[u32],
    device: Device,
) -> Result<(Restore<'a>, Vec<u32>)> {
    let listed = list.unwrap_or_default();
    match Restore::plan(read, copies, listed, bad.to_vec()) {
        Err(error) if device == Device::Onyx && list.is_some() => {
            log::warn!("The image does not fit around the bad blocks {bad:#x?}: {error}");
            let since = marked_since(bad, listed);
            let kept = bad.iter().copied().filter(|block| !since.contains(block)).collect();
            Ok((Restore::plan(read, copies, listed, kept)?, since))
        }
        plan => Ok((plan?, Vec::new())),
    }
}

/// The blocks a verify leaves out: those the image's list names, and the
/// chip's bad block table, which changes as blocks go bad.
fn left_out(image: &Path) -> Result<Vec<u32>> {
    let mut blocks = read_bad_blocks(&bad_blocks_path(image))?.unwrap_or_default();
    blocks.extend(table_blocks());
    Ok(blocks)
}

/// Compares NAND with the image but for the blocks [`left_out`] and those that
/// read uncorrectable now, which it returns.
fn verify(unit: &mut Unit, progress: &mut dyn Progress, image: &Path) -> Result<Vec<u32>> {
    let listed = left_out(image)?;
    let skipped = [unit.bad.as_slice(), listed.as_slice()].concat();
    let mut found = Vec::new();
    each_chunk(
        progress,
        "Verify",
        &chunks_with_limit(0, NAND_SIZE, unit.board.buffer_capacity().min(0x400_0000) as u32),
        |_, _| false,
        |offset, size| {
            let mut expected = read_at(image, offset.into(), size as usize)?;
            erase_blocks(&mut expected, offset, &listed);
            if offset < BOOT_SIZE {
                let (mut actual, uncorrectable) = unit.board.read_nand(offset, size, &skipped)?;
                erase_blocks(&mut actual, offset, &uncorrectable);
                erase_blocks(&mut expected, offset, &uncorrectable);
                found.extend(uncorrectable);
                let control = BOOT_CONTROL as usize;
                if actual[control..] != expected[control..] {
                    return Err(failure(
                        "the boot partition reads differently a second time outside the boot-control blocks",
                    ));
                }
                let flips: u32 =
                    actual[..control].iter().zip(&expected[..control]).map(|(a, b)| (a ^ b).count_ones()).sum();
                log::info!("Boot-control blocks: {flips} bits differ between reads");
                return Ok(());
            }
            let (actual, uncorrectable) = unit.board.tolerant_nand_crc(offset, size, &skipped)?;
            erase_blocks(&mut expected, offset, &uncorrectable);
            found.extend(uncorrectable);
            let expected = crc32fast::hash(&expected);
            if actual != expected {
                return Err(failure(format!(
                    "NAND {offset:#x}+{size:#x} reads back as CRC32 {actual:08x}, \
                                        the image has {expected:08x}"
                )));
            }
            Ok(())
        },
    )?;
    if !found.is_empty() {
        log::warn!("NAND blocks {found:#x?} read uncorrectable in the verify; left out of it");
    }
    Ok(found)
}

/// What a restore says of the blocks that failed under it, and of the U-Boot
/// copy they took.
fn worn_blocks(count: usize, copy: Option<u32>) -> String {
    let lost = copy.map_or_else(String::new, |copy| format!("; the U-Boot copy at {copy:#x} is lost with them"));
    match count {
        0 => String::new(),
        1 => format!(". 1 block failed and was marked bad{lost}"),
        _ => format!(". {count} blocks failed and were marked bad{lost}"),
    }
}

/// Returns what became of the blocks that failed under it.
fn restore(
    unit: &mut Unit,
    progress: &mut dyn Progress,
    image: &Path,
    copies: &[(u32, u32)],
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<String> {
    let fcb = stage(progress, "Read the FCB", || unit.board.fcb_firmware())?;
    let keep = fcb.as_deref().is_some_and(|fcb| fcb_matches(fcb, copies));
    if keep {
        progress.status("The FCB in NAND points at the image's U-Boot copies; keeping it");
    } else if copies.len() != 2 {
        return Err(failure(format!(
            "the FCB must be regenerated, but the image has {} U-Boot copies (need 2)",
            copies.len()
        )));
    } else {
        progress.waiting("The FCB is missing or points elsewhere; it will be regenerated from the image");
    }
    let ranges = restore_chunks(keep);
    let start = ranges[0].0;
    let end = ranges.last().map_or(start, |(offset, size)| offset + size);
    let chunks = chunks_with_limit(start, end, unit.board.buffer_capacity().min(0x400_0000) as u32);
    let (start, end) = (chunks[0].0, chunks.last().map_or(0, |c| c.0 + c.1));
    let list = read_bad_blocks(&bad_blocks_path(image))?;
    let listed = list.as_deref().unwrap_or_default();
    let read = |offset: u32, size: usize| read_at(image, offset.into(), size);
    let (mut plan, since) = plan(&read, copies, list.as_deref(), &unit.bad, unit.board.device())?;
    let moved = match plan.moves() {
        [] => String::new(),
        moves => {
            log::info!("UBI blocks moved off this chip's bad blocks (from, to): {moves:#x?}");
            format!(". {} UBI blocks fall on this chip's bad blocks and are written to free ones instead", moves.len())
        }
    };
    let mut lost_before = plan.lost_copy();
    let lost = lost_before.map_or_else(String::new, |copy| {
        format!(". The U-Boot copy at {copy:#x} falls on a bad block; the unit is left with the other one")
    });
    let warning = damage_warning(unreadable_blocks(image)?);
    let damage = match listed.iter().filter(|block| (start..end).contains(*block) && !unit.bad.contains(*block)).count() {
        0 => String::new(),
        _ if !warning.is_empty() => String::new(),
        count => format!(". {count} blocks had uncorrectable pages when this backup was taken; they are written as read, any damage included"),
    };
    let cleared = match since.len() {
        0 => String::new(),
        count => format!(
            ". The image does not fit around this chip's bad blocks, so the {count} marked since the backup are cleared \
             and used again. Continue only if the backup is this thermostat's own"
        ),
    };
    if !confirm(&format!(
        "{warning}Erase and write NAND {start:#x}-{end:#x} from {}{moved}{lost}{damage}{cleared}",
        image.display()
    )) {
        return Err(failure("restore not confirmed; NAND untouched"));
    }
    if !since.is_empty() {
        unit.bad = stage(progress, "Clear the blocks marked bad since the backup", || unit.board.unmark_bad(&since))?;
        log::info!("Cleared {since:#x?}; bad blocks now: {:#x?}", unit.bad);
        plan = Restore::plan(&read, copies, listed, unit.bad.clone())?;
        lost_before = plan.lost_copy();
    }
    let known = unit.bad.len();
    let written = each_chunk(
        progress,
        "Restore",
        &chunks,
        |_, _| false,
        |offset, size| plan.write(&mut unit.board, offset, size),
    )
    .and_then(|()| {
        if keep {
            return Ok(());
        }
        stage(progress, "Regenerate the FCB and DBBT", || {
            plan.erase_boot_control(&mut unit.board)?;
            unit.board.write_boot_control(&plan.copies())
        })
    });
    let worn = plan.bad().len() - known;
    if worn > 0 {
        log::warn!(
            "Blocks marked bad in this restore: {:#x?}; moved (from, to): {:#x?}",
            &plan.bad()[known..],
            plan.moves()
        );
    }
    written?;
    stage(progress, "Check the FCB against the restored U-Boot copies", || match unit.board.fcb_firmware()? {
        None => Err(failure("no valid FCB after the restore; the boot ROM will not boot from NAND")),
        Some(fcb) if !fcb_matches(&fcb, copies) => {
            Err(failure(format!("the FCB points at {fcb:#x?}, the image has U-Boot at {copies:#x?}")))
        }
        Some(_) => Ok(()),
    })?;
    Ok(worn_blocks(worn, plan.lost_copy().filter(|_| lost_before.is_none())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use unfr0zen_core::Error;

    #[test]
    fn a_verify_leaves_out_the_listed_blocks_and_the_chips_table() {
        let dir = std::env::temp_dir().join(format!("unfr0zen-left-out-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("nand.bin");
        let table = [0x1ff8_0000, 0x1ffa_0000, 0x1ffc_0000, 0x1ffe_0000];
        assert_eq!(left_out(&image).unwrap(), table);
        write_bad_blocks(&bad_blocks_path(&image), &[0x7d0_0000]).unwrap();
        assert_eq!(left_out(&image).unwrap(), [&[0x7d0_0000][..], &table].concat());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blocks_marked_since_the_backup_are_those_its_list_does_not_name() {
        let table: Vec<u32> = table_blocks().collect();
        let bad = [&[0x454_0000, 0x7d0_0000][..], &table].concat();
        assert_eq!(marked_since(&bad, &table), [0x454_0000, 0x7d0_0000]);
        assert_eq!(marked_since(&bad, &[0x7d0_0000]), [0x454_0000], "the chip's table is not among them");
        assert!(marked_since(&bad, &bad).is_empty());
    }

    #[test]
    fn marks_made_since_the_backup_are_cleared_only_for_an_image_that_does_not_fit() {
        let blank = |_: u32, size: usize| Ok(vec![0xff; size]);
        let table: Vec<u32> = table_blocks().collect();
        // Room for 80 bad blocks.
        let marked =
            |count: u32| [&(0..count).map(|i| 0x800_0000 + i * BLOCK).collect::<Vec<_>>()[..], &table].concat();
        let cleared = |list: Option<&[u32]>, bad: &[u32], device| {
            plan(&blank, &[], list, bad, device).map(|(plan, since)| (plan.bad().len(), since.len()))
        };
        assert_eq!(cleared(Some(&table), &marked(80), Device::Onyx).unwrap(), (84, 0), "it fits");
        assert_eq!(cleared(Some(&table), &marked(81), Device::Onyx).unwrap(), (4, 81));
        assert_eq!(cleared(Some(&marked(2)), &marked(81), Device::Onyx).unwrap(), (6, 79), "the backup's stay");
        for (list, device) in
            [(Some(&marked(81)[..]), Device::Onyx), (None, Device::Onyx), (Some(&table), Device::Diamond3)]
        {
            let error = cleared(list, &marked(81), device).unwrap_err().to_string();
            assert!(error.contains("81 of this chip's blocks are bad; the image has room for 80"), "{error}");
        }
    }

    #[test]
    fn a_backup_with_more_unreadable_blocks_than_a_chip_wears_out_fails() {
        assert!(refuse_damaged(0).is_ok());
        assert!(refuse_damaged(80).is_ok());
        for count in [81, 454] {
            let error = refuse_damaged(count).unwrap_err().to_string();
            assert!(error.starts_with(&format!("{count} of this thermostat's 4096 memory blocks")), "{error}");
        }
    }

    #[test]
    fn a_damaged_backup_is_told_of_even_when_the_unit_does_not_start_again() {
        let lost = || Err(failure("no USB device"));
        assert!(outcome(Ok(()), Ok(())).is_ok());
        assert_eq!(outcome(Ok(()), lost()).unwrap_err().to_string(), "no USB device");
        assert_eq!(
            outcome(refuse_damaged(81), Ok(())).unwrap_err().to_string(),
            refuse_damaged(81).unwrap_err().to_string()
        );
        let both = outcome(refuse_damaged(81), lost()).unwrap_err().to_string();
        assert!(both.starts_with("81 of this thermostat's") && both.ends_with("start again: no USB device"), "{both}");
    }

    #[test]
    fn a_restore_warns_of_a_damaged_image_only() {
        assert_eq!(damage_warning(0), "");
        assert_eq!(damage_warning(80), "");
        assert!(damage_warning(454).starts_with("This backup is damaged: 454 of its 4096 memory blocks"));
    }

    #[test]
    fn a_restore_tells_of_the_blocks_that_failed_under_it() {
        assert_eq!(worn_blocks(0, None), "");
        assert_eq!(worn_blocks(1, None), ". 1 block failed and was marked bad");
        assert_eq!(
            worn_blocks(2, Some(0x10_0000)),
            ". 2 blocks failed and were marked bad; the U-Boot copy at 0x100000 is lost with them"
        );
    }

    #[test]
    fn a_restore_whose_image_fails_its_check_opens_no_log() {
        #[derive(Default)]
        struct Seen {
            steps: Vec<String>,
            notes: Vec<String>,
        }
        impl Progress for Seen {
            fn begin(&mut self, label: &str) {
                self.steps.push(label.to_string());
            }
            fn end(&mut self, _: &str, _: Duration, _: bool) {}
            fn status(&mut self, message: &str) {
                self.notes.push(message.to_string());
            }
            fn waiting(&mut self, _: &str) {}
        }
        let dir = std::env::temp_dir().join(format!("unfr0zen-restore-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("nand.bin");
        fs::write(&image, b"image").unwrap();
        fs::write(checksum_path(&image), "sum  nand.bin\n").unwrap();
        let unit = device::Unit { device: device::Device::Diamond3, port: "1".into(), id: crate::diamond3::usb::SDP };
        let mut seen = Seen::default();
        assert!(
            run(&Job::Restore(image), unit, Duration::ZERO, &mut seen, &mut |_| false, &Default::default()).is_err()
        );
        assert_eq!(seen.steps, ["Check the image's SHA-256"]);
        assert!(!seen.notes.iter().any(|note| note.starts_with("Detailed log")), "{:?}", seen.notes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_restore_asks_for_download_mode_before_it_hashes_the_image() {
        struct Steps(Vec<String>);
        impl Progress for Steps {
            fn begin(&mut self, label: &str) {
                self.0.push(label.to_string());
            }
            fn end(&mut self, _: &str, _: Duration, _: bool) {}
            fn status(&mut self, _: &str) {}
            fn waiting(&mut self, _: &str) {}
        }
        let dir = std::env::temp_dir().join(format!("unfr0zen-restore-order-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("nand.bin");
        fs::write(&image, b"image").unwrap();
        fs::write(checksum_path(&image), "sum  nand.bin\n").unwrap();
        let unit =
            device::Unit { device: device::Device::Diamond3, port: "1".into(), id: crate::diamond3::usb::APP_ACM };
        let cancel = device::CancelFlag::new(true.into());
        let mut steps = Steps(Vec::new());
        assert!(run(&Job::Restore(image), unit, Duration::ZERO, &mut steps, &mut |_| false, &cancel).is_err());
        assert_eq!(steps.0, [device::WAIT_USB_BOOT_STAGE]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[derive(Default)]
    struct ProgressLog {
        transfers: Vec<(u64, u64, u64)>,
        outcomes: Vec<bool>,
    }

    impl Progress for ProgressLog {
        fn begin(&mut self, _: &str) {}
        fn end(&mut self, _: &str, _: Duration, ok: bool) {
            self.outcomes.push(ok);
        }
        fn status(&mut self, _: &str) {}
        fn waiting(&mut self, _: &str) {}
        fn transfer(&mut self, done: u64, next: u64, total: u64) {
            self.transfers.push((done, next, total));
        }
    }

    #[test]
    fn only_the_listed_blocks_of_a_chunk_are_erased() {
        let block = BLOCK as usize;
        let mut data = vec![1u8; 3 * block];
        erase_blocks(&mut data, BOOT_SIZE, &[0, BOOT_SIZE + BLOCK, BOOT_SIZE + 3 * BLOCK]);
        assert!(data[..block].iter().all(|&b| b == 1));
        assert!(data[block..2 * block].iter().all(|&b| b == 0xff));
        assert!(data[2 * block..].iter().all(|&b| b == 1));
    }

    #[test]
    fn a_disconnect_ends_the_stage_without_retrying_or_advancing() {
        for verb in ["Back up", "Verify", "Restore"] {
            let mut progress = ProgressLog::default();
            let mut attempted = Vec::new();
            let error = each_chunk(
                &mut progress,
                verb,
                &[(0, 4), (4, 4), (8, 4)],
                |_, _| false,
                |offset, _| {
                    attempted.push(offset);
                    if offset == 4 {
                        Err(Error::Io("USB disconnected".into()))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap_err();
            assert!(matches!(error, Error::Io(ref message) if message == "USB disconnected"));
            assert_eq!(attempted, [0, 4]);
            assert_eq!(progress.transfers, [(0, 4, 12), (4, 4, 12)]);
            assert_eq!(progress.outcomes, [false]);
        }
    }

    #[test]
    fn a_resumed_backup_skips_saved_chunks_and_reports_completion() {
        let mut progress = ProgressLog::default();
        let mut attempted = Vec::new();
        each_chunk(
            &mut progress,
            "Back up",
            &[(0, 4), (4, 4)],
            |offset, _| offset == 0,
            |offset, _| {
                attempted.push(offset);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(attempted, [4]);
        assert_eq!(progress.transfers, [(4, 4, 8), (8, 0, 8)]);
        assert_eq!(progress.outcomes, [true]);
    }
}
