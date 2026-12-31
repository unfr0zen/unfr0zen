import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

// Exercise the converter's own adapters without a Zigbee2MQTT installation.
const source = readFileSync(new URL("./nest-learning-thermostat.mjs", import.meta.url), "utf8")
  .replace(/^import .*;\n/gm, "")
  .replace("export default [definition, gen2];", "[definition, gen2];");
// fz.thermostat as zhc reports the last setpoint change: its names, the
// source "externally" and the time as a local-time string.
const thermostat = {
  cluster: "hvacThermostat",
  type: ["attributeReport", "readResponse"],
  convert: (_model, msg) => {
    const result = {};
    const { setpointChangeSource: source, setpointChangeAmount: amount } = msg.data;
    if (source !== undefined) result.setpoint_change_source = { 0: "manual", 1: "schedule", 2: "externally" }[source];
    if (amount !== undefined) result.setpoint_change_amount = amount / 100;
    if (msg.data.setpointChangeSourceTimeStamp !== undefined) {
      result.setpoint_change_source_timestamp = "2000-01-01T01:00:00";
    }
    return result;
  },
};
// An expose as zhc builds one, keeping what decides where it shows.
const expose = (type, name, access) =>
  new Proxy(
    { type, name, access },
    {
      get: (target, key, self) => {
        if (!String(key).startsWith("with")) return target[key];
        return (value) => {
          if (key === "withCategory") target.category = value;
          if (key === "withHomeAssistant") {
            target.category = value.entityCategory ?? target.category;
            target.deviceClass = value.deviceClass;
          }
          return self;
        };
      },
    },
  );
const presets = new Proxy({}, { get: (_, type) => (name, access) => expose(type, name ?? type, access) });
const [definition] = runInNewContext(source, {
  exposes: { presets, access: { STATE: 1, SET: 2, STATE_GET: 5, ALL: 7 } },
  fz: { thermostat },
  tz: {},
  logger: { debug() {} },
  isDummyDevice: () => true,
  Buffer,
  setTimeout,
});
const writer = (key) => definition.toZigbee.find((c) => c?.key.includes(key));
function endpoint(mode) {
  const writes = [];
  return {
    writes,
    read: async () => ({ programingOperMode: mode }),
    write: async (cluster, values) => writes.push([cluster, { ...values }]),
  };
}

test("preset preserves the schedule bit whether running or paused", async () => {
  for (const schedule of [0, 1]) {
    for (const preset of ["eco", "none"]) {
      const entity = endpoint(schedule | (preset === "eco" ? 0 : 4));
      await writer("preset").convertSet(entity, "preset", preset);
      assert.deepEqual(entity.writes, [
        ["hvacThermostat", { programingOperMode: schedule | (preset === "eco" ? 4 : 0) }],
      ]);
    }
  }
});

test("repeating a preset never writes the bitmap or cancels a hold", async () => {
  for (const schedule of [0, 1]) {
    for (const preset of ["eco", "none"]) {
      const entity = endpoint(schedule | (preset === "eco" ? 4 : 0));
      await writer("preset").convertSet(entity, "preset", preset);
      assert.equal(entity.writes.length, 0);
    }
  }
});

test("schedule switch preserves the independent economy bit", async () => {
  for (const economy of [0, 4]) {
    for (const enabled of ["ON", "OFF"]) {
      const entity = endpoint(economy | (enabled === "ON" ? 0 : 1));
      await writer("schedule_enabled").convertSet(entity, "schedule_enabled", enabled);
      assert.deepEqual(entity.writes, [
        ["hvacThermostat", { programingOperMode: economy | (enabled === "ON" ? 1 : 0) }],
      ]);
    }
  }
});

test("bitmap writes require a fresh read and reject invalid inputs before writing", async () => {
  for (const [key, value] of [
    ["preset", "invalid"],
    ["schedule_enabled", "invalid"],
    ["hold", "invalid"],
    ["hold_duration", 0],
    ["hold_duration", 1441],
    ["hold_duration", 1.5],
  ]) {
    const entity = endpoint(1);
    await assert.rejects(writer(key).convertSet(entity, key, value));
    assert.equal(entity.writes.length, 0);
  }
  for (const [key, value] of [
    ["preset", "eco"],
    ["schedule_enabled", "ON"],
  ]) {
    const entity = endpoint(undefined);
    await assert.rejects(writer(key).convertSet(entity, key, value), /unavailable/);
    assert.equal(entity.writes.length, 0);
  }
});

test("hold and duration use separate standard attributes", async () => {
  const entity = endpoint(1);
  await writer("hold_duration").convertSet(entity, "hold_duration", 30);
  await writer("hold").convertSet(entity, "hold", "ON");
  await writer("hold").convertSet(entity, "hold", "OFF");
  assert.deepEqual(entity.writes, [
    ["hvacThermostat", { tempSetpointHoldDuration: 30 }],
    ["hvacThermostat", { tempSetpointHold: 1 }],
    ["hvacThermostat", { tempSetpointHold: 0 }],
  ]);
});

test("hot water boost accepts whole minutes instead of preset choices", async () => {
  const entity = endpoint(1);
  const meta = {
    device: {
      getEndpoint: (id) => {
        assert.equal(id, 44);
        return entity;
      },
    },
  };
  for (const minutes of [0, 1, 37, 75, 120]) {
    const result = await writer("hot_water_boost").convertSet(null, "hot_water_boost", minutes, meta);
    assert.equal(result.state.hot_water_boost, minutes);
    assert.deepEqual(entity.writes.at(-1), ["genAnalogOutput", { presentValue: minutes }]);
  }
  assert.equal(
    (await writer("hot_water_boost").convertSet(null, "hot_water_boost", "off", meta)).state.hot_water_boost,
    0,
  );
  for (const bad of [-1, 121, 1.5, "", "37junk", true, null, NaN, Infinity]) {
    const before = entity.writes.length;
    await assert.rejects(writer("hot_water_boost").convertSet(null, "hot_water_boost", bad, meta));
    assert.equal(entity.writes.length, before);
  }
});

test("hot water boost reports exact numeric minutes and zero when stopped", () => {
  const message = (minutes) => ({ endpoint: { ID: 44 }, data: { presentValue: minutes } });
  const converter = definition.fromZigbee.find(
    (c) => c?.cluster === "genAnalogOutput" && c.convert(null, message(30))?.hot_water_boost !== undefined,
  );
  for (const minutes of [0, 1, 37, 75, 120]) {
    assert.equal(converter.convert(null, message(minutes)).hot_water_boost, minutes);
  }
  for (const bad of [NaN, Infinity, -1, 1.5]) {
    assert.equal(converter.convert(null, message(bad)), undefined);
  }
});

test("hold expiry reads Nest's manufacturer attribute and converts its epoch", async () => {
  const requests = [];
  await writer("hold_until").convertGet({ read: async (...args) => requests.push(args) });
  assert.equal(requests[0][0], "hvacThermostat");
  assert.equal(requests[0][1][0], 0xf000);
  assert.equal(requests[0][2].manufacturerCode, 0x10d6);
  const converter = definition.fromZigbee.find(
    (c) => c?.cluster === "hvacThermostat" && c.convert(null, { data: { 61440: 3600 } })?.hold_until !== undefined,
  );
  assert.equal(converter.convert(null, { data: { 61440: 3600 } }).hold_until, 946688400);
  assert.equal(converter.convert(null, { data: { 61440: 0xffffffff } }).hold_until, 0);
});

test("the last setpoint change takes nestlocal's MQTT names, values and epoch", async () => {
  // Zigbee2MQTT merges the converters' results in their order.
  const report = (data) => {
    const state = {};
    for (const c of definition.fromZigbee.filter((c) => c?.cluster === "hvacThermostat")) {
      Object.assign(state, c.convert(null, { data }));
    }
    return state;
  };
  assert.equal(definition.fromZigbee[0], thermostat, "fz.thermostat runs first");
  const data = { setpointChangeSource: 2, setpointChangeAmount: -50, setpointChangeSourceTimeStamp: 3600 };
  assert.deepEqual(report(data), {
    setpoint_change_source: "external",
    setpoint_change_amount: -0.5,
    setpoint_change_time: 946688400,
    setpoint_change_source_timestamp: undefined,
  });
  const none = { setpointChangeSource: 0, setpointChangeAmount: -0x8000, setpointChangeSourceTimeStamp: 0 };
  assert.deepEqual(report(none), {
    setpoint_change_source: "manual",
    setpoint_change_amount: null,
    setpoint_change_time: null,
    setpoint_change_source_timestamp: undefined,
  });
  assert.deepEqual(report({ setpointChangeSource: 1 }), { setpoint_change_source: "schedule" });
  const requests = [];
  await writer("setpoint_change_time").convertGet(
    { read: async (...args) => requests.push(args) },
    "setpoint_change_time",
  );
  assert.equal(requests[0][0], "hvacThermostat");
  assert.deepEqual([...requests[0][1]], ["setpointChangeSourceTimeStamp"]);
});

test("reports expose schedule, hold and remembered duration independently", () => {
  const state = {};
  for (const converter of definition.fromZigbee.filter(
    (c) => c?.cluster === "hvacThermostat" && c.type.includes("attributeReport"),
  )) {
    Object.assign(
      state,
      converter.convert(null, { data: { programingOperMode: 5, tempSetpointHold: 0, tempSetpointHoldDuration: 120 } }),
    );
  }
  assert.deepEqual(state, { preset: "eco", schedule_enabled: "ON", hold: "OFF", hold_duration: 120 });
});

test("configure completes on firmware that refuses the hold expiry attribute", async () => {
  const reads = [];
  const endpoint = {
    supportsInputCluster: () => true,
    bind: async () => {},
    unbind: async () => {},
    configureReporting: async () => {},
    read: async (cluster, _attributes, options) => {
      if (options?.manufacturerCode) {
        throw new Error("UNSUP_MANUF_GENERAL_COMMAND");
      }
      reads.push(cluster);
    },
  };
  await definition.configure({ getEndpoint: () => endpoint }, {});
  assert.ok(reads.includes("msTemperatureMeasurement"), "reads after the refused one still run");
});

test("configure asks for the backplate's offset, and goes on when the unit takes none", async () => {
  const reads = [];
  const endpoint = {
    supportsInputCluster: () => true,
    bind: async () => {},
    unbind: async () => {},
    configureReporting: async () => {},
    read: async (cluster, attributes) => {
      reads.push([cluster, ...attributes]);
      if (attributes.includes("localTemperatureCalibration")) {
        throw new Error("UNSUPPORTED_ATTRIBUTE");
      }
    },
  };
  await definition.configure({ getEndpoint: () => endpoint }, {});
  const at = reads.findIndex(
    ([cluster, name]) => cluster === "hvacThermostat" && name === "localTemperatureCalibration",
  );
  assert.ok(at >= 0);
  assert.ok(reads.length > at + 1, "reads after the refused one still run");
});

test("the backplate temperature offset is written and reported in tenths", async () => {
  const key = "backplate_temperature_offset";
  const writes = [];
  const converter = definition.toZigbee.find((c) => c?.key?.includes(key));
  const entity = { write: async (...args) => writes.push(args) };
  assert.equal((await converter.convertSet(entity, key, -1.5)).state[key], -1.5);
  assert.deepEqual(JSON.parse(JSON.stringify(writes)), [["hvacThermostat", { localTemperatureCalibration: -15 }]]);
  const report = { data: { localTemperatureCalibration: -15 } };
  const reported = definition.fromZigbee
    .filter((c) => c?.cluster === "hvacThermostat" && c.convert)
    .map((c) => c.convert({}, report, null, {}, {})?.[key])
    .filter((offset) => offset !== undefined);
  assert.deepEqual([...reported], [-1.5]);
});

test("the power source says whether the unit has outside power", () => {
  const power = definition.fromZigbee.find((c) => c?.cluster === "genBasic");
  for (const [source, external] of [
    [0x01, true],
    [0x03, false],
    [0x81, true],
  ]) {
    assert.equal(power.convert({}, { data: { powerSource: source } }).external_power, external, String(source));
  }
  assert.equal(power.convert({}, { data: { modelId: "Nest" } }), undefined);
});

test("the serial comes from Basic's SerialNumber, by name or by id, on endpoint 1 alone", () => {
  const thermostat = { ID: 1 };
  const serial = definition.fromZigbee.find(
    (c) => c?.cluster === "genBasic" && c.convert({}, { endpoint: thermostat, data: { 13: "x" } }),
  );
  const read = (data, endpoint = thermostat) => serial.convert({}, { endpoint, data });
  assert.equal(read({ serialNumber: "09AA01AC25160NMZ" }).serial_number, "09AA01AC25160NMZ");
  assert.equal(read({ 13: "09AA01AC25160NMZ" }).serial_number, "09AA01AC25160NMZ");
  assert.equal(read({ powerSource: 1 }), undefined);
  assert.equal(read({ serialNumber: "" }), undefined);
  assert.equal(read({ serialNumber: "18B4300000000001" }, { ID: 101 }), undefined, "a paired sensor's");
});

test("configure reads the serial, and firmware without one is no failure", async () => {
  const reads = [];
  const endpoint = {
    supportsInputCluster: () => true,
    bind: async () => {},
    unbind: async () => {},
    configureReporting: async () => {},
    read: async (cluster, attributes) => {
      reads.push(`${cluster} ${attributes.join()}`);
      if (cluster === "genBasic" && attributes.includes(13)) throw new Error("UNSUPPORTED_ATTRIBUTE");
    },
  };
  await definition.configure({ getEndpoint: () => endpoint }, {});
  assert.ok(reads.includes("genBasic 13"));
  assert.ok(reads.includes("msTemperatureMeasurement measuredValue"), "reads after it still run");
});

test("a start reads the serial again", async () => {
  const reads = [];
  const thermostat = {
    supportsInputCluster: () => false,
    read: async (cluster, attributes) => reads.push(`${cluster} ${attributes.join()}`),
  };
  await definition.onEvent({
    type: "start",
    data: { device: { getEndpoint: (id) => (id === 1 ? thermostat : undefined) } },
  });
  assert.ok(reads.includes("genBasic 13"));
  assert.ok(reads.includes("64512 7"), "and the time zone");
});

test("a start survives firmware that refuses the time zone", async () => {
  const reads = [];
  const thermostat = {
    supportsInputCluster: () => false,
    read: async (cluster, attributes) => {
      reads.push(`${cluster} ${attributes.join()}`);
      if (cluster === 0xfc00) throw new Error("UNSUPPORTED_ATTRIBUTE");
    },
  };
  await definition.onEvent({
    type: "start",
    data: { device: { getEndpoint: (id) => (id === 1 ? thermostat : undefined) } },
  });
  assert.ok(reads.includes("64512 7"));
});

test("configure reports the battery's charge and reads the power source again", async () => {
  const done = [];
  const endpoint = {
    supportsInputCluster: () => true,
    bind: async () => {},
    unbind: async () => {},
    configureReporting: async (cluster, [{ attribute }]) => done.push(`report ${cluster} ${attribute}`),
    read: async (cluster, attributes) => done.push(`read ${cluster} ${attributes.join()}`),
  };
  await definition.configure({ getEndpoint: () => endpoint }, {});
  assert.ok(done.includes("report genPowerCfg batteryPercentageRemaining"));
  assert.ok(done.includes("read genBasic powerSource"));
});

test("motion writes true to the weather cluster's motion attribute with Nest's code", async () => {
  const writes = [];
  const thermostat = { write: async (...args) => writes.push(args) };
  await writer("motion").convertSet(null, "motion", "detected", { device: { getEndpoint: () => thermostat } });
  assert.equal(writes.length, 1);
  assert.equal(writes[0][0], 0xfc00);
  assert.deepEqual(Object.keys(writes[0][1]), ["6"]);
  assert.equal(writes[0][1][6].type, 0x10);
  assert.equal(writes[0][1][6].value, 1);
  assert.equal(writes[0][2].manufacturerCode, 0x10d6);
});

test("time zone writes the weather cluster's zone name with Nest's code and reads it back", async () => {
  const writes = [];
  const reads = [];
  const thermostat = { write: async (...args) => writes.push(args), read: async (...args) => reads.push(args) };
  const meta = { device: { getEndpoint: () => thermostat } };
  const plain = (value) => JSON.parse(JSON.stringify(value));
  const result = await writer("time_zone").convertSet(null, "time_zone", " America/New_York ", meta);
  assert.deepEqual(plain(result), { state: { time_zone: "America/New_York" } });
  assert.equal(writes[0][0], 0xfc00);
  assert.deepEqual(plain(writes[0][1]), { 7: { type: 0x42, value: "America/New_York" } });
  assert.equal(writes[0][2].manufacturerCode, 0x10d6);
  await writer("time_zone").convertGet(null, "time_zone", meta);
  assert.deepEqual(plain(reads), [[0xfc00, [7], { manufacturerCode: 0x10d6 }]]);
  const zone = definition.fromZigbee.find((c) => c?.cluster === String(0xfc00));
  assert.deepEqual(plain(zone.convert(null, { data: { 7: "Europe/London" } })), { time_zone: "Europe/London" });
  assert.deepEqual(plain(zone.convert(null, { data: { 7: "" } })), { time_zone: null }, "none yet");
  assert.equal(zone.convert(null, { data: { 0: 1200 } }), undefined);
});

test("a remote thermostat's status is written by its number and read back by name", async () => {
  const writes = [];
  const reads = [];
  const thermostat = { write: async (...args) => writes.push(args), read: async (...args) => reads.push(args) };
  const meta = { device: { getEndpoint: () => thermostat } };
  const plain = (value) => JSON.parse(JSON.stringify(value));
  const result = await writer("remote_status").convertSet(null, "remote_status", "heat_cool heating", meta);
  assert.deepEqual(plain(result), { state: { remote_status: "heat_cool heating" } });
  assert.equal(writes[0][0], 0xfc00);
  assert.deepEqual(plain(writes[0][1]), { 8: { type: 0x30, value: 9 } });
  assert.equal(writes[0][2].manufacturerCode, 0x10d6);
  await assert.rejects(writer("remote_status").convertSet(null, "remote_status", "heat cooling", meta));
  await writer("remote_status").convertGet(null, "remote_status", meta);
  assert.deepEqual(plain(reads), [[0xfc00, [8], { manufacturerCode: 0x10d6 }]]);
  const convert = (data) =>
    definition.fromZigbee
      .filter((c) => c?.cluster === String(0xfc00))
      .map((c) => c.convert(null, { data }))
      .filter(Boolean);
  assert.deepEqual(plain(convert({ 8: 0 })), [{ remote_status: "none" }]);
  assert.deepEqual(plain(convert({ 0: 1200 })), []);
});

test("heat pump lockouts and balance write their endpoints and read back", async () => {
  const written = [];
  const meta = {
    device: { getEndpoint: (id) => ({ write: async (cluster, values) => written.push([id, cluster, { ...values }]) }) },
  };
  const set = writer("heat_pump_balance");
  assert.equal(
    (await set.convertSet(null, "aux_heat_lockout_temperature", "4.5", meta)).state.aux_heat_lockout_temperature,
    4.5,
  );
  await set.convertSet(null, "compressor_lockout_temperature", -10, meta);
  assert.equal(
    (await set.convertSet(null, "heat_pump_balance", "max_savings", meta)).state.heat_pump_balance,
    "max_savings",
  );
  assert.deepEqual(written, [
    [48, "genAnalogOutput", { presentValue: 4.5 }],
    [49, "genAnalogOutput", { presentValue: -10 }],
    [50, "genAnalogOutput", { presentValue: 3 }],
  ]);
  await assert.rejects(set.convertSet(null, "heat_pump_balance", "Balanced", meta));
  await assert.rejects(set.convertSet(null, "aux_heat_lockout_temperature", "warm", meta));
  assert.equal(written.length, 3);

  const message = (id, value) => ({ endpoint: { ID: id }, data: { presentValue: value } });
  const converter = definition.fromZigbee.find(
    (c) => c?.cluster === "genAnalogOutput" && c.convert(null, message(50, 2))?.heat_pump_balance !== undefined,
  );
  assert.equal(converter.convert(null, message(50, 2)).heat_pump_balance, "balanced");
  assert.equal(converter.convert(null, message(48, 2.7799999)).aux_heat_lockout_temperature, 2.78);
  assert.equal(converter.convert(null, message(49, -31.5)).compressor_lockout_temperature, -31.5);
  assert.equal(converter.convert(null, message(3, 15)), undefined);
});

test("the maintenance band writes each side's endpoint in hundredths and its auto switch", async () => {
  const written = [];
  const meta = {
    device: { getEndpoint: (id) => ({ write: async (cluster, values) => written.push([id, cluster, { ...values }]) }) },
  };
  const set = writer("heat_band");
  assert.equal((await set.convertSet(null, "heat_band", "0.17", meta)).state.heat_band, 0.17);
  assert.equal((await set.convertSet(null, "cool_band", 0.333, meta)).state.cool_band, 0.33);
  await assert.rejects(set.convertSet(null, "heat_band", "wide", meta));
  await writer("cool_band_auto").convertSet(null, "cool_band_auto", "OFF", meta);
  // Both bands in one message: the converter is called once, for the first.
  const both = { message: { heat_band: 0.28, cool_band: "0.2" } };
  assert.deepEqual(
    JSON.parse(JSON.stringify((await set.convertSet(null, "heat_band", 0.28, { ...meta, ...both })).state)),
    { heat_band: 0.28, cool_band: 0.2 },
  );
  assert.deepEqual(written, [
    [60, "genAnalogOutput", { presentValue: 0.17 }],
    [62, "genAnalogOutput", { presentValue: 0.33 }],
    [63, "genBinaryOutput", { presentValue: false }],
    [60, "genAnalogOutput", { presentValue: 0.28 }],
    [62, "genAnalogOutput", { presentValue: 0.2 }],
  ]);

  // The band as the unit's float reports it, to the hundredth, by its converter alone.
  const message = (id, value) => ({ endpoint: { ID: id }, data: { presentValue: value } });
  const reported = (id, value) =>
    JSON.parse(
      JSON.stringify(
        definition.fromZigbee
          .filter((c) => c?.cluster === "genAnalogOutput")
          .map((c) => c.convert(null, message(id, value)))
          .filter(Boolean),
      ),
    );
  assert.deepEqual(reported(60, 0.17000000178813934), [{ heat_band: 0.17 }]);
  assert.deepEqual(reported(62, 0.5), [{ cool_band: 0.5 }]);
  const switches = definition.fromZigbee.find((c) => c?.cluster === "genBinaryOutput");
  assert.equal(switches.convert(null, message(61, 1)).heat_band_auto, "ON");
  assert.equal(switches.convert(null, message(63, 0)).cool_band_auto, "OFF");
});

test("Home Assistant's climate shows emergency heating as heat and never offers it", () => {
  const payload = {
    mode_command_topic: "zigbee2mqtt/nest/set/system_mode",
    modes: ["off", "heat", "cool", "auto", "emergency_heating"],
    preset_modes: ["none", "eco"],
  };
  definition.meta.overrideHaDiscoveryPayload(payload);
  assert.deepEqual([...payload.modes], ["off", "heat", "cool", "heat_cool"]);
  assert.match(payload.mode_state_template, /'emergency_heating': 'heat'/);
  assert.match(payload.temperature_state_template, /'emergency_heating'/);
});

test("the temperature lock writes its keypad lockout, range and PIN and reads them back", async () => {
  const written = [];
  const meta = {
    device: {
      getEndpoint: (id) => ({
        write: async (cluster, values, options) => written.push([id, cluster, { ...values }, options]),
      }),
    },
  };
  assert.equal(
    (await writer("temperature_lock").convertSet(null, "temperature_lock", "on", meta)).state.temperature_lock,
    "ON",
  );
  await writer("temperature_lock").convertSet(null, "temperature_lock", "OFF", meta);
  await assert.rejects(writer("temperature_lock").convertSet(null, "temperature_lock", "locked", meta));
  const range = writer("temperature_lock_low");
  assert.equal((await range.convertSet(null, "temperature_lock_low", "19.5", meta)).state.temperature_lock_low, 19.5);
  await range.convertSet(null, "temperature_lock_high", 23, meta);
  await assert.rejects(range.convertSet(null, "temperature_lock_high", "warm", meta));
  // Both bounds in one message, the high first past the unit's; the unit's half degrees.
  const both = {
    message: { temperature_lock_low: 25.2, temperature_lock_high: 27 },
    state: { temperature_lock_high: 23 },
  };
  assert.deepEqual(
    JSON.parse(
      JSON.stringify((await range.convertSet(null, "temperature_lock_low", 25.2, { ...meta, ...both })).state),
    ),
    { temperature_lock_low: 25, temperature_lock_high: 27 },
  );
  const pin = writer("temperature_lock_pin");
  // The PIN is never kept in the state.
  assert.equal(await pin.convertSet(null, "temperature_lock_pin", "0421", meta), undefined);
  await assert.rejects(pin.convertSet(null, "temperature_lock_pin", "421", meta));
  await assert.rejects(pin.convertSet(null, "temperature_lock_pin", "04a1", meta));
  // Through JSON: the PIN's value object comes from the converter's own context.
  assert.deepEqual(JSON.parse(JSON.stringify(written)), [
    [1, "hvacUserInterfaceCfg", { keypadLockout: 1 }, null],
    [1, "hvacUserInterfaceCfg", { keypadLockout: 0 }, null],
    [54, "genAnalogOutput", { presentValue: 19.5 }, null],
    [55, "genAnalogOutput", { presentValue: 23 }, null],
    [55, "genAnalogOutput", { presentValue: 27 }, null],
    [54, "genAnalogOutput", { presentValue: 25 }, null],
    [1, 0xfc02, { 0: { value: "0421", type: 0x42 } }, { manufacturerCode: 0x10d6 }],
  ]);

  const text = { command_topic: "zigbee2mqtt/nest/set/temperature_lock_pin", name: "Temperature lock PIN" };
  definition.meta.overrideHaDiscoveryPayload(text);
  assert.deepEqual([text.state_topic, text.value_template, text.mode], ["zigbee2mqtt/nest", "{{ '' }}", "password"]);

  const lockout = definition.fromZigbee.find(
    (c) => c?.cluster === "hvacUserInterfaceCfg" && c.convert(null, { data: { keypadLockout: 1 } }),
  );
  assert.equal(lockout.convert(null, { data: { keypadLockout: 1 } }).temperature_lock, "ON");
  assert.equal(lockout.convert(null, { data: { keypadLockout: 0 } }).temperature_lock, "OFF");
  const message = (id, value) => ({ endpoint: { ID: id }, data: { presentValue: value } });
  const ranges = definition.fromZigbee.find(
    (c) => c?.cluster === "genAnalogOutput" && c.convert(null, message(54, 20))?.temperature_lock_low !== undefined,
  );
  assert.equal(ranges.convert(null, message(55, 22.2222)).temperature_lock_high, 22.22);
  assert.equal(ranges.convert(null, message(48, 5)), undefined);
});

test("paired sensor reports combine split lists and track selection by serial", async () => {
  const converter = definition.fromZigbee.find((c) => c?.cluster === String(0xfc03));
  const entity = endpoint();
  const device = { getEndpoint: (id) => (id === 56 ? entity : undefined) };
  let updates = 0;
  const meta = { device, deviceExposesChanged: () => updates++ };
  const report = (data) => converter.convert(null, { device, data }, null, null, meta).paired_sensor;
  const a = "18B4300000000001";
  const b = "18B4300000000002";
  const first = `Bedroom [${a}]`;
  const second = `Bedroom [${b}]`;
  assert.equal(report({ 0: b, 1: first }), null);
  assert.equal(report({ 2: second }), second);
  assert.equal(report({ 2: second }), second);
  assert.equal(updates, 2);
  assert.equal(report({ 0: a }), first);
  assert.equal(report({ 0: "backplate", 7: "Backplate" }), "Backplate");
  assert.equal(report({ 0: b, 2: "", 7: "", 1: `External thermometer [${b}]` }), `External thermometer [${b}]`);
  assert.equal(report({ 1: "", 2: "" }), null);
  const binary = { device, endpoint: { ID: 28 }, data: { presentValue: false } };
  const legacy = definition.fromZigbee.find(
    (c) => c?.cluster === "genBinaryInput" && c.convert(null, binary)?.temperature_source === "backplate",
  );
  for (const source of ["sensor", "external", "backplate"]) {
    assert.equal(converter.convert(null, { device, data: { 8: source } }, null, null, meta).temperature_source, source);
    assert.equal(legacy.convert(null, binary), undefined);
  }
  await writer("paired_sensor").convertSet(null, "paired_sensor", b, meta);
  assert.equal(entity.writes[0][0], 0xfc03);
  assert.equal(entity.writes[0][1][0].value, b);
  assert.equal(entity.writes[0][1][0].type, 0x42);
});

// A fake endpoint uses the same bounded binary envelope as ThemeWire. Lost
// reads trigger repeated writes; the request bytes and final job are unique.
function themeEndpoint(response, options = {}) {
  let bytes = Buffer.alloc(0);
  let reply;
  let currentToken;
  let writes = 0;
  let polls = 0;
  let submissions = 0;
  let lost = false;
  let stale = false;
  let previousReply;
  let request;
  const responseBytes = Buffer.from(JSON.stringify(response), "utf8");
  const endpoint = {
    supportsInputCluster: (cluster) => cluster === 0xfc04,
    write: async (cluster, attributes, opts) => {
      assert.equal(cluster, 0xfc04);
      assert.equal(opts.manufacturerCode, 0x10d6);
      assert.equal(attributes[1].type, 0x41);
      const packet = attributes[1].value;
      assert.ok(Buffer.isBuffer(packet));
      assert.ok(packet.length + 9 <= 82);
      const token = packet.readUInt32LE(1);
      const offset = packet.readUInt16LE(5);
      currentToken ??= token;
      assert.equal(currentToken, token);
      assert.notEqual(token, 0);
      writes++;
      if (options.wireError || (options.busyOnce && writes === 1)) {
        reply = Buffer.alloc(6);
        reply[0] = 0x7f;
        reply.writeUInt32LE(token, 1);
        reply[5] = options.wireError ?? 2;
        return;
      }
      if (packet[0] === 1) {
        const fragment = packet.subarray(8);
        if (offset < bytes.length) {
          assert.deepEqual(fragment, bytes.subarray(offset, offset + fragment.length));
        } else {
          assert.equal(offset, bytes.length);
          bytes = Buffer.concat([bytes, fragment]);
        }
        if (packet[7] && !request) {
          request = JSON.parse(bytes.toString("utf8"));
          submissions++;
        }
        reply = Buffer.alloc(7);
        reply[0] = 1;
        reply.writeUInt32LE(token, 1);
        reply.writeUInt16LE(bytes.length, 5);
      } else {
        assert.equal(packet[0], 2);
        assert.ok(request);
        const pending = polls++ === 0;
        const fragment = pending ? Buffer.alloc(0) : responseBytes.subarray(offset, offset + 62);
        reply = Buffer.alloc(10 + fragment.length);
        reply[0] = 2;
        reply.writeUInt32LE(token, 1);
        reply[5] = Number(!pending);
        reply.writeUInt16LE(pending ? 0 : responseBytes.length, 6);
        reply.writeUInt16LE(offset, 8);
        fragment.copy(reply, 10);
      }
    },
    read: async (cluster, attrs, opts) => {
      assert.equal(cluster, 0xfc04);
      assert.equal(attrs[0], 2);
      assert.equal(opts.manufacturerCode, 0x10d6);
      if (options.dropFirstRead && !lost) {
        lost = true;
        throw new Error("lost response");
      }
      assert.ok(reply.length + 10 <= 82);
      if (options.staleRead && !stale && previousReply && !previousReply.equals(reply)) {
        stale = true;
        return { 2: previousReply };
      }
      previousReply = reply;
      return { 2: reply };
    },
    inspect: () => ({ request, submissions, writes, polls }),
  };
  return endpoint;
}
const sendTheme = async (endpoint, request, get = false) => {
  let state;
  const meta = {
    device: {
      getEndpoint: (id) => {
        assert.equal(id, 1);
        return endpoint;
      },
    },
    // Zigbee2MQTT publishes this authoritative device response, including
    // when its optimistic mode is disabled.
    publish: async (payload) => {
      state = payload;
    },
    options: { optimistic: false },
  };
  const converter = writer("theme_install");
  if (get) await converter.convertGet(null, "theme_install_inventory", meta);
  else await converter.convertSet(null, "theme_install", request, meta);
  return { state };
};

test("theme writes fragment UTF-8, retry identical lost acknowledgements, and poll a paged response", async () => {
  const request = {
    op: "chunk",
    job: "job",
    request_id: "send-1",
    offset: 512,
    data: "a".repeat(684),
    note: "°",
  };
  const response = {
    job: "job",
    state: "receiving",
    offset: 1024,
    note: "é".repeat(60),
  };
  const endpoint = themeEndpoint(response, { dropFirstRead: true, staleRead: true, busyOnce: true });
  const result = await sendTheme(endpoint, request);
  assert.deepEqual(JSON.parse(JSON.stringify(result.state.theme_install_status)), {
    ...response,
    request_id: "send-1",
  });
  const seen = endpoint.inspect();
  assert.deepEqual(seen.request, request);
  assert.equal(seen.submissions, 1);
  assert.ok(seen.writes > 12);
  assert.ok(seen.polls > 2);
});

test("theme inventory is nested and advertises Zigbee-sized chunks", async () => {
  const inventory = {
    protocol: 1,
    chunk_size: 16384,
    active: "stock",
    themes: [{ id: "stock", label: "Stock" }],
  };
  const endpoint = themeEndpoint(inventory);
  const result = await sendTheme(endpoint, { op: "inventory" }, true);
  assert.deepEqual(JSON.parse(JSON.stringify(result.state.theme_install_inventory)), {
    ...inventory,
    chunk_size: 512,
    last_failure: null,
  });
  assert.equal(result.state.theme_install_protocol, 1);
  assert.deepEqual(endpoint.inspect().request, { op: "inventory" });
});

test("the last theme failure is passed on, and is null once the thermostat has none", async () => {
  const last_failure = { id: "paper", sha256: "ab", error: "broken frame", action: "stock" };
  const inventory = { protocol: 1, active: "stock", themes: [] };
  const failure = async (response) =>
    (await sendTheme(themeEndpoint(response), { op: "inventory" }, true)).state.theme_install_inventory.last_failure;
  assert.deepEqual({ ...(await failure({ ...inventory, last_failure })) }, last_failure);
  assert.equal(await failure(inventory), null);
});

test("the theme cluster's reports carry its protocol and inventory revision", () => {
  const converter = definition.fromZigbee.find((c) => c?.cluster === String(0xfc04));
  const convert = (data) => JSON.parse(JSON.stringify(converter.convert(null, { data })));
  assert.deepEqual(convert({ 3: 0x1234abcd }), { theme_install_revision: 0x1234abcd });
  assert.deepEqual(convert({ 0: 1, 3: 7 }), {
    theme_install_protocol: 1,
    theme_install_revision: 7,
  });
  assert.equal(converter.convert(null, { data: { 2: Buffer.alloc(0) } }), undefined);
});

test("theme transport errors are correlated, unsupported devices do not write, and busy calls cannot interleave", async () => {
  const endpoint = themeEndpoint({}, { wireError: 4 });
  const result = await sendTheme(endpoint, { op: "finish", job: "job", request_id: "send-2" });
  assert.equal(result.state.theme_install_status.job, "job");
  assert.equal(result.state.theme_install_status.request_id, "send-2");
  assert.equal(result.state.theme_install_status.state, "error");
  assert.match(result.state.theme_install_status.error, /offset conflict/);
  await assert.rejects(sendTheme({ supportsInputCluster: () => false }, { op: "inventory" }), /unavailable/);

  const active = themeEndpoint({ job: "one", state: "installed" });
  const first = sendTheme(active, { op: "finish", job: "one" });
  const second = await sendTheme(active, { op: "finish", job: "two", request_id: "send-3" });
  assert.equal(second.state.theme_install_status.job, "two");
  assert.equal(second.state.theme_install_status.request_id, "send-3");
  assert.match(second.state.theme_install_status.error, /busy/);
  assert.equal((await first).state.theme_install_status.state, "installed");
});

test("an inventory asked for during another request is read after it, once", async () => {
  let inventories = 0;
  const themes = ["ember", "clottie"].map((active) => themeEndpoint({ protocol: 1, active, themes: [] }));
  // The thermostat answers each request with the theme shown as it comes.
  const endpoint = {
    supportsInputCluster: () => true,
    write: (cluster, attributes, options) => {
      const packet = attributes[1].value;
      if (packet[0] === 1 && packet.readUInt16LE(5) === 0) inventories++;
      return themes[inventories - 1].write(cluster, attributes, options);
    },
    read: (...args) => themes[inventories - 1].read(...args),
  };
  const asked = [1, 2, 3].map(() => sendTheme(endpoint, { op: "inventory" }));
  const active = (await Promise.all(asked)).map(({ state }) => state?.theme_install_inventory.active);
  assert.deepEqual(active, ["ember", "clottie", undefined]);
  assert.equal(inventories, 2);
});

test("the light is lux from its log scale, and none is no reading", () => {
  const light = (measuredValue, id = 58) =>
    definition.fromZigbee
      .find((c) => c?.cluster === "msIlluminanceMeasurement")
      .convert(null, { endpoint: { ID: id }, data: { measuredValue } })?.illuminance;
  assert.equal(light(0), 0);
  assert.equal(light(1), 1);
  assert.equal(light(20001), 100);
  assert.equal(light(0xffff), undefined);
  assert.equal(light(20001, 2), undefined);
});

test("motion on its own endpoint is the thermostat's occupancy, and approach a state", () => {
  const motion = definition.fromZigbee.find((c) => c?.cluster === "msOccupancySensing");
  const occupancy = (value) => motion.convert(null, { endpoint: { ID: 57 }, data: { occupancy: value } })?.occupancy;
  assert.equal(occupancy(1), true);
  assert.equal(occupancy(0), false);
  const states = definition.fromZigbee.find((c) => c?.cluster === "genBinaryInput");
  assert.equal(states.convert(null, { endpoint: { ID: 59 }, data: { presentValue: 1 } })?.approach, true);
});

test("each paired sensor reports on its own endpoint and the thermostat's battery stays its own", () => {
  const msg = (id, data) => ({ endpoint: { ID: id }, data });
  const plain = (value) => JSON.parse(JSON.stringify(value ?? null));
  const results = (cluster, id, data) =>
    plain(
      definition.fromZigbee
        .filter((c) => c?.cluster === cluster)
        .map((c) => c.convert(null, msg(id, data), null, {}, {})),
    ).filter(Boolean);
  assert.deepEqual(results("msTemperatureMeasurement", 101, { measuredValue: 2080 }), [{ sensor_1_temperature: 20.8 }]);
  assert.deepEqual(results("msTemperatureMeasurement", 103, { measuredValue: -32768 }), [
    { sensor_3_temperature: null },
  ]);
  assert.deepEqual(results("msTemperatureMeasurement", 2, { measuredValue: 2080 }), [{ backplate_temperature: 20.8 }]);
  assert.deepEqual(results("genPowerCfg", 101, { batteryPercentageRemaining: 174 }), [{ sensor_1_battery: 87 }]);
});

test("a message setting several values of one converter writes each", async () => {
  const written = [];
  const device = {
    getEndpoint: (id) => ({ write: async (cluster, values) => written.push([id, cluster, { ...values }]) }),
  };
  const state = async (key, message) =>
    JSON.parse(
      JSON.stringify((await writer(key).convertSet(null, key, message[key], { device, message, state: {} })).state),
    );
  assert.deepEqual(await state("screen_timeout", { screen_timeout: 60, target_humidity: 40 }), {
    target_humidity: 40,
    screen_timeout: 60,
  });
  assert.deepEqual(await state("sunblock", { sunblock: "ON", early_on: "OFF" }), { sunblock: "ON", early_on: "OFF" });
  assert.deepEqual(
    await state("heat_pump_balance", { heat_pump_balance: "balanced", compressor_lockout_temperature: -10 }),
    { compressor_lockout_temperature: -10, heat_pump_balance: "balanced" },
  );
  assert.deepEqual(written, [
    [4, "genAnalogOutput", { presentValue: 40 }],
    [40, "genAnalogOutput", { presentValue: 60 }],
    [12, "genBinaryOutput", { presentValue: true }],
    [13, "genBinaryOutput", { presentValue: false }],
    [49, "genAnalogOutput", { presentValue: -10 }],
    [50, "genAnalogOutput", { presentValue: 2 }],
  ]);
});

test("stock temperature rounding is a switch on endpoint 64", async () => {
  const written = [];
  const meta = {
    device: { getEndpoint: (id) => ({ write: async (cluster, values) => written.push([id, cluster, { ...values }]) }) },
  };
  await writer("stock_temperature_rounding").convertSet(null, "stock_temperature_rounding", "OFF", meta);
  assert.deepEqual(written, [[64, "genBinaryOutput", { presentValue: false }]]);
  const switches = definition.fromZigbee.find((c) => c?.cluster === "genBinaryOutput");
  const message = { endpoint: { ID: 64 }, data: { presentValue: 1 } };
  assert.equal(switches.convert(null, message).stock_temperature_rounding, "ON");
});

test("a week is emptied with one command, and otherwise written by day", async () => {
  const sent = [];
  const entity = {
    command: async (_cluster, command, payload) => {
      if (command === "setWeeklySchedule") sent.push([payload.dayofweek, payload.numoftrans]);
    },
  };
  const write = (days) =>
    writer("heating_times").convertSet(entity, "heating_times", days, { state: { heating_times: { mode: "heat" } } });
  const none = { mon: [], tue: [], wed: [], thu: [], fri: [], sat: [], sun: [] };
  await write(none);
  assert.deepEqual(sent.splice(0), [[0x7f, 0]]);
  await write({ mon: [], tue: [] });
  assert.deepEqual(sent.splice(0), [
    [0x02, 0],
    [0x04, 0],
  ]);
  await write({ ...none, sun: [{ time: "06:00", temp: 20 }] });
  assert.equal(sent.length, 7);
});

test("only controls and readings of the home have no category", () => {
  const shown = definition.exposes({});
  const writable = (x) => x.type === "climate" || (x.access & 2) !== 0;
  // MQTT's controls, as nestlocal's own test lists them, and the injected motion.
  assert.deepEqual(
    Array.from(shown)
      .filter((x) => writable(x) && !x.category)
      .map((x) => x.name)
      .sort(),
    [
      "climate",
      "emergency_heat_mode",
      "hold",
      "hold_duration",
      "hot_water_boost",
      "hot_water_schedule",
      "motion",
      "schedule_enabled",
      "wake_screen",
    ],
  );
  for (const x of shown) {
    if (x.category) assert.equal(x.category, writable(x) ? "config" : "diagnostic", x.name);
    if (x.deviceClass === "problem") assert.equal(x.category, "diagnostic", x.name);
  }
});
