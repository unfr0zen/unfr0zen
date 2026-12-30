/* The backplate's temperature after nlclient starts. The backplate's own
 * firmware takes the unit's heat off each reading, by a model of its last ten
 * minutes of samples. nlclient resets it at every start, which clears them:
 * its first sample stands in for all of them, so its readings are off, by up
 * to a few °C, until ten minutes of new ones replace it.
 *
 * So the last reading before the start carries over: it counts in full at the
 * first one after it and fades out over SETTLE_SECONDS, which keeps each
 * between the two. The fade goes by the time since boot, as the clock may be
 * set meanwhile.
 *
 *   backplate.reading  nlclient   time reading process start held: when a
 *                                 reading was last the settled backplate's, 0
 *                                 for not since the start, and the last one
 *                                 nlclient was given; the nlclient whose it
 *                                 is, by its start, its first reading since
 *                                 boot, and what carries over into it
 *                      nestlocal  time reading: from before the unit's restart
 *
 * The time stays while a reading carries over: one from more than
 * SETTLE_SECONDS before a start carries nothing, however many starts it was
 * carried over since. Readings are 16.16 fixed point, °C. */
#define SETTLE_RECORD      RUN "backplate.reading"
#define SETTLE_RECORD_NEXT RUN "backplate.reading.new"
#ifndef SETTLE_UPTIME
#define SETTLE_UPTIME "/proc/uptime"
#endif
#define SETTLE_SECONDS 600u
/* Readings further apart than this are not the model's doing: 5 °C. */
#define SETTLE_WIDEST  (5 * 65536)
enum {
    SETTLE_TIME,
    SETTLE_READING,
    SETTLE_KEPT,
    SETTLE_PROCESS = SETTLE_KEPT,
    SETTLE_START,
    SETTLE_HELD,
    SETTLE_COUNT
};

/* The backplate's reading with what carries over from before the start. */
static int settle(int reading) {
    u32 record[SETTLE_COUNT], now = native_time(0), process = band_start(), up;
    if (!process || band_read(SETTLE_UPTIME, &up, 1) != 1)
        return reading;
    int found = band_read(SETTLE_RECORD, record, SETTLE_COUNT);
    if (found < SETTLE_COUNT || record[SETTLE_PROCESS] != process) {
        /* A time ahead of the clock's is as good as an old one. */
        if (found < SETTLE_KEPT || now - record[SETTLE_TIME] > SETTLE_SECONDS)
            record[SETTLE_TIME] = record[SETTLE_READING] = 0;
        record[SETTLE_PROCESS] = process;
        record[SETTLE_START] = up;
        record[SETTLE_HELD] = record[SETTLE_READING];
    }
    u32 passed = up - record[SETTLE_START];
    int away = (int)(record[SETTLE_HELD] - (u32)reading);
    if (passed >= SETTLE_SECONDS)
        record[SETTLE_TIME] = now;
    else if (away < -SETTLE_WIDEST || away > SETTLE_WIDEST)
        record[SETTLE_TIME] = 0;
    else if (record[SETTLE_TIME])
        reading += away * (int)(SETTLE_SECONDS - passed) / (int)SETTLE_SECONDS;
    record[SETTLE_READING] = (u32)reading;
    band_write(SETTLE_RECORD, SETTLE_RECORD_NEXT, record, SETTLE_COUNT);
    return reading;
}
