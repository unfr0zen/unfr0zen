/* The maintenance band: how far the room may drift past the setpoint before
 * heating or cooling runs again, one band per side.
 *
 * Firmware 6.2 on learns it, from how fast its cycles move the room and how
 * long they last: a selector picks 0.17, 0.28, 0.39 or 0.50 °C from the
 * side's means (BAND_*_CHANGE_OFFSET, BAND_*_DURATION_OFFSET) and a window,
 * as nlclient loads them and as each cycle ends, and the band object keeps
 * the result (BAND_*_OFFSET), which the controller reads as it runs. Every
 * branch to the selector goes through custom_band_select
 * (BAND_SELECT_RETURNS: the band in s0) or custom_band_select_into
 * (BAND_SELECT_STORES: the band through r1), which return nestlocal's band
 * for a side that has one, else the learned one. Each bucket commit applies
 * the request to the band object at once (apply_band); a side going back to
 * learned takes the selector's band for its means then, as nlclient's own
 * load would. Until a selection has named the object (BAND_OBJECT), the
 * request waits for it.
 *
 * Older firmware keeps fixed bands (BAND_FIXED), 0.39 °C heating and 0.56 °C
 * cooling, made by immediates in each rethink of its control, in 16.16 fixed
 * point: each side's far end a movw, and its near end, less an adjustment,
 * an rsb of the value's high byte then an add of its low byte. Each bucket
 * commit rewrites those six immediates in nlclient's own text to nestlocal's
 * bands, or back to the firmware's own (BAND_FIXED_HEAT, BAND_FIXED_COOL).
 *
 *   band          nestlocal   heat cool: hundredths of a °C, 0 the unit's own
 *   band.object   nlclient    pid start address: the band object, once
 *                             selected, and the nlclient whose it is
 *   band.state    nlclient    pid heat-set cool-set heat cool: the bands this
 *                             nlclient set (0 its own) and the bands in force
 *                             (0 until known) */
#define BAND_REQUEST     RUN "band"
#define BAND_OBJECT      RUN "band.object"
#define BAND_STATE       RUN "band.state"
#define BAND_STATE_NEXT  RUN "band.state.new"
#define BAND_OBJECT_NEXT RUN "band.object.new"
/* The bands nestlocal may ask for, in hundredths of a °C: from the narrowest
 * firmware learns, 0.3 °F, to 1.5 °F, the widest Google's own app offers.
 * Firmware that learns the band loads saved ones up to it, as the setup
 * patched it to (unfr0zen-core's nlclient::band). */
#define BAND_LOWEST      17u
#define BAND_HIGHEST     83u
#define BAND_STATE_COUNT 5
#define BAND_TEXT_SIZE   64
enum { BAND_HEAT, BAND_COOL, BAND_SIDES };
enum { BAND_SELECT_RETURNS = 1, BAND_SELECT_STORES = 2 };

union band_bits {
    float value;
    u32 bits;
};

/* The band object's address as BAND_OBJECT records it, and back. */
#ifndef band_address
#define band_address(band)   ((u32)(band))
#define band_object(address) ((void *)(address))
#endif

/* Up to `count` decimal numbers, one space apart, as the file starts; how
 * many were read. Each fits a u32: an address of the upper half included. */
static int band_read(const char *path, u32 *out, int count) {
    char text[BAND_TEXT_SIZE];
    int fd = native_open(path, 0);
    if (fd < 0)
        return 0;
    int n = native_read(fd, text, sizeof(text));
    native_close(fd);
    int at = 0, found = 0;
    while (found < count && at < n && text[at] >= '0' && text[at] <= '9') {
        u32 value = 0;
        for (; at < n && text[at] >= '0' && text[at] <= '9'; at++) {
            u32 digit = (u32)(text[at] - '0');
            if (value > (0xffffffffu - digit) / 10)
                return found;
            value = value * 10 + digit;
        }
        out[found++] = value;
        if (at < n && text[at] == ' ')
            at++;
    }
    return found;
}

/* Replaces `path` with `count` numbers through `next`, beside it. */
static void band_write(const char *path, const char *next, const u32 *values, int count) {
    char text[BAND_TEXT_SIZE];
    unsigned int length = 0;
    for (int i = 0; i < count; i++) {
        if (i)
            text[length++] = ' ';
        length += custom_put_number(text + length, values[i]);
    }
    text[length++] = '\n';
    void *file = native_fopen(next, "w");
    if (!file)
        return;
    unsigned int put = native_fwrite(text, 1, length, file);
    if (native_fclose(file) == 0 && put == length)
        rename_setting(next, path);
}

#ifndef BAND_PROCESS
#define BAND_PROCESS "/proc/self/stat"
#endif
/* When this nlclient started, in clock ticks since boot: the 22nd field of
 * BAND_PROCESS, after the command's closing parenthesis. With the pid it
 * tells this nlclient from an earlier one with its pid, whose band object
 * is gone. */
static u32 band_start(void) {
    char text[512];
    int fd = native_open(BAND_PROCESS, 0);
    if (fd < 0)
        return 0;
    int n = native_read(fd, text, sizeof(text));
    native_close(fd);
    int at = n > 0 ? n : 0;
    while (at > 0 && text[at - 1] != ')')
        at--;
    for (int spaces = 0; at < n && spaces < 20; at++)
        spaces += text[at] == ' ';
    u32 start = 0;
    for (; at < n && text[at] >= '0' && text[at] <= '9'; at++)
        start = start * 10 + (u32)(text[at] - '0');
    return start;
}

/* The band nestlocal asks for on each side, 0 for the unit's own. */
static void band_request(u32 *want) {
    u32 read[BAND_SIDES] = {0, 0};
    band_read(BAND_REQUEST, read, BAND_SIDES);
    for (int side = 0; side < BAND_SIDES; side++)
        want[side] = read[side] >= BAND_LOWEST && read[side] <= BAND_HIGHEST ? read[side] : 0;
}

/* This nlclient's state: the bands it set; zero for another's, or none.
 * Whether the file was this nlclient's. */
static int band_state(u32 *state, u32 pid) {
    if (band_read(BAND_STATE, state, BAND_STATE_COUNT) == BAND_STATE_COUNT && state[0] == pid)
        return 1;
    for (int i = 0; i < BAND_STATE_COUNT; i++)
        state[i] = 0;
    state[0] = pid;
    return 0;
}

/* Writes the state when it differs from `before`, or was another's. */
static void band_report(const u32 *state, const u32 *before, int changed) {
    for (int i = 0; i < BAND_STATE_COUNT; i++)
        changed |= state[i] != before[i];
    if (changed)
        band_write(BAND_STATE, BAND_STATE_NEXT, state, BAND_STATE_COUNT);
}

/* --- Learned bands ------------------------------------------------------- */

/* The side a selection is for, by its window; -1 for neither. */
static int band_side(float window) {
    union band_bits heat = {.bits = BAND_HEAT_WINDOW}, cool = {.bits = BAND_COOL_WINDOW};
    if (window == heat.value)
        return BAND_HEAT;
    if (window == cool.value)
        return BAND_COOL;
    return -1;
}

static u32 band_offset(int side) { return side == BAND_HEAT ? BAND_HEAT_OFFSET : BAND_COOL_OFFSET; }

static u32 band_hundredths(float band) { return band > 0 ? (u32)(band * 100.0f + 0.5f) : 0; }

/* The learned band for a side's means, as the selector gives it. */
static float band_learned(void *band, int side) {
    union band_bits window = {.bits = side == BAND_HEAT ? BAND_HEAT_WINDOW : BAND_COOL_WINDOW};
    float change = FLOAT(band, side == BAND_HEAT ? BAND_HEAT_CHANGE_OFFSET : BAND_COOL_CHANGE_OFFSET);
    float duration = FLOAT(band, side == BAND_HEAT ? BAND_HEAT_DURATION_OFFSET : BAND_COOL_DURATION_OFFSET);
    if (BAND_SELECT == BAND_SELECT_STORES) {
        float learned = 0;
        native_band_select_into(band, &learned, change, duration, window.value);
        return learned;
    }
    return native_band_select(band, change, duration, window.value);
}

/* A selection's result, for the band object at `band`: nestlocal's band, or
 * the learned one. Names the object for the commits that follow. */
static float band_selected(void *band, float window, float learned) {
    u32 pid = (u32)native_getpid(), start = band_start(), object[3];
    if (band_read(BAND_OBJECT, object, 3) != 3 || object[0] != pid || object[1] != start ||
        object[2] != band_address(band)) {
        u32 named[3] = {pid, start, band_address(band)};
        band_write(BAND_OBJECT, BAND_OBJECT_NEXT, named, 3);
    }
    int side = band_side(window);
    if (side < 0)
        return learned;
    u32 want[BAND_SIDES], state[BAND_STATE_COUNT];
    band_request(want);
    band_state(state, pid);
    float result = want[side] ? (float)want[side] / 100.0f : learned;
    int other = 1 - side;
    state[1 + side] = want[side];
    state[3 + side] = band_hundredths(result);
    state[3 + other] = band_hundredths(FLOAT(band, band_offset(other)));
    band_write(BAND_STATE, BAND_STATE_NEXT, state, BAND_STATE_COUNT);
    return result;
}

/* nestlocal's request, applied to this nlclient's band object, and the bands
 * in force reported. Before a selection names the object the state says only
 * that this nlclient takes a request. */
static void apply_learned_band(void) {
    u32 pid = (u32)native_getpid(), object[3] = {0, 0, 0}, want[BAND_SIDES], state[BAND_STATE_COUNT],
        before[BAND_STATE_COUNT];
    int named = band_read(BAND_OBJECT, object, 3) == 3 && object[0] == pid && object[1] == band_start() && object[2];
    int changed = !band_state(state, pid);
    for (int i = 0; i < BAND_STATE_COUNT; i++)
        before[i] = state[i];
    band_request(want);
    void *band = band_object(object[2]);
    for (int side = 0; named && side < BAND_SIDES; side++) {
        u32 offset = band_offset(side);
        if (want[side])
            FLOAT(band, offset) = (float)want[side] / 100.0f;
        else if (state[1 + side])
            FLOAT(band, offset) = band_learned(band, side);
        state[1 + side] = want[side];
        state[3 + side] = band_hundredths(FLOAT(band, offset));
    }
    band_report(state, before, changed);
}

/* The selector's replacements, each branch to it in nlclient made to one. */
float custom_band_select(void *band, float change, float duration, float window) {
    return band_selected(band, window, native_band_select(band, change, duration, window));
}
void custom_band_select_into(void *band, float *out, float change, float duration, float window) {
    native_band_select_into(band, out, change, duration, window);
    *out = band_selected(band, window, *out);
}

/* --- Fixed bands --------------------------------------------------------- */

#define BAND_ONE       65536u
/* ARM Linux EABI's mprotect and cacheflush, and the protections. */
#define NR_MPROTECT    125
#define NR_CACHEFLUSH  0xf0002
#define PROT_READ_EXEC 5
#define PROT_ALL       7
#define BAND_PAGE      4096ul

#ifndef band_protect
static long band_syscall(u32 number, unsigned long a, unsigned long b, unsigned long c) {
    register unsigned long r0 __asm__("r0") = a;
    register unsigned long r1 __asm__("r1") = b;
    register unsigned long r2 __asm__("r2") = c;
    register u32 r7 __asm__("r7") = number;
    __asm__ volatile("svc 0" : "+r"(r0) : "r"(r1), "r"(r2), "r"(r7) : "memory", "cc");
    return (long)r0;
}
#define band_protect(start, length, protection) band_syscall(NR_MPROTECT, start, length, protection)
#define band_flush(start, end)                  band_syscall(NR_CACHEFLUSH, start, end, 0)
#endif

/* A band, hundredths of a °C, in 16.16 fixed point, and back. */
static u32 band_fixed(u32 hundredths) { return (hundredths * BAND_ONE + 50) / 100; }
static u32 band_fixed_hundredths(u32 fixed) { return (fixed * 100 + BAND_ONE / 2) / BAND_ONE; }

/* The instructions with `value` as their immediate: movw's 16 bits, rsb's
 * high byte (rotated right by 24) and add's low byte. */
static u32 band_movw(u32 word, u32 value) { return (word & 0xfff0f000u) | (value & 0xf000) << 4 | (value & 0xfff); }
static u32 band_rsb(u32 word, u32 value) { return (word & 0xfffff000u) | 0xc00 | (value >> 8 & 0xff); }
static u32 band_add(u32 word, u32 value) { return (word & 0xfffff000u) | (value & 0xff); }
/* What a movw moves. */
static u32 band_moved(u32 word) { return ((word >> 4) & 0xf000) | (word & 0xfff); }

/* Writes `words` over the instructions at `sites` in nlclient's text, which
 * is writable while it does: a private copy of its pages, nlclient's own. */
static void band_code(u32 **sites, const u32 *words, int count) {
    unsigned long low = ~0ul, high = 0;
    for (int i = 0; i < count; i++) {
        unsigned long at = (unsigned long)sites[i];
        low = at < low ? at : low;
        high = at + 4 > high ? at + 4 : high;
    }
    unsigned long start = low & ~(BAND_PAGE - 1), length = ((high + BAND_PAGE - 1) & ~(BAND_PAGE - 1)) - start;
    if (band_protect(start, length, PROT_ALL))
        return;
    for (int i = 0; i < count; i++)
        *sites[i] = words[i];
    band_flush(low, high);
    band_protect(start, length, PROT_READ_EXEC);
}

/* The rethink's six instructions are made to give nestlocal's bands, or the
 * firmware's own, and the bands in force reported. */
static void apply_fixed_band(void) {
    u32 pid = (u32)native_getpid(), want[BAND_SIDES], state[BAND_STATE_COUNT], before[BAND_STATE_COUNT];
    int changed = !band_state(state, pid);
    for (int i = 0; i < BAND_STATE_COUNT; i++)
        before[i] = state[i];
    band_request(want);
    u32 heat = want[BAND_HEAT] ? band_fixed(want[BAND_HEAT]) : BAND_FIXED_HEAT;
    u32 cool = want[BAND_COOL] ? band_fixed(want[BAND_COOL]) : BAND_FIXED_COOL;
    u32 *sites[] = {native_band_heat_high, native_band_heat_low, native_band_heat_low_add,
                    native_band_cool_high, native_band_cool_low, native_band_cool_low_add};
    u32 words[] = {band_movw(*sites[0], heat), band_rsb(*sites[1], heat), band_add(*sites[2], heat),
                   band_movw(*sites[3], cool), band_rsb(*sites[4], cool), band_add(*sites[5], cool)};
    int count = (int)(sizeof(words) / sizeof(*words)), differs = 0;
    for (int i = 0; i < count; i++)
        differs |= *sites[i] != words[i];
    if (differs)
        band_code(sites, words, count);
    state[1] = want[BAND_HEAT];
    state[2] = want[BAND_COOL];
    state[3] = band_fixed_hundredths(band_moved(*sites[0]));
    state[4] = band_fixed_hundredths(band_moved(*sites[3]));
    band_report(state, before, changed);
}

/* On every bucket commit. */
static void apply_band(void) {
    if (BAND_FIXED)
        apply_fixed_band();
    else if (BAND_SELECT)
        apply_learned_band();
}
