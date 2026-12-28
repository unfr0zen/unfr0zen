/* The temperature calibration against a simulated sensor and threshold
 * encoder, its files in a temporary directory. */
#define _DEFAULT_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef unsigned int u32;
#define RUN            ""
#define BAND_TEXT_SIZE 64
#define native_open    open
#define native_read    read
#define native_close   close
#define native_fopen   fopen
#define native_fwrite  fwrite
#define native_fclose  fclose
#define rename_setting rename
#define C(hundredths)  ((int)((hundredths) * 65536LL / 100))

static int pid = 77, sensor, writes, step[3];
static int native_getpid(void) { return pid; }
static unsigned int custom_put_number(char *text, unsigned int value) {
    writes++;
    return (unsigned int)sprintf(text, "%u", value);
}
static void native_backplate_temperature(void *object, int reading) { *(int *)object = reading; }
static int native_wake_thresholds(void *controller, int duration, int low, int high, void *out) {
    assert(controller == &sensor && out == step);
    step[0] = duration, step[1] = low, step[2] = high;
    return 1;
}

static int settle(int reading) { return reading; }
#include "../src/calibration.h"

static void ask(const char *text) {
    FILE *file = fopen("calibration", "w");
    assert(file && fputs(text, file) >= 0 && fclose(file) == 0);
}
static void state_is(const char *wanted) {
    char text[64] = "";
    FILE *file = fopen("calibration.state", "r");
    assert(file && fgets(text, sizeof(text), file) && fclose(file) == 0);
    if (strcmp(text, wanted))
        fprintf(stderr, "state %swanted %s", text, wanted);
    assert(!strcmp(text, wanted));
}
static int near(int a, int b) { return abs(a - b) <= 2; }

int main(void) {
    char dir[] = "/tmp/calibration-test-XXXXXX";
    assert(mkdtemp(dir) && chdir(dir) == 0);

    /* No request, or none it takes: the reading as it came. */
    custom_backplate_temperature(&sensor, C(2618));
    assert(sensor == C(2618));
    state_is("77 0 0\n");
    const char *refused[] = {"", "-", "x", "51\n", "-51\n", "99999999999\n"};
    for (unsigned int i = 0; i < sizeof(refused) / sizeof(*refused); i++) {
        ask(refused[i]);
        custom_backplate_temperature(&sensor, C(2618));
        assert(sensor == C(2618));
    }

    /* An offset either way, each on the reading as it came: none adds up. */
    ask("-15\n");
    for (int i = 0; i < 3; i++) {
        custom_backplate_temperature(&sensor, C(2618));
        assert(near(sensor, C(2468)));
    }
    state_is("77 -15 2618\n");
    ask("50\n");
    custom_backplate_temperature(&sensor, C(-525));
    assert(near(sensor, C(-25)));
    state_is("77 50 -525\n");

    /* The file is written for a change alone. */
    writes = 0;
    custom_backplate_temperature(&sensor, C(-525));
    assert(!writes);

    /* The backplate gets thresholds for its own readings, by the offset the
     * last reading took, whatever is asked since. */
    ask("0\n");
    assert(custom_wake_thresholds(&sensor, 300, C(2000), C(2100), step) == 1);
    assert(step[0] == 300 && near(step[1], C(1500)) && near(step[2], C(1600)));
    /* One that is none stays none. */
    custom_wake_thresholds(&sensor, 300, (int)0x80000000, 0x7fffffff, step);
    assert(step[1] == (int)0x80000000 && step[2] == 0x7fffffff);

    /* Another nlclient's state is not this one's. */
    pid = 78;
    custom_wake_thresholds(&sensor, 300, C(2000), C(2100), step);
    assert(step[1] == C(2000) && step[2] == C(2100));
    custom_backplate_temperature(&sensor, C(2618));
    state_is("78 0 0\n");

    puts("calibration: ok");
    return 0;
}
