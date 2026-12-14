/* The maintenance band's selections and commits against a simulated band
 * object and selector, and the fixed bands against simulated instructions,
 * its files in a temporary directory. */
#define _DEFAULT_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef unsigned int u32;
#define RUN                       ""
#define BAND_PROCESS              "stat"
#define FLOAT(p, offset)          (*(float *)((unsigned char *)(p) + (offset)))
#define native_open               open
#define native_read               read
#define native_close              close
#define native_fopen              fopen
#define native_fwrite             fwrite
#define native_fclose             fclose
#define rename_setting            rename
#define BAND_HEAT_OFFSET          8
#define BAND_HEAT_CHANGE_OFFSET   0
#define BAND_HEAT_DURATION_OFFSET 4
#define BAND_COOL_OFFSET          0x14
#define BAND_COOL_CHANGE_OFFSET   0xc
#define BAND_COOL_DURATION_OFFSET 0x10
#define BAND_HEAT_WINDOW          0x40400000u /* 3.0 */
#define BAND_COOL_WINDOW          0x40a00000u /* 5.0 */
/* The band object's address in BAND_OBJECT, as a 64-bit host cannot write it. */
#define band_address(band)        ((band) == (void *)fake ? 1u : 0u)
#define band_object(address)      ((address) == 1 ? (void *)fake : 0)

static u32 select_kind = 1, fixed_kind;
#define BAND_SELECT     select_kind
#define BAND_FIXED      fixed_kind
#define BAND_FIXED_HEAT 0x63d7u
#define BAND_FIXED_COOL 0x8f5cu
/* The rethink's instructions, as gen 2 5.9.4-5 has them: movw r2, #0x63d7;
 * rsb r2, r2, #0x6300; add r2, r2, #0xd7; and cooling's, with ip. */
static u32 native_band_heat_high[] = {0xe30623d7}, native_band_heat_low[] = {0xe2622c63},
           native_band_heat_low_add[] = {0xe28220d7}, native_band_cool_high[] = {0xe3082f5c},
           native_band_cool_low[] = {0xe26ccc8f}, native_band_cool_low_add[] = {0xe28cc05c};
static int protections;
#define band_protect(start, length, protection) (protections++, (void)(start), (void)(length), (void)(protection), 0)
#define band_flush(start, end)                  ((void)(start), (void)(end))
/* The band object. */
static float fake[12];
static int pid = 77, selections;

static int native_getpid(void) { return pid; }
static unsigned int custom_put_number(char *text, unsigned int value) {
    return (unsigned int)sprintf(text, "%u", value);
}

/* nlclient's selector: 0.39 for any means but these, which learn 0.17. */
static float learn(float change, float duration, float window) {
    (void)window;
    selections++;
    return change < 0.01f && duration > 30 ? 0.17f : 0.39f;
}
static float native_band_select(void *band, float change, float duration, float window) {
    assert(band == fake);
    return learn(change, duration, window);
}
static void native_band_select_into(void *band, float *out, float change, float duration, float window) {
    assert(band == fake && out);
    *out = learn(change, duration, window);
}

#include "../src/band.h"

static void request(const char *text) {
    FILE *f = fopen("band", "w");
    assert(f && fputs(text, f) >= 0 && fclose(f) == 0);
}

/* This nlclient's /proc/self/stat: started `start` ticks after boot, its
 * command with a parenthesis of its own. */
static void started(u32 start) {
    FILE *f = fopen("stat", "w");
    assert(f &&
           fprintf(f, "%d (nl) client) S 1 %d %d 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 9 0 %u 123 45\n", pid, pid, pid,
                   start) > 0 &&
           fclose(f) == 0);
    assert(band_start() == start);
}

static void expect_state(u32 heat_set, u32 cool_set, u32 heat, u32 cool) {
    u32 state[BAND_STATE_COUNT];
    assert(band_read(BAND_STATE, state, BAND_STATE_COUNT) == BAND_STATE_COUNT);
    assert(state[0] == (u32)pid && state[1] == heat_set && state[2] == cool_set);
    assert(state[3] == heat && state[4] == cool);
}

/* nlclient's load: both sides selected from their means. */
static void load(void) {
    FLOAT(fake, BAND_HEAT_OFFSET) = custom_band_select(fake, FLOAT(fake, 0), FLOAT(fake, 4), 3.0f);
    FLOAT(fake, BAND_COOL_OFFSET) = custom_band_select(fake, FLOAT(fake, 0xc), FLOAT(fake, 0x10), 5.0f);
}

int main(void) {
    char dir[] = "/tmp/band-test-XXXXXX";
    assert(mkdtemp(dir) && chdir(dir) == 0);
    started(4200);
    /* Means that learn 0.39 on both sides. */
    FLOAT(fake, 0) = 0.78f, FLOAT(fake, 4) = 10, FLOAT(fake, 0xc) = 0.78f, FLOAT(fake, 0x10) = 10;

    /* No band object yet: a commit says only that a request is taken. */
    request("17 0\n");
    apply_band();
    expect_state(0, 0, 0, 0);
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0);
    request("0 0\n");

    /* Loading with no request keeps the learned bands, and names the band object. */
    load();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.39f && FLOAT(fake, BAND_COOL_OFFSET) == 0.39f);
    expect_state(0, 0, 39, 39);

    /* A heating band, applied at the next commit; cooling stays learned. */
    request("17 0\n");
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.17f && FLOAT(fake, BAND_COOL_OFFSET) == 0.39f);
    expect_state(17, 0, 17, 39);

    /* A cycle's end keeps it, whatever the selector learns. */
    float heat = custom_band_select(fake, 0.005f, 40, 3.0f);
    assert(heat == 0.17f);
    float cool = custom_band_select(fake, 0.005f, 40, 5.0f);
    assert(cool == 0.17f);
    FLOAT(fake, BAND_COOL_OFFSET) = cool;

    /* Back to learned: each side takes the selector's band for its means. */
    request("0 0\n");
    selections = 0;
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.39f && FLOAT(fake, BAND_COOL_OFFSET) == 0.17f);
    assert(selections == 1);
    expect_state(0, 0, 39, 17);
    /* Learned bands are left alone after that. */
    FLOAT(fake, BAND_HEAT_OFFSET) = 0.28f;
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.28f && selections == 1);
    expect_state(0, 0, 28, 17);

    /* Out of range and malformed requests are learned. */
    request("16 84\n");
    apply_band();
    expect_state(0, 0, 28, 17);
    request("x\n");
    apply_band();
    expect_state(0, 0, 28, 17);

    /* The selector storing through r1 (6.2-27). */
    select_kind = BAND_SELECT_STORES;
    request("0 50\n");
    apply_band();
    assert(FLOAT(fake, BAND_COOL_OFFSET) == 0.5f);
    float out = 0;
    custom_band_select_into(fake, &out, 0.78f, 10, 5.0f);
    assert(out == 0.5f);
    request("0 0\n");
    apply_band();
    assert(FLOAT(fake, BAND_COOL_OFFSET) == 0.39f);
    expect_state(0, 0, 28, 39);

    /* Another nlclient: its band object is unknown until its first selection,
     * and a band set by the last one is not this one's to undo. */
    request("28 28\n");
    pid = 78;
    started(5100);
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.28f && FLOAT(fake, BAND_COOL_OFFSET) == 0.39f);
    load();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.28f && FLOAT(fake, BAND_COOL_OFFSET) == 0.28f);
    expect_state(28, 28, 28, 28);

    /* A later nlclient with that pid: the object the earlier one named is
     * gone, so a commit leaves it alone until a selection names this one's. */
    started(5300);
    request("50 50\n");
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.28f && FLOAT(fake, BAND_COOL_OFFSET) == 0.28f);
    load();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.5f && FLOAT(fake, BAND_COOL_OFFSET) == 0.5f);
    request("28 28\n");
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.28f && FLOAT(fake, BAND_COOL_OFFSET) == 0.28f);

    /* A selection with another window is left as learned. */
    select_kind = BAND_SELECT_RETURNS;
    assert(custom_band_select(fake, 0.78f, 10, 4.0f) == 0.39f);

    /* A build without the selector does nothing. */
    select_kind = 0;
    request("50 50\n");
    apply_band();
    assert(FLOAT(fake, BAND_HEAT_OFFSET) == 0.28f);

    /* Numbers take all of a u32: nlclient's heap is in the upper half. */
    u32 numbers[3];
    request("1465 2882968904 4294967295\n");
    assert(band_read("band", numbers, 3) == 3);
    assert(numbers[1] == 2882968904u && numbers[2] == 4294967295u);
    request("1465 4294967296\n");
    assert(band_read("band", numbers, 2) == 1);

    /* Fixed bands: the firmware's own, 0.39 and 0.56, until asked. */
    select_kind = 0, fixed_kind = 1, pid = 79;
    request("0 0\n");
    apply_band();
    expect_state(0, 0, 39, 56);
    assert(protections == 0);
    /* 0.17 heating rewrites heating's three instructions alone. */
    request("17 0\n");
    apply_band();
    expect_state(17, 0, 17, 56);
    assert(protections == 2);
    assert(native_band_heat_high[0] == 0xe3022b85 && native_band_heat_low[0] == 0xe2622c2b);
    assert(native_band_heat_low_add[0] == 0xe2822085 && native_band_cool_high[0] == 0xe3082f5c);
    assert(native_band_cool_low[0] == 0xe26ccc8f && native_band_cool_low_add[0] == 0xe28cc05c);
    /* An unchanged request leaves the text alone: 0.56 cooling is the firmware's own. */
    apply_band();
    assert(protections == 2);
    request("17 56\n");
    apply_band();
    expect_state(17, 56, 17, 56);
    assert(protections == 2);
    /* 0.83, 1.5 °F, at most. */
    request("17 83\n");
    apply_band();
    expect_state(17, 83, 17, 83);
    assert(native_band_cool_high[0] == 0xe30d247b && native_band_cool_low[0] == 0xe26cccd4);
    assert(native_band_cool_low_add[0] == 0xe28cc07b);
    request("17 84\n");
    apply_band();
    expect_state(17, 0, 17, 56);
    /* Back to the firmware's own. */
    request("0 0\n");
    apply_band();
    expect_state(0, 0, 39, 56);
    assert(native_band_heat_high[0] == 0xe30623d7 && native_band_heat_low[0] == 0xe2622c63);
    assert(native_band_heat_low_add[0] == 0xe28220d7);
    assert(protections == 8);
    /* Learned firmware takes 0.83 too, which nlclient loads as the setup patched it. */
    fixed_kind = 0;
    request("0 83\n");
    u32 want[BAND_SIDES];
    band_request(want);
    assert(want[BAND_COOL] == 83);

    const char *files[] = {"band", "band.object", "band.state", "stat"};
    for (unsigned int i = 0; i < sizeof(files) / sizeof(*files); i++)
        assert(unlink(files[i]) == 0);
    assert(chdir("/") == 0 && rmdir(dir) == 0);
    puts("band: ok");
}
