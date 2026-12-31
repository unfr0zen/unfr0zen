// biome-ignore-all lint/correctness/noUnusedFunctionParameters: Zigbee2MQTT calls a converter with positional arguments it may not use.
// Zigbee2MQTT external converter for a Nest Learning Thermostat (2nd or 3rd gen)
// set up with unfr0zen (https://github.com/unfr0zen/unfr0zen), Zigbee checked.
//
// The thermostat is endpoint 1, in standard clusters: Thermostat (eco is the
// economy bit of its programming operation mode, the eco temperatures are the
// unoccupied setpoints), Fan Control (with a fan), Thermostat User Interface
// Configuration, Relative Humidity and Power Configuration (the battery's
// voltage and charge; Basic's power source says whether the unit has outside
// power, from its backplate or USB, or runs on the battery); and one
// manufacturer-specific cluster, Weather (see WEATHER below). The rest have
// endpoints of their own, present as the unit's equipment calls for:
//
//   2   backplate temperature   Temperature Measurement
//   3   fan timer duration      Analog Output, minutes (with a fan)
//   4   target humidity         Analog Output, % (with a humidifier or dehumidifier)
//   5   time to temperature     Analog Input, seconds left (0: none)
//   6   filter runtime          Analog Input, hours (with an air filter); writing 0 resets it
//   7   fan schedule run time   Analog Output, minutes per hour: 15, 30, 45 or 60 (with a fan)
//   8   fan schedule start      Analog Output, hour of the day, 0-23 (with a fan)
//   9   fan schedule end        Analog Output, hour of the day, 0-23 (with a fan); the start's: all day
//   10  Auto-Schedule           Binary Output
//   11  Home/Away Assist        Binary Output
//   12  Sunblock                Binary Output
//   13  Early-On                Binary Output
//   14  eco heat limit          Binary Output (to heat)
//   15  eco cool limit          Binary Output (to cool)
//   16  humidity control        Binary Output (with a humidifier or dehumidifier)
//   17  hot water boost         Binary Output (with hot water control): on is 30 minutes; not exposed, 44 has the lengths
//   18  hot water schedule      Binary Output (with hot water control): off stops it
//   19  filter reminder         Binary Output (with an air filter)
//   20  leaf                    Binary Input
//   21  Early-On active         Binary Input
//   22  Sunblock active         Binary Input
//   23  safety shutoff          Binary Input
//   24  filter replacement      Binary Input (with an air filter)
//   25  hot water               Binary Input (with hot water control)
//   28  stand-in sensor in use  Binary Input (with the external temperature option)
//   29  fan schedule            Binary Output (with a fan): the fan runs on its schedule
//   26  humidifier running      Binary Input (with a humidifier)
//   27  dehumidifier running    Binary Input (with a dehumidifier)
//   30  heat stage 1            Binary Input (with any other heat stage below)
//   31  heat stage 2            Binary Input (W2 wired)
//   32  heat stage 3            Binary Input (W3 wired)
//   33  aux heat                Binary Input (aux heat wired)
//   34  alt heat                Binary Input (alt heat wired)
//   35  alt heat stage 2        Binary Input (a second alt heat stage wired)
//   36  emergency heat          Binary Input (emergency heat wired)
//   37  cool stage 1            Binary Input (with another cool stage)
//   38  cool stage 2            Binary Input (Y2 wired)
//   39  cool stage 3            Binary Input (Y3 wired)
//   40  screen timeout          Analog Output, seconds the screen stays lit after the last touch, 10-600
//   41  screen always on        Binary Output
//   42  screen brightness       Analog Output, %, 0-100; writing it turns 43 off
//   43  screen brightness auto  Binary Output
//   44  hot water boost length  Analog Output, minutes (with hot water control): 30, 60 or 120 while a boost runs,
//                               0 without; writing 1-120 boosts that long, 0 ends it
//   48  aux heat lockout temp   Analog Output, °C, -17.5-32 (with a heat pump and aux heat); writing it turns
//                               Heat Pump Balance off
//   49  compressor lockout temp Analog Output, °C, -31.5-0 (with a heat pump)
//   50  Heat Pump Balance       Analog Output, 0 off, 1 max comfort, 2 balanced, 3 max savings (with a heat pump
//                               and aux heat)
//   51  aux heat lockout        Binary Output (with a heat pump and aux heat)
//   52  compressor lockout      Binary Output (with a heat pump)
//   53  emergency heat mode     Binary Output (emergency heat wired); systemMode emergency_heating too
//   54  temperature lock low    Analog Output, °C, 4.5-35
//   55  temperature lock high   Analog Output, °C, 4.5-35; the same low and high lock one temperature
//   57  motion                  Occupancy Sensing (PIR): the thermostat's occupancy, its motion sensors'
//   58  light                   Illuminance Measurement (gen 3): 0 is under 1 lx
//   59  approach                Binary Input (gen 1, the one with a proximity sensor): someone close to the
//                               unit in the last 15 minutes
//   60  heating band            Analog Output, °C, 0.17-0.83 (where the unit takes it, with heating): how far the
//                               room may drift below the setpoint before heating runs again; writing it turns 61
//                               off
//   61  heating band auto       Binary Output (as 60): the unit picks the band itself
//   62  cooling band            Analog Output, °C (as 60, with cooling): above the setpoint, before cooling runs
//                               again; writing it turns 63 off
//   63  cooling band auto       Binary Output (as 62)
//   101-240  paired sensors     each paired Nest Temperature Sensor, on 100 + its slot in the sensor
//                               selection: Basic (its name as LocationDescription, its serial number),
//                               Power Configuration's battery percentage and Temperature Measurement
//
// The temperature lock itself is Thermostat User Interface Configuration's
// keypad lockout (0 off, 1 on), which takes a PIN set first: four digits,
// written to the manufacturer-specific cluster 0xfc02's attribute 0 and read
// back as nothing.
//
// The Thermostat cluster's running state also sets heat stage 2 (0x0008) and
// cool stage 2 (0x0010) beside heat or cool.
//
// The Thermostat cluster's weekly schedule is the unit's: Clear Weekly
// Schedule clears it, and heating_times reads and writes it by day, as the
// MQTT relay's <base>/heating_times does, in the state with no entity:
//
//   zigbee2mqtt/<thermostat>/set  {"heating_times": {"mon": [{"time": "06:00", "temp": 20.5}], "sat": []}}
//   zigbee2mqtt/<thermostat>/get  {"heating_times": ""}
//   zigbee2mqtt/<thermostat>      {"heating_times": {"mode": "heat", "days": {"mon": [...], ...}}, ...}
//
// The schedule is the one for the unit's mode: heat, cool, or range (its
// heat-cool mode), whose setpoints are a low and a high instead of a temp,
// {"time": "06:00", "low": 19, "high": 24}. A set replaces the days it
// names, at most 10 setpoints each, keeping the learning setting. The state is
// published once every day has been read. A mode change reads the new week.
//
// On a unit with hot water control, the hot water schedule's on periods go
// the same way as hot_water_times, through the manufacturer-specific Hot
// water cluster (HOT_WATER below), which reports each day as it changes:
//
//   zigbee2mqtt/<thermostat>/set  {"hot_water_times": {"mon": [{"on": "06:00", "off": "08:00"}], "sat": []}}
//   zigbee2mqtt/<thermostat>/get  {"hot_water_times": ""}
//   zigbee2mqtt/<thermostat>      {"hot_water_times": {"days": {"mon": [...], ...}}, ...}
//
// Home Assistant gets the entities unfr0zen's MQTT relay announces, under
// the same names: the climate has one target in heat or cool and the range
// in heat_cool (ZCL's auto), eco its one preset. Emergency heating shows
// there as heat, as Home Assistant has no such mode: the emergency heat mode
// switch turns it on.
//
// The unit asks the coordinator for the time (Time cluster), which
// Zigbee2MQTT answers by itself. The weather it used to get from Google is
// set as the MQTT relay takes it, with no entity to show for it:
//
//   zigbee2mqtt/<thermostat>/set  {"outdoor_temperature": 12.3, "outdoor_humidity": 60,
//                                  "weather": {"condition": ..., "next_rising": ..., "next_setting": ...,
//                                              "hourly": [...], "daily": [...]}}
//
// A room thermometer's reading goes the same way, on a unit installed with the
// external temperature option; it regulates from it until readings stop:
//
//   zigbee2mqtt/<thermostat>/set  {"external_temperature": 21.5}
//
// Motion another sensor saw, for the unit to take as its own motion sensor's
// (on a gen 3), goes the same way:
//
//   zigbee2mqtt/<thermostat>/set  {"motion": "detected"}
//
// The time zone, a tz database name, replaces the one the coordinator's
// offset gives, whose daylight saving time it cannot follow; the unit takes
// it at once and keeps it:
//
//   zigbee2mqtt/<thermostat>/set  {"time_zone": "America/New_York"}
//
// weather is what Home Assistant's weather blueprint for Zigbee
// (integrations/home-assistant/weather-zigbee.yaml) sends: a weather entity's
// condition, sun.sun's next_rising and next_setting, and the lists
// weather.get_forecasts returns (daily may be twice_daily, NWS has no daily).
//
// Needs Zigbee2MQTT 2.12.1 or later. Install: copy to Zigbee2MQTT's
// data/external_converters/ and restart it.

import * as exposes from "zigbee-herdsman-converters/lib/exposes";
import * as fz from "zigbee-herdsman-converters/converters/fromZigbee";
import * as tz from "zigbee-herdsman-converters/converters/toZigbee";
import { logger } from "zigbee-herdsman-converters/lib/logger";
import { isDummyDevice } from "zigbee-herdsman-converters/lib/utils";

const e = exposes.presets;
const ea = exposes.access;

// Zigbee2MQTT resolves every device before it loads external converters, so
// each start first generates a definition for the unit, reading every
// attribute below it has no cached value for. The unit has none of them, so
// nothing gets cached and every start reads them again; with the unit offline
// each read times out and Zigbee2MQTT starts minutes late. Zigbee2MQTT 2.15
// skips attributes the unit's discovery left out; for older versions, cache a
// placeholder the generator treats as absent: an application type and unit
// outside its tables, and a non-numeric range it drops.
const ANALOG_PLACEHOLDERS = {
  description: "",
  applicationType: 0xff0000,
  engineeringUnits: 0xffff,
  minPresentValue: "none",
  maxPresentValue: "none",
  resolution: 0,
};
const GENERATED_DEFINITION_PLACEHOLDERS = {
  genAnalogInput: ANALOG_PLACEHOLDERS,
  genAnalogOutput: ANALOG_PLACEHOLDERS,
  genBinaryInput: { description: "" },
  genBinaryOutput: { description: "" },
};

function cacheGeneratedDefinitionPlaceholders(device) {
  let changed = false;
  for (const endpoint of device.endpoints) {
    for (const [cluster, placeholders] of Object.entries(GENERATED_DEFINITION_PLACEHOLDERS)) {
      if (!endpoint.supportsInputCluster(cluster)) continue;
      const missing = Object.fromEntries(
        Object.entries(placeholders).filter(([key]) => endpoint.getClusterAttributeValue(cluster, key) == null),
      );
      if (Object.keys(missing).length > 0) {
        endpoint.saveClusterAttributeKeyValue(cluster, missing);
        changed = true;
      }
    }
  }
  if (changed) device.save();
}

const THERMOSTAT = 1;
const BACKPLATE = 2;
const OUTPUTS = {
  fan_timer_duration: 3,
  target_humidity: 4,
  fan_schedule_minutes: 7,
  fan_schedule_start: 8,
  fan_schedule_end: 9,
  screen_timeout: 40,
  screen_brightness: 42,
};
const INPUTS = { time_to_target: 5, filter_runtime: 6 };
const HOT_WATER_BOOST = 44;
// Whole minutes, with zero stopping the boost.
const HOT_WATER_BOOST_MAX_MINUTES = 120;
const TEMPERATURE_SOURCE = 28;
const MOTION_SENSOR = 57;
const LIGHT = 58;
// A paired Nest Temperature Sensor's endpoint: this plus its slot.
const SENSOR_ENDPOINTS = 100;
const SWITCHES = {
  auto_schedule: 10,
  home_away_assist: 11,
  sunblock: 12,
  early_on: 13,
  eco_heat_limit: 14,
  eco_cool_limit: 15,
  humidity_control: 16,
  hot_water_schedule: 18,
  filter_reminder: 19,
  fan_schedule: 29,
  screen_always_on: 41,
  screen_brightness_auto: 43,
  aux_heat_lockout: 51,
  compressor_lockout: 52,
  emergency_heat_mode: 53,
  heat_band_auto: 61,
  cool_band_auto: 63,
  stock_temperature_rounding: 64,
};
// A heat pump's outdoor lockouts, °C, and Heat Pump Balance.
const LOCKOUTS = { aux_heat_lockout_temperature: 48, compressor_lockout_temperature: 49 };
const HEAT_PUMP_BALANCE = 50;
// The temperature lock's range, °C.
const LOCK_RANGE = { temperature_lock_low: 54, temperature_lock_high: 55 };
const LOCK_LIMITS = [4.5, 35];
// The maintenance band of each side, °C.
const BANDS = { heat_band: 60, cool_band: 62 };
const BAND_LIMITS = [0.17, 0.83];
const BALANCE_LEVELS = ["off", "max_comfort", "balanced", "max_savings"];
// Label, icon, description.
const SWITCH_LABELS = {
  auto_schedule: ["Auto-Schedule", "mdi:school", "The thermostat learns the schedule"],
  home_away_assist: ["Home/Away Assist", "mdi:home-account", "Eco when no one is home"],
  sunblock: ["Sunblock", "mdi:weather-sunny", "Corrects for direct sunlight"],
  early_on: ["Early-On", "mdi:clock-fast", "Starts early to reach the target on time"],
  eco_heat_limit: ["Eco heat limit", "mdi:leaf", "Heats to the eco heat temperature while in eco"],
  eco_cool_limit: ["Eco cool limit", "mdi:leaf", "Cools to the eco cool temperature while in eco"],
  humidity_control: ["Humidity control", "mdi:water-percent", "Runs the (de)humidifier"],
  hot_water_schedule: ["Hot water schedule", "mdi:water-boiler", "Hot water follows its schedule; off stops it"],
  filter_reminder: ["Filter reminder", "mdi:air-filter", "The thermostat reminds you to change the air filter"],
  fan_schedule: [
    "Fan schedule",
    "mdi:fan-auto",
    "The fan runs part of every hour, between the schedule's start and end",
  ],
  screen_always_on: ["Screen always on", "mdi:monitor-shimmer", "The screen stays lit (a day after the last touch)"],
  screen_brightness_auto: [
    "Screen brightness auto",
    "mdi:brightness-auto",
    "The screen's brightness follows the room's light; off goes back to screen_brightness",
  ],
  aux_heat_lockout: [
    "Aux heat lockout",
    "mdi:radiator-disabled",
    "Aux heat runs only below the aux heat lockout temperature; off: at any outdoor temperature. Turns Heat Pump Balance off",
  ],
  compressor_lockout: [
    "Compressor lockout",
    "mdi:heat-pump-outline",
    "The compressor heats only above the compressor lockout temperature; off: at any outdoor temperature",
  ],
  emergency_heat_mode: [
    "Emergency heat mode",
    "mdi:fire-alert",
    "Heats with the emergency heat alone; any other system mode ends it",
  ],
  heat_band_auto: [
    "Heating band auto",
    "mdi:auto-mode",
    "The unit picks the band itself, learned on firmware 6.2 and later; off keeps heat_band",
  ],
  cool_band_auto: [
    "Cooling band auto",
    "mdi:auto-mode",
    "The unit picks the band itself, learned on firmware 6.2 and later; off keeps cool_band",
  ],
  stock_temperature_rounding: [
    "Stock temperature rounding",
    "mdi:decimal-decrease",
    "The room and backplate temperatures as the screen shows them; off: as measured, to the hundredth",
  ],
};
// The switches operated day to day; the others are settings.
const CONTROLS = ["hot_water_schedule", "emergency_heat_mode"];
const STATES = {
  leaf: 20,
  early_on_active: 21,
  sunblock_active: 22,
  safety_shutoff: 23,
  filter_replacement: 24,
  hot_water: 25,
  humidifier: 26,
  dehumidifier: 27,
  heat_stage_1: 30,
  heat_stage_2: 31,
  heat_stage_3: 32,
  aux_heat: 33,
  alt_heat: 34,
  alt_heat_stage_2: 35,
  emergency_heat: 36,
  cool_stage_1: 37,
  cool_stage_2: 38,
  cool_stage_3: 39,
  approach: 59,
};
// Label, Home Assistant metadata (a name beside a device class, which
// Home Assistant would name it after otherwise), description.
const STATE_LABELS = {
  leaf: ["Leaf", { icon: "mdi:leaf" }, "The leaf shows: an energy-saving temperature"],
  early_on_active: ["Early-On active", { icon: "mdi:clock-fast" }, "Early-On is starting early"],
  sunblock_active: ["Sunblock active", { icon: "mdi:weather-sunny" }, "Sunblock is correcting for sunlight"],
  safety_shutoff: [
    "Safety shutoff",
    { deviceClass: "problem", name: "Safety shutoff", entityCategory: "diagnostic" },
    "The system was shut off for safety",
  ],
  filter_replacement: [
    "Filter replacement",
    { deviceClass: "problem", name: "Filter replacement", entityCategory: "diagnostic" },
    "The air filter needs replacing",
  ],
  hot_water: ["Hot water", { deviceClass: "heat", name: "Hot water" }, "Hot water is heating"],
  humidifier: ["Humidifier", { deviceClass: "running", name: "Humidifier" }, "The humidifier runs"],
  dehumidifier: ["Dehumidifier", { deviceClass: "running", name: "Dehumidifier" }, "The dehumidifier runs"],
  approach: [
    "Approach",
    { deviceClass: "occupancy", name: "Approach" },
    "Someone close to the thermostat in the last 15 minutes",
  ],
  ...Object.fromEntries(
    Object.entries({
      heat_stage_1: "Heat stage 1",
      heat_stage_2: "Heat stage 2",
      heat_stage_3: "Heat stage 3",
      aux_heat: "Aux heat",
      alt_heat: "Alt heat",
      alt_heat_stage_2: "Alt heat stage 2",
      emergency_heat: "Emergency heat",
      cool_stage_1: "Cool stage 1",
      cool_stage_2: "Cool stage 2",
      cool_stage_3: "Cool stage 3",
    }).map(([name, label]) => [name, [label, { deviceClass: "running", name: label }, `${label} runs`]]),
  ),
};

// The Weather cluster, manufacturer-specific under Nest Labs' code: the
// readings, the conditions, and the forecast in slots, hour hh (0-23) at
// 0x1hhf and day dd (0-5) at 0x2ddf, f the slot's field. A slot with no time
// is empty. The thermostat shows the first 24 hours and 6 days.
const WEATHER = 0xfc00;
const NEST_LABS = 0x10d6;
const SERIAL_NUMBER = 0x000d;
const OUTDOOR_TEMPERATURE = 0x0000; // int16, 0.01 °C
const OUTDOOR_HUMIDITY = 0x0001; // uint8, %
const CONDITION = 0x0002; // string, Home Assistant's condition name
const NEXT_RISING = 0x0003; // UTCTime
const NEXT_SETTING = 0x0004; // UTCTime
const EXTERNAL_TEMPERATURE = 0x0005; // int16, 0.01 °C
const MOTION = 0x0006; // bool, write true
const TIME_ZONE = 0x0007; // string, a tz database name
const REMOTE_STATUS = 0x0008; // enum8, a place in REMOTE_STATUSES; on a remote thermostat alone
// What the thermostat a remote one stands in for has and does.
const REMOTE_STATUSES = [
  "none",
  "heat idle",
  "heat fan",
  "heat heating",
  "cool idle",
  "cool fan",
  "cool cooling",
  "heat_cool idle",
  "heat_cool fan",
  "heat_cool heating",
  "heat_cool cooling",
];
const HOURLY = 0x1000;
const DAILY = 0x2000;
const HOURS = 24;
const DAYS = 6;
const SLOT_TIME = 0; // UTCTime
const SLOT_TEMPERATURE = 1; // int16; a day's high
const SLOT_HUMIDITY = 2; // uint8
const SLOT_LOW = 3; // int16, days only
const BOOLEAN = 0x10;
const INT16 = 0x29;
const UINT8 = 0x20;
const ENUM8 = 0x30;
const STRING = 0x42;
const UTC = 0xe2;
// UTCTime counts from 2000-01-01 UTC.
const ZIGBEE_EPOCH = 946684800;

// ThermostatProgrammingOperationMode: following its schedule, economy.
const SCHEDULE = 0x01;
const ECONOMY = 0x04;
// Nest manufacturer attribute on Thermostat: UTCTime, 0xFFFFFFFF when not held.
const HOLD_EXPIRY = 0xf000;
// The last setpoint change's fields, by the standard attributes they are.
const SETPOINT_CHANGE = {
  setpoint_change_source: "setpointChangeSource",
  setpoint_change_amount: "setpointChangeAmount",
  setpoint_change_time: "setpointChangeSourceTimeStamp",
};
const SETPOINT_CHANGE_SOURCES = ["manual", "schedule", "external"];
// Weekly schedule days, from Monday as heating_times names them; the ZCL
// day bit of each is bit 0 Sunday to bit 6 Saturday.
const WEEK = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const FULL_DAYS = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
const dayBit = (index) => 1 << ((index + 1) % 7);
const HEAT_SETPOINTS = 0x01;
const COOL_SETPOINTS = 0x02;

// Hot water schedule, manufacturer-specific: attribute d (0 Monday to 6
// Sunday) is that day's on periods, a string "06:00-08:00,17:00-20:00".
const HOT_WATER = 0xfc01;
const HOT_WATER_NAME = String(HOT_WATER); // the cluster's name in Zigbee2MQTT's messages
// The temperature lock's PIN, manufacturer-specific: attribute 0, written only.
const LOCK = 0xfc02;
const PAIRED_SENSOR_ENDPOINT = 56;
const PAIRED_SENSORS = 0xfc03;
// Theme installer: bounded manufacturer-specific octet-string attributes.
// Each exchange fits one unfragmented secured APS frame (82 bytes). A request
// fragment leaves 16 of them for the source route the coordinator adds to
// reach a thermostat behind other routers (2 bytes and 2 per relay).
const THEME_INSTALL = 0xfc04;
const THEME_PROTOCOL = 0;
const THEME_REQUEST = 1;
const THEME_RESPONSE = 2;
// Changes with the inventory; the thermostat reports it so clients need not poll.
const THEME_REVISION = 3;
const OCTET_STRING = 0x41;
const THEME_FRAGMENT = 49;
const THEME_CHUNK_SIZE = 512;
const THEME_MAX_JSON = 65535;
const THEME_TIMEOUT = 50000;
const themeBusy = new WeakSet();
const inventoryWaiting = new WeakSet();
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function themeExchange(endpoint, request, token, deadline, valid) {
  let lastError;
  let failures = 0;
  const options = () => ({ manufacturerCode: NEST_LABS, timeout: Math.max(1, Math.min(deadline - Date.now(), 5000)) });
  while (Date.now() < deadline && failures < 3) {
    try {
      await endpoint.write(THEME_INSTALL, { [THEME_REQUEST]: { type: OCTET_STRING, value: request } }, options());
      if (Date.now() >= deadline) break;
      const attributes = await endpoint.read(THEME_INSTALL, [THEME_RESPONSE], options());
      const reply = attributes[THEME_RESPONSE];
      if (!Buffer.isBuffer(reply) || reply.length < 6 || reply.length > 72 || reply.readUInt32LE(1) !== token) {
        throw new Error("invalid theme wire reply");
      }
      if (reply[0] === 0x7f) {
        if (reply.length !== 6) throw new Error("invalid theme wire error");
        if (reply[5] === 2) {
          lastError = new Error("theme wire: busy");
          await delay(250);
          continue;
        }
        return reply;
      }
      // A previous acknowledgement can survive a lost write of this packet.
      // Validate its operation and offset before moving forward.
      if (!valid(reply)) throw new Error("stale or invalid theme wire reply");
      return reply;
    } catch (error) {
      lastError = error;
      failures++;
    }
  }
  throw lastError ?? new Error("theme wire timed out");
}

async function themeRpc(endpoint, value) {
  if (themeBusy.has(endpoint)) throw new Error("theme installer busy");
  if (!value || typeof value !== "object" || Array.isArray(value) || typeof value.op !== "string") {
    throw new Error("theme_install: expected a request object");
  }
  const request = Buffer.from(JSON.stringify(value), "utf8");
  if (request.length === 0 || request.length > 2048) throw new Error("theme request too large");
  const token = Math.floor(Math.random() * 0xffffffff) + 1;
  const deadline = Date.now() + THEME_TIMEOUT;
  themeBusy.add(endpoint);
  try {
    const exchange = async (packet, valid) => {
      const reply = await themeExchange(endpoint, packet, token, deadline, valid);
      if (reply[0] === 0x7f) {
        throw new Error(
          `theme wire: ${["", "malformed request", "busy", "unknown token", "offset conflict", "too large"][reply[5]] ?? "unknown error"}`,
        );
      }
      return reply;
    };
    for (let offset = 0; offset < request.length;) {
      const fragment = request.subarray(offset, offset + THEME_FRAGMENT);
      const next = offset + fragment.length;
      const packet = Buffer.alloc(8 + fragment.length);
      packet[0] = 1;
      packet.writeUInt32LE(token, 1);
      packet.writeUInt16LE(offset, 5);
      packet[7] = Number(next === request.length);
      fragment.copy(packet, 8);
      await exchange(packet, (reply) => reply.length === 7 && reply[0] === 1 && reply.readUInt16LE(5) === next);
      offset = next;
    }
    const fragments = [];
    let offset = 0;
    let total;
    while (Date.now() < deadline) {
      const packet = Buffer.alloc(7);
      packet[0] = 2;
      packet.writeUInt32LE(token, 1);
      packet.writeUInt16LE(offset, 5);
      const reply = await exchange(packet, (reply) => {
        if (reply.length < 10 || reply[0] !== 2 || reply.readUInt16LE(8) !== offset) return false;
        const length = reply.readUInt16LE(6);
        if (reply[5] === 0) return length === 0 && reply.length === 10 && offset === 0;
        return (
          reply[5] === 1 &&
          length > 0 &&
          length <= THEME_MAX_JSON &&
          (total === undefined || total === length) &&
          reply.length > 10 &&
          offset + reply.length - 10 <= length
        );
      });
      if (reply[5] === 0) {
        await delay(200);
        continue;
      }
      total = reply.readUInt16LE(6);
      const fragment = reply.subarray(10);
      fragments.push(fragment);
      offset += fragment.length;
      if (offset === total) {
        const response = JSON.parse(Buffer.concat(fragments, total).toString("utf8"));
        if (!response || typeof response !== "object" || Array.isArray(response))
          throw new Error("invalid theme response");
        return response;
      }
    }
    throw new Error("theme wire timed out");
  } finally {
    themeBusy.delete(endpoint);
  }
}

const temperatureSources = ["backplate", "external", "sensor"];
const sensorMenus = new WeakMap();

async function readSensorMenu(endpoint) {
  // A single labelled option can fill most of a Zigbee frame.
  for (let id = 0; id <= 7; id++) {
    await endpoint.read(PAIRED_SENSORS, [id], { manufacturerCode: NEST_LABS });
  }
  await endpoint
    .read(PAIRED_SENSORS, [8], { manufacturerCode: NEST_LABS })
    .catch((error) => logger.debug(`Temperature source read: ${error}`, "zhc:nest"));
}
const heatingWeeks = new WeakMap();
const scheduleReads = new WeakMap();
const hotWaterWeeks = new WeakMap();

// ThermostatRunningState: heat, cool and fan on.
const RUNNING = { heating: 0x0001, cooling: 0x0002, fan_running: 0x0004 };

const byEndpoint = (map, id) => Object.keys(map).find((name) => map[name] === id);

/** A number, or undefined for anything else (unavailable, null, ...). */
function number(value) {
  const n = typeof value === "string" ? Number.parseFloat(value) : value;
  return typeof n === "number" && Number.isFinite(n) ? n : undefined;
}

/** A value to the hundredth. */
const hundredths = (value) => Math.round(value * 100) / 100;

// Weather attribute values: ZCL's none when there is no number or time.
const int16 = (celsius) => ({
  type: INT16,
  value: number(celsius) === undefined ? -32768 : Math.round(number(celsius) * 100),
});
const uint8 = (percent) => ({ type: UINT8, value: number(percent) === undefined ? 0xff : Math.round(number(percent)) });
const utc = (iso) => {
  const ms = Date.parse(iso);
  return { type: UTC, value: Number.isNaN(ms) ? 0xffffffff : Math.floor(ms / 1000) - ZIGBEE_EPOCH };
};

/** Days from a daily list, or a twice_daily one: each daytime half with the
 *  following night's temperature as its low. */
function days(list) {
  return list.flatMap((f, i) => {
    if (f.is_daytime === undefined) {
      return [f];
    }
    const night = list[i + 1];
    return f.is_daytime ? [{ ...f, templow: night?.is_daytime === false ? night.temperature : f.templow }] : [];
  });
}

/** The forecast slots from `base`, every one of `slots`: those past the list are emptied. */
function forecast(base, slots, list, low) {
  const attributes = {};
  for (let i = 0; i < slots; i++) {
    const f = list[i] ?? {};
    const slot = base | (i << 4);
    attributes[slot | SLOT_TIME] = utc(f.datetime);
    attributes[slot | SLOT_TEMPERATURE] = int16(f.temperature);
    attributes[slot | SLOT_HUMIDITY] = uint8(f.humidity);
    if (low) {
      attributes[slot | SLOT_LOW] = int16(f.templow);
    }
  }
  return attributes;
}

/** Writes Weather attributes, 12 a frame: 4 hours or 3 days, under a frame's 82 bytes. */
async function writeWeather(endpoint, attributes) {
  const entries = Object.entries(attributes);
  for (let i = 0; i < entries.length; i += 12) {
    await endpoint.write(WEATHER, Object.fromEntries(entries.slice(i, i + 12)), { manufacturerCode: NEST_LABS });
  }
}

/** nest.heating_times collects the responses for the requested days. */
function readDays(entity, days) {
  return entity.command("hvacThermostat", "getWeeklySchedule", {
    daystoreturn: days,
    modetoreturn: HEAT_SETPOINTS | COOL_SETPOINTS,
  });
}

// The thermostat reports systemMode before it switches weekly schedules.
async function readModeSchedule(endpoint, systemMode) {
  const mode = { 1: "range", 3: "cool", 4: "heat", 5: "heat" }[systemMode];
  const previous = scheduleReads.get(endpoint);
  if (previous?.mode === mode && mode) {
    return;
  }
  if (!mode) {
    scheduleReads.delete(endpoint);
    return;
  }
  const request = { mode };
  scheduleReads.set(endpoint, request);
  for (const delay of [1000, 2000, 4000, 8000, 16000]) {
    await new Promise((resolve) => setTimeout(resolve, delay));
    if (scheduleReads.get(endpoint) !== request || request.complete) {
      return;
    }
    try {
      await readDays(endpoint, 0x7f);
    } catch (error) {
      logger.debug(`Weekly schedule read: ${error}`, "zhc:nest");
    }
  }
  // A later report can retry if the thermostat never supplied the full week.
  if (scheduleReads.get(endpoint) === request && !request.complete) {
    scheduleReads.delete(endpoint);
  }
}

/** Publish a week once every day has answered, including days that are empty. */
function updatedWeek(cache, endpoint, mode, changes) {
  let week = cache.get(endpoint);
  if (!week || week.mode !== mode) {
    week = { mode, days: {} };
    cache.set(endpoint, week);
  }
  Object.assign(week.days, changes);
  if (WEEK.every((name) => Object.hasOwn(week.days, name))) {
    return { ...week.days };
  }
}

// The backplate's temperature offset, in tenths of a °C.
const OFFSET = "localTemperatureCalibration";

const takesOffset = (device) =>
  isDummyDevice(device) ||
  Number.isInteger(device.getEndpoint(THERMOSTAT)?.getClusterAttributeValue("hvacThermostat", OFFSET));

const backplateOffset = () =>
  e
    .numeric("backplate_temperature_offset", ea.ALL)
    .withLabel("Backplate temperature offset")
    .withDescription("Corrects the thermostat's own sensor: what it shows and regulates from is its reading plus this")
    .withCategory("config")
    .withUnit("°C")
    .withValueMin(-5)
    .withValueMax(5)
    .withValueStep(0.1);

const nest = {
  // Under nestlocal's MQTT name.
  backplate_temperature_offset: {
    cluster: "hvacThermostat",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const tenths = msg.data[OFFSET];
      if (tenths !== undefined) return { backplate_temperature_offset: tenths / 10 };
    },
  },
  theme_install_protocol: {
    cluster: String(THEME_INSTALL),
    type: ["readResponse", "attributeReport"],
    convert: (model, msg) => {
      const result = {};
      if (msg.data[THEME_PROTOCOL] === 1) result.theme_install_protocol = 1;
      if (Number.isInteger(msg.data[THEME_REVISION])) result.theme_install_revision = msg.data[THEME_REVISION];
      return Object.keys(result).length ? result : undefined;
    },
  },
  time_zone: {
    cluster: String(WEATHER),
    type: ["readResponse", "attributeReport"],
    convert: (model, msg) => {
      const zone = msg.data[TIME_ZONE];
      if (typeof zone === "string") return { time_zone: zone || null };
    },
  },
  remote_status: {
    cluster: String(WEATHER),
    type: ["readResponse", "attributeReport"],
    convert: (model, msg) => {
      const status = REMOTE_STATUSES[msg.data[REMOTE_STATUS]];
      if (status) return { remote_status: status };
    },
  },
  paired_sensor: {
    cluster: String(PAIRED_SENSORS),
    type: ["attributeReport", "readResponse"],
    convert: (model, msg, publish, options, meta) => {
      const menu = sensorMenus.get(msg.device) ?? { slots: Array(8).fill(""), selected: "" };
      sensorMenus.set(msg.device, menu);
      let changed = false;
      for (const [key, value] of Object.entries(msg.data)) {
        const slot = Number(key);
        if (typeof value !== "string") continue;
        if (slot === 8 && temperatureSources.includes(value)) {
          if (menu.source === undefined) changed = true;
          menu.source = value;
        } else if (slot === 0) menu.selected = value;
        else if (slot >= 1 && slot <= 7 && menu.slots[slot] !== value) {
          menu.slots[slot] = value;
          changed = true;
        }
      }
      if (changed) meta.deviceExposesChanged();
      const selected = menu.slots.find(
        (s) =>
          s &&
          ((s === "Backplate" && menu.selected === "backplate") ||
            s === menu.selected ||
            s.endsWith(`[${menu.selected}]`)),
      );
      return { paired_sensor: selected ?? null, ...(menu.source && { temperature_source: menu.source }) };
    },
  },
  // Eco, as the climate's preset.
  preset: {
    cluster: "hvacThermostat",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.data.programingOperMode !== undefined) {
        return {
          preset: msg.data.programingOperMode & ECONOMY ? "eco" : "none",
          schedule_enabled: msg.data.programingOperMode & SCHEDULE ? "ON" : "OFF",
        };
      }
    },
  },
  hold: {
    cluster: "hvacThermostat",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const state = {};
      if (msg.data.tempSetpointHold !== undefined) {
        state.hold = msg.data.tempSetpointHold ? "ON" : "OFF";
      }
      if (msg.data.tempSetpointHoldDuration !== undefined) {
        state.hold_duration = msg.data.tempSetpointHoldDuration;
      }
      if (msg.data[HOLD_EXPIRY] !== undefined) {
        state.hold_until = msg.data[HOLD_EXPIRY] === 0xffffffff ? 0 : msg.data[HOLD_EXPIRY] + ZIGBEE_EPOCH;
      }
      return state;
    },
  },
  // The last setpoint change, under nestlocal's MQTT names: after
  // fz.thermostat, whose names and values for it differ, and whose
  // local-time setpoint_change_source_timestamp it clears.
  setpoint_change: {
    cluster: "hvacThermostat",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const state = {};
      const { setpointChangeSource: source, setpointChangeAmount: amount } = msg.data;
      const time = msg.data.setpointChangeSourceTimeStamp;
      if (source !== undefined) {
        state.setpoint_change_source = SETPOINT_CHANGE_SOURCES[source] ?? null;
      }
      if (amount !== undefined) {
        state.setpoint_change_amount = amount === -0x8000 ? null : amount / 100;
      }
      if (time !== undefined) {
        state.setpoint_change_time = time === 0 || time === 0xffffffff ? null : time + ZIGBEE_EPOCH;
        state.setpoint_change_source_timestamp = undefined;
      }
      return state;
    },
  },
  // What runs, as binary sensors beside the climate's action. The action
  // is set here too: fz.thermostat names none for the second stages' bits
  // in most combinations.
  running: {
    cluster: "hvacThermostat",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const state = msg.data.runningState;
      if (state !== undefined) {
        const action =
          state & RUNNING.heating
            ? "heat"
            : state & RUNNING.cooling
              ? "cool"
              : state & RUNNING.fan_running
                ? "fan_only"
                : "idle";
        return {
          running_state: action,
          ...Object.fromEntries(Object.entries(RUNNING).map(([name, bit]) => [name, Boolean(state & bit)])),
        };
      }
    },
  },
  schedule_mode: {
    cluster: "hvacThermostat",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.data.systemMode !== undefined) {
        void readModeSchedule(msg.endpoint, msg.data.systemMode);
      }
    },
  },
  // A weekly schedule response can cover several days with the same setpoints.
  heating_times: {
    cluster: "hvacThermostat",
    type: ["commandGetWeeklyScheduleRsp"],
    convert: (model, msg) => {
      const names = WEEK.filter((_, i) => msg.data.dayofweek & dayBit(i));
      if (!names.length) {
        return;
      }
      const heat = msg.data.mode & HEAT_SETPOINTS;
      const cool = msg.data.mode & COOL_SETPOINTS;
      const mode = heat && cool ? "range" : heat ? "heat" : "cool";
      const points = msg.data.transitions.map((t) => {
        const time = `${String(Math.floor(t.transitionTime / 60)).padStart(2, "0")}:${String(t.transitionTime % 60).padStart(2, "0")}`;
        if (mode === "range") {
          return { time, low: t.heatSetpoint / 100, high: t.coolSetpoint / 100 };
        }
        return { time, temp: (heat ? t.heatSetpoint : t.coolSetpoint) / 100 };
      });
      const changes = Object.fromEntries(names.map((name) => [name, points]));
      const days = updatedWeek(heatingWeeks, msg.endpoint, mode, changes);
      if (days) {
        const request = scheduleReads.get(msg.endpoint);
        if (request?.mode === mode) {
          request.complete = true;
        }
        const byDay = Object.fromEntries(
          WEEK.map((day, i) => [
            FULL_DAYS[i],
            days[day].map((p) => ({
              time: p.time,
              ...(mode !== "cool" && { heating_setpoint: p.low ?? p.temp }),
              ...(mode !== "heat" && { cooling_setpoint: p.high ?? p.temp }),
            })),
          ]),
        );
        return { heating_times: { mode, days }, weekly_schedule_by_day: byDay };
      }
    },
  },
  // Each reported hot water attribute covers one day.
  hot_water_times: {
    cluster: HOT_WATER_NAME,
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const changes = {};
      for (const [id, text] of Object.entries(msg.data)) {
        const name = WEEK[Number(id)];
        if (name && typeof text === "string") {
          changes[name] = text ? text.split(",").map((p) => ({ on: p.slice(0, 5), off: p.slice(6, 11) })) : [];
        }
      }
      const days = updatedWeek(hotWaterWeeks, msg.endpoint, undefined, changes);
      if (days && Object.keys(changes).length) {
        return { hot_water_times: { days } };
      }
    },
  },
  backplate: {
    cluster: "msTemperatureMeasurement",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.endpoint.ID === BACKPLATE && msg.data.measuredValue !== undefined && msg.data.measuredValue !== -32768) {
        return { backplate_temperature: msg.data.measuredValue / 100 };
      }
    },
  },
  // Occupancy Sensing on its own endpoint: the thermostat's occupancy again.
  motion: {
    cluster: "msOccupancySensing",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.endpoint.ID === MOTION_SENSOR && msg.data.occupancy !== undefined) {
        return { occupancy: (msg.data.occupancy & 1) === 1 };
      }
    },
  },
  // MeasuredValue is 10000 log10(lux) + 1; 0 too dark to measure, 0xffff none.
  // Each paired sensor's temperature and battery, on its own endpoint.
  sensor_temperature: {
    cluster: "msTemperatureMeasurement",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const value = msg.data.measuredValue;
      if (msg.endpoint.ID > SENSOR_ENDPOINTS && value !== undefined) {
        return { [`${sensorKey(msg.endpoint)}_temperature`]: value === -32768 ? null : value / 100 };
      }
    },
  },
  sensor_battery: {
    cluster: "genPowerCfg",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const value = msg.data.batteryPercentageRemaining;
      if (msg.endpoint.ID > SENSOR_ENDPOINTS && value !== undefined) {
        return { [`${sensorKey(msg.endpoint)}_battery`]: value === 0xff ? null : value / 2 };
      }
    },
  },
  // The thermostat's own battery: a paired sensor's is its own.
  battery: {
    cluster: "genPowerCfg",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg, publish, options, meta) => {
      if (msg.endpoint.ID === THERMOSTAT) {
        return fz.battery.convert(model, msg, publish, options, meta);
      }
    },
  },
  light: {
    cluster: "msIlluminanceMeasurement",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const value = msg.data.measuredValue;
      if (msg.endpoint.ID === LIGHT && Number.isInteger(value) && value !== 0xffff) {
        return { illuminance: value === 0 ? 0 : Math.round(10 ** ((value - 1) / 10000)) };
      }
    },
  },
  outputs: {
    cluster: "genAnalogOutput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const name = byEndpoint(OUTPUTS, msg.endpoint.ID);
      if (name && msg.data.presentValue !== undefined) {
        return { [name]: Math.round(msg.data.presentValue) };
      }
    },
  },
  lock_range: {
    cluster: "genAnalogOutput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const name = byEndpoint(LOCK_RANGE, msg.endpoint.ID);
      if (name && msg.data.presentValue !== undefined) {
        return { [name]: hundredths(msg.data.presentValue) };
      }
    },
  },
  bands: {
    cluster: "genAnalogOutput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const name = byEndpoint(BANDS, msg.endpoint.ID);
      if (name && msg.data.presentValue !== undefined) {
        return { [name]: hundredths(msg.data.presentValue) };
      }
    },
  },
  temperature_lock: {
    cluster: "hvacUserInterfaceCfg",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.data.keypadLockout !== undefined) {
        return { temperature_lock: msg.data.keypadLockout ? "ON" : "OFF" };
      }
    },
  },
  heat_pump: {
    cluster: "genAnalogOutput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const value = msg.data.presentValue;
      if (value === undefined) {
        return;
      }
      if (msg.endpoint.ID === HEAT_PUMP_BALANCE) {
        return { heat_pump_balance: BALANCE_LEVELS[Math.round(value)] };
      }
      const name = byEndpoint(LOCKOUTS, msg.endpoint.ID);
      if (name) {
        return { [name]: hundredths(value) };
      }
    },
  },
  inputs: {
    cluster: "genAnalogInput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const value = msg.data.presentValue;
      if (value === undefined) {
        return;
      }
      if (msg.endpoint.ID === INPUTS.time_to_target) {
        return { time_to_target: value > 0 ? new Date(Date.now() + value * 1000).toISOString() : null };
      }
      if (msg.endpoint.ID === INPUTS.filter_runtime) {
        return { filter_runtime: Math.round(value * 10) / 10 };
      }
    },
  },
  // Outside power, from the backplate or USB: Basic's power source is mains
  // then, and battery (3) on the battery alone.
  power: {
    cluster: "genBasic",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.data.powerSource !== undefined) {
        return { external_power: (msg.data.powerSource & 0x7f) !== 3 };
      }
    },
  },
  // Basic's SerialNumber (0x000d), the serial MQTT and Matter report, for
  // Home Assistant to tell the same unit over each: endpoint 1's, as a
  // paired sensor's endpoint has its own.
  serial: {
    cluster: "genBasic",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const serial = msg.data.serialNumber ?? msg.data[SERIAL_NUMBER];
      if (msg.endpoint.ID === THERMOSTAT && typeof serial === "string" && serial) {
        return { serial_number: serial };
      }
    },
  },
  states: {
    cluster: "genBinaryInput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      if (msg.endpoint.ID === TEMPERATURE_SOURCE && msg.data.presentValue !== undefined) {
        if (sensorMenus.get(msg.device)?.source === undefined) {
          return { temperature_source: msg.data.presentValue ? "external" : "backplate" };
        }
        return;
      }
      const name = byEndpoint(STATES, msg.endpoint.ID);
      if (name && msg.data.presentValue !== undefined) {
        return { [name]: Boolean(msg.data.presentValue) };
      }
    },
  },
  switches: {
    cluster: "genBinaryOutput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const name = byEndpoint(SWITCHES, msg.endpoint.ID);
      if (name && msg.data.presentValue !== undefined) {
        return { [name]: msg.data.presentValue ? "ON" : "OFF" };
      }
    },
  },
  // The running boost's length, minutes; 0 is none.
  hot_water_boost: {
    cluster: "genAnalogOutput",
    type: ["attributeReport", "readResponse"],
    convert: (model, msg) => {
      const minutes = msg.data.presentValue;
      if (msg.endpoint.ID === HOT_WATER_BOOST && Number.isInteger(minutes) && minutes >= 0) {
        return { hot_water_boost: minutes };
      }
    },
  },
};

/** Whole boost minutes; the legacy off command remains an alias for zero. */
function boostMinutes(value) {
  if (typeof value === "string") {
    value = value.trim();
    if (value.toLowerCase() === "off") return 0;
    if (/^\d+$/.test(value)) value = Number(value);
  }
  if (!Number.isInteger(value) || value < 0 || value > HOT_WATER_BOOST_MAX_MINUTES) {
    throw new Error(`hot_water_boost: expected whole minutes 0-${HOT_WATER_BOOST_MAX_MINUTES}, got '${value}'`);
  }
  return value;
}

async function setWeeklySchedule(entity, payload, options) {
  const reply = await entity.command("hvacThermostat", "setWeeklySchedule", payload, options);
  if (reply?.statusCode) {
    throw new Error(`Set Weekly Schedule refused (ZCL status 0x${reply.statusCode.toString(16)})`);
  }
}

// Zigbee2MQTT calls a converter once a message, for the first of its keys
// there: the keys of `keys` the message sets, with their values.
const given = (keys, key, value, meta) =>
  keys
    .filter((name) => name === key || meta.message?.[name] !== undefined)
    .map((name) => [name, name === key ? value : meta.message[name]]);

const set = {
  backplate_temperature_offset: {
    key: ["backplate_temperature_offset"],
    convertSet: async (entity, key, value) => {
      const tenths = Math.round(Number(value) * 10);
      await entity.write("hvacThermostat", { [OFFSET]: tenths });
      return { state: { backplate_temperature_offset: tenths / 10 } };
    },
    convertGet: async (entity) => {
      await entity.read("hvacThermostat", [OFFSET]);
    },
  },
  paired_sensor: {
    key: ["paired_sensor"],
    convertSet: async (entity, key, value, meta) => {
      const endpoint = meta.device.getEndpoint(PAIRED_SENSOR_ENDPOINT);
      await endpoint.write(PAIRED_SENSORS, { 0: { type: STRING, value } }, { manufacturerCode: NEST_LABS });
      await endpoint.read(PAIRED_SENSORS, [0], { manufacturerCode: NEST_LABS });
    },
    convertGet: async (entity, key, meta) => readSensorMenu(meta.device.getEndpoint(PAIRED_SENSOR_ENDPOINT)),
  },
  preset: {
    key: ["preset"],
    convertSet: async (entity, key, value) => {
      if (!["eco", "none"].includes(value)) {
        throw new Error("preset: expected eco or none");
      }
      const current = await entity.read("hvacThermostat", ["programingOperMode"]);
      if (!Number.isInteger(current.programingOperMode)) {
        throw new Error("preset: programming mode unavailable");
      }
      const mode = (current.programingOperMode & ~ECONOMY) | (value === "eco" ? ECONOMY : 0);
      if (mode !== current.programingOperMode) {
        await entity.write("hvacThermostat", { programingOperMode: mode });
      }
      return { state: { preset: value } };
    },
    convertGet: async (entity) => {
      await entity.read("hvacThermostat", ["programingOperMode"]);
    },
  },
  schedule_enabled: {
    key: ["schedule_enabled"],
    convertSet: async (entity, key, value) => {
      if (!["ON", "OFF"].includes(value)) {
        throw new Error("schedule_enabled: expected ON or OFF");
      }
      const current = await entity.read("hvacThermostat", ["programingOperMode"]);
      if (!Number.isInteger(current.programingOperMode)) {
        throw new Error("schedule_enabled: programming mode unavailable");
      }
      const mode = (current.programingOperMode & ~SCHEDULE) | (value === "ON" ? SCHEDULE : 0);
      await entity.write("hvacThermostat", { programingOperMode: mode });
      return { state: { schedule_enabled: value } };
    },
    convertGet: async (entity) => {
      await entity.read("hvacThermostat", ["programingOperMode"]);
    },
  },
  hold_until: {
    key: ["hold_until"],
    convertGet: async (entity) => {
      await entity.read("hvacThermostat", [HOLD_EXPIRY], { manufacturerCode: NEST_LABS });
    },
  },
  setpoint_change: {
    key: Object.keys(SETPOINT_CHANGE),
    convertGet: async (entity, key) => {
      await entity.read("hvacThermostat", [SETPOINT_CHANGE[key]]);
    },
  },
  hold: {
    key: ["hold", "hold_duration"],
    convertSet: async (entity, key, value) => {
      if (key === "hold") {
        if (!["ON", "OFF"].includes(value)) {
          throw new Error("hold: expected ON or OFF");
        }
        await entity.write("hvacThermostat", { tempSetpointHold: value === "ON" ? 1 : 0 });
      } else {
        if (!Number.isInteger(value) || value < 1 || value > 1440) {
          throw new Error("hold_duration: expected 1-1440 minutes");
        }
        await entity.write("hvacThermostat", { tempSetpointHoldDuration: value });
      }
      return { state: { [key]: value } };
    },
    convertGet: async (entity, key) => {
      await entity.read("hvacThermostat", [key === "hold" ? "tempSetpointHold" : "tempSetpointHoldDuration"]);
    },
  },
  outputs: {
    key: Object.keys(OUTPUTS),
    convertSet: async (entity, key, value, meta) => {
      const state = {};
      for (const [name, number] of given(Object.keys(OUTPUTS), key, value, meta)) {
        await meta.device.getEndpoint(OUTPUTS[name]).write("genAnalogOutput", { presentValue: Number(number) });
        state[name] = Number(number);
      }
      return { state };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(OUTPUTS[key]).read("genAnalogOutput", ["presentValue"]);
    },
  },
  heat_pump: {
    key: [...Object.keys(LOCKOUTS), "heat_pump_balance"],
    convertSet: async (entity, key, value, meta) => {
      const state = {};
      for (const [name, wanted] of given([...Object.keys(LOCKOUTS), "heat_pump_balance"], key, value, meta)) {
        const balance = name === "heat_pump_balance";
        const presentValue = balance ? BALANCE_LEVELS.indexOf(wanted) : Number(wanted);
        if (balance ? presentValue < 0 : !Number.isFinite(presentValue)) {
          throw new Error(`${name}: expected ${balance ? BALANCE_LEVELS.join(", ") : "a temperature, °C"}`);
        }
        await meta.device
          .getEndpoint(balance ? HEAT_PUMP_BALANCE : LOCKOUTS[name])
          .write("genAnalogOutput", { presentValue });
        state[name] = balance ? wanted : presentValue;
      }
      return { state };
    },
    convertGet: async (entity, key, meta) => {
      const id = key === "heat_pump_balance" ? HEAT_PUMP_BALANCE : LOCKOUTS[key];
      await meta.device.getEndpoint(id).read("genAnalogOutput", ["presentValue"]);
    },
  },
  temperature_lock: {
    key: ["temperature_lock"],
    convertSet: async (entity, key, value, meta) => {
      const requested = String(value).toUpperCase();
      if (!["ON", "OFF"].includes(requested)) {
        throw new Error(`temperature_lock: expected ON or OFF, got '${value}'`);
      }
      // Refused while no PIN is set.
      await meta.device
        .getEndpoint(THERMOSTAT)
        .write("hvacUserInterfaceCfg", { keypadLockout: requested === "ON" ? 1 : 0 });
      return { state: { temperature_lock: requested } };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(THERMOSTAT).read("hvacUserInterfaceCfg", ["keypadLockout"]);
    },
  },
  temperature_lock_range: {
    key: Object.keys(LOCK_RANGE),
    convertSet: async (entity, key, value, meta) => {
      // Both bounds may come in one message, which reaches this converter
      // once: write each given.
      const given = Object.keys(LOCK_RANGE).filter((name) => name === key || meta.message?.[name] !== undefined);
      const values = {};
      for (const name of given) {
        const temperature = Number(name === key ? value : meta.message[name]);
        if (!Number.isFinite(temperature)) {
          throw new Error(`${name}: expected a temperature, °C`);
        }
        // The unit keeps half degrees.
        values[name] = Math.round(temperature * 2) / 2;
      }
      // The unit refuses a low above its high: the high moves first then.
      const high = meta.state?.temperature_lock_high;
      if (given.length === 2 && typeof high === "number" && values.temperature_lock_low >= high) {
        given.reverse();
      }
      for (const name of given) {
        await meta.device.getEndpoint(LOCK_RANGE[name]).write("genAnalogOutput", { presentValue: values[name] });
      }
      return { state: values };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(LOCK_RANGE[key]).read("genAnalogOutput", ["presentValue"]);
    },
  },
  bands: {
    key: Object.keys(BANDS),
    // Every band the message sets, in hundredths, as the unit keeps them.
    convertSet: async (entity, key, value, meta) => {
      const state = {};
      for (const [name, wanted] of given(Object.keys(BANDS), key, value, meta)) {
        const band = hundredths(Number(wanted));
        if (!Number.isFinite(band)) {
          throw new Error(`${name}: expected a band, °C`);
        }
        state[name] = band;
      }
      for (const name of Object.keys(state)) {
        await meta.device.getEndpoint(BANDS[name]).write("genAnalogOutput", { presentValue: state[name] });
      }
      return { state };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(BANDS[key]).read("genAnalogOutput", ["presentValue"]);
    },
  },
  temperature_lock_pin: {
    key: ["temperature_lock_pin"],
    convertSet: async (entity, key, value, meta) => {
      const pin = String(value);
      if (!/^\d{4}$/.test(pin)) {
        throw new Error("temperature_lock_pin: expected four digits");
      }
      await meta.device
        .getEndpoint(THERMOSTAT)
        .write(LOCK, { 0: { value: pin, type: STRING } }, { manufacturerCode: NEST_LABS });
    },
  },
  clear_schedule: {
    key: ["clear_schedule"],
    convertSet: async (entity) => {
      await entity.command("hvacThermostat", "clearWeeklySchedule", {});
    },
  },
  wake_screen: {
    key: ["wake_screen"],
    convertSet: async (entity) => {
      await entity.command("genIdentify", "identify", { identifytime: 5 });
    },
  },
  weekly_schedule: {
    key: ["weekly_schedule"],
    convertSet: async (entity, key, value, meta) => {
      // The stock converter builds the standard Z2M payload, one group of days per command.
      const target = Object.create(entity);
      target.command = (_cluster, _command, payload, options) => setWeeklySchedule(entity, payload, options);
      await tz.thermostat_weekly_schedule.convertSet(target, key, value, meta);
      await readDays(entity, 0x7f);
    },
    convertGet: (entity) => readDays(entity, 0x7f).then(() => undefined),
  },
  heating_times: {
    key: ["heating_times"],
    // Send the setpoint mask for the last week read so a mode change can refuse a stale edit.
    convertSet: async (entity, key, value, meta) => {
      // Every day checked before the first is sent.
      const mode = meta.state?.heating_times?.mode;
      const mask =
        mode === "heat" ? HEAT_SETPOINTS : mode === "cool" ? COOL_SETPOINTS : HEAT_SETPOINTS | COOL_SETPOINTS;
      // The thermostat reports its mode before it switches schedules, and a
      // range's mask passes on a heat or cool schedule: an edit of the week
      // read for another mode waits for the mode's own.
      const running = { heat: "heat", emergency_heating: "heat", cool: "cool", auto: "range" }[meta.state?.system_mode];
      if (mode && running && running !== mode) {
        await readDays(entity, 0x7f).catch((error) => logger.debug(`Weekly schedule read: ${error}`, "zhc:nest"));
        throw new Error(
          `heating_times: the schedule read is the ${mode} one and the thermostat is in ${running}: try again once its schedule is read`,
        );
      }
      const named = Object.entries(value ?? {}).map(([name, points]) => {
        if (!WEEK.includes(name) || !Array.isArray(points) || points.length > 10) {
          throw new Error(`heating_times: ${name}: expected a day mon-sun of at most 10 setpoints`);
        }
        // A temp (heat or cool schedule), or a range schedule's low and high:
        // the shape of the schedule last read, which the unit takes alone.
        const transitions = points.map(({ time, temp, low, high } = {}) => {
          const match = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(time ?? "");
          const range = low !== undefined || high !== undefined;
          if (mode && range !== (mode === "range")) {
            throw new Error(
              `heating_times: ${name}: the schedule is ${mode}: ${mode === "range" ? "a low and a high" : "a temp"} for each setpoint`,
            );
          }
          const values = range ? [number(low), number(high)] : [number(temp), number(temp)];
          if (!match || values.some((v) => v === undefined)) {
            throw new Error(`heating_times: ${name}: each setpoint needs a time HH:MM and a temp, or a low and a high`);
          }
          const [heatSetpoint, coolSetpoint] = values.map((v) => Math.round(v * 100));
          // A setpoint the day holds goes back as it is, outside the limits too.
          const echoed = (heatingWeeks.get(entity)?.days[name] ?? []).some(
            (p) =>
              p.time === time &&
              Math.round((p.low ?? p.temp) * 100) === heatSetpoint &&
              Math.round((p.high ?? p.temp) * 100) === coolSetpoint,
          );
          for (const [v, setpoint] of [
            [values[0], heatSetpoint],
            [values[1], coolSetpoint],
          ]) {
            if (!echoed && (setpoint < 900 || setpoint > 3200)) {
              throw new Error(`heating_times: ${name}: ${v} °C outside 9-32 °C`);
            }
          }
          if (range && coolSetpoint - heatSetpoint < 150) {
            throw new Error(`heating_times: ${name}: ${low}-${high} °C: the high must be 1.5 °C or more above the low`);
          }
          return {
            transitionTime: Number(match[1]) * 60 + Number(match[2]),
            ...(mask & HEAT_SETPOINTS ? { heatSetpoint } : {}),
            ...(mask & COOL_SETPOINTS ? { coolSetpoint } : {}),
          };
        });
        const times = transitions.map((t) => t.transitionTime);
        if (new Set(times).size !== times.length) {
          throw new Error(`heating_times: ${name}: two setpoints at one time`);
        }
        return [name, transitions];
      });
      // A week is emptied at once: a day at a time, the unit keeps the target it
      // holds at midnight on days without setpoints.
      const emptied = named.length === WEEK.length && named.every(([, transitions]) => !transitions.length);
      const frames = emptied ? [[0x7f, []]] : named.map(([name, points]) => [dayBit(WEEK.indexOf(name)), points]);
      for (const [dayofweek, transitions] of frames) {
        await setWeeklySchedule(entity, { numoftrans: transitions.length, dayofweek, mode: mask, transitions });
      }
      const written = new Set(named.map(([name]) => name));
      for (const [index, name] of WEEK.entries()) {
        if (written.has(name) || !heatingWeeks.get(entity)?.days[name]) {
          await readDays(entity, dayBit(index));
        }
      }
    },
    convertGet: async (entity) => {
      for (let index = 0; index < WEEK.length; index++) {
        await readDays(entity, dayBit(index));
      }
    },
  },
  hot_water_times: {
    key: ["hot_water_times"],
    convertSet: async (entity, key, value, meta) => {
      const endpoint = meta.device.getEndpoint(THERMOSTAT);
      const named = Object.entries(value ?? {});
      const hhmm = /^([01]\d|2[0-3]):([0-5]\d)$/;
      const days = {};
      for (const [name, periods] of named) {
        if (!WEEK.includes(name) || !Array.isArray(periods) || periods.length > 6) {
          throw new Error(`hot_water_times: ${name}: expected a day mon-sun of at most 6 periods`);
        }
        if (periods.some((p) => !hhmm.test(p?.on ?? "") || !hhmm.test(p?.off ?? "") || p.on === p.off)) {
          throw new Error(`hot_water_times: ${name}: each period needs an on and a different off, HH:MM`);
        }
        days[WEEK.indexOf(name)] = periods.map((p) => `${p.on}-${p.off}`).join(",");
      }
      // A day a frame (a day can fill one). The unit checks each day against
      // the whole week, so several days named are cleared first: a period
      // moving across midnight never meets the one it replaces. If one is
      // refused, restore the values read from the unit before clearing it.
      const write = (id, value) =>
        endpoint.write(HOT_WATER, { [id]: { value, type: STRING } }, { manufacturerCode: NEST_LABS });
      const replace = async (week) => {
        const ids = Object.keys(week);
        if (ids.length > 1) {
          for (const id of ids) {
            await write(id, "");
          }
        }
        for (const id of ids) {
          if (week[id] || ids.length === 1) {
            await write(id, week[id]);
          }
        }
      };
      const ids = Object.keys(days);
      const before = {};
      if (ids.length > 1) {
        for (const id of ids) {
          const values = await endpoint.read(HOT_WATER, [Number(id)], { manufacturerCode: NEST_LABS });
          if (typeof values[id] !== "string") {
            throw new Error(`hot_water_times: no schedule for ${WEEK[id]}`);
          }
          before[id] = values[id];
        }
      }
      try {
        await replace(days);
      } catch (error) {
        if (ids.length > 1) {
          await replace(before);
        }
        throw error;
      } finally {
        for (const [id, name] of WEEK.entries()) {
          if (Object.hasOwn(days, id) || !hotWaterWeeks.get(endpoint)?.days[name]) {
            await endpoint.read(HOT_WATER, [id], { manufacturerCode: NEST_LABS });
          }
        }
      }
    },
    convertGet: async (entity, key, meta) => {
      const endpoint = meta.device.getEndpoint(THERMOSTAT);
      for (let id = 0; id < WEEK.length; id++) {
        await endpoint.read(HOT_WATER, [id], { manufacturerCode: NEST_LABS });
      }
    },
  },
  filter_reset: {
    key: ["filter_reset"],
    convertSet: async (entity, key, value, meta) => {
      await meta.device.getEndpoint(INPUTS.filter_runtime).write("genAnalogInput", { presentValue: 0 });
      return { state: { filter_runtime: 0 } };
    },
  },
  theme_install: {
    key: ["theme_install", "theme_install_inventory"],
    convertSet: async (entity, key, value, meta) => {
      if (key !== "theme_install") throw new Error("theme_install_inventory is read-only");
      const endpoint = meta.device.getEndpoint(THERMOSTAT);
      if (!endpoint?.supportsInputCluster(THEME_INSTALL)) throw new Error("theme installer unavailable");
      // The inventory has no error reply: asked for during another request, it
      // is read after that one, once however often it is asked for meanwhile.
      if (value?.op === "inventory" && themeBusy.has(endpoint)) {
        if (inventoryWaiting.has(endpoint)) return;
        inventoryWaiting.add(endpoint);
        const deadline = Date.now() + THEME_TIMEOUT;
        while (themeBusy.has(endpoint) && Date.now() < deadline) await delay(100);
        inventoryWaiting.delete(endpoint);
      }
      let state;
      // Zigbee2MQTT merges state updates with its cached state. Correlate
      // status with this individual MQTT request as well as the persisted job.
      const correlation = typeof value?.request_id === "string" ? { request_id: value.request_id } : {};
      try {
        const response = await themeRpc(endpoint, value);
        if (value.op === "inventory") {
          if (response.protocol !== 1) throw new Error("unsupported theme installer protocol");
          // Zigbee2MQTT merges this into the inventory before it, which keeps
          // a failure the thermostat has dropped unless it is sent as null.
          const inventory = { last_failure: null, ...response, chunk_size: THEME_CHUNK_SIZE };
          state = { theme_install_protocol: 1, theme_install_inventory: inventory };
        } else {
          if (response.job !== value.job || typeof response.state !== "string")
            throw new Error("mismatched theme response");
          state = { theme_install_status: { ...response, ...correlation } };
        }
      } catch (error) {
        if (value?.op === "inventory" || typeof value?.job !== "string") throw error;
        state = {
          theme_install_status: {
            job: value.job,
            state: "error",
            error: String(error.message ?? error),
            ...correlation,
          },
        };
      }
      // These are actual device responses, not optimistic predictions. Give
      // them to Zigbee2MQTT's publisher even when optimistic state is off.
      await meta.publish(state);
    },
    convertGet: async (entity, key, meta) => {
      if (key !== "theme_install_inventory") throw new Error("get theme_install_inventory instead");
      await set.theme_install.convertSet(entity, "theme_install", { op: "inventory" }, meta);
    },
  },
  weather: {
    key: ["outdoor_temperature", "outdoor_humidity", "weather"],
    // Zigbee2MQTT calls a converter once a message, for the first of its
    // keys in it: all three are taken from the message here.
    convertSet: async (entity, key, value, meta) => {
      const endpoint = meta.device.getEndpoint(THERMOSTAT);
      const message = meta.message;
      const readings = {};
      if (message.outdoor_temperature !== undefined) {
        readings[OUTDOOR_TEMPERATURE] = int16(message.outdoor_temperature);
      }
      if (message.outdoor_humidity !== undefined) {
        readings[OUTDOOR_HUMIDITY] = uint8(message.outdoor_humidity);
      }
      await writeWeather(endpoint, readings);
      const weather = message.weather;
      if (weather === undefined) {
        return;
      }
      if (typeof weather !== "object" || weather === null) {
        throw new Error(`weather: expected Home Assistant's weather as an object, got '${weather}'`);
      }
      const condition = typeof weather.condition === "string" ? weather.condition.slice(0, 32) : "";
      await writeWeather(endpoint, {
        [CONDITION]: { type: STRING, value: condition },
        [NEXT_RISING]: utc(weather.next_rising),
        [NEXT_SETTING]: utc(weather.next_setting),
      });
      await writeWeather(endpoint, forecast(HOURLY, HOURS, Array.isArray(weather.hourly) ? weather.hourly : [], false));
      await writeWeather(
        endpoint,
        forecast(DAILY, DAYS, days(Array.isArray(weather.daily) ? weather.daily : []), true),
      );
    },
  },
  external_temperature: {
    key: ["external_temperature"],
    convertSet: async (entity, key, value, meta) => {
      await writeWeather(meta.device.getEndpoint(THERMOSTAT), { [EXTERNAL_TEMPERATURE]: int16(value) });
      return { state: { external_temperature: value } };
    },
  },
  motion: {
    key: ["motion"],
    convertSet: async (entity, key, value, meta) => {
      await writeWeather(meta.device.getEndpoint(THERMOSTAT), { [MOTION]: { type: BOOLEAN, value: 1 } });
    },
  },
  time_zone: {
    key: ["time_zone"],
    convertSet: async (entity, key, value, meta) => {
      const zone = String(value).trim();
      await writeWeather(meta.device.getEndpoint(THERMOSTAT), { [TIME_ZONE]: { type: STRING, value: zone } });
      return { state: { time_zone: zone } };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(THERMOSTAT).read(WEATHER, [TIME_ZONE], { manufacturerCode: NEST_LABS });
    },
  },
  // Written by unfr0zen's Home Assistant integration, so it is no entity.
  remote_status: {
    key: ["remote_status"],
    convertSet: async (entity, key, value, meta) => {
      const status = REMOTE_STATUSES.indexOf(value);
      if (status < 0) throw new Error(`remote_status: expected one of ${REMOTE_STATUSES.join(", ")}, got '${value}'`);
      await writeWeather(meta.device.getEndpoint(THERMOSTAT), { [REMOTE_STATUS]: { type: ENUM8, value: status } });
      return { state: { remote_status: value } };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(THERMOSTAT).read(WEATHER, [REMOTE_STATUS], { manufacturerCode: NEST_LABS });
    },
  },
  switches: {
    key: Object.keys(SWITCHES),
    convertSet: async (entity, key, value, meta) => {
      const state = {};
      for (const [name, wanted] of given(Object.keys(SWITCHES), key, value, meta)) {
        const requested = String(wanted).toUpperCase();
        if (!["ON", "OFF", "TOGGLE"].includes(requested)) {
          throw new Error(`${name}: expected ON, OFF or TOGGLE, got '${wanted}'`);
        }
        const on = requested === "TOGGLE" ? meta.state[name] !== "ON" : requested === "ON";
        await meta.device.getEndpoint(SWITCHES[name]).write("genBinaryOutput", { presentValue: on });
        state[name] = on ? "ON" : "OFF";
      }
      return { state };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(SWITCHES[key]).read("genBinaryOutput", ["presentValue"]);
    },
  },
  hot_water_boost: {
    key: ["hot_water_boost"],
    convertSet: async (entity, key, value, meta) => {
      const minutes = boostMinutes(value);
      await meta.device.getEndpoint(HOT_WATER_BOOST).write("genAnalogOutput", { presentValue: minutes });
      return { state: { hot_water_boost: minutes } };
    },
    convertGet: async (entity, key, meta) => {
      await meta.device.getEndpoint(HOT_WATER_BOOST).read("genAnalogOutput", ["presentValue"]);
    },
  },
};

/** The paired sensors' endpoints. */
function sensorEndpoints(device) {
  if (isDummyDevice(device)) {
    return [];
  }
  return device.endpoints.filter(
    (endpoint) =>
      endpoint.ID > SENSOR_ENDPOINTS && endpoint.ID <= 240 && endpoint.supportsInputCluster("msTemperatureMeasurement"),
  );
}

/** A paired sensor's state keys start with this. */
const sensorKey = (endpoint) => `sensor_${endpoint.ID - SENSOR_ENDPOINTS}`;

/** Whether the unit has an endpoint, or a cluster on it (all, for the docs' dummy device). */
function has(device, id, cluster) {
  if (isDummyDevice(device)) {
    return true;
  }
  const endpoint = device.getEndpoint(id);
  return Boolean(endpoint) && (!cluster || endpoint.supportsInputCluster(cluster));
}

// The picture Zigbee2MQTT's frontend shows: the unit heating, on client-ng's
// classic face (200x200 WebP).
const PICTURE =
  "data:image/webp;base64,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";

// Firmware without the serial refuses the attribute.
async function readSerial(endpoint) {
  await endpoint.read("genBasic", [SERIAL_NUMBER]).catch((error) => logger.debug(`Serial read: ${error}`, "zhc:nest"));
}

const definition = {
  zigbeeModel: ["Nest Learning Thermostat"],
  model: "Nest Learning Thermostat (3rd gen, unfr0zen)",
  vendor: "Google Nest",
  description: "Nest Learning Thermostat, 3rd generation, freed by unfr0zen (nestlocal)",
  icon: PICTURE,
  // unfr0zen's updates, from the index each release publishes
  // (unfr0zen-zigbee-ota.json, for zigbee_ota_override_index_location).
  ota: true,
  fromZigbee: [
    fz.thermostat,
    fz.fan,
    fz.humidity,
    nest.battery,
    fz.hvac_user_interface,
    nest.preset,
    nest.hold,
    nest.setpoint_change,
    nest.schedule_mode,
    nest.heating_times,
    nest.hot_water_times,
    nest.theme_install_protocol,
    nest.running,
    nest.backplate,
    nest.motion,
    nest.light,
    nest.sensor_temperature,
    nest.sensor_battery,
    nest.backplate_temperature_offset,
    nest.paired_sensor,
    nest.time_zone,
    nest.remote_status,
    nest.outputs,
    nest.heat_pump,
    nest.lock_range,
    nest.bands,
    nest.temperature_lock,
    nest.inputs,
    nest.states,
    nest.switches,
    nest.hot_water_boost,
    nest.power,
    nest.serial,
  ],
  toZigbee: [
    tz.thermostat_occupied_heating_setpoint,
    tz.thermostat_occupied_cooling_setpoint,
    tz.thermostat_unoccupied_heating_setpoint,
    tz.thermostat_unoccupied_cooling_setpoint,
    tz.thermostat_system_mode,
    tz.thermostat_local_temperature,
    tz.thermostat_running_state,
    tz.fan_mode,
    tz.thermostat_temperature_display_mode,
    set.backplate_temperature_offset,
    set.preset,
    set.paired_sensor,
    set.schedule_enabled,
    set.hold,
    set.hold_until,
    set.setpoint_change,
    set.outputs,
    set.heat_pump,
    set.temperature_lock,
    set.temperature_lock_range,
    set.bands,
    set.temperature_lock_pin,
    set.clear_schedule,
    set.heating_times,
    set.weekly_schedule,
    set.hot_water_times,
    set.filter_reset,
    set.wake_screen,
    set.switches,
    set.hot_water_boost,
    set.weather,
    set.theme_install,
    set.external_temperature,
    set.motion,
    set.time_zone,
    set.remote_status,
  ],
  exposes: (device) => {
    // What the unit's wiring can do: cooling only (0), heating only (2), both.
    const sequence = isDummyDevice(device)
      ? 4
      : device.getEndpoint(THERMOSTAT)?.getClusterAttributeValue("hvacThermostat", "ctrlSeqeOfOper");
    const [canHeat, canCool] = [sequence !== 0, sequence !== 2];
    const modes = [
      "off",
      ...(canHeat ? ["heat"] : []),
      ...(canCool ? ["cool"] : []),
      ...(canHeat && canCool ? ["auto"] : []),
      ...(has(device, SWITCHES.emergency_heat_mode) ? ["emergency_heating"] : []),
    ];
    const climate = e
      .climate()
      .withLocalTemperature()
      .withSetpoint("occupied_heating_setpoint", 9, 32, 0.5)
      .withSetpoint("occupied_cooling_setpoint", 9, 32, 0.5)
      .withSystemMode(modes)
      .withWeeklySchedule([...(canHeat ? ["heat"] : []), ...(canCool ? ["cool"] : [])])
      .withRunningState(["idle", "heat", "cool", "fan_only"])
      .withPreset(["none", "eco"], "Eco: the eco temperatures apply");
    if (has(device, THERMOSTAT, "hvacFanCtrl")) {
      climate.withFanMode(["on", "auto"]);
    }
    const result = [
      climate,
      e.humidity(),
      e.battery(),
      e
        .binary("external_power", ea.STATE, true, false)
        .withLabel("External power")
        .withCategory("diagnostic")
        .withDescription("Outside power, from the backplate or USB; off on the battery alone"),
      e.battery_voltage().withLabel("Battery voltage").withHomeAssistant({ name: "Battery voltage" }),
      e.binary("occupancy", ea.STATE, true, false).withDescription("Motion at the thermostat in the last 15 minutes"),
      e
        .enum("temperature_display_mode", ea.ALL, ["celsius", "fahrenheit"])
        .withLabel("Temperature scale")
        .withCategory("config")
        .withDescription("The screen's units"),
      e
        .numeric("backplate_temperature", ea.STATE)
        .withUnit("°C")
        .withCategory("diagnostic")
        .withHomeAssistant({ deviceClass: "temperature", name: "Backplate temperature" })
        .withDescription("Temperature at the backplate"),
    ];
    if (has(device, LIGHT, "msIlluminanceMeasurement")) {
      result.push(
        e
          .numeric("illuminance", ea.STATE)
          .withUnit("lx")
          .withLabel("Illuminance")
          .withHomeAssistant({ deviceClass: "illuminance", name: "Illuminance" })
          .withDescription("Light at the thermostat, the brightest of its last five-minute reading"),
      );
    }
    const running = {
      heating: [canHeat, "Heating", "heat"],
      cooling: [canCool, "Cooling", "cold"],
      fan_running: [has(device, THERMOSTAT, "hvacFanCtrl"), "Fan", "running"],
    };
    for (const [name, [present, label, deviceClass]] of Object.entries(running)) {
      if (present) {
        result.push(
          e
            .binary(name, ea.STATE, true, false)
            .withLabel(label)
            .withHomeAssistant({ deviceClass, name: label })
            .withDescription(`${label} runs`),
        );
      }
    }
    if (canHeat) {
      result.push(
        e
          .numeric("unoccupied_heating_setpoint", ea.ALL)
          .withLabel("Eco heat temperature")
          .withUnit("°C")
          .withValueMin(4.5)
          .withValueMax(21)
          .withValueStep(0.5)
          .withCategory("config")
          .withDescription("Eco heats to this"),
      );
    }
    if (canCool) {
      result.push(
        e
          .numeric("unoccupied_cooling_setpoint", ea.ALL)
          .withLabel("Eco cool temperature")
          .withUnit("°C")
          .withValueMin(24)
          .withValueMax(32)
          .withValueStep(0.5)
          .withCategory("config")
          .withDescription("Eco cools to this"),
      );
    }
    const sensors = sensorMenus.get(device)?.slots.filter(Boolean) ?? [];
    if (sensors.length >= 2) {
      result.push(e.enum("paired_sensor", ea.ALL, sensors).withLabel("Temperature sensor"));
    }
    const reportsSource = sensorMenus.get(device)?.source !== undefined;
    if (reportsSource || has(device, TEMPERATURE_SOURCE)) {
      result.push(
        e
          .enum("temperature_source", ea.STATE, reportsSource ? temperatureSources : ["backplate", "external"])
          .withLabel("Temperature source")
          .withCategory("diagnostic")
          .withDescription("Which sensor regulates"),
      );
    }
    if (takesOffset(device)) result.push(backplateOffset());
    if (has(device, OUTPUTS.fan_timer_duration)) {
      result.push(
        e
          .numeric("fan_timer_duration", ea.ALL)
          .withUnit("min")
          .withValueMin(15)
          .withValueMax(1440)
          .withValueStep(15)
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:fan-clock" })
          .withDescription("How long the fan runs when turned on"),
      );
    }
    if (has(device, OUTPUTS.fan_schedule_minutes)) {
      result.push(
        e
          .numeric("fan_schedule_minutes", ea.ALL)
          .withLabel("Fan schedule run time")
          .withUnit("min/h")
          .withValueMin(15)
          .withValueMax(60)
          .withValueStep(15)
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:fan-clock" })
          .withDescription("Minutes of each hour the fan runs on its schedule (60: always)"),
      );
      for (const [name, label, when] of [
        ["fan_schedule_start", "Fan schedule start", "starts"],
        ["fan_schedule_end", "Fan schedule end", "stops"],
      ]) {
        result.push(
          e
            .numeric(name, ea.ALL)
            .withLabel(label)
            .withUnit("h")
            .withValueMin(0)
            .withValueMax(23)
            .withValueStep(1)
            .withCategory("config")
            .withHomeAssistant({ icon: "mdi:clock-outline" })
            .withDescription(`Hour of the day the fan schedule ${when}; the same start and end: all day`),
        );
      }
    }
    if (has(device, OUTPUTS.screen_timeout)) {
      result.push(
        e
          .numeric("screen_timeout", ea.ALL)
          .withLabel("Screen timeout")
          .withUnit("s")
          .withValueMin(10)
          .withValueMax(600)
          .withValueStep(5)
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:monitor" })
          .withDescription("How long the screen stays lit after the last touch"),
      );
    }
    if (has(device, OUTPUTS.screen_brightness)) {
      result.push(
        e
          .numeric("screen_brightness", ea.ALL)
          .withLabel("Screen brightness")
          .withUnit("%")
          .withValueMin(0)
          .withValueMax(100)
          .withValueStep(1)
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:brightness-6" })
          .withDescription("The screen's brightness; setting it turns screen_brightness_auto off"),
      );
    }
    if (has(device, OUTPUTS.target_humidity)) {
      result.push(
        e
          .numeric("target_humidity", ea.ALL)
          .withUnit("%")
          .withValueMin(10)
          .withValueMax(60)
          .withValueStep(5)
          .withCategory("config")
          .withDescription("Humidity the (de)humidifier aims for"),
      );
    }
    // None is the only payload a timestamp sensor takes for no value: the
    // text expose's own template turns null into '', which it logs as invalid.
    result.push(
      e
        .text("time_to_target", ea.STATE)
        .withLabel("Time to temperature")
        .withHomeAssistant({
          deviceClass: "timestamp",
          name: "Time to temperature",
          valueTemplate: "{{ value_json.time_to_target | default('None', true) }}",
        })
        .withDescription("When the target is reached"),
    );
    if (has(device, INPUTS.filter_runtime)) {
      result.push(
        e
          .numeric("filter_runtime", ea.STATE)
          .withUnit("h")
          .withCategory("diagnostic")
          .withLabel("Filter runtime")
          .withHomeAssistant({ deviceClass: "duration", name: "Filter runtime" })
          .withDescription("How long the air filter has run"),
      );
      result.push(
        e
          .enum("filter_reset", ea.SET, ["reset"])
          .withLabel("Reset filter")
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:air-filter" })
          .withDescription("The air filter was changed: zeroes its runtime and clears the reminder"),
      );
    }
    for (const [name, id] of Object.entries(STATES)) {
      if (has(device, id)) {
        const [label, homeassistant, description] = STATE_LABELS[name];
        result.push(
          e
            .binary(name, ea.STATE, true, false)
            .withLabel(label)
            .withHomeAssistant(homeassistant)
            .withDescription(description),
        );
      }
    }
    result.push(
      e
        .enum("wake_screen", ea.SET, ["wake"])
        .withLabel("Wake screen")
        .withHomeAssistant({ icon: "mdi:gesture-tap-button" })
        .withDescription("Lights the display, as a press does"),
    );
    result.push(
      e
        .enum("motion", ea.SET, ["detected"])
        .withLabel("Motion")
        .withHomeAssistant({ icon: "mdi:motion-sensor" })
        .withDescription("Motion seen elsewhere, taken as the unit's own motion sensor's"),
    );
    result.push(
      e
        .text("time_zone", ea.ALL)
        .withLabel("Time zone")
        .withCategory("config")
        .withHomeAssistant({ icon: "mdi:map-clock" })
        .withDescription("The unit's time zone, a tz database name such as America/New_York"),
    );
    result.push(
      e
        .enum("clear_schedule", ea.SET, ["clear"])
        .withLabel("Clear Nest schedule")
        .withCategory("config")
        .withHomeAssistant({ icon: "mdi:calendar-remove" })
        .withDescription("Empties the schedule and turns Auto-Schedule off: Home Assistant schedules"),
    );
    result.push(
      e
        .binary("schedule_enabled", ea.ALL, "ON", "OFF")
        .withLabel("Schedule enabled")
        .withDescription("Run the saved schedule; off pauses it without deleting its setpoints"),
      e
        .binary("hold", ea.ALL, "ON", "OFF")
        .withLabel("Hold")
        .withDescription("Hold the current temperature for the hold duration; off resumes the saved schedule now"),
      e
        .numeric("hold_duration", ea.ALL)
        .withLabel("Hold duration")
        .withUnit("min")
        .withValueMin(1)
        .withValueMax(1440)
        .withValueStep(1)
        .withDescription("Minutes for a hold; changing this during a hold renews it from now"),
      e
        .numeric("hold_until", ea.STATE_GET)
        .withLabel("Hold until")
        .withUnit("s")
        .withDescription("Hold expiry as Unix seconds; 0 when no timed hold is active"),
      e
        .enum("setpoint_change_source", ea.STATE_GET, ["manual", "schedule", "external"])
        .withLabel("Setpoint change source")
        .withCategory("diagnostic")
        .withDescription("Where the last setpoint change came from: the unit, its schedule, or a controller"),
      e
        .numeric("setpoint_change_amount", ea.STATE_GET)
        .withLabel("Setpoint change amount")
        .withUnit("°C")
        .withCategory("diagnostic")
        .withDescription("The last setpoint change: the new setpoint less the previous one"),
      e
        .numeric("setpoint_change_time", ea.STATE_GET)
        .withLabel("Setpoint change time")
        .withUnit("s")
        .withCategory("diagnostic")
        .withDescription("The last setpoint change's time as Unix seconds"),
    );
    if (has(device, HOT_WATER_BOOST)) {
      result.push(
        e
          .numeric("hot_water_boost", ea.ALL)
          .withLabel("Hot water boost")
          .withUnit("min")
          .withValueMin(0)
          .withValueMax(HOT_WATER_BOOST_MAX_MINUTES)
          .withValueStep(1)
          .withHomeAssistant({ icon: "mdi:water-boiler-alert" })
          .withDescription("Whole minutes remaining; set 1-120 to start a boost, or 0 to stop it"),
      );
    }
    for (const [name, id] of Object.entries(LOCKOUTS)) {
      if (has(device, id)) {
        const [label, low, high, description] = name.startsWith("aux")
          ? [
              "Aux heat lockout temperature",
              -17.5,
              32,
              "With the aux heat lockout on, aux heat runs only below this outdoor temperature; setting it turns Heat Pump Balance off",
            ]
          : [
              "Compressor lockout temperature",
              -31.5,
              0,
              "With the compressor lockout on, the compressor heats only above this outdoor temperature",
            ];
        result.push(
          e
            .numeric(name, ea.ALL)
            .withLabel(label)
            .withUnit("°C")
            .withValueMin(low)
            .withValueMax(high)
            .withValueStep(0.5)
            .withCategory("config")
            .withHomeAssistant({ icon: "mdi:thermometer-chevron-down" })
            .withDescription(description),
        );
      }
    }
    if (has(device, HEAT_PUMP_BALANCE)) {
      result.push(
        e
          .enum("heat_pump_balance", ea.ALL, BALANCE_LEVELS)
          .withLabel("Heat Pump Balance")
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:scale-balance" })
          .withDescription("Nest Sense Heat Pump Balance: on, the thermostat sets the aux heat lockout itself"),
      );
    }
    if (has(device, LOCK_RANGE.temperature_lock_low)) {
      result.push(
        e
          .binary("temperature_lock", ea.ALL, "ON", "OFF")
          .withLabel("Temperature lock")
          .withCategory("config")
          .withHomeAssistant({ icon: "mdi:lock" })
          .withDescription(
            "The thermostat's lock: changes need the PIN on the thermostat; turning it on takes a PIN set first",
          ),
        e
          .text("temperature_lock_pin", ea.SET)
          .withLabel("Temperature lock PIN")
          .withCategory("config")
          .withDescription("Sets the lock's PIN, four digits; never read back"),
      );
      for (const [name, label] of [
        ["temperature_lock_low", "Temperature lock low"],
        ["temperature_lock_high", "Temperature lock high"],
      ]) {
        result.push(
          e
            .numeric(name, ea.ALL)
            .withLabel(label)
            .withUnit("°C")
            .withValueMin(LOCK_LIMITS[0])
            .withValueMax(LOCK_LIMITS[1])
            .withValueStep(0.5)
            .withCategory("config")
            .withHomeAssistant({ icon: "mdi:thermometer-lock" })
            .withDescription(
              "While locked, the range the setpoint stays in; the same low and high lock one temperature",
            ),
        );
      }
    }
    for (const [name, id] of Object.entries(BANDS)) {
      if (has(device, id)) {
        const [label, side, runs] =
          name === "heat_band" ? ["Heating band", "below", "heating"] : ["Cooling band", "above", "cooling"];
        result.push(
          e
            .numeric(name, ea.ALL)
            .withLabel(label)
            .withUnit("°C")
            .withValueMin(BAND_LIMITS[0])
            .withValueMax(BAND_LIMITS[1])
            .withValueStep(0.01)
            .withCategory("config")
            .withHomeAssistant({ icon: "mdi:arrow-expand-vertical" })
            .withDescription(
              `How far the room may drift ${side} the setpoint before ${runs} runs again; setting it turns ${name}_auto off`,
            ),
        );
      }
    }
    for (const [name, id] of Object.entries(SWITCHES)) {
      if (has(device, id)) {
        const [label, icon, description] = SWITCH_LABELS[name];
        const expose = e
          .binary(name, ea.ALL, "ON", "OFF")
          .withLabel(label)
          .withHomeAssistant({ icon })
          .withDescription(description);
        result.push(CONTROLS.includes(name) ? expose : expose.withCategory("config"));
      }
    }
    if (has(device, THERMOSTAT, THEME_INSTALL)) {
      result.push(
        e
          .numeric("theme_install_protocol", ea.STATE)
          .withLabel("Theme installer protocol")
          .withCategory("diagnostic")
          .withDescription("Version of the signed theme installation protocol"),
      );
    }
    for (const endpoint of sensorEndpoints(device)) {
      const key = sensorKey(endpoint);
      const name = endpoint.getClusterAttributeValue("genBasic", "locationDesc") || key.replace("_", " ");
      const serial = endpoint.getClusterAttributeValue("genBasic", "serialNumber");
      const sensor = `the paired Nest Temperature Sensor ${name}${serial ? ` (${serial})` : ""}`;
      result.push(
        e
          .numeric(`${key}_temperature`, ea.STATE)
          .withLabel(`${name} temperature`)
          .withUnit("°C")
          .withHomeAssistant({ deviceClass: "temperature", name: `${name} temperature` })
          .withDescription(`Temperature at ${sensor}; null while it is silent`),
        e
          .numeric(`${key}_battery`, ea.STATE)
          .withLabel(`${name} battery`)
          .withUnit("%")
          .withCategory("diagnostic")
          .withHomeAssistant({ deviceClass: "battery", name: `${name} battery` })
          .withDescription(`Battery of ${sensor}`),
      );
    }
    return result;
  },
  meta: {
    // Home Assistant's climate as the MQTT relay announces it: one
    // target in heat or cool (the unit takes either setpoint as it), the
    // range in heat_cool, eco the one preset (Home Assistant refuses a
    // 'none' among them, and with it the whole entity).
    overrideHaDiscoveryPayload: (payload) => {
      // The PIN is written, never read: its text in Home Assistant reads the
      // device's state as empty, so the PIN it sent never stays its state.
      const pin = "/set/temperature_lock_pin";
      if (payload.command_topic?.endsWith(pin)) {
        payload.state_topic = payload.command_topic.slice(0, -pin.length);
        payload.value_template = "{{ '' }}";
        payload.mode = "password";
        payload.pattern = "^([0-9]{4})?$";
        payload.min = 0;
        payload.max = 4;
        return;
      }
      if (!payload.mode_command_topic?.endsWith("/system_mode")) {
        return;
      }
      const range = payload.modes.includes("auto");
      payload.modes = payload.modes
        .filter((mode) => mode !== "emergency_heating")
        .map((mode) => (mode === "auto" ? "heat_cool" : mode));
      payload.mode_state_template =
        "{{ {'auto': 'heat_cool', 'emergency_heating': 'heat'}.get(value_json.system_mode, value_json.system_mode) }}";
      payload.mode_command_template = "{{ 'auto' if value == 'heat_cool' else value }}";
      payload.temperature_command_topic = payload.temperature_low_command_topic;
      payload.temperature_state_topic = payload.temperature_low_state_topic;
      payload.temperature_state_template =
        "{{ value_json.occupied_heating_setpoint if value_json.system_mode in ['heat', 'emergency_heating', 'cool'] else None }}";
      if (range) {
        payload.temperature_low_state_template =
          "{{ value_json.occupied_heating_setpoint if value_json.system_mode == 'auto' else None }}";
        payload.temperature_high_state_template =
          "{{ value_json.occupied_cooling_setpoint if value_json.system_mode == 'auto' else None }}";
      } else {
        for (const end of ["low", "high"]) {
          for (const key of ["command_topic", "state_topic", "state_template"]) {
            delete payload[`temperature_${end}_${key}`];
          }
        }
      }
      payload.preset_modes = payload.preset_modes.filter((preset) => preset !== "none");
    },
  },
  // The boost's length has no state until the unit reports it: read it
  // when Zigbee2MQTT starts or meets the thermostat without one, so Home
  // Assistant's number never shows unknown.
  onEvent: async (event) => {
    if (event.type === "start" && event.data.device && !isDummyDevice(event.data.device)) {
      cacheGeneratedDefinitionPlaceholders(event.data.device);
    }
    const start = ["start", "deviceAnnounce"].includes(event.type);
    const interviewed = event.type === "deviceInterview" && event.data.status === "successful";
    const thermostat = event.data.device?.getEndpoint?.(THERMOSTAT);
    if ((start || interviewed) && thermostat?.supportsInputCluster(THEME_INSTALL)) {
      await thermostat
        .read(THEME_INSTALL, [THEME_PROTOCOL], { manufacturerCode: NEST_LABS })
        .catch((error) => logger.debug(`Theme protocol read: ${error}`, "zhc:nest"));
    }
    if ((start || interviewed) && thermostat) {
      await readSerial(thermostat);
      // Firmware without a named time zone refuses the attribute.
      await thermostat
        .read(WEATHER, [TIME_ZONE], { manufacturerCode: NEST_LABS })
        .catch((error) => logger.debug(`Time zone read: ${error}`, "zhc:nest"));
      // Only a remote thermostat has it.
      await thermostat
        .read(WEATHER, [REMOTE_STATUS], { manufacturerCode: NEST_LABS })
        .catch((error) => logger.debug(`Remote status read: ${error}`, "zhc:nest"));
    }
    const selector = event.data.device?.getEndpoint?.(PAIRED_SENSOR_ENDPOINT);
    if ((start || interviewed) && selector) {
      await readSensorMenu(selector).catch((error) => logger.debug(`Paired sensor read: ${error}`, "zhc:nest"));
    }
    const endpoint = event.data.device?.getEndpoint?.(HOT_WATER_BOOST);
    if ((start || interviewed) && !Number.isInteger(event.data.state?.hot_water_boost) && endpoint) {
      try {
        await endpoint.read("genAnalogOutput", ["presentValue"]);
      } catch (error) {
        logger.debug(`Hot water boost read: ${error}`, "zhc:nest");
      }
    }
  },
  configure: async (device, coordinatorEndpoint) => {
    // The binding table survives firmware updates and can hold genOnOff
    // entries for the switches, leaving no room for the binds below.
    // Forced, as Zigbee2MQTT may have no record of them.
    for (const id of Object.values(SWITCHES)) {
      await device
        .getEndpoint(id)
        ?.unbind("genOnOff", coordinatorEndpoint, true)
        .catch(() => {});
    }
    const report = async (id, cluster, attributes) => {
      const endpoint = device.getEndpoint(id);
      if (!endpoint?.supportsInputCluster(cluster)) {
        return;
      }
      await endpoint.bind(cluster, coordinatorEndpoint);
      // One at a time: all of the thermostat's at once overflow a frame.
      for (const attribute of attributes) {
        await endpoint.configureReporting(cluster, [
          { attribute, minimumReportInterval: 0, maximumReportInterval: 3600, reportableChange: 0 },
        ]);
      }
      await endpoint.read(cluster, attributes);
    };
    await report(THERMOSTAT, "hvacThermostat", [
      "localTemp",
      "occupancy",
      "occupiedHeatingSetpoint",
      "occupiedCoolingSetpoint",
      "unoccupiedHeatingSetpoint",
      "unoccupiedCoolingSetpoint",
      "ctrlSeqeOfOper",
      "systemMode",
      "programingOperMode",
      "tempSetpointHold",
      "tempSetpointHoldDuration",
      "runningState",
    ]);
    // Firmware without holds refuses the manufacturer attribute.
    await device
      .getEndpoint(THERMOSTAT)
      .read("hvacThermostat", [HOLD_EXPIRY], { manufacturerCode: NEST_LABS })
      .catch((error) => logger.debug(`Hold expiry read: ${error}`, "zhc:nest"));
    // Its answer, which herdsman keeps, is how takesOffset knows; a unit
    // that takes no offset refuses.
    try {
      await device.getEndpoint(THERMOSTAT).read("hvacThermostat", [OFFSET]);
    } catch (error) {
      logger.debug(`No backplate temperature offset: ${error}`, "zhc:nest");
    }
    // The unit reports the last setpoint change unasked; firmware without
    // it refuses the read.
    await device
      .getEndpoint(THERMOSTAT)
      .read("hvacThermostat", Object.values(SETPOINT_CHANGE))
      .catch((error) => logger.debug(`Setpoint change read: ${error}`, "zhc:nest"));
    await report(THERMOSTAT, "hvacFanCtrl", ["fanMode"]);
    await report(THERMOSTAT, "hvacUserInterfaceCfg", ["tempDisplayMode", "keypadLockout"]);
    await report(THERMOSTAT, "msRelativeHumidity", ["measuredValue"]);
    await report(THERMOSTAT, "genPowerCfg", ["batteryVoltage", "batteryPercentageRemaining"]);
    // The power source as the unit says it now: Zigbee2MQTT's interview
    // kept the 0x81 earlier firmware gave, which it can't name.
    await device.getEndpoint(THERMOSTAT).read("genBasic", ["powerSource"]);
    await readSerial(device.getEndpoint(THERMOSTAT));
    // The paired sensors report unbound; their names label the exposes. A
    // sensor's read failing leaves the rest of the configuration to run.
    for (const endpoint of sensorEndpoints(device)) {
      for (const [cluster, attributes] of [
        ["genBasic", ["locationDesc", "serialNumber"]],
        ["msTemperatureMeasurement", ["measuredValue"]],
        ["genPowerCfg", ["batteryPercentageRemaining"]],
      ]) {
        await endpoint
          .read(cluster, attributes)
          .catch((error) => logger.debug(`Sensor ${endpoint.ID} ${cluster} read: ${error}`, "zhc:nest"));
      }
    }
    await report(BACKPLATE, "msTemperatureMeasurement", ["measuredValue"]);
    // The unit reports to the coordinator bound or not, and its binding
    // table (16 entries) is about full: the rest are only read.
    const read = async (id, cluster) => {
      if (device.getEndpoint(id)?.supportsInputCluster(cluster)) {
        await device.getEndpoint(id).read(cluster, ["presentValue"]);
      }
    };
    for (const [name, id] of Object.entries(OUTPUTS)) {
      if (name.startsWith("fan_schedule") || name.startsWith("screen_")) {
        await read(id, "genAnalogOutput");
      } else {
        await report(id, "genAnalogOutput", ["presentValue"]);
      }
    }
    for (const [name, id] of Object.entries(SWITCHES)) {
      if (
        name.startsWith("hot_water") ||
        name.startsWith("screen_") ||
        [
          "filter_reminder",
          "fan_schedule",
          "aux_heat_lockout",
          "compressor_lockout",
          "emergency_heat_mode",
          "heat_band_auto",
          "cool_band_auto",
        ].includes(name)
      ) {
        await read(id, "genBinaryOutput");
      } else {
        await report(id, "genBinaryOutput", ["presentValue"]);
      }
    }
    await read(HOT_WATER_BOOST, "genAnalogOutput");
    for (const id of [
      ...Object.values(LOCKOUTS),
      HEAT_PUMP_BALANCE,
      ...Object.values(LOCK_RANGE),
      ...Object.values(BANDS),
    ]) {
      await read(id, "genAnalogOutput");
    }
    for (const id of Object.values(INPUTS)) {
      await read(id, "genAnalogInput");
    }
    for (const id of [...Object.values(STATES), TEMPERATURE_SOURCE]) {
      await read(id, "genBinaryInput");
    }
    if (device.getEndpoint(MOTION_SENSOR)?.supportsInputCluster("msOccupancySensing")) {
      await device.getEndpoint(MOTION_SENSOR).read("msOccupancySensing", ["occupancy"]);
    }
    if (device.getEndpoint(LIGHT)?.supportsInputCluster("msIlluminanceMeasurement")) {
      await device.getEndpoint(LIGHT).read("msIlluminanceMeasurement", ["measuredValue"]);
    }
  },
};

// The gen 2 reports a model of its own; it has the same clusters.
const gen2 = {
  ...definition,
  zigbeeModel: ["Nest Learning Thermostat (gen2)"],
  model: "Nest Learning Thermostat (2nd gen, unfr0zen)",
  description: "Nest Learning Thermostat, 2nd generation, freed by unfr0zen (nestlocal)",
};

export default [definition, gen2];
