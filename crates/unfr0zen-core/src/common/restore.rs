//! A whole-NAND image written back through recovery U-Boot around the chip's
//! bad blocks, those it has and those it turns out to have.
//!
//! In the UBI partition a block is found by its headers, so one a volume
//! holds goes to a block the image holds free instead, and a free one is
//! dropped. The boot partition is read by place: a bad block there costs the
//! U-Boot copy it lies in, and the boot ROM falls back to the other. The
//! boot-control blocks hold copies of each other, and the area after the UBI
//! partition crash logs: both do without a bad block.
//!
//! A block that fails under the restore is recorded in the chip's own bad
//! block table, which the unit's system goes by, before its data goes
//! elsewhere: UBI must not find both. A restore run again finds it there.

use crate::common::recovery::{Fastboot, Recovery};
use crate::console::Serial;
use crate::diamond3::nand::{relocate_ubi, Peb, BBT_AREA, BLOCK, BOOT_SIZE, FIRMWARE, NAND_SIZE, UBI_END};
use crate::{device, Result};

/// The bad blocks the chip may have in its life, of its 4096.
pub const MOST_BAD: usize = 80;
/// The blocks that may fail in one restore. Wear takes them one at a time:
/// more are the fault of the writes, which marks would outlast.
const MOST_FAILED: usize = 4;
/// The blocks UBI reserves besides the volumes': two for the volume table,
/// one each for wear levelling and for atomic changes.
const UBI_OVERHEAD: usize = 4;
const VOLUME_TABLE: u32 = 0x7fff_efff;
const VOLUME_RECORD: usize = 172;
const VOLUMES: usize = 128;

/// What each UBI block holds, and those written elsewhere: (from, to).
type Layout = (Vec<Peb>, Vec<(u32, u32)>);

/// Reads bytes of the image at an offset.
pub type ReadImage<'a> = dyn Fn(u32, usize) -> Result<Vec<u8>> + 'a;

pub struct Restore<'a> {
    image: &'a ReadImage<'a>,
    copies: &'a [(u32, u32)],
    /// The blocks uncorrectable when the image was read.
    damaged: &'a [u32],
    /// The chip's bad blocks, its bad block table's own among them.
    bad: Vec<u32>,
    /// What each UBI block holds once restored.
    kinds: Vec<Peb>,
    /// The UBI blocks written elsewhere: (from, to).
    moves: Vec<(u32, u32)>,
    room: usize,
    /// How many blocks failed in this restore.
    failed: usize,
}

fn within(block: u32, (offset, size): (u32, u32)) -> bool {
    block < offset + size && offset < block + BLOCK
}

/// The good blocks the volumes in a volume table reserve, or None when a
/// record fails its CRC.
fn reserved_blocks(table: &[u8]) -> Option<usize> {
    table.as_chunks::<VOLUME_RECORD>().0.iter().take(VOLUMES).try_fold(0, |total, record| {
        let word = |at: usize| u32::from_be_bytes(record[at..at + 4].try_into().unwrap());
        (word(VOLUME_RECORD - 4) == !crc32fast::hash(&record[..VOLUME_RECORD - 4])).then(|| total + word(0) as usize)
    })
}

impl<'a> Restore<'a> {
    /// The restore of an image with U-Boot at `copies` onto a chip with these
    /// `bad` blocks, or why the chip cannot take it.
    pub fn plan(
        image: &'a ReadImage<'a>,
        copies: &'a [(u32, u32)],
        damaged: &'a [u32],
        bad: Vec<u32>,
    ) -> Result<Restore<'a>> {
        let mut kinds = Vec::new();
        let mut reserved = None;
        for block in (BOOT_SIZE..UBI_END).step_by(BLOCK as usize) {
            let headers = image(block, Peb::HEADERS)?;
            kinds.push(Peb::of(&headers));
            if reserved.is_none() && kinds.last() == Some(&Peb::Used) && Peb::volume(&headers) == VOLUME_TABLE {
                let data = Peb::data_offset(&headers);
                if data < BLOCK - (VOLUMES * VOLUME_RECORD) as u32 {
                    reserved = reserved_blocks(&image(block + data, VOLUMES * VOLUME_RECORD)?);
                }
            }
        }
        // UBI refuses to attach with fewer good blocks than its volumes reserve.
        let room = reserved.map_or(MOST_BAD, |reserved| kinds.len().saturating_sub(reserved + UBI_OVERHEAD));
        let mut restore =
            Restore { image, copies, damaged, bad: Vec::new(), kinds, moves: Vec::new(), room, failed: 0 };
        (restore.kinds, restore.moves) = restore.around(&bad)?;
        restore.bad = bad;
        Ok(restore)
    }

    /// The chip's bad blocks, with those found since.
    pub fn bad(&self) -> &[u32] {
        &self.bad
    }

    /// The UBI blocks written elsewhere than in the image: (from, to).
    pub fn moves(&self) -> &[(u32, u32)] {
        &self.moves
    }

    /// The U-Boot copy with a bad block in it, if one has.
    pub fn lost_copy(&self) -> Option<u32> {
        self.copies.iter().find(|copy| self.bad.iter().any(|&block| within(block, **copy))).map(|copy| copy.0)
    }

    /// The U-Boot copies in the order a new FCB names them: the boot ROM starts
    /// with the first, so one with a bad block in it comes last.
    pub fn copies(&self) -> Vec<(u32, u32)> {
        let mut copies = self.copies.to_vec();
        copies.sort_by_key(|copy| self.lost_copy() == Some(copy.0));
        copies
    }

    fn holds_data(&self, block: u32) -> Result<bool> {
        Ok((self.image)(block, BLOCK as usize)?.iter().any(|&byte| byte != 0xff))
    }

    /// The UBI blocks and moves with `found` bad too, or why the image does
    /// not fit the chip then.
    fn around(&self, found: &[u32]) -> Result<Layout> {
        let bad = [&self.bad, found].concat();
        let count = bad.iter().filter(|&&block| block < NAND_SIZE - BBT_AREA).count();
        if count > self.room {
            return device(format!("{count} of this chip's blocks are bad; the image has room for {}", self.room));
        }
        for &block in found.iter().filter(|block| (FIRMWARE..BOOT_SIZE).contains(*block)) {
            let whole = |copy: &(u32, u32)| !bad.iter().any(|&block| within(block, *copy));
            let spared = self.copies.iter().any(|copy| within(block, *copy)) && self.copies.iter().any(whole);
            if !spared && self.holds_data(block)? {
                return device(format!(
                    "NAND block {block:#x} is bad on this chip but holds data in the image that the unit needs to boot"
                ));
            }
        }
        let mut kinds = self.kinds.clone();
        let mut moves = self.moves.clone();
        for (from, to) in relocate_ubi(&mut kinds, &bad, self.damaged)? {
            // A block moved before moves on.
            match moves.iter_mut().find(|earlier| earlier.1 == from) {
                Some(earlier) => earlier.1 = to,
                None => moves.push((from, to)),
            }
        }
        Ok((kinds, moves))
    }

    /// The image's `offset..offset + size` as the restore writes it: each moved
    /// block in its new place, and the chip's bad blocks erased.
    fn chunk(&self, offset: u32, size: u32) -> Result<Vec<u8>> {
        let mut data = (self.image)(offset, size as usize)?;
        let chunk = offset..offset + size;
        for &(from, to) in self.moves.iter().filter(|(_, to)| chunk.contains(to)) {
            let at = (to - offset) as usize;
            data[at..at + BLOCK as usize].copy_from_slice(&(self.image)(from, BLOCK as usize)?);
        }
        for &block in self.bad.iter().filter(|block| chunk.contains(*block)) {
            let at = (block - offset) as usize;
            data[at..at + BLOCK as usize].fill(0xff);
        }
        Ok(data)
    }

    /// Writes the image's `offset..offset + size`, whole blocks.
    pub fn write<S: Serial, F: Fastboot>(&mut self, board: &mut Recovery<S, F>, offset: u32, size: u32) -> Result<()> {
        let data = self.chunk(offset, size)?;
        self.write_data(board, offset, &data)
    }

    /// Erases the blocks the FCB and DBBT are regenerated in.
    pub fn erase_boot_control<S: Serial, F: Fastboot>(&mut self, board: &mut Recovery<S, F>) -> Result<()> {
        self.write_data(board, 0, &[0xff; FIRMWARE as usize])
    }

    fn write_data<S: Serial, F: Fastboot>(
        &mut self,
        board: &mut Recovery<S, F>,
        offset: u32,
        data: &[u8],
    ) -> Result<()> {
        let end = offset + data.len() as u32;
        let mut found = board.write_nand(offset, data, &self.bad)?;
        while !found.is_empty() {
            let before = self.moves.clone();
            self.failed += found.len();
            if self.failed > MOST_FAILED {
                return device(format!(
                    "{} blocks failed in this restore, too many to be worn out; stopped without marking {found:#x?} bad",
                    self.failed
                ));
            }
            // Planned before anything is recorded.
            let (kinds, moves) = self.around(&found)?;
            for &block in &found {
                log::warn!("NAND block {block:#x} fails to erase or to hold data; marking it bad");
                board.mark_bad(block)?;
                self.bad.push(block);
            }
            (self.kinds, self.moves) = (kinds, moves);
            found.clear();
            // Those that land further on are written with their chunk.
            for (from, to) in self.moves.clone() {
                if to < end && !before.contains(&(from, to)) {
                    found.extend(board.write_nand(to, &self.chunk(to, BLOCK)?, &self.bad)?);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::recovery::tests::{board_for, Unit, Wear, FAULT};
    use crate::Device;

    const COPIES: [(u32, u32); 2] = [(0x10_0000, 0x6_6800), (0x28_0000, 0x6_6800)];
    const SIZE: usize = BLOCK as usize;

    fn ubi(index: u32) -> u32 {
        BOOT_SIZE + index * BLOCK
    }

    /// The volume table of an image whose volumes reserve `blocks`.
    fn volume_table(blocks: u32) -> Vec<u8> {
        let mut table = Vec::new();
        for reserved in std::iter::once(blocks).chain([0; VOLUMES - 1]) {
            let mut record = vec![0u8; VOLUME_RECORD - 4];
            record[..4].copy_from_slice(&reserved.to_be_bytes());
            record.extend((!crc32fast::hash(&record)).to_be_bytes());
            table.extend(record);
        }
        table
    }

    /// A block of the image: U-Boot in its copies, then a UBI partition whose
    /// first block holds the volume table, the next `used` a volume, and the
    /// rest nothing; a crash log after it.
    fn image_block(block: u32, used: u32) -> Vec<u8> {
        let mut data = vec![0xff; SIZE];
        if COPIES.iter().any(|copy| within(block, *copy)) || block == UBI_END {
            data.fill((block / BLOCK) as u8);
        } else if (BOOT_SIZE..ubi(1 + used)).contains(&block) {
            let volume = if block == BOOT_SIZE { VOLUME_TABLE } else { 3 };
            data.fill((block / BLOCK) as u8);
            data[..4].copy_from_slice(b"UBI#");
            data[20..24].copy_from_slice(&0x1000u32.to_be_bytes());
            data[0x800..0x804].copy_from_slice(b"UBI!");
            data[0x808..0x80c].copy_from_slice(&volume.to_be_bytes());
            if block == BOOT_SIZE {
                let table = volume_table(3916);
                data[0x1000..0x1000 + table.len()].copy_from_slice(&table);
            }
        }
        data
    }

    fn image(used: u32) -> impl Fn(u32, usize) -> Result<Vec<u8>> {
        move |offset, size| {
            let first = offset / BLOCK * BLOCK;
            let blocks = (first..offset + size as u32).step_by(SIZE);
            let data = if size <= SIZE && offset == first {
                image_block(first, used)
            } else {
                blocks.flat_map(|block| image_block(block, used)).collect()
            };
            Ok(data[(offset - first) as usize..][..size].to_vec())
        }
    }

    fn worn(blocks: &[(u32, Wear)]) -> Unit {
        let worn = blocks.iter().map(|&(block, wear)| (block, (wear, FAULT))).collect();
        Unit { worn, dram: 0x0800_0000, ..Unit::default() }
    }

    #[test]
    fn a_block_that_dies_is_marked_bad_and_its_data_moved() {
        for target in [Device::Diamond3, Device::Onyx] {
            for wear in [Wear::Erase, Wear::Program, Wear::Read] {
                let image = image(5);
                let (mut board, unit) = board_for(worn(&[(ubi(3), wear)]), target);
                let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
                restore.write(&mut board, BOOT_SIZE, 8 * BLOCK).unwrap();
                assert_eq!(unit.borrow().marked, [ubi(3)].into(), "{wear:?}");
                // Its new place, the partition's last block, comes with its chunk.
                assert_eq!(restore.moves(), [(ubi(3), ubi(3999))]);
                restore.write(&mut board, ubi(3992), 8 * BLOCK).unwrap();
                let unit = unit.borrow();
                assert_eq!(unit.nand[&ubi(3999)], image_block(ubi(3), 5), "{wear:?}");
                for i in [0, 1, 2, 4, 5] {
                    assert_eq!(unit.nand[&ubi(i)], image_block(ubi(i), 5), "{wear:?}, block {i}");
                }
            }
        }
    }

    #[test]
    fn a_restore_run_again_leaves_the_marked_block_alone() {
        let image = image(5);
        let (mut board, unit) = board_for(worn(&[(ubi(3), Wear::Erase)]), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        restore.write(&mut board, BOOT_SIZE, 8 * BLOCK).unwrap();
        unit.borrow_mut().lines.clear();
        let bad: Vec<u32> = unit.borrow().marked.iter().copied().collect();
        let mut again = Restore::plan(&image, &COPIES, &[], bad).unwrap();
        assert_eq!(again.moves(), [(ubi(3), ubi(3999))]);
        again.write(&mut board, BOOT_SIZE, 8 * BLOCK).unwrap();
        assert_eq!(again.bad(), [ubi(3)]);
        let writes = ["nand erase", "nand write", "nand markbad"];
        let touching = |line: &&String| writes.iter().any(|w| line.starts_with(w));
        let lines = unit.borrow().lines.iter().filter(touching).cloned().collect::<Vec<_>>();
        assert_eq!(lines.len(), 4, "one erase and write on either side of it: {lines:#?}");
    }

    #[test]
    fn a_new_place_that_dies_too_is_left_for_the_next() {
        let image = image(5);
        let blocks = [(ubi(3), Wear::Erase), (ubi(3999), Wear::Program), (ubi(3998), Wear::Read)];
        let (mut board, unit) = board_for(worn(&blocks), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        restore.write(&mut board, BOOT_SIZE, 8 * BLOCK).unwrap();
        restore.write(&mut board, ubi(3992), 8 * BLOCK).unwrap();
        assert_eq!(unit.borrow().marked, blocks.map(|(block, _)| block).into());
        assert_eq!(restore.moves(), [(ubi(3), ubi(3997))]);
        assert_eq!(unit.borrow().nand[&ubi(3997)], image_block(ubi(3), 5));
    }

    #[test]
    fn a_block_that_fails_once_is_not_marked() {
        let image = image(5);
        let unit = Unit { worn: [(ubi(3), (Wear::Program, 1))].into(), dram: 0x0800_0000, ..Unit::default() };
        let (mut board, unit) = board_for(unit, Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        restore.write(&mut board, BOOT_SIZE, 8 * BLOCK).unwrap();
        assert!(unit.borrow().marked.is_empty() && restore.moves().is_empty());
        assert_eq!(unit.borrow().nand[&ubi(3)], image_block(ubi(3), 5));
    }

    #[test]
    fn a_fault_of_every_block_marks_none() {
        let image = image(5);
        let all: Vec<(u32, Wear)> = (0..100).map(|i| (ubi(i), Wear::Erase)).collect();
        let (mut board, unit) = board_for(worn(&all), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        let error = restore.write(&mut board, BOOT_SIZE, 100 * BLOCK).unwrap_err().to_string();
        assert!(error.starts_with("100 blocks failed in this restore"), "{error}");
        assert!(unit.borrow().marked.is_empty());
    }

    #[test]
    fn a_restore_marks_few_blocks_over_all_its_chunks() {
        let image = image(50);
        let some: Vec<(u32, Wear)> = (0..5).map(|i| (ubi(8 * i + 3), Wear::Program)).collect();
        let (mut board, unit) = board_for(worn(&some), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        for i in 0..4 {
            restore.write(&mut board, ubi(8 * i), 8 * BLOCK).unwrap();
        }
        let error = restore.write(&mut board, ubi(32), 8 * BLOCK).unwrap_err().to_string();
        assert!(error.starts_with("5 blocks failed in this restore"), "{error}");
        assert_eq!(unit.borrow().marked, some[..4].iter().map(|&(block, _)| block).collect());
    }

    #[test]
    fn the_volumes_leave_room_for_so_many_bad_blocks() {
        let image = image(5);
        let bad = |count: u32| (100..100 + count).map(ubi).collect::<Vec<_>>();
        assert!(Restore::plan(&image, &COPIES, &[], bad(80)).is_ok());
        assert!(Restore::plan(&image, &COPIES, &[], bad(81)).is_err());
        // The chip's own table counts for nothing.
        let table = (1..=4).map(|i| NAND_SIZE - i * BLOCK);
        assert!(Restore::plan(&image, &COPIES, &[], bad(80).into_iter().chain(table).collect()).is_ok());
        let mut table = volume_table(3916);
        assert_eq!(reserved_blocks(&table), Some(3916));
        table[0] ^= 1;
        assert_eq!(reserved_blocks(&table), None);
    }

    #[test]
    fn one_u_boot_copy_may_be_lost_but_not_both() {
        let image = image(5);
        let (first, second) = (COPIES[0].0 + BLOCK, COPIES[1].0);
        let (mut board, unit) = board_for(worn(&[(first, Wear::Program)]), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        assert_eq!(restore.lost_copy(), None);
        restore.write(&mut board, FIRMWARE, BOOT_SIZE - FIRMWARE).unwrap();
        assert_eq!(unit.borrow().marked, [first].into());
        assert_eq!(restore.lost_copy(), Some(COPIES[0].0));
        assert_eq!(restore.copies(), [COPIES[1], COPIES[0]], "the boot ROM starts with the whole one");
        assert_eq!(unit.borrow().nand[&second], image_block(second, 5));

        assert_eq!(Restore::plan(&image, &COPIES, &[], vec![first]).unwrap().lost_copy(), Some(COPIES[0].0));
        assert!(Restore::plan(&image, &COPIES, &[], vec![first, second]).is_err());

        let (mut board, unit) = board_for(worn(&[(first, Wear::Erase), (second, Wear::Erase)]), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        let error = restore.write(&mut board, FIRMWARE, BOOT_SIZE - FIRMWARE).unwrap_err().to_string();
        assert!(error.contains("needs to boot"), "{error}");
        assert!(unit.borrow().marked.is_empty());
    }

    #[test]
    fn a_dead_boot_control_block_is_marked_before_the_fcb_is_written() {
        let image = image(5);
        let (mut board, unit) = board_for(worn(&[(BLOCK, Wear::Erase)]), Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        restore.erase_boot_control(&mut board).unwrap();
        assert_eq!(unit.borrow().marked, [BLOCK].into());
        assert!(!unit.borrow().lines.iter().any(|line| line.contains(&format!("{:#x}", FIRMWARE + BLOCK))));
    }

    #[test]
    fn a_crash_log_on_a_bad_block_is_dropped() {
        let image = image(5);
        let restore = Restore::plan(&image, &COPIES, &[], vec![UBI_END]).unwrap();
        assert!(restore.moves().is_empty());
        assert!(restore.chunk(UBI_END, BLOCK).unwrap().iter().all(|&byte| byte == 0xff));
    }

    #[test]
    fn a_dead_block_that_cannot_be_marked_stops_the_restore() {
        let image = image(5);
        let unit = Unit { unmarkable: true, ..worn(&[(ubi(3), Wear::Erase)]) };
        let (mut board, unit) = board_for(unit, Device::Onyx);
        let mut restore = Restore::plan(&image, &COPIES, &[], vec![]).unwrap();
        let error = restore.write(&mut board, BOOT_SIZE, 8 * BLOCK).unwrap_err().to_string();
        assert!(error.contains(&format!("{:#x}", ubi(3))), "{error}");
        assert!(restore.moves().is_empty() && restore.bad().is_empty());
        assert_eq!(unit.borrow().nand[&ubi(5)], image_block(ubi(5), 5), "the rest of the chunk is written");
    }
}
