/* The backplate's temperature calibration: an offset nestlocal gives, added
 * to each reading as nlclient takes it from the backplate, so the screen, the
 * control and the buckets all have the corrected one. The backplate's
 * temperature message is the one place it goes in: nlclient's simulated
 * backplate, which works from its own last reading, keeps its own.
 *
 * Before the unit sleeps nlclient gives the backplate the temperatures to
 * wake it at, which it works out from corrected readings and the backplate
 * compares with its own: custom_wake_thresholds takes the offset off them.
 *
 *   calibration        nestlocal   the offset, tenths of a °C, 0 for none
 *   calibration.state  nlclient    pid offset reading: the offset this
 *                                  nlclient's last reading took, and with one
 *                                  the reading without it, hundredths of a °C */
#define CALIBRATION_REQUEST    RUN "calibration"
#define CALIBRATION_STATE      RUN "calibration.state"
#define CALIBRATION_STATE_NEXT RUN "calibration.state.new"
/* The offsets nestlocal may ask for, tenths of a °C either way. */
#define CALIBRATION_WIDEST     50
/* nlclient's temperatures are 16.16 fixed point, °C. */
#define CALIBRATION_ONE        65536
/* A threshold past this is none, and has no reading to compare with. */
#define CALIBRATION_THRESHOLD  (200 * CALIBRATION_ONE)
enum { CALIBRATION_PID, CALIBRATION_OFFSET, CALIBRATION_READING, CALIBRATION_COUNT };

/* `count` numbers, each with its sign and one space apart, as the file
 * starts: whether it has them. */
static int calibration_read(const char *path, int *out, int count) {
    char text[BAND_TEXT_SIZE];
    int fd = native_open(path, 0);
    if (fd < 0)
        return 0;
    int n = native_read(fd, text, sizeof(text)), at = 0;
    native_close(fd);
    for (int i = 0; i < count; i++) {
        int negative = at < n && text[at] == '-', value = 0, digits = 0;
        for (at += negative; at < n && digits < 9 && text[at] >= '0' && text[at] <= '9'; at++, digits++)
            value = value * 10 + (text[at] - '0');
        if (!digits)
            return 0;
        out[i] = negative ? -value : value;
        if (at < n && text[at] == ' ')
            at++;
    }
    return 1;
}

static void calibration_write(const int *values) {
    char text[BAND_TEXT_SIZE];
    unsigned int length = 0;
    for (int i = 0; i < CALIBRATION_COUNT; i++) {
        if (i)
            text[length++] = ' ';
        if (values[i] < 0)
            text[length++] = '-';
        length += custom_put_number(text + length, (u32)(values[i] < 0 ? -values[i] : values[i]));
    }
    text[length++] = '\n';
    void *file = native_fopen(CALIBRATION_STATE_NEXT, "w");
    if (!file)
        return;
    unsigned int put = native_fwrite(text, 1, length, file);
    if (native_fclose(file) == 0 && put == length)
        rename_setting(CALIBRATION_STATE_NEXT, CALIBRATION_STATE);
}

/* An offset in nlclient's fixed point. */
static int calibration_fixed(int tenths) { return tenths * CALIBRATION_ONE / 10; }

/* A reading in hundredths of a °C, to the nearest. */
static int calibration_hundredths(int fixed) {
    int part = fixed % CALIBRATION_ONE * 100;
    return fixed / CALIBRATION_ONE * 100 + (part + (part < 0 ? -1 : 1) * CALIBRATION_ONE / 2) / CALIBRATION_ONE;
}

/* This nlclient's state, or none of its own yet. */
static int calibration_state(int *state) {
    return calibration_read(CALIBRATION_STATE, state, CALIBRATION_COUNT) && state[CALIBRATION_PID] == native_getpid();
}

/* nlclient's setter of the backplate's temperature, for a reading of its own. */
void custom_backplate_temperature(void *sensor, int reading) {
    int offset = 0, state[CALIBRATION_COUNT];
    reading = settle(reading);
    if (!calibration_read(CALIBRATION_REQUEST, &offset, 1) || offset < -CALIBRATION_WIDEST ||
        offset > CALIBRATION_WIDEST)
        offset = 0;
    native_backplate_temperature(sensor, reading + calibration_fixed(offset));
    int now[CALIBRATION_COUNT] = {native_getpid(), offset, offset ? calibration_hundredths(reading) : 0};
    if (!calibration_state(state) || state[CALIBRATION_OFFSET] != offset ||
        state[CALIBRATION_READING] != now[CALIBRATION_READING])
        calibration_write(now);
}

/* nlclient's encoder of one step of the temperatures the backplate wakes the
 * unit at: below `low` or above `high`, for `duration`. */
int custom_wake_thresholds(void *controller, int duration, int low, int high, void *out) {
    int state[CALIBRATION_COUNT];
    int offset = calibration_state(state) ? calibration_fixed(state[CALIBRATION_OFFSET]) : 0;
    if (low > -CALIBRATION_THRESHOLD && low < CALIBRATION_THRESHOLD)
        low -= offset;
    if (high > -CALIBRATION_THRESHOLD && high < CALIBRATION_THRESHOLD)
        high -= offset;
    return native_wake_thresholds(controller, duration, low, high, out);
}
