/* What a remote thermostat's switches show, its status file in a temporary
 * directory. */
#define _DEFAULT_SOURCE
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

typedef unsigned int u32;
#define RUN ""

/* band.h's reader: up to count whole numbers; how many were read. */
static int band_read(const char *path, u32 *values, int count) {
    FILE *file = fopen(path, "r");
    int n = 0;
    if (!file)
        return 0;
    while (n < count && fscanf(file, "%u", &values[n]) == 1)
        n++;
    fclose(file);
    return n;
}

/* A control as C++ lays it out: its method table, after its type information. */
struct control {
    const char *const **methods;
    int states[19];
};
#define CONTROL(name) {&(const char *const *[]){(const char *const[]){0, name}, 0}[1], {0}}
static struct control base = CONTROL("21nlBackplateController"),
                      heat_link = CONTROL("N20nlHeatLinkController20nlHeatLinkControllerE");
static int native_switch_set(void *control, u32 which, int state) {
    ((struct control *)control)->states[which] = state;
    return 1;
}

#include "../src/remote.h"

static void ask(int state) {
    for (u32 which = 0; which < 19; which++)
        assert(custom_switch_set(&base, which, state) == 1 && custom_switch_set(&heat_link, which, state) == 1);
}

static void status(const char *text) {
    FILE *file = fopen(REMOTE_STATUS, "w");
    assert(file && fputs(text, file) >= 0 && fclose(file) == 0);
}

/* Only the base's fan, first stage of cooling and of heating are as named. */
static void shows(int heat, int cool, int fan) {
    for (u32 which = 0; which < 19; which++)
        assert(!heat_link.states[which] && base.states[which] == (which == SWITCH_HEAT   ? heat
                                                                  : which == SWITCH_COOL ? cool
                                                                  : which == SWITCH_FAN  ? fan
                                                                                         : 0));
}

int main(void) {
    char directory[] = "/tmp/remote-test.XXXXXX";
    assert(mkdtemp(directory) && chdir(directory) == 0);

    /* No status, or half of one: nothing runs. */
    ask(1);
    shows(0, 0, 0);
    status("1 1");
    ask(1);
    shows(0, 0, 0);

    status("1 0 0\n");
    ask(0);
    shows(1, 0, 0);
    status("0 1 1\n");
    ask(1);
    shows(0, 1, 1);
    status("0 0 0\n");
    ask(1);
    shows(0, 0, 0);

    assert(unlink(REMOTE_STATUS) == 0 && chdir("/") == 0 && rmdir(directory) == 0);
    puts("remote thermostat: ok");
    return 0;
}
