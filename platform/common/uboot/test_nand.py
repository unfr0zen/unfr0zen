"""Exercise the i.MX6 recoveries' NAND geometry detection and bad block tables."""

import subprocess
import tempfile
import unittest
from pathlib import Path

PLATFORM = Path(__file__).resolve().parents[2]
UPSTREAM = PLATFORM / "diamond3/uboot/upstream"
DIAMOND3 = PLATFORM / "diamond3/uboot/patches/recovery"
ONYX = PLATFORM / "onyx/uboot/patches/onyx"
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

CHIP = r"""
#define SZ_512 512
#define MXS_NAND_METADATA_SIZE 10
#define MTD_WRITEABLE 0x400
#define NAND_SKIP_BBTSCAN 0x10000
#define NAND_BBT_SCAN_MAXBLOCKS 4
#define NAND_BBT_USE_FLASH 0x2
#define NAND_BBT_NO_OOB 0x4
#define DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
struct bch_geometry { unsigned ecc_strength, ecc_chunkn_size; };
struct mxs_nand_info { struct bch_geometry bch_geometry; };
struct nand_chip { struct mxs_nand_info *info; unsigned options, bbt_options; struct { unsigned size, strength; } ecc; };
struct mtd_info {
    uint64_t size;
    unsigned writesize, erasesize, oobsize, flags, ecc_step_size, ecc_strength, bitflip_threshold;
    struct nand_chip *chip;
};
#define mtd_to_nand(mtd) ((mtd)->chip)
#define nand_get_controller_data(nand) ((nand)->info)

/* The NAND: what each block's first page holds, and the strength it was written with. */
enum { BLANK, HEADER, FIRMWARE, WORN, TABLE, MIRROR };
static int blocks[4096];
static unsigned written;
static u32 crc32(u32 crc, const u8 *p, unsigned len)
{
    for (crc = ~crc; len--; p++) {
        crc ^= *p;
        for (int i = 0; i < 8; i++) crc = crc >> 1 ^ (crc & 1 ? 0xedb88320 : 0);
    }
    return ~crc;
}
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
    } else if (holds == FIRMWARE) {
        memcpy(buf + 0x400, "\xd1\x00\x20\x40", 4);
    } else {
        memcpy(buf, holds == TABLE ? "Bbt0" : "1tbB", 4);
    }
    return -EUCLEAN;
}
/* STRENGTH, then FIRST COUNT KIND for each run of blocks. */
static void fill(int argc, char **argv)
{
    written = atoi(argv[1]);
    for (int i = 2; i + 2 < argc; i += 3)
        for (int j = 0; j < atoi(argv[i + 1]); j++) blocks[atoi(argv[i]) + j] = atoi(argv[i + 2]);
}
#define MTD(chip_, strength_) { .size = 0x20000000, .writesize = 2048, .erasesize = 0x20000, .oobsize = 128, \
                                .flags = MTD_WRITEABLE, .ecc_strength = strength_, .chip = &chip_ }
"""

GEOMETRY = r"""
static void mxs_nand_program_bch(struct mtd_info *mtd) { (void)mtd; }
static int mxs_nand_calc_ecc_layout_by_info(struct bch_geometry *geo, struct mtd_info *mtd, unsigned strength,
                                            unsigned size)
{
    (void)mtd;
    geo->ecc_strength = strength;
    geo->ecc_chunkn_size = size;
    return 0;
}
static u32 get_unaligned_be32(const u8 *p) { return (u32)p[0] << 24 | p[1] << 16 | p[2] << 8 | p[3]; }
static u32 get_unaligned_le32(const u8 *p) { return (u32)p[3] << 24 | p[2] << 16 | p[1] << 8 | p[0]; }
"""

GEOMETRY_MAIN = r"""
int main(int argc, char **argv)
{
    struct mxs_nand_info info = { .bch_geometry = { 4, 512 } };
    struct nand_chip chip = { .info = &info };
    struct mtd_info mtd = MTD(chip, 4);
    fill(argc, argv);
    mxs_nand_verify_geometry(&mtd, 0x400000);
    assert(!(mtd.flags & MTD_WRITEABLE) == !!(chip.options & NAND_SKIP_BBTSCAN));
    printf("state=%s strength=%u %s\n", mxs_nand_geometry, info.bch_geometry.ecc_strength,
           mtd.flags & MTD_WRITEABLE ? "rw" : "ro");
    return 0;
}
"""

BBT_MAIN = r"""
int main(int argc, char **argv)
{
    /* The gen 3's geometry is BCH18. */
    struct nand_chip chip = { 0 };
    struct mtd_info mtd = MTD(chip, 18);
    fill(argc, argv);
    bool found = mxs_nand_use_bbt(&mtd);
    assert(chip.bbt_options == (found ? NAND_BBT_USE_FLASH | NAND_BBT_NO_OOB : 0));
    puts(found ? "on flash" : "in memory");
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


def patched(work, patches, name):
    out = work / f"{patches.name}-{name}"
    patch = patches / f"drivers-mtd-nand-raw-{name}.patch"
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
        source = patched(work, ONYX, "mxs_nand.c")
        start = source.index("#define MXS_NAND_UBI_EC_MAGIC")
        probe = source[start : source.index("int mxs_nand_init_ctrl(", start)]
        cls.geometry = build(work, "geometry", STUBS + CHIP + GEOMETRY + probe + GEOMETRY_MAIN)
        source = patched(work, DIAMOND3, "mxs_nand.c")
        names = ["mxs_nand_probe_page", "mxs_nand_reads_bbt", "mxs_nand_use_bbt"]
        bbt = "\n".join(function(source, name) for name in names)
        cls.bbt = build(work, "bbt", STUBS + CHIP + bbt + BBT_MAIN)
        cls.markbad = {}
        for patches in (DIAMOND3, ONYX):
            marking = function(patched(work, patches, "nand_base.c"), "nand_block_markbad_lowlevel")
            cls.markbad[patches] = build(work, f"markbad-{patches.name}", STUBS + MARKBAD + marking + MARKBAD_MAIN)

    def chip(self, binary, strength, *runs):
        kinds = {"header": 1, "firmware": 2, "worn": 3, "table": 4, "mirror": 5}
        return run(binary, strength, *(a for first, n, kind in runs for a in (first, n, kinds[kind])))

    def geometry_of(self, strength, *runs):
        return self.chip(self.geometry, strength, *runs)

    def marked(self, *arguments):
        return {run(binary, *arguments) for binary in self.markbad.values()}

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

    def test_the_gen_3_goes_by_the_table_on_flash(self):
        self.assertEqual(self.chip(self.bbt, 18, (4094, 1, "mirror"), (4095, 1, "table")), "on flash\n")
        self.assertEqual(self.chip(self.bbt, 18, (4094, 1, "mirror"), (4095, 1, "worn")), "on flash\n")

    def test_the_gen_3_never_creates_a_table_on_flash(self):
        self.assertEqual(self.chip(self.bbt, 18), "in memory\n")
        self.assertEqual(self.chip(self.bbt, 18, (4091, 1, "table")), "in memory\n")
        self.assertEqual(self.chip(self.bbt, 18, (4094, 2, "worn")), "in memory\n")
        self.assertEqual(self.chip(self.bbt, 4, (4094, 1, "mirror"), (4095, 1, "table")), "in memory\n")

    def test_a_worn_block_is_bad_once_the_table_on_flash_records_it(self):
        self.assertEqual(self.marked(-5, 0, 1), {"0\n"})

    def test_a_table_on_flash_that_fails_to_write_is_an_error(self):
        self.assertEqual(self.marked(0, -5, 1), {"-5\n"})
        self.assertEqual(self.marked(-5, -28, 1), {"-28\n"})

    def test_without_a_table_on_flash_the_marker_counts(self):
        self.assertEqual(self.marked(-5, 0, 0), {"-5\n"})

    def test_the_gen_e_always_uses_the_table_on_flash(self):
        # Its signature lies in the page data: the controller's OOB is ECC metadata.
        config = (PLATFORM / "onyx/uboot/onyx.config").read_text().splitlines()
        self.assertIn("CONFIG_SYS_NAND_USE_FLASH_BBT=y", config)
        enabled = (UPSTREAM / RAW / "mxs_nand.c").read_text().split("#ifdef CONFIG_SYS_NAND_USE_FLASH_BBT", 1)[1]
        self.assertIn("NAND_BBT_USE_FLASH | NAND_BBT_NO_OOB", enabled.split("#endif", 1)[0])


if __name__ == "__main__":
    unittest.main()
