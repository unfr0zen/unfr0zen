/* The supply worker against a simulated nlclient: requests go through the
 * keeper's poll and the UI thread's handler, files in a temporary directory. */
#define _DEFAULT_SOURCE
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef unsigned int u32;
#define RUN            ""
#define RUN_DIR        "/var/run/unfr0zen"
#define RESULT_HANDLED 1
#define native_fread   fread
#define native_fwrite  fwrite
#define native_fclose  fclose
#define rename_setting rename
#define native_delete  free
#define DEG(n)         ((u32)(n) * 65536u)

/* The installer's limits file stands in as "limits" in the directory. */
static FILE *native_fopen(const char *path, const char *mode) { return fopen(path[0] == '/' ? "limits" : path, mode); }

static u32 now = 5000, setpoint = DEG(65), heating = 1, calls;
static int sticks = 1, attempting, dir_private = 1;
static int globals;
static int attempt_pending(void) { return attempting; }
static int native_getpid(void) { return 77; }
static u32 native_time(void *unused) {
    (void)unused;
    return now;
}
static u32 ot_heat(void *g) {
    assert(g == &globals);
    return heating;
}
static u32 ot_supply(void *g) {
    assert(g == &globals);
    return setpoint;
}
static void native_ot_supply_set(void *g, u32 value) {
    assert(g == &globals);
    calls++;
    if (sticks)
        setpoint = value;
}
static int private_entry(const char *path, unsigned int type) {
    if (!strcmp(path, RUN_DIR) && type == 0040000)
        return dir_private;
    assert(!strcmp(path, "/etc/nestlocal/supply-limits") && type == 0100000);
    return access("limits", F_OK) == 0 ? 1 : -1;
}

struct wake_handler {
    void *globals;
    u32 token;
};
static struct wake_handler *queued;
static int (*handle)(struct wake_handler *, void *);
static int queue_handler(void *g, u32 token, int (*callback)(struct wake_handler *, void *)) {
    assert(!queued);
    queued = malloc(sizeof(*queued));
    assert(queued);
    queued->globals = g;
    queued->token = token;
    handle = callback;
    return 1;
}
static void run_ui(void) {
    assert(queued && handle(queued, NULL) == RESULT_HANDLED);
    queued = NULL;
}

#include "../src/opentherm_worker.h"

static u32 last_read;

/* nestlocal's side: a request from 65 °C (as it last saw) to `target`. */
static void ask(u32 token, u32 expected, u32 target) {
    u32 r[] = {TAG_REQUEST, 77, token, now + 30, DEG(40), DEG(75), DEG(expected), DEG(target)};
    FILE *f = fopen("supply-request", "wb");
    assert(f && fwrite(r, sizeof(r), 1, f) == 1 && fclose(f) == 0);
    supply_poll(&globals, &last_read);
    assert(access("supply-request", F_OK) != 0);
}
static void expect(u32 token, u32 result, u32 before, u32 after) {
    if (queued)
        run_ui();
    u32 a[6];
    assert(supply_load("supply-answer", a, sizeof(a)));
    assert(a[0] == TAG_ANSWER && a[1] == 77 && a[2] == token && a[3] == result);
    assert(a[4] == before && a[5] == after);
}

int main(void) {
    char dir[] = "/tmp/supply-worker-XXXXXX";
    assert(mkdtemp(dir) && chdir(dir) == 0);

    /* The first poll says it's alive and reads the setpoint. */
    supply_poll(&globals, &last_read);
    u32 alive[3], value[4];
    assert(supply_load("supply-alive", alive, sizeof(alive)) && alive[0] == TAG_ALIVE && alive[1] == 77);
    run_ui();
    assert(supply_load("supply-value", value, sizeof(value)));
    assert(value[0] == TAG_VALUE && value[1] == 77 && value[2] == now && value[3] == DEG(65));
    supply_poll(&globals, &last_read);
    assert(!queued);

    ask(1, 65, 60);
    assert(calls == 0);
    expect(1, SUPPLY_WRITTEN, DEG(65), DEG(60));
    assert(supply_load("supply-value", value, sizeof(value)) && value[3] == DEG(60));

    /* A setpoint changed since nestlocal looked is left alone. */
    ask(2, 65, 50);
    expect(2, SUPPLY_REFUSED, DEG(60), DEG(60));

    /* Outside the request's own range. */
    ask(3, 60, 80);
    expect(3, SUPPLY_REFUSED, 0, 0);

    /* Expired by the time the UI thread runs it. */
    ask(4, 60, 55);
    now += 31;
    expect(4, SUPPLY_REFUSED, 0, 0);

    ask(5, 60, 55);
    attempting = 1;
    expect(5, SUPPLY_REFUSED, 0, 0);
    attempting = 0;

    ask(6, 60, 55);
    heating = 0;
    expect(6, SUPPLY_REFUSED, 0, 0);
    heating = 1;

    /* The setter ran but the setpoint reads back unchanged. */
    ask(7, 60, 55);
    sticks = 0;
    expect(7, SUPPLY_MISREAD, DEG(60), DEG(60));
    sticks = 1;

    ask(8, 60, 55);
    dir_private = 0;
    expect(8, SUPPLY_REFUSED, 0, 0);
    dir_private = 1;

    /* The request's range can extend beyond the defaults, within OpenTherm. */
    u32 low, high;
    assert(supply_range(&low, &high));
    struct supply_request wider = {TAG_REQUEST, 77, 9, now + 30, DEG(0), DEG(105), DEG(60), DEG(101)};
    assert(supply_allowed(&wider, low, high));
    wider.high = DEG(128);
    assert(!supply_allowed(&wider, low, high));

    /* The installer's limits narrow the request's. */
    FILE *limits = fopen("limits", "w");
    assert(limits && fputs("58 70\n", limits) >= 0 && fclose(limits) == 0);
    ask(9, 60, 59);
    expect(9, SUPPLY_REFUSED, 0, 0);
    assert(unlink("limits") == 0);

    /* A request for another process is taken but never answered. */
    u32 other[] = {TAG_REQUEST, 78, 10, now + 30, DEG(40), DEG(75), DEG(60), DEG(55)};
    FILE *f = fopen("supply-request", "wb");
    assert(f && fwrite(other, sizeof(other), 1, f) == 1 && fclose(f) == 0);
    supply_poll(&globals, &last_read);
    u32 last[6];
    assert(!queued && supply_load("supply-answer", last, sizeof(last)) && last[2] == 9);

    assert(calls == 2);
    const char *files[] = {"supply-alive", "supply-value", "supply-answer", "supply-taken"};
    for (unsigned int i = 0; i < sizeof(files) / sizeof(*files); i++)
        assert(unlink(files[i]) == 0);
    assert(chdir("/") == 0 && rmdir(dir) == 0);
}
