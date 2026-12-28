"""Exercise the recovery's NAND geometry detection and bad block marking."""

import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
UPSTREAM = ROOT.parents[1] / "diamond3/uboot/upstream"
RAW = Path("drivers/mtd/nand/raw")

STUBS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifndef EUCLEAN
#define EUCLEAN 117
#endif
#ifndef EBADMSG
#define EBADMSG 74
#endif
typedef uint32_t u32;
typedef uint8_t u8;
typedef long long test_loff_t;
#define loff_t test_loff_t
"""

GEOMETRY = r"""
#define SZ_512 512
#define MXS_NAND_METADATA_SIZE 10
#define MTD_WRITEABLE 0x400
#define NAND_SKIP_BBTSCAN 0x10000
#define DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
struct bch_geometry { unsigned ecc_strength, ecc_chunkn_size; };
struct mxs_nand_info { struct bch_geometry bch_geometry; };
struct nand_chip { struct mxs_nand_info *info; unsigned options; struct { unsigned size, strength; } ecc; };
struct mtd_info {
    unsigned writesize, erasesize, oobsize, flags, ecc_step_size, ecc_strength, bitflip_threshold;
    struct nand_chip *chip;
};
#define mtd_to_nand(mtd) ((mtd)->chip)
#define nand_get_controller_data(nand) ((nand)->info)
static void mxs_nand_program_bch(struct mtd_info *mtd) { (void)mtd; }
static int mxs_nand_calc_ecc_layout_by_info(struct bch_geometry *geo, struct mtd_info *mtd, unsigned strength,
                                            unsigned size)
{
    (void)mtd;
    geo->ecc_strength = strength;
    geo->ecc_chunkn_size = size;
    return 0;
}
static u32 crc32(u32 crc, const u8 *p, unsigned len)
{
    for (crc = ~crc; len--; p++) {
        crc ^= *p;
        for (int i = 0; i < 8; i++) crc = crc >> 1 ^ (crc & 1 ? 0xedb88320 : 0);
    }
    return ~crc;
}
static u32 get_unaligned_be32(const u8 *p) { return (u32)p[0] << 24 | p[1] << 16 | p[2] << 8 | p[3]; }
static u32 get_unaligned_le32(const u8 *p) { return (u32)p[3] << 24 | p[2] << 16 | p[1] << 8 | p[0]; }

/* The NAND: what each block's first page holds, and the strength it was written with. */
enum { BLANK, HEADER, FIRMWARE, WORN };
static int blocks[4096];
static unsigned written;
static int mtd_read(struct mtd_info *mtd, loff_t offs, size_t len, size_t *retlen, u8 *buf)
{
    int holds = blocks[offs / mtd->erasesize];

    *retlen = len;
    memset(buf, 0xff, len);
    if (holds == BLANK) return 0;
    if (holds == WORN || mtd->ecc_strength != written) {
        memset(buf, 0x5a, len);
        return -EBADMSG;
    }
    if (holds == HEADER) {
        memset(buf, 0, len);
        memcpy(buf, "UBI#\1", 5);
        u32 crc = ~crc32(0, buf, 60);
        for (int i = 0; i < 4; i++) buf[60 + i] = crc >> (24 - 8 * i);
    } else {
        memcpy(buf + 0x400, "\xd1\x00\x20\x40", 4);
    }
    return -EUCLEAN;
}
"""

GEOMETRY_MAIN = r"""
int main(int argc, char **argv)
{
    /* STRENGTH, then FIRST COUNT KIND for each run of blocks. */
    struct mxs_nand_info info = { .bch_geometry = { 4, 512 } };
    struct nand_chip chip = { .info = &info };
    struct mtd_info mtd = { .writesize = 2048, .erasesize = 0x20000, .oobsize = 128, .flags = MTD_WRITEABLE,
                            .ecc_strength = 4, .chip = &chip };
    written = atoi(argv[1]);
    for (int i = 2; i + 2 < argc; i += 3)
        for (int j = 0; j < atoi(argv[i + 1]); j++) blocks[atoi(argv[i]) + j] = atoi(argv[i + 2]);
    mxs_nand_verify_geometry(&mtd, 0x400000);
    assert(!(mtd.flags & MTD_WRITEABLE) == !!(chip.options & NAND_SKIP_BBTSCAN));
    printf("state=%s strength=%u %s\n", mxs_nand_geometry, info.bch_geometry.ecc_strength,
           mtd.flags & MTD_WRITEABLE ? "rw" : "ro");
    return 0;
}
"""

MARKBAD = r"""
#define NAND_BBT_NO_OOB_BBM 0x1
#define NAND_BBT_USE_FLASH 0x2
#define FL_WRITING 0
struct mtd_info;
struct erase_info { struct mtd_info *mtd; loff_t addr, len; };
struct nand_chip { unsigned bbt_options, phys_erase_shift; void *bbt; int (*block_markbad)(struct mtd_info *, loff_t); };
struct mtd_info { struct nand_chip *chip; struct { unsigned badblocks; } ecc_stats; };
#define mtd_to_nand(mtd) ((mtd)->chip)
static int marker, table;
static int nand_erase_nand(struct mtd_info *mtd, struct erase_info *e, int bbt) { (void)mtd; (void)e; (void)bbt; return -EIO; }
static void nand_get_device(struct mtd_info *mtd, int state) { (void)mtd; (void)state; }
static void nand_release_device(struct mtd_info *mtd) { (void)mtd; }
static int nand_markbad_bbt(struct mtd_info *mtd, loff_t ofs) { (void)mtd; (void)ofs; return table; }
static int write_marker(struct mtd_info *mtd, loff_t ofs) { (void)mtd; (void)ofs; return marker; }
"""

MARKBAD_MAIN = r"""
int main(int argc, char **argv)
{
    /* The marker's result, the table's, and whether the table is on flash. */
    assert(argc == 4);
    marker = atoi(argv[1]);
    table = atoi(argv[2]);
    struct nand_chip chip = { .bbt_options = atoi(argv[3]) ? NAND_BBT_USE_FLASH : 0, .phys_erase_shift = 17,
                              .bbt = &chip, .block_markbad = write_marker };
    struct mtd_info mtd = { .chip = &chip };
    printf("%d\n", nand_block_markbad_lowlevel(&mtd, 0));
    return 0;
}
"""


def patched(work, name):
    out = work / name
    patch = ROOT / "patches/onyx" / f"drivers-mtd-nand-raw-{name}.patch"
    subprocess.run(["patch", "-s", "-o", str(out), str(UPSTREAM / RAW / name), str(patch)], check=True)
    return out.read_text()


def function(source, name):
    start = source.index(f" {name}(")
    while source.index("{", start) > source.find(";", start) > 0:
        start = source.index(f" {name}(", start + 1)
    start = source.rfind("\n", 0, start) + 1
    return source[start : source.index("\n}", start) + 2]


def build(work, name, source):
    path = work / f"{name}.c"
    path.write_text(source)
    binary = work / name
    flags = ["-std=gnu11", "-Wall", "-Wextra", "-Werror", "-Wno-sign-compare", "-Wno-unused-parameter"]
    subprocess.run(["cc", *flags, str(path), "-o", str(binary)], check=True)
    return binary


def run(binary, *arguments):
    command = [str(binary), *map(str, arguments)]
    return subprocess.run(command, check=True, capture_output=True, text=True, timeout=10).stdout


class NandTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        work = Path(directory.name)
        source = patched(work, "mxs_nand.c")
        start = source.index("#define MXS_NAND_UBI_EC_MAGIC")
        probe = source[start : source.index("int mxs_nand_init_ctrl(", start)]
        cls.geometry = build(work, "geometry", STUBS + GEOMETRY + probe + GEOMETRY_MAIN)
        source = patched(work, "nand_base.c")
        marking = function(source, "nand_block_markbad_lowlevel")
        cls.markbad = build(work, "markbad", STUBS + MARKBAD + marking + MARKBAD_MAIN)

    def geometry_of(self, strength, *runs):
        kinds = {"header": 1, "firmware": 2, "worn": 3}
        return run(self.geometry, strength, *(a for first, n, kind in runs for a in (first, n, kinds[kind])))

    def test_the_ubi_headers_tell_the_geometry(self):
        for strength in (4, 18, 8):
            out = self.geometry_of(strength, (32, 4000, "header"), (8, 1, "firmware"))
            self.assertIn(f"state=verified bch{strength}/512 by UBI strength={strength} rw", out)

    def test_worn_blocks_among_the_headers_do_not_hide_the_geometry(self):
        out = self.geometry_of(18, (32, 4000, "header"), (32, 56, "worn"))
        self.assertIn("state=verified bch18/512 by UBI strength=18 rw", out)

    def test_a_blank_ubi_partition_leaves_it_to_a_u_boot_copy(self):
        for copy in (8, 20):
            out = self.geometry_of(18, (copy, 1, "firmware"))
            self.assertIn("state=verified bch18/512 by U-Boot strength=18 rw", out)

    def test_too_few_headers_leave_it_to_a_u_boot_copy(self):
        out = self.geometry_of(18, (32, 7, "header"), (20, 1, "firmware"), (8, 1, "worn"))
        self.assertIn("state=verified bch18/512 by U-Boot strength=18 rw", out)

    def test_a_nand_that_tells_nothing_stays_read_only(self):
        for runs in ((), ((0, 4096, "worn"),), ((32, 7, "header"),)):
            self.assertIn("state=unverified: oob 128, bch2-18/512 tried strength=4 ro", self.geometry_of(18, *runs))

    def test_a_worn_block_is_bad_once_the_table_on_flash_records_it(self):
        self.assertEqual(run(self.markbad, -5, 0, 1), "0\n")

    def test_a_table_on_flash_that_fails_to_write_is_an_error(self):
        self.assertEqual(run(self.markbad, 0, -5, 1), "-5\n")
        self.assertEqual(run(self.markbad, -5, -28, 1), "-28\n")

    def test_without_a_table_on_flash_the_marker_counts(self):
        self.assertEqual(run(self.markbad, -5, 0, 0), "-5\n")

    def test_the_table_on_flash_is_the_stock_systems(self):
        # Its signature lies in the page data: the controller's OOB is ECC metadata.
        config = (ROOT / "onyx.config").read_text().splitlines()
        self.assertIn("CONFIG_SYS_NAND_USE_FLASH_BBT=y", config)
        enabled = (UPSTREAM / RAW / "mxs_nand.c").read_text().split("#ifdef CONFIG_SYS_NAND_USE_FLASH_BBT", 1)[1]
        self.assertIn("NAND_BBT_USE_FLASH | NAND_BBT_NO_OOB", enabled.split("#endif", 1)[0])


if __name__ == "__main__":
    unittest.main()
