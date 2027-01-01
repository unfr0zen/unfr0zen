/* OpenThread host suspend: the EM3581 wakes Linux for the next deadline. */
#include <openthread/instance.h>
#include <openthread/ip6.h>
#include <openthread/link.h>
#include <openthread/openthread-system.h>
#include <openthread/thread.h>
#include <openthread/platform/radio.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <fcntl.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
#include "lib/spinel/radio_spinel.hpp"

extern ot::Spinel::RadioSpinel &GetRadioSpinel(void);
extern "C" void platformRadioUpdateFdSet(otSysMainloopContext *context);

/* CLOCK_BOOTTIME, which includes suspend (Nest's 2.6.37 for the gen 2 has it
   backported); on a kernel without it nestlocal's sleep check fails, the unit
   stays awake while Thread runs, and the monotonic clock serves. */
static clockid_t bootClock(void) {
    static clockid_t clock = -1;
    struct timespec probe;
    if (clock == (clockid_t)-1)
        clock = clock_gettime(CLOCK_BOOTTIME, &probe) == 0 ? CLOCK_BOOTTIME : CLOCK_MONOTONIC;
    return clock;
}

extern "C" int nestThreadClock(clockid_t clock, struct timespec *now) {
    if (clock == CLOCK_MONOTONIC_RAW || clock == CLOCK_MONOTONIC)
        clock = bootClock();
    return clock_gettime(clock, now);
}

static void fail(const char *operation) {
    perror(operation);
    exit(EXIT_FAILURE);
}

/* OpenThread's POSIX radio lacks this one. The radio switches a sleepy end
   device's receiver, and polls the parent, by itself (rcp.c). */
extern "C" void otPlatRadioSetRxOnWhenIdle(otInstance *, bool on) {
    if (GetRadioSpinel().SetRxOnWhenIdle(on) != OT_ERROR_NONE)
        fail("Thread radio idle mode");
}

static bool sleepy(otInstance *instance) { return !otThreadGetLinkMode(instance).mRxOnWhenIdle; }

/* The channel for the radio's own polls of the parent while this sleeps, 0 for none. */
static uint32_t pollChannel(otInstance *instance) {
    bool polls = sleepy(instance) && otThreadGetDeviceRole(instance) == OT_DEVICE_ROLE_CHILD;
    return polls ? otLinkGetChannel(instance) : 0;
}

/* In place of the 10 s that main.c looks around after at the latest: everything here has its descriptor or its time. */
extern "C" void nestThreadMainloopUpdate(otInstance *instance, otSysMainloopContext *context) {
    context->mTimeout.tv_sec = 3600;
    otSysMainloopUpdate(instance, context);
}

/* OpenThread reads the radio's clock once a minute while its interface is up, for timed transmissions to its
   children: a sleepy end device has none, and with the interface down the time to read it stays past. */
extern "C" void nestThreadRadioUpdateFdSet(otSysMainloopContext *context) {
    otInstance *instance = otInstanceGetSingle();
    bool timed = !sleepy(instance) && otIp6IsEnabled(instance);
    if (!timed && !GetRadioSpinel().IsTransmitting() && !GetRadioSpinel().IsTransmitDone())
        return;
    platformRadioUpdateFdSet(context);
}

/* Frames come in bursts: the radio is asked for an alarm, which takes it longer than a short frame does, only once
   nothing came for this long. */
#define BURST_US 50000

extern "C" int nestThreadMainloopPoll(otSysMainloopContext *context) {
    static int alarm = -1, state = -1;
    static uint32_t sequence = 0;
    static bool alarmDisabled = false;
    otInstance *instance = otInstanceGetSingle();
    if (alarm < 0) {
        alarm = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
        if (alarm < 0)
            fail("Thread alarm socket");
        struct sockaddr_un address = {};
        address.sun_family = AF_UNIX;
        snprintf(address.sun_path, sizeof(address.sun_path), "/run/nestlocal-thread-alarm.sock");
        unlink(address.sun_path);
        if (bind(alarm, (struct sockaddr *)&address, sizeof(address)))
            fail("Thread bind alarm socket");
        snprintf(address.sun_path, sizeof(address.sun_path), "/run/nestlocal-thread-wake.sock");
        if (connect(alarm, (struct sockaddr *)&address, sizeof(address)))
            fail("Thread connect wake bridge");
        struct timeval timeout = {2, 0};
        if (setsockopt(alarm, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)))
            fail("Thread alarm timeout");
        state = open("/run/nestlocal-thread-sleep", O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
        if (state < 0)
            fail("Thread sleep state");
        // The interface is down, and stays so without a network: the radio may sleep.
        otPlatRadioSetRxOnWhenIdle(instance, false);
        // The radio's own polls may have used up to 900 frame counters past the saved one.
        otPlatRadioSetMacFrameCounterIfLarger(instance, otLinkGetFrameCounter(instance) + 1000);
    }
    struct {
        uint32_t sequence, poll;
    } reply;
    // Empty datagrams signal a radio alarm, to wake this alone; serial data arrives over the PTY.
    while (recv(alarm, &reply, sizeof(reply), MSG_DONTWAIT) >= 0) {
    }
    FD_SET(alarm, &context->mReadFdSet);
    if (alarm > context->mMaxFd)
        context->mMaxFd = alarm;
    uint64_t delay = (uint64_t)context->mTimeout.tv_sec * 1000000 + context->mTimeout.tv_usec;
    if (delay > 300000) {
        otSysMainloopContext burst = *context;
        burst.mTimeout = {0, BURST_US};
        int result = otSysMainloopPoll(&burst);
        if (result != 0) {
            *context = burst;
            return result;
        }
        delay -= BURST_US;
        context->mTimeout = {(time_t)(delay / 1000000), (suseconds_t)(delay % 1000000)};
    }
    struct timespec now;
    if (clock_gettime(bootClock(), &now))
        fail("Thread clock");
    // Wake ahead of the deadline to cover IRQ delivery and CPU resume latency.
    struct {
        uint32_t sequence, milliseconds, pollChannel;
    } request = {++sequence, 0, pollChannel(instance)};
    if (delay > 300000)
        request.milliseconds = (uint32_t)((delay - 300000) / 1000);
    if (request.milliseconds != 0 || !alarmDisabled) {
        if (send(alarm, &request, sizeof(request), 0) != sizeof(request))
            fail("Thread request wake alarm");
        // The bridge acknowledges only after the radio has accepted the alarm.
        for (;;) {
            ssize_t length = recv(alarm, &reply, sizeof(reply), 0);
            if (length < 0 && errno == EINTR)
                continue;
            if (length < 0)
                fail("Thread arm wake alarm");
            if (length == sizeof(reply) && reply.sequence == request.sequence)
                break;
        }
        alarmDisabled = request.milliseconds == 0;
        // The parent answers none of the radio's polls, or they have used up the frame counters
        // left to them: a poll from here learns whether the parent is gone, and the counter.
        if (reply.poll) {
            (void)otLinkSendDataRequest(instance);
            context->mTimeout.tv_sec = context->mTimeout.tv_usec = 0;
            delay = 0;
        }
    }
    struct {
        uint32_t pid, sleepy;
        uint64_t deadline;
    } record = {(uint32_t)getpid(), sleepy(instance), 0};
    // Short waits remain awake. The clock starts before the arm handshake.
    if (delay > 500000)
        record.deadline = (uint64_t)now.tv_sec * 1000000 + now.tv_nsec / 1000 + delay - 300000;
    if (pwrite(state, &record, sizeof(record), 0) != sizeof(record))
        fail("Thread publish idle");
    int result = otSysMainloopPoll(context);
    record.deadline = 0;
    if (pwrite(state, &record, sizeof(record), 0) != sizeof(record))
        fail("Thread publish busy");
    return result;
}
