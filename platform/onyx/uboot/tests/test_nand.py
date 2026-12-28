"""Exercise the recovery's bad block marking."""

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
        source = patched(work, "nand_base.c")
        marking = function(source, "nand_block_markbad_lowlevel")
        cls.markbad = build(work, "markbad", STUBS + MARKBAD + marking + MARKBAD_MAIN)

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
