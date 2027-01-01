//! The whole NAND as an ECC-corrected logical image, through recovery U-Boot:
//! 2048-byte pages, no OOB, byte offset equal to NAND offset. Reads go through
//! `nand read` and the fastboot buffer; writes through `nand write.trimffs`
//! (erased pages stay erased for UBI). Port of scripts/backup_nand.py.
//!
//! Both commands skip bad blocks and carry on in the next good one, which
//! would shift everything after. So every access is split around the bad
//! blocks: they read as erased and are never written.
//!
//! A block with a page the ECC cannot correct is not bad on the chip: U-Boot
//! still hands over what it read, and UBI copes with such pages itself. So a
//! read names those blocks for the caller to record instead of failing.

use std::time::Duration;

use crate::common::recovery::Recovery;
use crate::common::recovery::{fcb_fields, is_ivt, Fastboot};
use crate::console::Serial;
use crate::{device, Result};

pub const NAND_SIZE: u32 = 0x2000_0000;
/// The boot partition. The ROM's boot-control pages in its first blocks are
/// not BCH18, so ECC errors there are expected and its pages kept as read.
pub const BOOT_SIZE: u32 = 0x40_0000;
/// The FCB/DBBT copies in the first four erase blocks.
pub const BOOT_CONTROL: u32 = 0x8_0000;
const CHUNK: u32 = 0x400_0000;
const PAGE: u32 = 0x800;
pub const BLOCK: u32 = 0x2_0000;
/// The first U-Boot copy may start here, after the FCB and DBBT search areas.
pub const FIRMWARE: u32 = 0x10_0000;
/// Stock U-Boot and Linux keep their flash bad block table in the last 4 blocks.
pub const BBT_AREA: u32 = 4 * BLOCK;

fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The boot partition, then the rest in fastboot-buffer-sized pieces:
/// (offset, size) covering `start..end`.
pub fn chunks(start: u32, end: u32) -> Vec<(u32, u32)> {
    chunks_with_limit(start, end, CHUNK)
}

pub fn chunks_with_limit(start: u32, end: u32, limit: u32) -> Vec<(u32, u32)> {
    assert!(limit >= BLOCK && limit.is_multiple_of(BLOCK));
    let mut chunks = Vec::new();
    if start < BOOT_SIZE {
        chunks.push((start, BOOT_SIZE - start));
    }
    let mut offset = start.max(BOOT_SIZE);
    while offset < end {
        chunks.push((offset, limit.min(end - offset)));
        offset += limit;
    }
    chunks
}

/// Every chunk of the whole NAND.
pub fn all_chunks() -> Vec<(u32, u32)> {
    chunks(0, NAND_SIZE)
}

/// What restore writes: the FCB blocks only when they must be regenerated
/// anyway, and never the chip's own bad block table at the end.
pub fn restore_chunks(keep_fcb: bool) -> Vec<(u32, u32)> {
    chunks(if keep_fcb { BOOT_CONTROL } else { FIRMWARE }, NAND_SIZE - BBT_AREA)
}

/// The end of the UBI partition, mtdparts' 500m(ubipart) after the boot
/// partition.
pub const UBI_END: u32 = BOOT_SIZE + 500 * 0x10_0000;
/// The fastmap's volume IDs: its blocks record where the others lie.
const UBI_FASTMAP: std::ops::RangeInclusive<u32> = 0x7fff_f000..=0x7fff_f001;

/// What a UBI partition block holds in an image, from its first two pages:
/// the erase counter header, then the volume ID header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peb {
    /// Erased: UBI formats it when it attaches.
    Erased,
    /// An erase counter and no volume: UBI's free pool.
    Free,
    /// A block of a volume.
    Used,
    /// A block of the fastmap.
    Fastmap,
    /// No UBI headers.
    Unknown,
}

impl Peb {
    /// The bytes [`Peb::of`] reads from the start of a block.
    pub const HEADERS: usize = 2 * PAGE as usize;

    pub fn of(headers: &[u8]) -> Peb {
        let erased = |bytes: &[u8]| bytes.iter().all(|&b| b == 0xff);
        let (ec, vid) = headers[..Self::HEADERS].split_at(PAGE as usize);
        if erased(ec) && erased(vid) {
            Peb::Erased
        } else if !ec.starts_with(b"UBI#") {
            Peb::Unknown
        } else if erased(vid) {
            Peb::Free
        } else if !vid.starts_with(b"UBI!") {
            Peb::Unknown
        } else if UBI_FASTMAP.contains(&Self::volume(headers)) {
            Peb::Fastmap
        } else {
            Peb::Used
        }
    }

    /// The volume a [`Peb::Used`] block's headers name.
    pub fn volume(headers: &[u8]) -> u32 {
        be_word(headers, PAGE as usize + 8)
    }

    /// Where in the block its headers put the volume's data.
    pub fn data_offset(headers: &[u8]) -> u32 {
        be_word(headers, 20)
    }
}

fn be_word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// Where the image's UBI blocks that fall on this chip's `bad` blocks are
/// written instead, as (from, to): each volume's block into one the image
/// holds free or erased, the last first, and a free one dropped. UBI finds
/// a block by its headers, not its place, unless a fastmap records them.
/// `kinds` holds each UBI block's [`Peb`] in order, and is left as the moves
/// make it; `damaged` blocks, uncorrectable when the image was read, are not
/// reused, and dropped where the damage took their headers.
pub fn relocate_ubi(kinds: &mut [Peb], bad: &[u32], damaged: &[u32]) -> Result<Vec<(u32, u32)>> {
    let at = |index: usize| BOOT_SIZE + index as u32 * BLOCK;
    let fastmap = kinds.contains(&Peb::Fastmap);
    let mut moves = Vec::new();
    for &block in bad.iter().filter(|&&block| (BOOT_SIZE..UBI_END).contains(&block)) {
        let index = ((block - BOOT_SIZE) / BLOCK) as usize;
        match kinds[index] {
            Peb::Erased | Peb::Free => {}
            Peb::Unknown if damaged.contains(&block) => {}
            Peb::Used if !fastmap => {
                let spare = kinds.iter().enumerate().rposition(|(i, kind)| {
                    matches!(kind, Peb::Free | Peb::Erased) && !bad.contains(&at(i)) && !damaged.contains(&at(i))
                });
                let Some(to) = spare else {
                    return device(format!("no free UBI block left in the image for its block {block:#x}"));
                };
                kinds.swap(index, to);
                moves.push((block, at(to)));
            }
            Peb::Used | Peb::Fastmap => {
                return device(format!(
                    "UBI block {block:#x} is bad on this chip, and the image's fastmap pins it there"
                ))
            }
            Peb::Unknown => {
                return device(format!(
                    "block {block:#x} is bad on this chip and holds data without UBI headers in the image"
                ))
            }
        }
    }
    Ok(moves)
}

/// `offset..offset + size` in pieces `nand read` and `nand write` take as they
/// are: (offset, size, bad) each, split where the boot-control blocks end and
/// around each bad block.
fn pieces(offset: u32, size: u32, bad: &[u32]) -> Vec<(u32, u32, bool)> {
    let end = offset + size;
    let mut cuts = vec![offset, end, BOOT_CONTROL];
    cuts.extend(bad.iter().flat_map(|&block| [block, block + BLOCK]));
    cuts.retain(|&cut| offset <= cut && cut <= end);
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .map(|w| (w[0], w[1] - w[0], bad.iter().any(|&block| block <= w[0] && w[0] < block + BLOCK)))
        .collect()
}

/// The blocks `nand bad` lists, as U-Boot prints them ("  %08llx"), up to
/// the prompt. Output without the list, or with any other line in it, is an error.
pub fn bad_blocks(response: &str) -> Result<Vec<u32>> {
    let Some((_, list)) = response.split_once("bad blocks:") else {
        return device(format!("nand bad printed no bad block list: {}", response.trim()));
    };
    let list = list.trim_end();
    list.strip_suffix("=>")
        .unwrap_or(list)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match u32::from_str_radix(line, 16) {
            Ok(offset) if line.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(offset),
            _ => device(format!("nand bad printed {line:?}, not a block offset")),
        })
        .collect()
}

/// (offset, size) of each U-Boot copy in an image's boot partition, from its IVT.
pub fn image_firmware(boot: &[u8]) -> Result<Vec<(u32, u32)>> {
    let word = |at: usize| boot.get(at..at + 4).map(|w| u32::from_le_bytes(w.try_into().unwrap()));
    let mut copies = Vec::new();
    for offset in (FIRMWARE..BOOT_SIZE).step_by(BLOCK as usize) {
        let ivt = (offset + 0x400) as usize;
        let (Some(header), Some(boot_data), Some(own)) = (word(ivt), word(ivt + 16), word(ivt + 20)) else {
            return device("the image's boot partition is cut short");
        };
        if !is_ivt(header) {
            continue;
        }
        // boot_data is an address in the loaded image, which starts 0x400 before the IVT.
        let length = boot_data.checked_sub(own).and_then(|d| word(ivt + d as usize + 4));
        let size = length.map(|l| l.div_ceil(PAGE) * PAGE);
        match size {
            Some(size) if size > 0 && size <= BOOT_SIZE - offset => copies.push((offset, size)),
            _ => return device(format!("U-Boot IVT at {offset:#x} gives an impossible length {length:?}")),
        }
    }
    Ok(copies)
}

/// Whether each U-Boot copy the FCB names is one of the image's, with room for it.
pub fn fcb_matches(fcb: &[(u32, u32)], copies: &[(u32, u32)]) -> bool {
    fcb.iter().all(|(offset, size)| copies.iter().any(|(o, s)| o == offset && size >= s))
}

/// What U-Boot prints for each block the chip fails to erase.
const ERASE_FAILURE: &str = "MTD Erase failure: -5";
/// What it ends with at the first one the chip fails to program.
const WRITE_FAILURE: &str = " failed -5";

impl<S: Serial, F: Fastboot> Recovery<S, F> {
    /// The bad blocks, those of the chip's own bad block table among them.
    pub fn bad_blocks(&mut self) -> Result<Vec<u32>> {
        bad_blocks(&self.console.command("nand bad", seconds(60))?)
    }

    /// Reads NAND into the fastboot buffer, `bad` blocks as erased, and returns
    /// the blocks with pages the ECC cannot correct, which stay in RAM as read.
    /// U-Boot reads to the end of a failing read but names only its start, so
    /// the blocks of such a read are read again on their own to find them.
    fn nand_to_ram(&mut self, offset: u32, size: u32, bad: &[u32]) -> Result<Vec<u32>> {
        let ram_base = self.buffer_address();
        let mut uncorrectable = Vec::new();
        for (at, size, is_bad) in pieces(offset, size, bad) {
            let address = ram_base + (at - offset);
            if is_bad {
                self.console.command(&format!("mw.b {address:#x} 0xff {size:#x}"), seconds(10))?;
            } else if !self.nand_to_address(address, at, size)? {
                for block in (at..at + size).step_by(BLOCK as usize) {
                    let length = BLOCK.min(at + size - block);
                    if !self.nand_to_address(address + (block - at), block, length)? {
                        uncorrectable.push(block);
                    }
                }
            }
        }
        Ok(uncorrectable)
    }

    /// Whether the read came back free of uncorrectable pages. The boot-control
    /// blocks are not BCH18, so ECC errors do not count there; they are read on
    /// their own, as U-Boot names only the start of a read that fails.
    fn nand_to_address(&mut self, address: u32, offset: u32, size: u32) -> Result<bool> {
        let response = self
            .console
            .command_allow_failure(&format!("nand read {address:#x} {offset:#x} {size:#x}"), seconds(120))?;
        if response.contains(&format!("NAND read from offset {offset:x} failed -74")) {
            return Ok(offset + size <= BOOT_CONTROL);
        }
        if !response.contains(&format!("{size} bytes read: OK")) {
            return device(format!("nand read at {offset:#x} failed: {}", response.trim()));
        }
        Ok(true)
    }

    /// NAND as it reads now, and the blocks in it with uncorrectable pages.
    pub fn read_nand(&mut self, offset: u32, size: u32, bad: &[u32]) -> Result<(Vec<u8>, Vec<u32>)> {
        if size as usize > self.buffer_capacity() {
            return device("NAND read exceeds the fastboot buffer");
        }
        let uncorrectable = self.nand_to_ram(offset, size, bad)?;
        Ok((self.upload_ram(size as usize)?, uncorrectable))
    }

    /// The CRC32 of NAND as it reads now, computed on the unit, and the blocks in
    /// it with uncorrectable pages, which count as erased: such a page reads
    /// differently each time.
    pub fn tolerant_nand_crc(&mut self, offset: u32, size: u32, bad: &[u32]) -> Result<(u32, Vec<u32>)> {
        let ram_base = self.buffer_address();
        if size as usize > self.buffer_capacity() {
            return device("NAND read exceeds the fastboot buffer");
        }
        let uncorrectable = self.nand_to_ram(offset, size, bad)?;
        for &block in &uncorrectable {
            let (address, length) = (ram_base + (block - offset), BLOCK.min(offset + size - block));
            self.console.command(&format!("mw.b {address:#x} 0xff {length:#x}"), seconds(10))?;
        }
        Ok((self.checked_crc(ram_base, size as usize)?, uncorrectable))
    }

    /// Erases NAND at `offset` and writes `data` there but in the `bad` blocks,
    /// checked in RAM first and read back after: `data` must be erased there.
    /// Returns the blocks that twice failed to erase, to program or to read
    /// back; the others hold `data`.
    pub fn write_nand(&mut self, offset: u32, data: &[u8], bad: &[u32]) -> Result<Vec<u32>> {
        let mut failed = Vec::new();
        for block in self.try_write(offset, data, bad)? {
            let at = (block - offset) as usize;
            failed.extend(self.try_write(block, &data[at..data.len().min(at + BLOCK as usize)], &[])?);
        }
        Ok(failed)
    }

    /// As write_nand, returning the blocks that failed once.
    fn try_write(&mut self, offset: u32, data: &[u8], bad: &[u32]) -> Result<Vec<u32>> {
        let ram_base = self.buffer_address();
        let (size, _) = self.stage(data)?;
        let mut failed = Vec::new();
        for (at, size, is_bad) in pieces(offset, size as u32, bad) {
            if is_bad || self.program(ram_base + (at - offset), at, size)? {
                continue;
            }
            // U-Boot does not say which block failed: each on its own does.
            for block in (at..at + size).step_by(BLOCK as usize) {
                if !self.program(ram_base + (block - offset), block, BLOCK.min(at + size - block))? {
                    failed.push(block);
                }
            }
        }
        let skipped = [bad, failed.as_slice()].concat();
        let (actual, uncorrectable) = self.tolerant_nand_crc(offset, size as u32, &skipped)?;
        failed.extend(uncorrectable);
        let mut expected = data.to_vec();
        for &block in &failed {
            let at = (block - offset) as usize;
            let end = expected.len().min(at + BLOCK as usize);
            expected[at..end].fill(0xff);
        }
        let expected = crc32fast::hash(&expected);
        if actual != expected {
            return device(format!(
                "NAND {offset:#x}+{size:#x} reads back as CRC32 {actual:08x}, \
                                   the image has {expected:08x}"
            ));
        }
        Ok(failed)
    }

    /// Erases NAND at `offset` and writes it from RAM. False when a block of
    /// it fails: U-Boot goes on past one that does not erase and ends with OK,
    /// and stops at one that does not program.
    fn program(&mut self, address: u32, offset: u32, size: u32) -> Result<bool> {
        let response = self.console.command(&format!("nand erase {offset:#x} {size:#x}"), seconds(120))?;
        if response.contains(ERASE_FAILURE) {
            return Ok(false);
        }
        if !response.contains("OK") || response.contains("Erase failure") {
            return device(format!("nand erase at {offset:#x} failed: {}", response.trim()));
        }
        let write = format!("nand write.trimffs {address:#x} {offset:#x} {size:#x}");
        let response = self.console.command(&write, seconds(300))?;
        if response.contains(WRITE_FAILURE) {
            return Ok(false);
        }
        if !response.contains(&format!("{size} bytes written: OK")) {
            return device(format!("nand write at {offset:#x} failed: {}", response.trim()));
        }
        Ok(true)
    }

    /// Records a block as bad in the chip's bad block table, which the unit's
    /// own system goes by.
    pub fn mark_bad(&mut self, block: u32) -> Result<()> {
        let response = self.console.command(&format!("nand markbad {block:#x}"), seconds(60))?;
        if !response.contains("successfully marked as bad") {
            return device(format!(
                "NAND block {block:#x} fails to erase or to hold data, and could not be marked bad: {}",
                response.trim()
            ));
        }
        Ok(())
    }

    /// Erases `blocks` and their bad marks, and returns the blocks bad after
    /// it. A mark is in the block and in the chip's bad block table, which
    /// U-Boot makes anew from the blocks' own once it is erased: one that the
    /// table alone held is put back.
    pub fn unmark_bad(&mut self, blocks: &[u32]) -> Result<Vec<u32>> {
        let before = self.bad_blocks()?;
        for (offset, size) in blocks.iter().map(|&block| (block, BLOCK)).chain([(NAND_SIZE - BBT_AREA, BBT_AREA)]) {
            let response = self.console.command(&format!("nand scrub -y {offset:#x} {size:#x}"), seconds(60))?;
            if !response.contains("OK") {
                return device(format!("nand scrub at {offset:#x} failed: {}", response.trim()));
            }
        }
        let mut bad = self.bad_blocks()?;
        for block in before {
            if !blocks.contains(&block) && !bad.contains(&block) {
                self.mark_bad(block)?;
                bad.push(block);
            }
        }
        bad.sort_unstable();
        Ok(bad)
    }

    /// The U-Boot copies the FCB in NAND names, or None without a valid FCB.
    pub fn fcb_firmware(&mut self) -> Result<Option<Vec<(u32, u32)>>> {
        let response = self.console.command_allow_failure("nandbcb dump 0", seconds(60))?;
        Ok(fcb_fields(&response).map(|f| {
            let page = |key: &str| f[key] as u32 * PAGE;
            vec![(page("fw1_start"), page("fw1_pages")), (page("fw2_start"), page("fw2_pages"))]
        }))
    }

    /// Writes a new FCB and DBBT for the two U-Boot copies, in erased blocks.
    pub fn write_boot_control(&mut self, copies: &[(u32, u32)]) -> Result<()> {
        let &[(fw1, size1), (fw2, size2)] = copies else {
            return device(format!("the FCB needs two U-Boot copies; the image has {}", copies.len()));
        };
        let response = self.console.command_allow_failure(
            &format!("nandbcb bcbonly 0 {fw1:#x} {size1:#x} {fw2:#x} {size2:#x}"),
            seconds(60),
        )?;
        // It erases the FCB's first blocks itself before it writes them.
        if response.contains("ERROR") || response.contains(ERASE_FAILURE) {
            return device(format!("nandbcb bcbonly failed: {}", response.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::recovery::tests::{board, board_for, uboot, Unit, Wear, FAULT};
    use crate::Device;

    #[test]
    fn chunks_cover_the_nand_once() {
        let all = all_chunks();
        assert_eq!(all[0], (0, BOOT_SIZE));
        assert_eq!(all.len(), 9);
        assert_eq!(all.iter().map(|c| c.1 as u64).sum::<u64>(), NAND_SIZE as u64);
        assert!(all.windows(2).all(|w| w[0].0 + w[0].1 == w[1].0));
        let restore = restore_chunks(true);
        assert_eq!(restore[0], (BOOT_CONTROL, BOOT_SIZE - BOOT_CONTROL));
        assert_eq!(restore.last().map(|c| c.0 + c.1), Some(NAND_SIZE - BBT_AREA));
        assert_eq!(restore_chunks(false)[0].0, FIRMWARE);
    }

    fn headers(ec: &[u8], vid: &[u8]) -> Vec<u8> {
        let mut block = vec![0xff; Peb::HEADERS];
        block[..ec.len()].copy_from_slice(ec);
        block[PAGE as usize..PAGE as usize + vid.len()].copy_from_slice(vid);
        block
    }

    #[test]
    fn ubi_blocks_are_told_apart_by_their_headers() {
        let volume = |id: u32| [&b"UBI!\x01\x01\x00\x00"[..], &id.to_be_bytes()].concat();
        assert_eq!(Peb::of(&headers(b"", b"")), Peb::Erased);
        assert_eq!(Peb::of(&headers(b"UBI#\x01", b"")), Peb::Free);
        assert_eq!(Peb::of(&headers(b"UBI#\x01", &volume(3))), Peb::Used);
        assert_eq!(Peb::of(&headers(b"UBI#\x01", &volume(0x7fff_efff))), Peb::Used);
        assert_eq!(Peb::of(&headers(b"UBI#\x01", &volume(0x7fff_f000))), Peb::Fastmap);
        assert_eq!(Peb::of(&headers(b"hsqs", b"")), Peb::Unknown);
        assert_eq!(Peb::of(&headers(b"UBI#\x01", b"junk")), Peb::Unknown);
    }

    #[test]
    fn a_volume_block_on_a_bad_block_moves_to_the_last_free_one() {
        let block = |i: u32| BOOT_SIZE + i * BLOCK;
        let mut kinds = vec![Peb::Used; 4000];
        kinds[3990..].fill(Peb::Free);
        kinds[3999] = Peb::Erased;
        kinds[5] = Peb::Free;
        // Block 5 is free in the image: dropped. 3999 is bad here, 3998 damaged.
        let bad = [block(5), block(7), block(8), block(3999), 0x1fff_0000];
        let moves = relocate_ubi(&mut kinds, &bad, &[block(3998)]).unwrap();
        assert_eq!(moves, [(block(7), block(3997)), (block(8), block(3996))]);
        assert_eq!((kinds[7], kinds[3997]), (Peb::Free, Peb::Used));
        assert!(relocate_ubi(&mut kinds, &bad, &[block(3998)]).unwrap().is_empty(), "already moved");
    }

    #[test]
    fn a_volume_block_on_a_bad_block_stays_put_without_room_or_with_a_fastmap() {
        let block = |i: u32| BOOT_SIZE + i * BLOCK;
        let kinds = vec![Peb::Used; 4000];
        let moves = |kinds: &[Peb], bad: &[u32], damaged: &[u32]| relocate_ubi(&mut kinds.to_vec(), bad, damaged);
        assert!(moves(&kinds, &[block(7)], &[]).is_err());
        let mut kinds = kinds;
        kinds[3999] = Peb::Free;
        assert!(moves(&kinds, &[block(7)], &[]).is_ok());
        assert!(moves(&kinds, &[block(7), block(8)], &[]).is_err());
        kinds[100] = Peb::Fastmap;
        assert!(moves(&kinds, &[block(7)], &[]).is_err());
        kinds[100] = Peb::Used;
        kinds[7] = Peb::Unknown;
        assert!(moves(&kinds, &[block(7)], &[]).is_err());
        assert!(moves(&kinds, &[block(7)], &[block(7)]).unwrap().is_empty(), "nothing left of it to move");
    }

    #[test]
    fn every_listed_bad_block_counts() {
        let response = "nand bad\n\nDevice 0 bad blocks:\n  00080000\n  04400000\n  1ff00000\n";
        assert_eq!(bad_blocks(response).unwrap(), [0x8_0000, 0x440_0000, 0x1ff0_0000]);
        assert!(bad_blocks("nand bad\n\nDevice 0 bad blocks:\n").unwrap().is_empty());
        assert!(bad_blocks("nand bad\r\n\r\nDevice 0 bad blocks:\r\n=> ").unwrap().is_empty());
        assert_eq!(bad_blocks("nand bad\r\n\r\nDevice 0 bad blocks:\r\n  00080000\r\n=> ").unwrap(), [0x8_0000]);
    }

    #[test]
    fn bad_block_output_that_does_not_parse_is_an_error() {
        assert!(bad_blocks("nand bad\n").is_err());
        assert!(bad_blocks("nand bad\n\nno devices available\n").is_err());
        assert!(bad_blocks("nand bad\n\nDevice 0 bad blocks:\n  00080000\n  garbled\n").is_err());
        assert!(bad_blocks("nand bad\n\nDevice 0 bad blocks:\n  +0080000\n").is_err());
    }

    #[test]
    fn firmware_copies_come_from_their_ivts() {
        let mut boot = vec![0xffu8; BOOT_SIZE as usize];
        for offset in [0x10_0000, 0x20_0000] {
            let image = uboot(0x66010, 0x4020_00d1);
            boot[offset..offset + image.len()].copy_from_slice(&image);
        }
        assert_eq!(image_firmware(&boot).unwrap(), [(0x10_0000, 0x66800), (0x20_0000, 0x66800)]);
        boot[0x20_0424..0x20_0428].copy_from_slice(&0x30_0000u32.to_le_bytes());
        assert!(image_firmware(&boot).is_err());
    }

    #[test]
    fn a_boot_partition_cut_short_or_without_ivts_gives_no_copies() {
        assert!(image_firmware(&vec![0xffu8; FIRMWARE as usize]).unwrap_err().to_string().contains("cut short"));
        assert_eq!(image_firmware(&vec![0xffu8; BOOT_SIZE as usize]).unwrap(), []);
    }

    #[test]
    fn boot_control_is_rewritten_only_for_two_copies() {
        let (mut board, unit) = board(Unit::default());
        let error = board.write_boot_control(&[(0x10_0000, 0x66800)]).unwrap_err();
        assert!(error.to_string().contains("two U-Boot copies"), "{error}");
        assert!(!unit.borrow().lines.iter().any(|l| l.starts_with("nand")));
        board.write_boot_control(&[(0x10_0000, 0x66800), (0x20_0000, 0x66800)]).unwrap();
        let lines = &unit.borrow().lines;
        assert_eq!(lines.last().unwrap(), "nandbcb bcbonly 0 0x100000 0x66800 0x200000 0x66800");
    }

    #[test]
    fn a_worn_block_is_named_and_the_rest_written() {
        let size = BLOCK as usize;
        let data: Vec<u8> = (0..4 * size).map(|at| 1 + (at / size) as u8).collect();
        let block = |i: u32| BOOT_SIZE + i * BLOCK;
        for wear in [Wear::Erase, Wear::Program, Wear::Read] {
            let (mut board, unit) = board(Unit { worn: [(block(2), (wear, FAULT))].into(), ..Unit::default() });
            assert_eq!(board.write_nand(BOOT_SIZE, &data, &[]).unwrap(), [block(2)], "{wear:?}");
            for i in [0, 1, 3] {
                assert_eq!(unit.borrow().nand[&block(i)], vec![1 + i as u8; size], "{wear:?}, block {i}");
            }
        }
    }

    #[test]
    fn a_block_that_fails_once_is_written_again() {
        let data = vec![7u8; 2 * BLOCK as usize];
        for wear in [Wear::Erase, Wear::Program, Wear::Read] {
            let worn = [(BOOT_SIZE + BLOCK, (wear, 2))].into();
            let (mut board, unit) = board(Unit { worn, ..Unit::default() });
            assert!(board.write_nand(BOOT_SIZE, &data, &[]).unwrap().is_empty(), "{wear:?}");
            assert_eq!(unit.borrow().nand[&(BOOT_SIZE + BLOCK)], vec![7u8; BLOCK as usize], "{wear:?}");
        }
    }

    #[test]
    fn a_block_is_bad_only_once_u_boot_says_so() {
        for (target, dram) in [(Device::Diamond3, 0x2000_0000), (Device::Onyx, 0x0800_0000)] {
            let (mut board, unit) = board_for(Unit { dram, ..Unit::default() }, target);
            board.mark_bad(BOOT_SIZE).unwrap();
            assert_eq!(unit.borrow().marked, [BOOT_SIZE].into());
            unit.borrow_mut().unmarkable = true;
            assert!(board.mark_bad(BOOT_SIZE + BLOCK).unwrap_err().to_string().contains("could not be marked bad"));
        }
    }

    #[test]
    fn cleared_blocks_are_good_again_and_the_others_stay_bad() {
        let block = |i: u32| BOOT_SIZE + i * BLOCK;
        // Only the table holds the mark of block 3.
        let marked = [block(1), block(2), block(3), block(4)].into();
        let (mut board, unit) = board(Unit { marked, markless: [block(3)].into(), ..Unit::default() });
        assert_eq!(board.unmark_bad(&[block(1), block(4)]).unwrap(), [block(2), block(3)]);
        assert_eq!(unit.borrow().marked, [block(2), block(3)].into());
    }

    #[test]
    fn the_fcb_names_its_copies_in_bytes() {
        let mut unit = Unit::default();
        unit.nand.insert(0x10_0000, Vec::new());
        let (mut board, _) = board(unit);
        assert_eq!(board.fcb_firmware().unwrap(), Some(vec![(0x10_0000, 0x8_0000), (0x18_0000, 0x8_0000)]));
    }

    #[test]
    fn the_fcb_must_name_the_images_copies() {
        let copies = [(0x10_0000, 0x66800), (0x20_0000, 0x66800)];
        assert!(fcb_matches(&[(0x10_0000, 0x80000), (0x20_0000, 0x80000)], &copies));
        assert!(!fcb_matches(&[(0x10_0000, 0x80000), (0x30_0000, 0x80000)], &copies));
        assert!(!fcb_matches(&[(0x10_0000, 0x1000), (0x20_0000, 0x80000)], &copies));
    }

    #[test]
    fn ecc_errors_do_not_count_in_the_boot_control_blocks() {
        let (mut board, _) = board(Unit { ecc_errors: true, ..Unit::default() });
        assert!(board.read_nand(0, BOOT_CONTROL, &[]).unwrap().1.is_empty());
        assert_eq!(board.read_nand(0, BOOT_CONTROL + BLOCK, &[]).unwrap().1, [BOOT_CONTROL]);
    }

    #[test]
    fn uncorrectable_blocks_are_named_and_kept_as_read() {
        let block = BOOT_SIZE + 2 * BLOCK;
        let mut unit = Unit::default();
        unit.nand.insert(BOOT_SIZE, vec![1u8; BLOCK as usize]);
        unit.nand.insert(BOOT_SIZE + BLOCK, vec![2u8; BLOCK as usize]);
        unit.nand.insert(block, vec![3u8; BLOCK as usize]);
        unit.uncorrectable.push(block);
        let (mut board, unit) = board(unit);
        let (data, uncorrectable) = board.read_nand(BOOT_SIZE, 4 * BLOCK, &[]).unwrap();
        assert_eq!(uncorrectable, [block]);
        let size = BLOCK as usize;
        assert!(data[..size].iter().all(|&b| b == 1));
        assert!(data[size..2 * size].iter().all(|&b| b == 2));
        assert!(data[2 * size..3 * size].iter().all(|&b| b == 3), "kept as read");
        assert!(data[3 * size..].iter().all(|&b| b == 0xff));
        let reads = unit.borrow().lines.iter().filter(|l| l.starts_with("nand read")).count();
        assert_eq!(reads, 1 + 4, "the failing read, then each of its blocks");
    }

    #[test]
    fn a_read_that_fails_once_and_then_reads_clean_names_nothing() {
        let (mut board, _) = board(Unit { flaky_reads: 1, ..Unit::default() });
        assert!(board.read_nand(BOOT_SIZE, 2 * BLOCK, &[]).unwrap().1.is_empty());
    }

    #[test]
    fn a_tolerant_crc_counts_uncorrectable_blocks_as_erased_and_names_them() {
        let size = BLOCK as usize;
        let block = BOOT_SIZE + BLOCK;
        let mut unit = Unit::default();
        unit.nand.insert(BOOT_SIZE, vec![1u8; size]);
        unit.nand.insert(block, vec![2u8; size]);
        unit.uncorrectable.push(block);
        let (mut board, _) = board(unit);
        let (crc, uncorrectable) = board.tolerant_nand_crc(BOOT_SIZE, 2 * BLOCK, &[]).unwrap();
        assert_eq!(uncorrectable, [block]);
        assert_eq!(crc, crc32fast::hash(&[vec![1u8; size], vec![0xffu8; size]].concat()));
    }

    #[test]
    fn a_write_that_reads_back_uncorrectable_names_the_block() {
        let mut unit = Unit::default();
        unit.uncorrectable.push(BOOT_SIZE);
        let (mut board, _) = board(unit);
        assert_eq!(board.write_nand(BOOT_SIZE, &[1u8; 0x1000], &[]).unwrap(), [BOOT_SIZE]);
    }

    #[test]
    fn the_boot_partition_is_read_in_two_parts_into_one_buffer() {
        let mut unit = Unit::default();
        unit.nand.insert(0, vec![1u8; BOOT_CONTROL as usize]);
        unit.nand.insert(BOOT_CONTROL, vec![2u8; (BOOT_SIZE - BOOT_CONTROL) as usize]);
        let (mut board, unit) = board(unit);
        let (data, _) = board.read_nand(0, BOOT_SIZE, &[]).unwrap();
        assert_eq!(data.len(), BOOT_SIZE as usize);
        assert!(data[..BOOT_CONTROL as usize].iter().all(|&b| b == 1));
        assert!(data[BOOT_CONTROL as usize..].iter().all(|&b| b == 2));
        let reads: Vec<String> = unit.borrow().lines.iter().filter(|l| l.starts_with("nand read")).cloned().collect();
        assert_eq!(reads, ["nand read 0x88000000 0x0 0x80000", "nand read 0x88080000 0x80000 0x380000"]);
    }

    #[test]
    fn writes_are_erased_first_and_read_back() {
        let (mut board, unit) = board(Unit::default());
        let data: Vec<u8> = (0..0x2000u32).map(|i| i as u8).collect();
        board.write_nand(BOOT_SIZE, &data, &[]).unwrap();
        assert_eq!(unit.borrow().nand[&BOOT_SIZE], data);
        {
            let lines = &unit.borrow().lines;
            let erase = lines.iter().position(|l| l.starts_with("nand erase 0x400000 0x2000")).unwrap();
            let write = lines.iter().position(|l| l.starts_with("nand write.trimffs")).unwrap();
            assert!(erase < write);
        }
        unit.borrow_mut().corrupt_writes = true;
        assert!(board.write_nand(BOOT_SIZE, &data, &[]).unwrap_err().to_string().contains("reads back"));
    }

    #[test]
    fn pieces_split_around_bad_blocks_and_the_boot_control_blocks() {
        assert_eq!(pieces(BOOT_SIZE, 0x10_0000, &[]), [(BOOT_SIZE, 0x10_0000, false)]);
        assert_eq!(
            pieces(0, BOOT_SIZE, &[]),
            [(0, BOOT_CONTROL, false), (BOOT_CONTROL, BOOT_SIZE - BOOT_CONTROL, false)]
        );
        let bad = [BOOT_SIZE + BLOCK, BOOT_SIZE + 2 * BLOCK, 0x1000_0000];
        assert_eq!(
            pieces(BOOT_SIZE, 8 * BLOCK, &bad),
            [
                (BOOT_SIZE, BLOCK, false),
                (BOOT_SIZE + BLOCK, BLOCK, true),
                (BOOT_SIZE + 2 * BLOCK, BLOCK, true),
                (BOOT_SIZE + 3 * BLOCK, 5 * BLOCK, false),
            ]
        );
        assert_eq!(pieces(BOOT_SIZE + BLOCK, BLOCK, &bad), [(BOOT_SIZE + BLOCK, BLOCK, true)]);
    }

    #[test]
    fn bad_blocks_read_as_erased_and_keep_offsets() {
        let mut unit = Unit::default();
        unit.nand.insert(BOOT_SIZE, vec![1u8; BLOCK as usize]);
        unit.nand.insert(BOOT_SIZE + 2 * BLOCK, vec![3u8; BLOCK as usize]);
        let (mut board, unit) = board(unit);
        // RAM holds older data where the bad block lands.
        board.stage(&vec![7u8; 3 * BLOCK as usize]).unwrap();
        let (data, _) = board.read_nand(BOOT_SIZE, 3 * BLOCK, &[BOOT_SIZE + BLOCK]).unwrap();
        let block = BLOCK as usize;
        assert!(data[..block].iter().all(|&b| b == 1));
        assert!(data[block..2 * block].iter().all(|&b| b == 0xff));
        assert!(data[2 * block..].iter().all(|&b| b == 3));
        let reads: Vec<String> = unit.borrow().lines.iter().filter(|l| l.starts_with("nand read")).cloned().collect();
        assert_eq!(reads, ["nand read 0x88000000 0x400000 0x20000", "nand read 0x88040000 0x440000 0x20000"]);
    }

    #[test]
    fn writes_skip_bad_blocks() {
        let (mut board, unit) = board(Unit::default());
        let block = BLOCK as usize;
        let mut data = vec![1u8; 3 * block];
        data[block..2 * block].fill(0xff);
        data[2 * block..].fill(3);
        board.write_nand(BOOT_SIZE, &data, &[BOOT_SIZE + BLOCK]).unwrap();
        assert_eq!(unit.borrow().nand[&BOOT_SIZE], vec![1u8; block]);
        assert_eq!(unit.borrow().nand[&(BOOT_SIZE + 2 * BLOCK)], vec![3u8; block]);
        assert!(!unit.borrow().lines.iter().any(|l| l.starts_with("nand") && l.contains("0x420000")));
        data[block] = 0;
        assert!(board
            .write_nand(BOOT_SIZE, &data, &[BOOT_SIZE + BLOCK])
            .unwrap_err()
            .to_string()
            .contains("reads back"));
    }
}
