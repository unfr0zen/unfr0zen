/* The backplate's readings after a start, against a simulated clock, uptime
 * and nlclient, its files in a temporary directory. */
#define _DEFAULT_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef unsigned int u32;
#define RUN            ""
#define BAND_PROCESS   "stat"
#define SETTLE_UPTIME  "uptime"
#define native_open    open
#define native_read    read
#define native_close   close
#define native_fopen   fopen
#define native_fwrite  fwrite
#define native_fclose  fclose
#define rename_setting rename
#define C(hundredths)  ((int)((hundredths) * 65536LL / 100))

/* band.h's reader and writer of numbers are used, its bands are not. */
#define FLOAT(p, offset)                        (*(float *)((unsigned char *)(p) + (offset)))
#define BAND_HEAT_OFFSET                        0
#define BAND_HEAT_CHANGE_OFFSET                 0
#define BAND_HEAT_DURATION_OFFSET               0
#define BAND_COOL_OFFSET                        0
#define BAND_COOL_CHANGE_OFFSET                 0
#define BAND_COOL_DURATION_OFFSET               0
#define BAND_HEAT_WINDOW                        0u
#define BAND_COOL_WINDOW                        0u
#define BAND_SELECT                             0u
#define BAND_FIXED                              0u
#define BAND_FIXED_HEAT                         0u
#define BAND_FIXED_COOL                         0u
#define band_address(band)                      ((void)(band), 0u)
#define band_object(address)                    ((void)(address), (void *)0)
#define band_protect(start, length, protection) ((void)(start), (void)(length), (void)(protection), 0)
#define band_flush(start, end)                  ((void)(start), (void)(end))
static u32 native_band_heat_high[1], native_band_heat_low[1], native_band_heat_low_add[1], native_band_cool_high[1],
    native_band_cool_low[1], native_band_cool_low_add[1];
static float native_band_select(void *band, float change, float duration, float window) {
    return (void)band, change + duration + window;
}
static void native_band_select_into(void *band, float *out, float change, float duration, float window) {
    *out = native_band_select(band, change, duration, window);
}
static int native_getpid(void) { return 77; }
static unsigned int custom_put_number(char *text, unsigned int value) {
    return (unsigned int)sprintf(text, "%u", value);
}

static u32 now = 1798416000, up = 5000;
static u32 native_time(void *out) { return (void)out, now; }

#include "../src/band.h"
#include "../src/settle.h"

static void put(const char *path, const char *text) {
    FILE *f = fopen(path, "w");
    assert(f && fputs(text, f) >= 0 && fclose(f) == 0);
}
static void pass(u32 seconds) {
    char text[32];
    now += seconds, up += seconds;
    sprintf(text, "%u.25 1.00\n", up);
    put("uptime", text);
}
/* Another nlclient, `seconds` after the last reading. */
static void restart(u32 seconds) {
    char text[128];
    pass(seconds);
    sprintf(text, "77 (nlclient) S 1 77 77 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 9 0 %u 123 45\n", up * 100);
    put("stat", text);
}
static int near(int a, int b) { return abs(a - b) <= 2; }

int main(void) {
    (void)apply_band;
    char dir[] = "/tmp/settle-test-XXXXXX";
    assert(mkdtemp(dir) && chdir(dir) == 0);

    /* With nothing before it, a reading stays, whatever the clock does. */
    restart(0);
    assert(settle(C(2312)) == C(2312));
    for (int step = -900; step <= 900; step += 300) {
        now += (u32)step;
        assert(settle(C(2000)) == C(2000));
        now -= (u32)step;
    }
    /* Nor does one the backplate had not settled for carry over. */
    restart(30);
    assert(settle(C(2100)) == C(2100));

    /* After a start: the last one, then ever less of it, either way. */
    for (int error = -100; error <= 300; error += 400) {
        pass(600);
        assert(settle(C(2312)) == C(2312));
        restart(60);
        assert(near(settle(C(2312 + error)), C(2312)));
        pass(300);
        assert(near(settle(C(2312 + error)), C(2312 + error / 2)));
        /* The clock set meanwhile changes nothing. */
        now += 86400;
        assert(near(settle(C(2312 + error)), C(2312 + error / 2)));
        now -= 2 * 86400;
        assert(near(settle(C(2312 + error)), C(2312 + error / 2)));
        now += 86400;
        pass(300);
        assert(settle(C(2312 + error)) == C(2312 + error));
    }

    /* Below 0 °C too. */
    pass(600);
    assert(settle(C(-50)) == C(-50));
    restart(60);
    assert(near(settle(C(50)), C(-50)));
    pass(300);
    assert(near(settle(C(50)), 0));

    /* Starts one after another hold a reading for ten minutes: the next one
     * has the backplate's own, and none carries over until it has settled. */
    pass(600);
    assert(settle(C(2300)) == C(2300));
    for (int i = 0; i < 20; i++) {
        restart(30);
        assert(near(settle(C(1800)), C(2300)));
    }
    restart(30);
    assert(settle(C(1800)) == C(1800));
    restart(30);
    assert(settle(C(1700)) == C(1700));
    /* A last start before that has it fade as after one start. */
    pass(600);
    assert(settle(C(2300)) == C(2300));
    restart(300);
    assert(near(settle(C(2100)), C(2300)));
    pass(150);
    assert(near(settle(C(2100)), C(2250)));
    restart(30);
    assert(near(settle(C(2100)), C(2250)));
    pass(599);
    assert(settle(C(2100)) < C(2101));

    /* An old reading, one from ahead of the clock and one too far off to be
     * the backplate's doing carry nothing. */
    pass(600);
    assert(settle(C(2100)) == C(2100));
    restart(601);
    assert(settle(C(2000)) == C(2000));
    pass(600);
    assert(settle(C(2000)) == C(2000));
    now -= 60;
    restart(30);
    assert(settle(C(1900)) == C(1900));
    pass(600);
    assert(settle(C(1900)) == C(1900));
    restart(30);
    assert(settle(C(1399)) == C(1399));
    assert(settle(C(1899)) == C(1899));

    /* The two numbers nestlocal keeps are enough. No record, half of one or a
     * time past a u32, which would be now cut to one, is no reading. */
    char kept[64];
    sprintf(kept, "%u %u\n", now, (u32)C(1200));
    put("backplate.reading", kept);
    assert(near(settle(C(1100)), C(1200)));
    put("backplate.reading", "");
    assert(settle(C(1100)) == C(1100));
    sprintf(kept, "%u\n", now);
    put("backplate.reading", kept);
    assert(settle(C(1100)) == C(1100));
    sprintf(kept, "%llu %u\n", now + (1ULL << 32), (u32)C(1200));
    put("backplate.reading", kept);
    assert(settle(C(1100)) == C(1100));

    /* Without the time since boot, or its own start, nothing carries over and
     * the record stays. */
    sprintf(kept, "%u %u\n", now, (u32)C(1200));
    put("backplate.reading", kept);
    assert(rename("uptime", "away") == 0 && settle(C(1100)) == C(1100) && rename("away", "uptime") == 0);
    assert(rename("stat", "away") == 0 && settle(C(1100)) == C(1100) && rename("away", "stat") == 0);
    assert(near(settle(C(1100)), C(1200)));

    puts("settle: ok");
    return 0;
}
