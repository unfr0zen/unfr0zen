/* Live changes of the boiler's maximum supply temperature (Pro Setup), made
 * with nlclient's own setter on its UI thread. nestlocal asks through files
 * in RUN, each a record of little-endian words that starts with its tag:
 *
 *   supply-alive    worker      tag, pid, time
 *   supply-value    worker      tag, pid, time, setpoint read
 *   supply-request  nestlocal   tag, pid, token, expiry, low, high, expected, target
 *   supply-answer   worker      tag, pid, token, result, before, after
 *
 * Temperatures are 16.16 fixed point. The keeper thread takes a request by
 * renaming it (supply-taken) and queues it for the UI thread, which checks it
 * again there before calling the setter. */
#define SUPPLY_ONE         65536u
#define SUPPLY_DEGREES_MAX 127u /* OpenTherm data IDs 49 and 57 */
#define SUPPLY_MAX         (SUPPLY_DEGREES_MAX * SUPPLY_ONE)
#define SUPPLY_LIMITS      "/etc/nestlocal/supply-limits"
#define TAG_ALIVE          0x48505553u /* "SUPH" */
#define TAG_VALUE          0x56505553u /* "SUPV" */
#define TAG_REQUEST        0x51505553u /* "SUPQ" */
#define TAG_ANSWER         0x41505553u /* "SUPA" */
/* An answer's result: the setter left alone, or called and read back. */
#define SUPPLY_REFUSED     1u
#define SUPPLY_WRITTEN     2u
#define SUPPLY_MISREAD     3u

struct supply_request {
    u32 tag, pid, token, expiry, low, high, expected, target;
};

/* Exactly `size` bytes, the whole file. */
static int supply_load(const char *path, void *data, unsigned int size) {
    void *f = native_fopen(path, "rb");
    if (!f)
        return 0;
    unsigned char more;
    unsigned int got = native_fread(data, 1, size, f);
    int whole = got == size && native_fread(&more, 1, 1, f) == 0;
    return native_fclose(f) == 0 && whole;
}

/* Replaces `path` with `words` through a file beside it. */
static void supply_store(const char *path, const char *next, const u32 *words, unsigned int count) {
    void *f = native_fopen(next, "wb");
    if (!f)
        return;
    unsigned int put = native_fwrite(words, sizeof(*words), count, f);
    if (native_fclose(f) == 0 && put == count)
        rename_setting(next, path);
}

static void supply_answer(u32 token, u32 result, u32 before, u32 after) {
    u32 record[] = {TAG_ANSWER, (u32)native_getpid(), token, result, before, after};
    supply_store(RUN "supply-answer", RUN "supply-answer.new", record, 6);
}

static void supply_report(u32 setpoint) {
    u32 record[] = {TAG_VALUE, (u32)native_getpid(), native_time(0), setpoint};
    supply_store(RUN "supply-value", RUN "supply-value.new", record, 4);
}

/* A whole number of OpenTherm degrees at text[*at], then a space or the end. */
static int supply_degrees(const char *text, unsigned int n, unsigned int *at, u32 *value) {
    while (*at < n && (text[*at] == ' ' || (text[*at] >= '\t' && text[*at] <= '\r')))
        (*at)++;
    u32 v = 0;
    unsigned int digits = 0;
    for (; *at < n && text[*at] >= '0' && text[*at] <= '9'; (*at)++, digits++)
        if ((v = v * 10 + (u32)(text[*at] - '0')) > SUPPLY_DEGREES_MAX)
            return 0;
    int separated = *at == n || text[*at] == ' ' || (text[*at] >= '\t' && text[*at] <= '\r');
    *value = v * SUPPLY_ONE;
    return digits && separated;
}

/* The range a write may move in: the installer's supply-limits, two whole
 * degrees in a root-only file, or else the OpenTherm protocol range. Read
 * again on the UI thread, as it can narrow while a request waits. */
static int supply_range(u32 *low, u32 *high) {
    if (private_entry(RUN_DIR, 0040000) != 1)
        return 0;
    int limits = private_entry(SUPPLY_LIMITS, 0100000);
    if (limits == -1) {
        *low = 0;
        *high = SUPPLY_MAX;
        return 1;
    }
    char text[64];
    void *f = limits == 1 ? native_fopen(SUPPLY_LIMITS, "rb") : 0;
    if (!f)
        return 0;
    unsigned int n = native_fread(text, 1, sizeof(text), f), at = 0;
    if (native_fclose(f) != 0 || n == sizeof(text) || !supply_degrees(text, n, &at, low) ||
        !supply_degrees(text, n, &at, high))
        return 0;
    while (at < n && (text[at] == ' ' || (text[at] >= '\t' && text[at] <= '\r')))
        at++;
    return at == n && *low < *high;
}

static int supply_whole(u32 v) { return v <= SUPPLY_MAX && v % SUPPLY_ONE == 0; }

/* Whether this nlclient may act on `r` now, inside [low, high]. */
static int supply_allowed(const struct supply_request *r, u32 low, u32 high) {
    u32 now = native_time(0), pid = (u32)native_getpid();
    if (r->tag != TAG_REQUEST || r->pid != pid || pid <= 1 || !r->token || !now)
        return 0;
    if (r->expiry < now || r->expiry - now > 30)
        return 0;
    if (!supply_whole(r->low) || !supply_whole(r->high) || !supply_whole(r->expected) || !supply_whole(r->target))
        return 0;
    if (r->low < low || r->high > high)
        return 0;
    return r->low <= r->expected && r->expected <= r->high && r->low <= r->target && r->target <= r->high &&
           r->expected != r->target;
}

/* The heat link heats through OpenTherm (heatlinkheat 1). */
static int supply_opentherm(void *globals) { return ot_heat(globals) == 1; }

/* On the UI thread: the setpoint as it stands, for nestlocal to start from. */
static int supply_read(struct wake_handler *handler, void *event) {
    (void)event;
    void *g = handler->globals;
    native_delete(handler);
    u32 low, high;
    if (!attempt_pending() && supply_range(&low, &high) && supply_opentherm(g))
        supply_report(ot_supply(g));
    return RESULT_HANDLED;
}

/* On the UI thread: the taken request, written only if the setpoint is still
 * the one nestlocal expects, then answered with what reads back. */
static int supply_write(struct wake_handler *handler, void *event) {
    (void)event;
    u32 token = handler->token;
    void *globals = handler->globals;
    native_delete(handler);
    struct supply_request r;
    u32 low, high, result = SUPPLY_REFUSED, before = 0, after = 0;
    if (globals && !attempt_pending() && supply_range(&low, &high) && supply_load(RUN "supply-taken", &r, sizeof(r)) &&
        r.token == token && supply_allowed(&r, low, high) && supply_opentherm(globals)) {
        before = after = ot_supply(globals);
        if (before == r.expected) {
            native_ot_supply_set(globals, r.target);
            after = ot_supply(globals);
            result = after == r.target ? SUPPLY_WRITTEN : SUPPLY_MISREAD;
        }
        supply_report(after);
    }
    supply_answer(token, result, before, after);
    return RESULT_HANDLED;
}

/* From the keeper thread, every KEEPER_PERIOD: say the worker is alive, take
 * a request, or else read the setpoint at start and then each minute nestlocal
 * has no reading from this nlclient. */
static void supply_poll(void *globals, u32 *last_read) {
    u32 low, high;
    if (!globals || attempt_pending() || !supply_range(&low, &high))
        return;
    u32 pid = (u32)native_getpid(), now = native_time(0);
    u32 alive[] = {TAG_ALIVE, pid, now};
    supply_store(RUN "supply-alive", RUN "supply-alive.new", alive, 3);
    if (rename_setting(RUN "supply-request", RUN "supply-taken") == 0) {
        struct supply_request r;
        if (supply_load(RUN "supply-taken", &r, sizeof(r)) && r.tag == TAG_REQUEST && r.pid == pid && r.token &&
            !queue_handler(globals, r.token, supply_write))
            supply_answer(r.token, SUPPLY_REFUSED, 0, 0);
        return;
    }
    if (*last_read && now - *last_read < 60)
        return;
    u32 seen[4];
    int known = *last_read && supply_load(RUN "supply-value", seen, sizeof(seen)) && seen[0] == TAG_VALUE &&
                seen[1] == pid && seen[3];
    if (!known)
        queue_handler(globals, 0, supply_read);
    *last_read = now;
}
