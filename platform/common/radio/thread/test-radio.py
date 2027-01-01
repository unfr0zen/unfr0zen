#!/usr/bin/env python3
"""ARM radio contracts: scans, entropy, transmissions, a sleepy end device's polls and sleep.

SDK calls are mocked, RF is not simulated.
"""

import runpy
from pathlib import Path

from unicorn import UC_HOOK_CODE
from unicorn.arm_const import (
    UC_ARM_REG_LR,
    UC_ARM_REG_PC,
    UC_ARM_REG_R0,
    UC_ARM_REG_R1,
    UC_ARM_REG_R2,
    UC_ARM_REG_R3,
)

rcp = runpy.run_path(str(Path(__file__).with_name("test-source-match.py")))
cpu, call, symbols = rcp["cpu"], rcp["call"], rcp["symbols"]
now, ticks, rssi, entropy_status, threshold = 0, 0, -90, 0, -75
events = []
FRAME, PSDU = 0x2001E000, 0x2001E100  # what otLinkRawGetTransmitBuffer gives


def mock(cpu, address, size, user):
    global threshold
    name = user
    args = [cpu.reg_read(r) for r in (UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2, UC_ARM_REG_R3)]
    events.append((name, args))
    result = 0
    if name == "otPlatAlarmMicroGetNow":
        result = now
    elif name == "halCommonGetInt32uMillisecondTick":
        result = ticks
    elif name == "otLinkRawGetTransmitBuffer":
        result = FRAME
    elif name == "emRadioEnergyDetection":
        result = rssi & 0xFFFFFFFF
    elif name == "emRadioGetEdCcaThreshold":
        result = threshold & 0xFFFFFFFF
    elif name == "emRadioSetEdCcaThreshold":
        threshold = args[0]
    elif name == "emberGetStrongRandomNumberArray":
        assert args[1] == 1
        if entropy_status == 0:
            cpu.mem_write(args[0], b"\x34\x12")
        result = entropy_status
    cpu.reg_write(UC_ARM_REG_R0, result)
    cpu.reg_write(UC_ARM_REG_PC, cpu.reg_read(UC_ARM_REG_LR))


for name in [
    "otPlatAlarmMicroGetNow",
    "halCommonGetInt32uMillisecondTick",
    "otLinkRawGetTransmitBuffer",
    "otLinkRawTransmit",
    "otPlatRadioTxDone",
    "otTaskletsArePending",
    "emRadioEnergyDetection",
    "emSetPhyRadioChannel",
    "emRadioWakeUp",
    "emRadioSleep",
    "emRadioEnableAutoAck",
    "otPlatRadioEnergyScanDone",
    "emberGetStrongRandomNumberArray",
    "emRadioSetEdCcaThreshold",
    "emRadioGetEdCcaThreshold",
    "halHostCallback",
]:
    cpu.hook_add(UC_HOOK_CODE, mock, name, begin=symbols[name], end=symbols[name])

assert call("otPlatRadioEnergyScan", 0, 20, 1) != 0  # disabled radio
assert call("otPlatRadioEnable", 0) == 0
assert call("otPlatRadioGetRssi", 0) == 127  # sleeping radio
assert call("otPlatRadioReceive", 0, 11) == 0
assert call("otPlatRadioGetRssi", 0) & 0xFF == (-90 & 0xFF)
assert call("otPlatRadioEnergyScan", 0, 10, 1) == 7
assert call("otPlatRadioEnergyScan", 0, 20, 0) == 7
assert call("otPlatRadioEnergyScan", 0, 20, 1) == 0
assert call("otPlatRadioEnergyScan", 0, 21, 1) == 5
assert call("otPlatRadioSleep", 0) == 5
assert call("otPlatRadioDisable", 0) == 5
assert call("otPlatRadioReceive", 0, 21) == 5
assert call("otPlatRadioTransmit", 0, 0) == 5
events.clear()
now = 127
call("threadRadioEnergyScanTick")
assert not any(name == "emRadioEnergyDetection" for name, _ in events)
now, rssi = 128, -70
call("threadRadioEnergyScanTick")
now, rssi = 500, -42
call("threadRadioEnergyScanTick")
now, rssi = 1000, -80
call("threadRadioEnergyScanTick")
assert any(name == "emSetPhyRadioChannel" and args[0] == 11 for name, args in events)
done = [args for name, args in events if name == "otPlatRadioEnergyScanDone"]
assert len(done) == 1 and done[0][1] & 0xFF == (-42 & 0xFF)
assert call("otPlatRadioGetRssi", 0) & 0xFF == (-80 & 0xFF)  # receive restored
assert call("otPlatRadioSleep", 0) == 0
now = 0xFFFFFFC0
assert call("otPlatRadioEnergyScan", 0, 26, 1) == 0
now = (now + 1000) & 0xFFFFFFFF
call("threadRadioEnergyScanTick")
assert call("otPlatRadioGetRssi", 0) == 127  # sleep restored across timer wrap

scratch = 0x2001F000
assert call("otPlatRadioSetCcaEnergyDetectThreshold", 0, 127) == 7
assert call("otPlatRadioSetCcaEnergyDetectThreshold", 0, (-85 & 0xFFFFFFFF)) == 0
assert call("otPlatRadioGetCcaEnergyDetectThreshold", 0, scratch) == 0
assert cpu.mem_read(scratch, 1) == b"\xab"
assert call("otPlatRadioGetCcaEnergyDetectThreshold", 0, 0) == 7

cpu.mem_write(scratch, b"\xaa" * 8)
assert call("otPlatEntropyGet", scratch, 3) == 0
assert cpu.mem_read(scratch, 4) == b"\x34\x12\x34\xaa"
entropy_status = 0x7F
assert call("otPlatEntropyGet", scratch, 3) == 1
assert call("otPlatEntropyGet", 0, 3) == 7
identity = bytes(cpu.mem_read(symbols["rcp_identity"], 64)).decode()
assert identity == Path(rcp["sys"].argv[1]).with_name("radio.identity").read_text().strip()


def put(name, value, size=1):
    cpu.mem_write(symbols[name], value.to_bytes(size, "little"))


def called(tick, name, *arguments):
    events.clear()
    call(tick, *arguments)
    return [args for event, args in events if event == name]


def sent(status, psdu, pending=0):
    """The error and the ACK that OpenThread is told of a transmission."""
    cpu.mem_write(symbols["phy_tx"], bytes([len(psdu)]) + psdu)
    put("tx_result", status)
    put("tx_pending", pending)
    put("tx_complete", 1)
    ((_, _, ack, error),) = called("threadRadioTransmitTick", "otPlatRadioTxDone")
    return error, ack != 0


NO_ACK, CHANNEL_ACCESS_FAILURE = 14, 15
# A frame to the parent, secured with key ID mode 1, and an announcement to every network, with mode 2.
acknowledged = bytes([0x69, 0x98]) + bytes(7) + b"\x0d" + bytes(22)
broadcast = bytes([0x09, 0xD8]) + bytes(15) + b"\x15" + bytes(14)
assert call("otPlatRadioReceive", 0, 15) == 0
assert sent(0x8F, acknowledged) == (0, True)  # EMBER_PHY_ACK_RECEIVED
assert sent(0x00, broadcast) == (0, False)
assert sent(0x40, acknowledged) == (NO_ACK, False)  # EMBER_MAC_NO_ACK_RECEIVED
assert sent(0x8D, acknowledged) == (CHANNEL_ACCESS_FAILURE, False)  # EMBER_PHY_TX_CCA_FAIL

# A sleepy end device: its receiver is off but for a while after a poll.
ticks = 1_000_000
cpu.mem_write(FRAME, PSDU.to_bytes(4, "little"))
call("otPlatRadioSetRxOnWhenIdle", 0, 0)
put("pan", 0x1234, 2)
put("short_address", 0x2C05, 2)
put("poll_channel", 15)
assert sent(0x8F, acknowledged, pending=1) == (0, True)
ticks += 99
assert not called("threadRadioListenTick", "emRadioSleep")
assert not called("threadRadioPollTick", "otLinkRawTransmit")  # overdue: the frame it was promised comes first
assert call("threadRadioSleepTime") == 0
ticks += 1
assert called("threadRadioListenTick", "emRadioSleep")
assert call("otPlatRadioGetRssi", 0) == 127

# It sleeps until its next poll, or an alarm before that.
put("polled_at", ticks - 100, 4)
assert call("threadRadioSleepTime") == 3900
put("alarm_at", ticks + 50, 4)
put("alarm_active", 1)
assert call("threadRadioSleepTime") == 50
put("alarm_active", 0)
put("serial_length", 1, 2)
assert call("threadRadioSleepTime") == 0  # the host has a frame to read
put("serial_length", 0, 2)

# A poll is a data request to the parent, whose address is its own without the child's number.
ticks += 3899
assert not called("threadRadioPollTick", "otLinkRawTransmit")
ticks += 1
assert called("threadRadioPollTick", "otLinkRawTransmit")
request = cpu.mem_read(PSDU, 22)
assert request[:2] == b"\x6b\x98" and request[3:11] == b"\x34\x12\x00\x2c\x05\x2c\x0d\x00" and request[15] == 4
assert call("threadRadioSleepTime") == 0  # until it is sent
put("polling", 0)

# Four times a second after a message either way, for 4.5 s.
assert sent(0x8F, acknowledged + bytes(40)) == (0, True)
called("threadRadioListenTick", "emRadioSleep")
assert call("threadRadioSleepTime") == 250
for age, period in [(4499, 250), (4500, 4000)]:
    put("polled_at", ticks + age, 4)
    put("host_at", ticks + age - 50, 4)
    ticks += age
    assert call("threadRadioSleepTime") == period
    ticks -= age
ticks += 4500
put("host_at", ticks - 49, 4)
assert call("threadRadioSleepTime") == 0  # the host may have another command
put("host_at", ticks - 50, 4)

# The host is woken, and told once to poll itself, after four polls without an ACK in a row.
put("own_polls", 0, 2)
assert sent(0x8F, acknowledged) == (0, True)
assert [bool(called("poll_done", "halHostCallback", 0, FRAME, 0, NO_ACK)) for _ in range(4)] == [False] * 3 + [True]
assert [call("threadRadioHostPolls") & 0xFF for _ in range(2)] == [1, 0]

# Not without the host's permission, nor with its spare frame counters used up, which the host is told until it sent
# a frame with one of them.
ticks += 4000
put("own_polls", 899, 2)
assert called("poll_done", "halHostCallback", 0, FRAME, 0, 0)
assert not called("threadRadioPollTick", "otLinkRawTransmit")
assert [call("threadRadioHostPolls") & 0xFF for _ in range(2)] == [1, 1]
assert sent(0x00, broadcast) == (0, False)
assert call("threadRadioHostPolls") & 0xFF == 1
assert sent(0x8F, acknowledged) == (0, True)
assert call("threadRadioHostPolls") & 0xFF == 0
called("threadRadioListenTick", "emRadioSleep")
put("host_alarm_pending", 0)  # the host has read it
put("poll_channel", 0)
assert not called("threadRadioPollTick", "otLinkRawTransmit")
assert call("threadRadioSleepTime") == 0x7FFFFFFF

# The slow timer wraps: the earlier of two alarms after it, then a poll.
ticks = 0xFFFFFFF0
put("host_at", ticks - 50, 4)
for first, second in [(0x10, 0x20), (0x20, 0x10)]:
    call("otPlatAlarmMilliStartAt", 0, ticks, (first - ticks) & 0xFFFFFFFF)
    put("host_alarm_at", second, 4)
    put("host_alarm_active", 1)
    assert call("threadRadioSleepTime") == 32
ticks = 0x10
assert call("threadRadioSleepTime") == 0
call("otPlatAlarmMilliStop", 0)
put("host_alarm_active", 0)
put("poll_channel", 15)
ticks = 0xFFFFFFF0
put("polled_at", ticks - 3980, 4)
put("message_at", ticks - 4500, 4)
assert call("threadRadioSleepTime") == 20
ticks = 3
assert not called("threadRadioPollTick", "otLinkRawTransmit")
ticks = 4
assert called("threadRadioPollTick", "otLinkRawTransmit")
assert not called("threadRadioPollTick", "otLinkRawTransmit")
put("polling", 0)
assert call("threadRadioSleepTime") == 4000

# So does the cycle counter, of 24 a microsecond.
put("last_cycles", 0xFFFFFFF0, 4)
put("elapsed_cycles", 240, 8)
cpu.mem_map(0xE0001000, 0x1000)
cpu.mem_write(0xE0001004, b"\x20\0\0\0")
assert call("otPlatTimeGet") == 12

call("otPlatRadioSetRxOnWhenIdle", 0, 1)
assert call("threadRadioSleepTime") == 0
print("ARM scan/restore, CCA, entropy, transmission, polling, sleep and firmware identity tests passed")
