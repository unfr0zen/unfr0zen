#!/usr/bin/env python3
"""A sleepy end device's radio against a simulated host and parent.

Usage: python test-end-device.py build/radio/radio.elf [RUNS]
The firmware's main loop, its radio interrupts and OpenThread run as built, with no more than the part's RAM. Python
plays the host behind the SPI link, the parent, the clock and deep sleep; the SDK's radio, SPI and sleep calls are
mocked.
"""

import random
import struct
import sys

from elftools.elf.elffile import ELFFile
from unicorn import (
    UC_ARCH_ARM,
    UC_HOOK_CODE,
    UC_HOOK_MEM_INVALID,
    UC_HOOK_MEM_WRITE,
    UC_MODE_MCLASS,
    UC_MODE_THUMB,
    Uc,
)
from unicorn.arm_const import (
    UC_ARM_REG_LR,
    UC_ARM_REG_PC,
    UC_ARM_REG_R0,
    UC_ARM_REG_R1,
    UC_ARM_REG_R2,
    UC_ARM_REG_SP,
)

ACKED, NO_ACK, CHANNEL_BUSY, SENT = 0x8F, 0x40, 0x8D, 0x00
CYCLES, GPIO = 0xE0001004, 0x4000B000  # DWT.CYCCNT, and the pins
RETURN, PACKET = 0x0807FFF0, 0x10000000  # where an interrupt returns to, and the SDK's buffer for it
STACK_FILL = 0xA5
CHANNEL, KEY_INDEX = 15, 1
SECOND = 1_000_000


def fcs(data):
    value = 0xFFFF
    for byte in data:
        value ^= byte
        for _ in range(8):
            value = (value >> 1) ^ (0x8408 if value & 1 else 0)
    return value ^ 0xFFFF


def hdlc(frame):
    """A Spinel frame as the daemon writes it to the serial line."""
    frame += struct.pack("<H", fcs(frame))
    escaped = (bytes([0x7D, b ^ 0x20]) if b in (0x7E, 0x7D, 0x11, 0x13, 0xF8) else bytes([b]) for b in frame)
    return b"\x7e" + b"".join(escaped) + b"\x7e"


class Radio:
    """The chip: its clock, its deep sleep, its transmissions and the link to the host."""

    def __init__(self, path, seed=1, ticks=0):
        with open(path, "rb") as firmware:
            elf = ELFFile(firmware)
            table = list(elf.get_section_by_name(".symtab").iter_symbols())
            segments = [(s["p_vaddr"], s.data()) for s in elf.iter_segments() if s["p_type"] == "PT_LOAD"]
        self.symbols = {
            s.name: s["st_value"] & ~1 if s["st_info"]["type"] == "STT_FUNC" else s["st_value"] for s in table
        }
        self.sizes = {s.name: s["st_size"] for s in table}
        self.cpu = Uc(UC_ARCH_ARM, UC_MODE_THUMB | UC_MODE_MCLASS)
        ram = self.symbols["RAM_TOP"] + 1 - 0x20000000
        for address, size in [
            (0x08000000, 0x80000),
            (PACKET, 0x1000),
            (0x20000000, ram),
            (0x40000000, 0x20000),
            (0xE0000000, 0x10000),
        ]:
            self.cpu.mem_map(address, size)
        for address, data in segments:
            self.cpu.mem_write(address, data)
        # The host wakes the EM357 with its chip select, the EM3581 with a handshake.
        self.em357, self.powered = ram == 0x3000, True
        self.wake(False)
        self.stack = self.symbols["CSTACK$$Base"], self.symbols["CSTACK$$Limit"]
        self.cpu.mem_write(self.stack[0], bytes([STACK_FILL]) * (self.stack[1] - self.stack[0]))
        self.cpu.reg_write(UC_ARM_REG_SP, self.stack[1])
        self.pc = self.symbols["threadMain"] | 1
        self.random, self.failure = random.Random(seed), None
        # In microseconds, but for the slow timer's first count, of 1,024 a second. The cycle counter stops in sleep.
        self.now, self.cycles_from, self.first_tick, self.slept = 0, 0, ticks, 0
        self.limit, self.until, self.events = 0, None, []
        self.commands, self.answering, self.interrupt = [], None, False
        self.receiving, self.transmitting = True, False
        self.sent, self.parent, self.as_it = [], lambda psdu: (ACKED, 0), {}
        for name, mock in {
            "emberTick": self.tick,
            "halCommonGetInt32uMillisecondTick": lambda *_: self.first_tick + self.now * 1024 // SECOND,
            "halSleepForMilliseconds": self.sleep,
            "halHostSerialTick": self.serial,
            "halHostSerialBusy": lambda *_: self.em357 and bool(self.commands),
            "halPowerDown": self.power_down,
            "halPowerUp": self.power_up,
            "emRadioInit": lambda *_: self.cpu.mem_write(self.symbols["emLocalEui64"], b"factory!"),
            "emPhySetEui64": self.set_address,
            "halHostCallback": self.host_interrupt,
            "emRadioWakeUp": lambda *_: self.receiver(True),
            "emRadioSleep": lambda *_: self.receiver(False),
            "emRadioTransmit": self.transmit,
            "emberGetStrongRandomNumberArray": self.entropy,
            "report_fault": self.fault,
            "halReboot": self.fault,
            **dict.fromkeys(
                "halInit emberInit emRadioSetPanId emRadioSetNodeId emRadioEnableAutoAck emRadioEnableAddressMatching "
                "emSetPhyRadioChannel emSetPhyRadioPower emRadioEnergyDetection".split(),
                lambda *_: 0,
            ),
        }.items():
            at = self.symbols[name]
            self.cpu.hook_add(UC_HOOK_CODE, self.mocked, mock, begin=at, end=at)
        at = self.symbols["threadRadioSleepTime"]
        self.cpu.hook_add(UC_HOOK_CODE, lambda *_: self.about_to("sleep"), begin=at, end=at)
        self.cpu.hook_add(UC_HOOK_MEM_INVALID, self.invalid)
        self.cpu.hook_add(UC_HOOK_MEM_WRITE, self.cycles_reset, begin=CYCLES, end=CYCLES + 3)

    def mocked(self, cpu, address, size, mock):
        try:
            result = mock(*[cpu.reg_read(r) for r in (UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2)])
        except AssertionError as error:
            self.failure = error
            cpu.emu_stop()
            return
        cpu.reg_write(UC_ARM_REG_R0, (result or 0) & 0xFFFFFFFF)
        cpu.reg_write(UC_ARM_REG_PC, cpu.reg_read(UC_ARM_REG_LR))

    def invalid(self, cpu, access, address, size, value, user):
        self.failure = AssertionError(f"access to {address:#x} at {cpu.reg_read(UC_ARM_REG_PC):#x}")
        return False

    def fault(self, *_):
        raise AssertionError("the firmware gave up")

    def get(self, name):
        return int.from_bytes(self.cpu.mem_read(self.symbols[name], self.sizes[name]), "little")

    def put(self, name, value):
        self.cpu.mem_write(self.symbols[name], value.to_bytes(self.sizes[name], "little"))

    def run_interrupt(self, name, *arguments):
        """Runs the callback of an interrupt on top of what the processor is at."""
        context = self.cpu.context_save()
        stack = self.cpu.reg_read(UC_ARM_REG_SP) - 32  # the registers it saves
        for register, value in zip(
            [UC_ARM_REG_SP, UC_ARM_REG_LR, UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2],
            [stack, RETURN | 1, *arguments],
            strict=True,
        ):
            self.cpu.reg_write(register, value)
        self.cpu.emu_start(self.symbols[name] | 1, RETURN)
        self.cpu.context_restore(context)

    def about_to(self, what):
        """Has happen now what a test wants to at such a moment, once."""
        self.as_it.pop(what, lambda: None)()

    def stack_left(self):
        memory = self.cpu.mem_read(self.stack[0], self.stack[1] - self.stack[0])
        return next(n for n, byte in enumerate(memory) if byte != STACK_FILL)

    # Time.
    def run(self, seconds, until=None):
        """Lets so much time pass, or less once `until` holds, and returns whether it does."""
        end = self.limit = self.now + int(seconds * SECOND)
        self.until = until
        while self.now < end and not (until and until()):
            self.cpu.emu_start(self.pc, 0xFFFFFFFE)
            if self.failure:
                raise self.failure
            self.pc = self.cpu.reg_read(UC_ARM_REG_PC) | 1
        return bool(until and until())

    def after(self, microseconds, event):
        self.events.append((self.now + microseconds, event))

    def pass_to(self, now):
        self.now = now
        self.cpu.mem_write(CYCLES, struct.pack("<I", (self.now - self.cycles_from) * 24 & 0xFFFFFFFF))
        for event in sorted((e for e in self.events if e[0] <= now), key=lambda e: e[0]):
            self.events.remove(event)
            event[1]()

    def cycles_reset(self, *_):
        self.cycles_from = self.now

    def tick(self, *_):
        """Each turn of the main loop."""
        self.pass_to(self.now + 100)
        if self.now >= self.limit or (self.until and self.until()):
            self.cpu.emu_stop()

    def sleep(self, pointer, *_):
        """Deep sleep ends with its time, with something from the air or the host, or for the test to go on."""
        assert not self.receiving and not self.transmitting, "asleep with the radio on"
        (ticks,) = struct.unpack("<I", self.cpu.mem_read(pointer, 4))
        ends = [self.now + ticks * SECOND // 1024, self.limit, *(at for at, _ in self.events)]
        end = self.now if self.commands else max(self.now, min(ends))
        self.slept += end - self.now
        awake = self.now - self.cycles_from
        self.cycles_from = end - awake
        self.pass_to(end)

    def power_down(self, *_):
        assert not self.commands, "asleep with the host at the door"
        self.powered = False
        self.about_to("power down")

    def power_up(self, *_):
        self.powered = True
        self.put("spipFlagWakeFallingEdge", 0)

    def set_address(self, *_):
        self.address = bytes(self.cpu.mem_read(self.symbols["emLocalEui64"], 8))

    # The host's link.
    def wake(self, asserted):
        """nWAKE, low when asserted: pin 6 of its port, whose register's place differs between the parts."""
        self.cpu.mem_write(GPIO, (b"\xbf" if asserted else b"\xff") * 0x1000)
        if self.powered and not self.em357:
            self.put("spipFlagWakeFallingEdge", asserted)

    def command(self, command, answered):
        self.commands.append((command, answered))
        self.wake(True)

    def serial(self, answered, *_):
        frame = self.get("halHostFrame")
        if answered & 0xFF:
            answer = bytes(self.cpu.mem_read(frame + 1, self.cpu.mem_read(frame, 1)[0]))
            callback, self.answering = self.answering, None
            self.after(150, lambda: callback(answer))
        elif self.commands and not self.answering:
            assert self.get("spipFlagWakeFallingEdge") != self.em357, "the host's wake"
            command, self.answering = self.commands.pop(0)
            self.cpu.mem_write(frame, bytes([len(command)]) + command)
            self.wake(bool(self.commands))
            return 1
        return 0

    def host_interrupt(self, active, *_):
        self.interrupt = bool(active & 0xFF)

    # The air.
    def receiver(self, on):
        self.receiving = on

    def entropy(self, pointer, count, *_):
        self.cpu.mem_write(pointer, self.random.randbytes(2 * count))

    def transmit(self, packet, *_):
        assert not self.transmitting
        length = self.cpu.mem_read(packet, 1)[0]
        psdu = bytes(self.cpu.mem_read(packet + 1, length - 2))
        status, pending = self.parent(psdu)
        self.sent.append(psdu)
        self.about_to("transmit")
        self.transmitting = True

        def done():
            self.transmitting = False
            self.run_interrupt("__wrap_emRadioTransmitCompleteCallback", status, 0, pending)

        self.after(airtime(length), done)

    def receive(self, psdu):
        """A frame on the air, and whether the radio has caught it."""
        if not self.receiving or self.transmitting:
            return False
        self.cpu.mem_write(PACKET, (bytes([len(psdu) + 2]) + psdu).ljust(136, b"\xc0"))
        self.run_interrupt("__wrap_emPacketReceivedInternalIsrCallback", PACKET, 136, 0)
        return True


def airtime(length):
    """A frame and its ACK."""
    return 1000 + 32 * (length + 6)


class Host:
    """The bridge and the daemon, as far as the radio sees them."""

    def __init__(self, radio, counter=5000):
        self.radio, self.tid, self.waiting = radio, 0, {}
        self.reading, self.serial, self.received, self.polls, self.answered = False, b"", 0, 0, 0
        for prop, value in [
            (0x20, b"\x01"),  # PHY_ENABLED
            (0x36, struct.pack("<H", 0x1234)),  # MAC_15_4_PANID
            (0x35, struct.pack("<H", 0x2C05)),  # MAC_15_4_SADDR
            (0x34, bytes.fromhex("1122334455667788")),  # MAC_15_4_LADDR
            (0x21, bytes([CHANNEL])),  # PHY_CHAN
            (0x800, bytes([8, KEY_INDEX]) + (struct.pack("<H", 16) + bytes(range(16))) * 3),  # RCP_MAC_KEY
            (0x3B, b"\x00"),  # MAC_RX_ON_WHEN_IDLE_MODE
            (0x37, b"\x01"),  # MAC_RAW_STREAM_ENABLED
        ]:
            self.set(prop, value)
        self.count_from(counter)

    def count_from(self, counter, if_larger=False):
        self.set(0x801, struct.pack("<IB", counter, if_larger))  # RCP_MAC_FRAME_COUNTER

    def settle(self, seconds, done):
        """Lets time pass until `done`, reading what the radio has for the host meanwhile."""
        return self.radio.run(seconds, lambda: self.read() or done())

    def read(self):
        if self.radio.interrupt and not self.reading:
            self.reading = True
            self.radio.command(b"\x02", self.have_read)

    def have_read(self, answer):
        self.reading = False
        self.check(answer)
        self.serial += answer[1:]
        while b"\x7e" in self.serial:
            frame, self.serial = self.serial.split(b"\x7e", 1)
            if frame:
                parts = frame.split(b"\x7d")
                frame = parts[0] + b"".join(bytes([part[0] ^ 0x20]) + part[1:] for part in parts[1:])
                assert fcs(frame[:-2]) == struct.unpack("<H", frame[-2:])[0]
                if frame[0] & 15:
                    self.waiting.pop(frame[0] & 15).append(frame[:-2])
                else:
                    self.received += frame[2] == 0x71  # STREAM_RAW

    @staticmethod
    def check(answer):
        assert answer[0] & ~8 in (0x52, 0x54), answer.hex()

    def set(self, prop, value, wait=True):
        """Sets a Spinel property and returns the list its answer will be in."""
        self.tid = self.tid % 15 + 1
        answers = self.waiting[self.tid] = []
        key = bytes([prop]) if prop < 0x80 else bytes([0x80 | prop & 0x7F, prop >> 7])
        data = hdlc(bytes([0x80 | self.tid, 3]) + key + value)
        for n in range(0, len(data), 116):
            self.radio.command(b"\x01" + data[n : n + 116], self.check)
        assert not wait or self.settle(5, lambda: answers), f"no answer to {prop:#x}"
        return answers

    def transmit(self, psdu, wait=True):
        """Has the radio send a frame: its channel, 4 backoffs, 3 retries, CSMA and defaults follow it."""
        frame = struct.pack("<H", len(psdu) + 2) + psdu + bytes(2)
        return self.set(0x71, frame + bytes([CHANNEL, 4, 3, 1]) + bytes(11) + bytes([CHANNEL, 0]), wait)

    def sleep(self, milliseconds):
        """The daemon's alarm, and the radio's leave to poll the parent itself."""

        def answered(answer):
            self.check(answer)
            self.polls += answer[1]
            self.answered += 1

        self.radio.command(b"\x03" + struct.pack("<IB", milliseconds, CHANNEL), answered)


def to_parent(kind, sequence, payload):
    return (
        kind + struct.pack("<BHHH", sequence & 0xFF, 0x1234, 0x2C00, 0x2C05) + b"\x0d" + bytes(5) + payload + bytes(4)
    )


def from_parent(payload):
    return b"\x69\x98" + struct.pack("<BHHH", 7, 0x1234, 0x2C05, 0x2C00) + b"\x0d" + bytes(5) + payload


def data_request(sequence):
    return to_parent(b"\x6b\x98", sequence, b"\x04")


def counter(psdu):
    assert psdu[9] == 0x0D and psdu[14] == KEY_INDEX
    return struct.unpack("<I", psdu[10:14])[0]


def highest_counter(sent):
    """The last frame counter, each frame having had one of its own, above the one before."""
    last = b""
    for psdu in sent:
        assert psdu == last or not last or counter(psdu) > counter(last), "a frame counter used twice"
        last = psdu
    return counter(last)


def transmissions(path):
    """Secured frames, their retries, and a frame with counters of its own."""
    radio = Radio(path)
    host = Host(radio)
    radio.run(10)
    assert not radio.sent  # not before the host's first frame
    host.transmit(data_request(1))
    host.sleep(3_600_000)
    radio.parent = lambda psdu: (NO_ACK, 0)
    radio.run(1, lambda: len(radio.sent) == 5)
    # Computed with another implementation of AES-CCM.
    assert radio.sent[1] == bytes.fromhex("6b98013412002c052c0d89130000010465148bf5")
    radio.run(0.1)
    assert len(radio.sent) == 5 and len(set(radio.sent[1:])) == 1
    radio.parent = lambda psdu: (ACKED, 0)
    radio.run(20)
    assert [counter(psdu) for psdu in radio.sent[5:]] == list(range(5002, 5002 + len(radio.sent) - 5))
    polls = radio.get("own_polls")
    announcement = bytes.fromhex("09d807ffffffff3412") + bytes(8) + b"\x15" + bytes(4) + b"\xff\xff\xff\xff\x01"
    radio.parent = lambda psdu: (ACKED if psdu[0] & 0x20 else SENT, 0)
    host.transmit(announcement + bytes(40))
    assert radio.get("own_polls") == polls > 0
    host.transmit(data_request(2))
    assert radio.get("own_polls") == 0


def wakes(path):
    """A command gets through at any moment, and what waits for the host reaches it whole."""
    radio = Radio(path)
    host = Host(radio)
    host.transmit(data_request(1))
    host.sleep(3_600_000)
    radio.run(6)
    for moment in ["sleep", "power down"] * 2:
        slept = radio.slept
        radio.as_it[moment] = lambda: host.sleep(3_600_000)
        assert radio.run(0.01, lambda: host.answered), moment
        host.answered = 0
        assert radio.slept == slept
        radio.run(1)
    assert radio.slept > 3 * SECOND and radio.address == bytes.fromhex("8877665544332211")

    # One that comes during a poll waits for its end, and has the last word on the next.
    radio.as_it["transmit"] = lambda: outcome.append(host.transmit(data_request(2), wait=False))
    outcome, sent = [], len(radio.sent)
    assert host.settle(5, lambda: outcome and outcome[0]) and len(radio.sent) == sent + 2
    highest_counter(radio.sent)
    radio.run(10)
    assert len(radio.sent) == sent + 2 and radio.get("poll_channel") == 0

    # An alarm beside a frame that takes two reads.
    host.sleep(1000)
    radio.run(0.01)
    answers, pins = [], []
    radio.parent = lambda psdu: (ACKED, 1)
    host.transmit(data_request(3))
    assert radio.receive(from_parent(bytes(90)))
    radio.run(1)
    for _ in range(2):
        radio.command(b"\x02", answers.append)
        radio.run(0.01)
        pins.append(radio.interrupt)
    assert [answer[0] for answer in answers] == [0x5C, 0x5A] and len(answers[0]) == 117, answers
    assert pins == [True, False]
    data = answers[0][1:] + answers[1][1:]
    assert data[0] == data[-1] == 0x7E and data.count(0x7E) == 2


def allowance(path):
    """The radio's own polls stop short of what the daemon allows for, which a restart goes past."""
    radio = Radio(path, ticks=0xFFFFFFFF - 1024 * 600)  # the slow timer wraps after ten minutes
    learned = 9_999  # the daemon's next counter, one below what it has saved
    host = Host(radio, learned)
    host.sleep(0)
    radio.run(30)
    assert not radio.sent
    host.transmit(data_request(1))
    learned, saved = counter(radio.sent[-1]) + 1, counter(radio.sent[-1]) + 2
    host.sleep(0)
    assert radio.run(900 * 4 + 60, lambda: radio.interrupt)
    radio.run(10)
    assert len(radio.sent) == 901
    for asked in range(1, 3):
        host.sleep(0)
        host.settle(1, lambda asked=asked: host.polls == asked)
        assert host.polls == asked
    used = highest_counter(radio.sent)
    assert used == learned + 899
    again = Radio(path)
    host = Host(again, saved)
    host.count_from(saved + 1000, if_larger=True)
    host.transmit(data_request(1))
    assert counter(again.sent[0]) > used


def traffic(path, seed):
    """Frames both ways, alarms and bad reception, all at any time."""
    rng = random.Random(seed)
    radio = Radio(path, seed, ticks=rng.choice([0, 0xFFFFFFFF - 1024 * 60]))
    host = Host(radio, rng.randrange(1 << 30))
    caught, reception = 0, [ACKED]

    def deliver():
        nonlocal caught
        caught += radio.receive(from_parent(rng.randbytes(rng.randrange(5, 100))))

    def parent(psdu):
        status = rng.choice(reception)
        pending = status == ACKED and psdu[0] & 7 == 3 and rng.random() < 0.15
        if pending:
            radio.after(airtime(len(psdu) + 2) + rng.randrange(3_000, 90_000), deliver)
        if rng.random() < 0.1:
            radio.as_it["transmit"] = deliver
        return status, pending

    radio.parent = parent
    for sequence in range(50):
        reception = rng.choice([[ACKED], [ACKED], [ACKED, NO_ACK], [NO_ACK], [CHANNEL_BUSY]])
        if rng.random() < 0.7:
            message = to_parent(b"\x69\x98", sequence, rng.randbytes(rng.randrange(1, 100)))
            before = len(radio.sent)
            outcome = host.transmit(rng.choice([data_request(sequence), message]), wait=False)
            if rng.random() < 0.3:
                host.sleep(rng.randrange(1000, 5000))
            assert host.settle(5, lambda outcome=outcome: outcome), "no outcome of a transmission"
            learned = struct.unpack("<I", outcome[0][-4:])[0]
            assert learned in [counter(psdu) for psdu in radio.sent[before:]]
        delay = rng.choice([0, rng.randrange(300, 20_000)])
        host.sleep(delay)
        pause = rng.choice([rng.random() / 10, rng.random() * 20])
        called = radio.run(pause, lambda: radio.interrupt)
        assert called or not delay or pause < delay / 1000 + 0.5, "no alarm"
        radio.run(rng.choice([0.001, 0.4]))  # the host resumes
        host.settle(0.5, lambda: not (radio.interrupt or host.reading or radio.commands))
    highest_counter(radio.sent)
    assert host.received == caught > 0

    # Left alone, it polls every 4 s and sleeps in between.
    radio.parent = lambda psdu: (ACKED, 0)
    host.transmit(data_request(0))
    host.sleep(3_600_000)
    radio.run(6)
    sent, slept = len(radio.sent), radio.slept
    radio.run(60)
    assert 14 <= len(radio.sent) - sent <= 16 and radio.slept - slept > 59 * SECOND
    return radio.stack_left()


elf = sys.argv[1]
transmissions(elf)
wakes(elf)
allowance(elf)
left = min(traffic(elf, seed) for seed in range(int(sys.argv[2]) if len(sys.argv) > 2 else 5))
assert left > 1024, f"{left} bytes of stack left for the interrupts"
print(f"sleepy end device tests passed, with {left} bytes of stack left")
