/* OpenThread Spinel RCP over the Nest SPI link. */
#include PLATFORM_HEADER
#include "stack/include/ember.h"
#include "hal/hal.h"
#include "hal/micro/cortexm3/spi-protocol.h"
#include "hal/micro/cortexm3/ezsp-spi-serial-controller-autoselect.h"
#include <openthread/instance.h>
#include <openthread/link_raw.h>
#include <openthread/ncp.h>
#include <openthread/tasklet.h>
#include <openthread/platform/alarm-milli.h>
#include <openthread/platform/alarm-micro.h>
#include <openthread/platform/entropy.h>
#include <openthread/platform/misc.h>
#include <openthread/platform/radio.h>
#include <openthread/platform/time.h>

extern bool halHostSerialTick(bool responseReady);
extern void emRadioSetPanId(uint16_t);
extern void emRadioSetNodeId(uint16_t);
extern void emRadioEnableAddressMatching(uint8_t);
extern void emRadioEnableAutoAck(bool);
extern void emRadioWakeUp(void);
extern void emRadioSleep(void);
extern void emRadioInit(EmberRadioPowerMode); /* 0 with the receiver on, 1 with it off */
extern EmberStatus emRadioTransmit(uint8_t *);
extern void emSetPhyRadioChannel(uint8_t);
extern void emSetPhyRadioPower(int8_t);
extern void emPhySetEui64(void);
extern uint8_t emLocalEui64[8];
extern int8_t emRadioEnergyDetection(void);
extern int8_t emRadioGetEdCcaThreshold(void);
extern void emRadioSetEdCcaThreshold(int8_t);
extern const char rcp_identity[];
extern uint16_t *emChildStatus;
extern const uint16_t *threadRadioChildStatus;
extern bool radioZigbee;
extern void radioSelectZigbee(void);
extern void __real_emRadioTransmitCompleteCallback(EmberStatus status, uint32_t time, uint8_t pending);
extern void __real_emPacketReceivedInternalIsrCallback(const uint8_t *data, uint8_t allocated, uint8_t flags);
extern void __real_halInternalAssertFailed(const char *file, int line);
extern void halHardFaultIsr(void);
extern bool halHostSerialBusy(void);
extern bool spipFlagWakeFallingEdge;

static otInstance *instance;
/* The stack's EUI-64 becomes the host's extended address; the factory one stays here. */
static uint8_t factory_eui64[8];
static otRadioState radio_state = OT_RADIO_STATE_DISABLED;
static uint8_t channel = 11;
static int8_t power = -15;
static bool promiscuous;
static uint8_t phy_tx[132] __attribute__((aligned(4)));
static uint8_t ack_psdu[5];
static otRadioFrame tx_frame, rx_frame, ack_frame;
static volatile bool tx_complete;
static volatile uint8_t tx_result, tx_pending;
static const uint8_t *serial_output;
static uint16_t serial_length, serial_offset;
static bool host_alarm_active, host_alarm_pending;
static uint32_t host_alarm_at;
static bool alarm_active;
static uint32_t alarm_at;
static bool micro_alarm_active;
static uint32_t micro_alarm_at, last_cycles;
static uint64_t elapsed_cycles;
static bool energy_scan;
static uint32_t energy_scan_start, energy_scan_duration;
static int8_t energy_scan_max;
static otRadioState energy_scan_restore;

/* A sleepy end device's receiver is off but for a while after a poll. While the
 * host sleeps, the radio polls the parent by itself, on the channel that came
 * with the host's alarm (0: not at all), until anything else comes from the host. */
#define POLL_MS      4000
#define FAST_POLL_MS 250
#define FAST_MS      4500 /* after a message: a Matter peer takes the node as active for 4 s */
#define DATA_WAIT_MS 100  /* for a frame the parent announced, as OpenThread waits */
#define ACK_MS       3    /* for a received frame's automatic ACK to leave */
#define HOST_MS      50   /* awake after a command: the next one needs no wake */
/* The host is to poll after this many without an ACK in a row, the parent may
 * be gone, or this many at all, as it allows for 1000 frame counters used
 * without its knowledge: none before its first secured frame. */
#define LOST_POLLS   4
#define OWN_POLLS    900
static bool sleepy, listening, polling;
static uint8_t poll_channel;
static uint16_t pan, short_address;
static uint32_t listen_since, listen_for, polled_at, message_at, host_at;
static uint8_t poll_sequence, lost_polls;
static uint16_t own_polls = OWN_POLLS;

static int serial_send(const uint8_t *data, uint16_t length) {
    if (serial_length)
        return 0;
    serial_output = data;
    serial_length = length;
    halHostCallback(true);
    serial_offset = 0;
    return length;
}

void __wrap_emRadioTransmitCompleteCallback(EmberStatus status, uint32_t time, uint8_t pending) {
    if (radioZigbee) {
        __real_emRadioTransmitCompleteCallback(status, time, pending);
        return;
    }
    tx_result = status;
    tx_pending = pending;
    tx_complete = true;
}

/* The PHY callback runs in the receive ISR after CRC validation. */
#define RX_QUEUE_SIZE 8
static struct {
    uint8_t psdu[127], length, channel;
    bool ack_pending;
    int8_t rssi;
} rx_queue[RX_QUEUE_SIZE];
static volatile uint8_t rx_read, rx_write;

void __wrap_emPacketReceivedInternalIsrCallback(const uint8_t *data, uint8_t allocated, uint8_t flags) {
    if (radioZigbee) {
        __real_emPacketReceivedInternalIsrCallback(data, allocated, flags);
        return;
    }
    if (energy_scan)
        return;
    uint8_t length = data[0], next = (rx_write + 1) % RX_QUEUE_SIZE;
    if (length < 5 || length > 127 || allocated < length + 1 || next == rx_read)
        return;
    halCommonMemMove(rx_queue[rx_write].psdu, data + 1, length - 2);
    rx_queue[rx_write].psdu[length - 2] = rx_queue[rx_write].psdu[length - 1] = 0;
    rx_queue[rx_write].length = length;
    rx_queue[rx_write].channel = channel;
    /* PHY bit 0 records pending in the automatic ACK, not the incoming frame. */
    rx_queue[rx_write].ack_pending = (flags & 1) != 0;
    /* The PHY converts RSSI in the trailing eight-byte DMA metadata to dBm. */
    rx_queue[rx_write].rssi = (int8_t)data[allocated - 6];
    __DMB();
    rx_write = next;
}

static uint32_t elapsed(uint32_t since) { return otPlatAlarmMilliGetNow() - since; }

/* OpenThread has a sleepy end device receiving all along. */
static void receiver(bool on) {
    if (on)
        emRadioWakeUp();
    else
        emRadioSleep();
    listening = on;
}

static void listen(uint32_t ms) {
    listen_since = otPlatAlarmMilliGetNow();
    listen_for = ms;
}

/* A data frame to one node that is not empty: 33 bytes are the longest header's, with the MIC and FCS. */
static bool message(const uint8_t *psdu, uint8_t length) { return (psdu[0] & 0x27) == 0x21 && length > 33; }

static void receive_pending(void) {
    while (rx_read != rx_write) {
        if (rx_queue[rx_read].psdu[0] & 0x20) /* the parent's answer to a poll asks for an ACK, a broadcast does not */
            listen(ACK_MS);
        if (message(rx_queue[rx_read].psdu, rx_queue[rx_read].length))
            message_at = otPlatAlarmMilliGetNow();
        halCommonMemSet(&rx_frame, 0, sizeof(rx_frame));
        rx_frame.mPsdu = rx_queue[rx_read].psdu;
        rx_frame.mLength = rx_queue[rx_read].length;
        rx_frame.mChannel = rx_queue[rx_read].channel;
        rx_frame.mInfo.mRxInfo.mRssi = rx_queue[rx_read].rssi;
        rx_frame.mInfo.mRxInfo.mAckedWithFramePending = rx_queue[rx_read].ack_pending;
        otPlatRadioReceiveDone(instance, &rx_frame, OT_ERROR_NONE);
        __DMB();
        rx_read = (rx_read + 1) % RX_QUEUE_SIZE;
    }
}

void otPlatRadioGetIeeeEui64(otInstance *i, uint8_t *address) {
    for (uint8_t n = 0; n < 8; n++)
        address[n] = factory_eui64[7 - n];
}
void otPlatRadioSetPanId(otInstance *i, otPanId id) {
    pan = id;
    emRadioSetPanId(id);
}
void otPlatRadioSetShortAddress(otInstance *i, otShortAddress address) {
    short_address = address;
    emRadioSetNodeId(address);
}
void otPlatRadioSetExtendedAddress(otInstance *i, const otExtAddress *address) {
    halCommonMemMove(emLocalEui64, address->m8, 8);
    emPhySetEui64();
}
void otPlatRadioSetPromiscuous(otInstance *i, bool enabled) {
    promiscuous = enabled;
    emRadioEnableAddressMatching(!enabled);
}
bool otPlatRadioGetPromiscuous(otInstance *i) { return promiscuous; }
bool otPlatRadioIsEnabled(otInstance *i) { return radio_state != OT_RADIO_STATE_DISABLED; }
otError otPlatRadioEnable(otInstance *i) {
    radio_state = OT_RADIO_STATE_SLEEP;
    return OT_ERROR_NONE;
}
otError otPlatRadioDisable(otInstance *i) {
    if (energy_scan)
        return OT_ERROR_BUSY;
    receiver(false);
    radio_state = OT_RADIO_STATE_DISABLED;
    return OT_ERROR_NONE;
}
otError otPlatRadioSleep(otInstance *i) {
    if (energy_scan || radio_state == OT_RADIO_STATE_TRANSMIT)
        return OT_ERROR_BUSY;
    receiver(false);
    radio_state = OT_RADIO_STATE_SLEEP;
    return OT_ERROR_NONE;
}
otError otPlatRadioReceive(otInstance *i, uint8_t value) {
    if (energy_scan)
        return OT_ERROR_BUSY;
    channel = value;
    emSetPhyRadioChannel(channel);
    receiver(true);
    radio_state = OT_RADIO_STATE_RECEIVE;
    return OT_ERROR_NONE;
}
void otPlatRadioSetRxOnWhenIdle(otInstance *i, bool on) {
    sleepy = !on;
    if (on && radio_state == OT_RADIO_STATE_RECEIVE)
        receiver(true);
}
otRadioFrame *otPlatRadioGetTransmitBuffer(otInstance *i) { return &tx_frame; }
otError otPlatRadioTransmit(otInstance *i, otRadioFrame *frame) {
    if (energy_scan)
        return OT_ERROR_BUSY;
    if (frame->mLength < 5 || frame->mLength > 127)
        return OT_ERROR_INVALID_ARGS;
    emSetPhyRadioChannel(frame->mChannel);
    phy_tx[0] = frame->mLength;
    tx_complete = false;
    EmberStatus result = emRadioTransmit(phy_tx);
    if (result != EMBER_SUCCESS)
        return OT_ERROR_BUSY;
    radio_state = OT_RADIO_STATE_TRANSMIT;
    otPlatRadioTxStarted(i, frame);
    return OT_ERROR_NONE;
}
int8_t otPlatRadioGetRssi(otInstance *i) {
    return radio_state == OT_RADIO_STATE_RECEIVE && listening ? emRadioEnergyDetection() : OT_RADIO_RSSI_INVALID;
}
otRadioCaps otPlatRadioGetCaps(otInstance *i) {
    return OT_RADIO_CAPS_ACK_TIMEOUT | OT_RADIO_CAPS_ENERGY_SCAN | OT_RADIO_CAPS_RX_ON_WHEN_IDLE;
}
otRadioState otPlatRadioGetState(otInstance *i) { return radio_state; }
int8_t otPlatRadioGetReceiveSensitivity(otInstance *i) { return -100; }
otError otPlatRadioGetTransmitPower(otInstance *i, int8_t *value) {
    *value = power;
    return OT_ERROR_NONE;
}
otError otPlatRadioSetTransmitPower(otInstance *i, int8_t value) {
#ifdef RADIO_TX_POWER_MAX
    if (value > RADIO_TX_POWER_MAX)
        value = RADIO_TX_POWER_MAX;
#endif
    power = value;
    emSetPhyRadioPower(value);
    return OT_ERROR_NONE;
}
otError otPlatRadioEnergyScan(otInstance *i, uint8_t c, uint16_t duration) {
    if (c < 11 || c > 26 || !duration)
        return OT_ERROR_INVALID_ARGS;
    if (radio_state == OT_RADIO_STATE_DISABLED)
        return OT_ERROR_INVALID_STATE;
    if (energy_scan || radio_state == OT_RADIO_STATE_TRANSMIT)
        return OT_ERROR_BUSY;
    energy_scan_restore = radio_state;
    energy_scan_max = -128;
    energy_scan = true;
    emRadioEnableAutoAck(false);
    emSetPhyRadioChannel(c);
    receiver(true);
    radio_state = OT_RADIO_STATE_RECEIVE;
    energy_scan_start = otPlatAlarmMicroGetNow();
    energy_scan_duration = (uint32_t)duration * 1000;
    return OT_ERROR_NONE;
}

/* Sampling starts after eight symbols of receiver settling; SPI remains live. */
void threadRadioEnergyScanTick(void) {
    if (!energy_scan)
        return;
    uint32_t elapsed = otPlatAlarmMicroGetNow() - energy_scan_start;
    if (elapsed < 128)
        return;
    int8_t sample = emRadioEnergyDetection();
    if (sample > energy_scan_max)
        energy_scan_max = sample;
    if (elapsed < energy_scan_duration)
        return;
    emSetPhyRadioChannel(channel);
    if (energy_scan_restore == OT_RADIO_STATE_SLEEP)
        receiver(false);
    emRadioEnableAutoAck(true);
    radio_state = energy_scan_restore;
    energy_scan = false;
    otPlatRadioEnergyScanDone(instance, energy_scan_max);
}

otError otPlatRadioGetCcaEnergyDetectThreshold(otInstance *i, int8_t *value) {
    if (!value)
        return OT_ERROR_INVALID_ARGS;
    *value = emRadioGetEdCcaThreshold();
    return OT_ERROR_NONE;
}
otError otPlatRadioSetCcaEnergyDetectThreshold(otInstance *i, int8_t value) {
    if (value > 0)
        return OT_ERROR_INVALID_ARGS;
    emRadioSetEdCcaThreshold(value);
    return OT_ERROR_NONE;
}
uint32_t otPlatAlarmMilliGetNow(void) { return halCommonGetInt32uMillisecondTick(); }
void otPlatAlarmMilliStartAt(otInstance *i, uint32_t t0, uint32_t dt) {
    alarm_at = t0 + dt;
    alarm_active = true;
}
void otPlatAlarmMilliStop(otInstance *i) { alarm_active = false; }
static void start_cycles(void) {
    *(volatile uint32_t *)0xe000edfc |= 1UL << 24; /* DEMCR.TRCENA */
    *(volatile uint32_t *)0xe0001004 = 0;          /* DWT.CYCCNT */
    *(volatile uint32_t *)0xe0001000 |= 1;         /* DWT.CTRL.CYCCNTENA */
    last_cycles = 0;
}
uint64_t otPlatTimeGet(void) {
    /* DWT runs at the 24 MHz core clock. The awake main loop extends its wrap. */
    uint32_t cycles = *(volatile uint32_t *)0xe0001004;
    elapsed_cycles += (uint32_t)(cycles - last_cycles);
    last_cycles = cycles;
    return elapsed_cycles / 24;
}
uint32_t otPlatAlarmMicroGetNow(void) { return (uint32_t)otPlatTimeGet(); }
void otPlatAlarmMicroStartAt(otInstance *i, uint32_t t0, uint32_t dt) {
    micro_alarm_at = t0 + dt;
    micro_alarm_active = true;
}
void otPlatAlarmMicroStop(otInstance *i) { micro_alarm_active = false; }
uint16_t otPlatTimeGetXtalAccuracy(void) { return 100; }
void otPlatWakeHost(void) {}
void otTaskletsSignalPending(otInstance *i) {}
otError otPlatEntropyGet(uint8_t *out, uint16_t length) {
    if (!out)
        return OT_ERROR_INVALID_ARGS;
    while (length) {
        uint16_t random;
        if (emberGetStrongRandomNumberArray(&random, 1) != EMBER_SUCCESS)
            return OT_ERROR_FAILED;
        *out++ = random;
        length--;
        if (length) {
            *out++ = random >> 8;
            length--;
        }
    }
    return OT_ERROR_NONE;
}
void otPlatReset(otInstance *i) { halReboot(); }
otPlatResetReason otPlatGetResetReason(otInstance *i) { return OT_PLAT_RESET_REASON_POWER_ON; }
static void report_fault(const char *file, int line) {
    uint8_t report[100];
    report[0] = 0x53;
    report[1] = 0xee;
    report[2] = line;
    report[3] = line >> 8;
    uint8_t length = 4;
    while (*file && length < sizeof(report))
        report[length++] = *file++;
    INTERRUPTS_ON();
    halHostCallback(true); /* the host may be asleep */
    while (true) {
        halResetWatchdog();
        if (halHostSerialTick(false)) {
            halHostFrame[0] = length;
            halCommonMemMove(halHostFrame + 1, report, length);
            halHostSerialTick(true);
        }
    }
}
static uint32_t fault_pc, fault_lr, fault_cfsr;
static void fault_entry(void) {
    char message[48] = "HardFault pc=00000000 lr=00000000 cfsr=00000000";
    const char hex[] = "0123456789abcdef";
    for (uint8_t n = 0; n < 8; n++) {
        message[13 + n] = hex[(fault_pc >> (28 - n * 4)) & 15];
        message[25 + n] = hex[(fault_lr >> (28 - n * 4)) & 15];
        message[39 + n] = hex[(fault_cfsr >> (28 - n * 4)) & 15];
    }
    report_fault(message, 0);
}
__attribute__((used)) void capture_fault(uint32_t *stack) {
    fault_pc = stack[6];
    fault_lr = stack[5];
    fault_cfsr = *(volatile uint32_t *)0xe000ed28;
    *(volatile uint32_t *)0xe000ed28 = fault_cfsr;
    stack[6] = (uint32_t)fault_entry;
    stack[7] = 0x01000000;
}
/* The Zigbee personality keeps the SDK's crash handling. */
__attribute__((naked)) void HardFault_Handler(void) {
    __asm volatile("ldr r0, =radioZigbee\nldrb r0, [r0]\ncbz r0, 1f\nb halHardFaultIsr\n"
                   "1:\ntst lr, #4\nite eq\nmrseq r0, msp\nmrsne r0, psp\nb capture_fault\n");
}
void otPlatAssertFail(const char *file, int line) { report_fault(file, line); }
void __wrap_halInternalAssertFailed(const char *file, int line) {
    if (radioZigbee)
        __real_halInternalAssertFailed(file, line);
    report_fault(file, line);
}
void __assert_func(const char *file, int line, const char *function, const char *assertion) {
    report_fault(file, line);
}

static void wake_host(void) {
    host_alarm_pending = true;
    halHostCallback(true);
}

static void poll_done(otInstance *i, otRadioFrame *frame, otRadioFrame *ack, otError error) {
    polling = false;
    own_polls++;
    if (error == OT_ERROR_NO_ACK)
        lost_polls++;
    if (own_polls == OWN_POLLS || lost_polls == LOST_POLLS)
        wake_host();
}

/* A transmission of OpenThread's is under way, from its backoff on, or a scan. */
static bool radio_busy(void) {
    return micro_alarm_active || radio_state == OT_RADIO_STATE_TRANSMIT || tx_complete || energy_scan;
}

static bool polls_parent(void) { return sleepy && poll_channel && own_polls < OWN_POLLS; }

static uint32_t poll_period(void) { return elapsed(message_at) < FAST_MS ? FAST_POLL_MS : POLL_MS; }

/* Asks the parent for a frame, once the last one it announced has come and the host has read it. */
void threadRadioPollTick(void) {
    if (!polls_parent() || polling || listening || radio_busy() || serial_length || elapsed(polled_at) < poll_period())
        return;
    /* A MAC data request, secured as OpenThread's, which fills in the frame counter, the key index and the MIC.
     * The parent's address is the child's without the child's number. */
    const uint8_t request[22] = {0x6b,
                                 0x98,
                                 ++poll_sequence,
                                 LOW_BYTE(pan),
                                 HIGH_BYTE(pan),
                                 0,
                                 HIGH_BYTE(short_address) & 0xfc,
                                 LOW_BYTE(short_address),
                                 HIGH_BYTE(short_address),
                                 0x0d,
                                 [15] = 4};
    otRadioFrame *frame = otLinkRawGetTransmitBuffer(instance);
    halCommonMemMove(frame->mPsdu, request, sizeof(request));
    halCommonMemSet(&frame->mInfo, 0, sizeof(frame->mInfo));
    frame->mLength = sizeof(request);
    frame->mChannel = poll_channel;
    frame->mInfo.mTxInfo.mRxChannelAfterTxDone = poll_channel;
    frame->mInfo.mTxInfo.mMaxCsmaBackoffs = 4;
    frame->mInfo.mTxInfo.mMaxFrameRetries = 3;
    frame->mInfo.mTxInfo.mCsmaCaEnabled = true;
    polling = otLinkRawTransmit(instance, poll_done) == OT_ERROR_NONE;
    polled_at = otPlatAlarmMilliGetNow();
}

/* Whether the host is to poll now. Told once that the parent may be gone, it tries again at its own pace. */
uint8_t threadRadioHostPolls(void) {
    bool polls = poll_channel && (lost_polls >= LOST_POLLS || own_polls >= OWN_POLLS);
    if (polls)
        lost_polls = 0;
    return polls;
}

/* Switches a sleepy end device's receiver off once it has listened long enough. */
void threadRadioListenTick(void) {
    if (sleepy && listening && radio_state == OT_RADIO_STATE_RECEIVE && !energy_scan && rx_read == rx_write &&
        elapsed(listen_since) >= listen_for)
        receiver(false);
}

/* How long the chip may sleep, until the next poll or alarm; 0 while there is something to do. */
uint32_t threadRadioSleepTime(void) {
    if (!sleepy || listening || polling || radio_busy() || rx_read != rx_write || serial_length || host_alarm_pending ||
        otTaskletsArePending(instance) || elapsed(host_at) < HOST_MS)
        return 0;
    uint32_t now = otPlatAlarmMilliGetNow();
    int32_t left = INT32_MAX;
    if (polls_parent())
        left = polled_at + poll_period() - now;
    if (alarm_active && (int32_t)(alarm_at - now) < left)
        left = alarm_at - now;
    if (host_alarm_active && (int32_t)(host_alarm_at - now) < left)
        left = host_alarm_at - now;
    return left > 0 ? left : 0;
}

/* Deep sleep, which the host ends with nWAKE. Only the RAM and the slow timer last through it. */
static void deep_sleep(uint32_t ms) {
    uint8_t address[8];
    INTERRUPTS_OFF();
    if (spipFlagWakeFallingEdge || halHostSerialBusy()) {
        INTERRUPTS_ON();
        return;
    }
    otPlatTimeGet();
    uint32_t start = otPlatAlarmMilliGetNow();
    halPowerDown();
    halSleepForMilliseconds(&ms); /* turns interrupts on */
    halPowerUp();
    /* It loads the factory's EUI-64 as well. */
    halCommonMemMove(address, emLocalEui64, 8);
    emRadioInit(1);
    halCommonMemMove(emLocalEui64, address, 8);
    emPhySetEui64();
    start_cycles();
    elapsed_cycles += (uint64_t)elapsed(start) * (24000000 / 64) / (MILLISECOND_TICKS_PER_SECOND / 64);
    /* The power-up drops an nWAKE that fell meanwhile; the EM357's falls with nSSEL and is no handshake. */
    if (nWAKE_IS_ASSERTED() && !halHostSerialBusy())
        spipFlagWakeFallingEdge = true;
}

/* Whether a frame has one of the counters the host and the radio's own polls share: those of key ID mode 1, where the
 * host's announcements to other channels have theirs. */
static bool counted(const uint8_t *psdu) {
    uint8_t to = psdu[1] >> 2 & 3, from = psdu[1] >> 6, security = 3;
    if (to)
        security += to == 3 ? 10 : 4;
    if (from)
        security += (from == 3 ? 8 : 2) + (psdu[0] & 0x40 ? 0 : 2);
    return (psdu[0] & 8) && (psdu[security] >> 3 & 3) == 1;
}

/* Hands OpenThread a transmission's outcome. */
void threadRadioTransmitTick(void) {
    if (!tx_complete)
        return;
    tx_complete = false;
    radio_state = OT_RADIO_STATE_RECEIVE;
    otError error = (tx_result == EMBER_PHY_ACK_RECEIVED || (tx_result == EMBER_SUCCESS && !(phy_tx[1] & 0x20)))
                        ? OT_ERROR_NONE
                    : tx_result == EMBER_MAC_NO_ACK_RECEIVED ? OT_ERROR_NO_ACK
                                                             : OT_ERROR_CHANNEL_ACCESS_FAILURE;
    otRadioFrame *ack = NULL;
    listen(error == OT_ERROR_NONE && tx_pending ? DATA_WAIT_MS : 0);
    if (message(phy_tx + 1, phy_tx[0]))
        message_at = listen_since;
    if (!polling && counted(phy_tx + 1)) /* the host learns its frame counter */
        own_polls = 0;
    if (error == OT_ERROR_NONE && (phy_tx[1] & 0x20)) {
        lost_polls = 0;
        ack_psdu[0] = 2 | (tx_pending ? 0x10 : 0);
        ack_psdu[1] = 0;
        ack_psdu[2] = phy_tx[3];
        ack_frame.mPsdu = ack_psdu;
        ack_frame.mLength = 5;
        ack_frame.mChannel = channel;
        ack = &ack_frame;
    }
    otPlatRadioTxDone(instance, &tx_frame, ack, error);
}

int threadMain(void) {
    halInit();
    INTERRUPTS_ON();
    EmberStatus init_status = emberInit();
    halCommonMemMove(factory_eui64, emLocalEui64, 8);
    /* The PHY's early-ACK lookup reads the stack's child status table; this
     * personality never joins a Zigbee network, so it reads Thread's instead. */
    emChildStatus = (uint16_t *)threadRadioChildStatus;
    start_cycles();
    emRadioEnableAutoAck(true);
    tx_frame.mPsdu = phy_tx + 1;
    instance = otInstanceInitSingle();
    otNcpHdlcInit(instance, serial_send);
    bool zigbee_requested = false;
    while (true) {
        halResetWatchdog();
        if (zigbee_requested && !halHostSerialBusy())
            radioSelectZigbee();
        emberTick();
        receive_pending();
        otTaskletsProcess(instance);
        uint32_t now_us = otPlatAlarmMicroGetNow();
        threadRadioEnergyScanTick();
        if (micro_alarm_active && (int32_t)(now_us - micro_alarm_at) >= 0) {
            micro_alarm_active = false;
            otPlatAlarmMicroFired(instance);
        }
        if (alarm_active && (int32_t)(otPlatAlarmMilliGetNow() - alarm_at) >= 0) {
            alarm_active = false;
            otPlatAlarmMilliFired(instance);
        }
        if (host_alarm_active && (int32_t)(otPlatAlarmMilliGetNow() - host_alarm_at) >= 0) {
            host_alarm_active = false;
            wake_host();
        }
        threadRadioTransmitTick();
        threadRadioPollTick();
        threadRadioListenTick();
        uint32_t sleep_time = threadRadioSleepTime();
        if (sleep_time)
            deep_sleep(sleep_time);
        /* The host's frame would take the poll's buffer; it waits longer for an answer than a poll lasts. */
        if (polling)
            continue;
        if (spipFlagWakeFallingEdge || halHostSerialBusy())
            host_at = otPlatAlarmMilliGetNow();
        if (halHostSerialTick(false)) {
            host_at = otPlatAlarmMilliGetNow();
            uint8_t command = halHostFrame[0] ? halHostFrame[1] : 0;
            if (command == 1 && halHostFrame[0] > 1) {
                poll_channel = 0;
                otNcpHdlcReceive(halHostFrame + 2, halHostFrame[0] - 1);
            }
            bool alarm_set = command == 3 && halHostFrame[0] == 6;
            if (alarm_set) {
                uint32_t delay = (uint32_t)halHostFrame[2] | ((uint32_t)halHostFrame[3] << 8) |
                                 ((uint32_t)halHostFrame[4] << 16) | ((uint32_t)halHostFrame[5] << 24);
                /* The slow timer's "milliseconds" are 1/1024 s. */
                host_alarm_at = otPlatAlarmMilliGetNow() + delay + delay / 1000 * (MILLISECOND_TICKS_PER_SECOND - 1000);
                host_alarm_active = delay != 0;
                host_alarm_pending = false;
                poll_channel = halHostFrame[6];
            }
            /* The transmit port and boost the board's front end needs: boards sharing this image differ. */
            bool power_mode = command == 7 && halHostFrame[0] == 3;
            if (power_mode)
                emberSetTxPowerMode(halHostFrame[2] | (halHostFrame[3] << 8));
            halHostFrame[0] = 3;
            halHostFrame[1] = 0x52;
            halHostFrame[2] = 2;
            halHostFrame[3] = init_status;
            if (power_mode) {
                uint16_t mode = emberGetTxPowerMode();
                halHostFrame[2] = mode;
                halHostFrame[3] = mode >> 8;
            }
            if (alarm_set) {
                halHostFrame[0] = 2;
                halHostFrame[2] = threadRadioHostPolls();
            }
            if (command == 4) {
                halHostFrame[0] = 65;
                halCommonMemMove(halHostFrame + 2, rcp_identity, 64);
            }
            /* Zigbee is selected once this answer has left. */
            if (command == 6)
                zigbee_requested = true;
            bool done = false;
            if (command == 2) {
                if (host_alarm_pending)
                    halHostFrame[1] = 0x54;
                host_alarm_pending = false;
                uint16_t length = serial_length ? serial_length - serial_offset : 0;
                if (length > 116)
                    length = 116;
                halHostFrame[0] = 1 + length;
                if (length)
                    halCommonMemMove(halHostFrame + 2, serial_output + serial_offset, length);
                serial_offset += length;
                done = serial_length && serial_offset == serial_length;
            }
            if (done) {
                serial_length = serial_offset = 0;
            }
            if (sleepy) /* the next command needs a wake */
                halHostFrame[1] |= 8;
            halHostCallback(serial_length != 0 || host_alarm_pending);
            halHostSerialTick(true);
            if (done)
                otNcpHdlcSendDone();
        }
    }
}
