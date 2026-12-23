//! Home Assistant discovery and entity renaming.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::Value;

use crate::cloud::json::{num, sprint, truthy, Fields};
use crate::fields;
use crate::logf;
use crate::thermostat::bridge::{
    radiant_hours, wired_stages, Bridge, FAN_SCHEDULE_MINUTES, HOT_WATER_BOOST_MAX_MINUTES,
};
use crate::thermostat::commands::{AUX_LOCKOUT, COMPRESSOR_LOCKOUT, ECO_HIGH, ECO_LOW, HEAT_PUMP_BALANCE, LOCK};
use crate::thermostat::naming::Names;

/// A paired sensor's entities: key, name, unit, device class, category.
const SENSOR_ENTITIES: [(&str, &str, &str, &str, Option<&str>); 4] = [
    ("temperature", "Temperature", "°C", "temperature", None),
    ("battery", "Battery", "%", "battery", Some("diagnostic")),
    ("rssi", "Signal strength", "dBm", "signal_strength", Some("diagnostic")),
    ("last_seen", "Last seen", "", "timestamp", Some("diagnostic")),
];

/// How long Home Assistant is given to remove the entities before they are
/// announced under a new root; announced sooner, it would keep their IDs.
const RENAME_WAIT: Duration = Duration::from_secs(2);

// Where Home Assistant shows an entity, the same on MQTT and in the
// Zigbee2MQTT converter: no category for what is operated day to day and for
// readings of the home and its equipment, "config" for what is set and left,
// "diagnostic" for the unit's own health, faults and maintenance.

impl Bridge {
    /// Publishes Home Assistant discovery, for what this unit's equipment
    /// can do (can_heat, has_fan, ...). Again only when that changes.
    /// A sensor the broker still holds retained state for from an earlier
    /// connection or run: its state and entities go once it is no longer
    /// paired. Left alone until the unit's sensor list is known.
    pub(super) fn forget_sensor(&self, id: &str) {
        if self.store.get(&format!("rcs_settings.{}", self.serial)).is_none()
            || self.paired_sensors().iter().any(|s| s.id == id)
        {
            return;
        }
        self.publish(&format!("{}/sensors/{id}", self.mqtt.base), true, b"");
        let root = Names::default_for(&self.serial).root;
        let serial = id.to_lowercase();
        for (key, ..) in SENSOR_ENTITIES {
            self.publish(&format!("{}/sensor/{root}/sensor_{serial}_{key}/config", self.mqtt.discovery), true, b"");
        }
    }

    pub(super) fn announce(&self, dev: &Fields, sh: &Fields) {
        let connected = self.mqtt.client.get().is_some_and(|c| c.is_connected());
        let (names, rename) = {
            let naming = self.naming.lock().unwrap();
            (naming.wanted.clone(), naming.rename_due())
        };
        if rename && (!connected || self.mqtt.renaming.load(Ordering::Relaxed)) {
            return;
        }
        let Names { device: name, root } = names;
        let id = Names::default_for(&self.serial).root;
        let mut device = fields! {
            "identifiers" => vec![id.clone()],
            "name" => name,
            "manufacturer" => "Google Nest",
            "serial_number" => self.serial.clone(),
        };
        for (field, key) in [("model", "model_version"), ("sw_version", "current_version")] {
            if let Some(value) = dev.get(key).and_then(Value::as_str) {
                device.insert(field.into(), value.into());
            }
        }
        let st = format!("{}/state", self.mqtt.base);
        let set = format!("{}/set/", self.mqtt.base);
        let mut configs = BTreeMap::new(); // discovery topic -> config
        let mut add = |component: &str, key: &str, name: &str, extra: Fields| {
            let mut c = fields! {
                "name" => if name.is_empty() { Value::Null } else { name.into() }, // null: the device's own name
                "unique_id" => format!("{id}_{key}"),
                "default_entity_id" => format!("{component}.{root}_{key}"),
                "device" => Value::Object(device.clone()),
                "availability_topic" => format!("{}/availability", self.mqtt.base),
                "state_topic" => st.clone(),
                // Commands at QoS 1, which the broker queues for the unit's
                // session while it is away; at 0 they would be dropped.
                "qos" => 1,
            };
            for (k, v) in extra {
                if v.is_null() {
                    c.remove(&k);
                } else {
                    c.insert(k, v);
                }
            }
            configs
                .insert(format!("{}/{component}/{id}/{key}/config", self.mqtt.discovery), Value::Object(c).to_string());
        };
        let tmpl = |k: &str| format!("{{{{ value_json.{k} }}}}");
        let on_off = |k: &str| format!("{{{{ 'ON' if value_json.{k} else 'OFF' }}}}");

        let (can_heat, can_cool) = (truthy(sh.get("can_heat")), truthy(sh.get("can_cool")));
        let mut modes = vec!["off"];
        if can_heat {
            modes.push("heat");
        }
        if can_cool {
            modes.push("cool");
        }
        if can_heat && can_cool {
            modes.push("heat_cool");
        }
        // The setpoint step the unit's screen takes; Home Assistant takes a
        // step in its own unit, unconverted. Its precision, also in its own
        // unit, is that step with the stock rounding, else its finest, 0.1.
        let step = if sprint(dev.get("temperature_scale")) == "F" { 1.0 } else { 0.5 };
        let precision = if self.rounding.rounded() { step } else { 0.1 };
        let mut climate = fields! {
            "state_topic" => Value::Null,
            "modes" => modes,
            "temperature_unit" => "C",
            "precision" => num(precision),
            "temp_step" => num(step),
            "min_temp" => 9,
            "max_temp" => 32,
            "mode_state_topic" => st.clone(),
            "mode_state_template" => tmpl("mode"),
            "mode_command_topic" => format!("{set}mode"),
            "action_topic" => st.clone(),
            "action_template" => tmpl("action"),
            "current_temperature_topic" => st.clone(),
            "current_temperature_template" => tmpl("current_temperature"),
            "current_humidity_topic" => st.clone(),
            "current_humidity_template" => tmpl("current_humidity"),
            "temperature_state_topic" => st.clone(),
            "temperature_state_template" => tmpl("target"),
            "temperature_command_topic" => format!("{set}target"),
            "preset_modes" => vec!["eco"],
            "preset_mode_state_topic" => st.clone(),
            "preset_mode_value_template" => tmpl("preset"),
            "preset_mode_command_topic" => format!("{set}preset"),
        };
        if can_heat && can_cool {
            // Home Assistant clears the single setpoint when a range is active.
            climate.extend(fields!{
                "temperature_state_template" => "{{ value_json.target if value_json.mode != 'heat_cool' else None }}",
                "temperature_low_state_topic" => st.clone(),
                "temperature_low_state_template" => "{{ value_json.target_low if value_json.mode == 'heat_cool' else None }}",
                "temperature_low_command_topic" => format!("{set}target_low"),
                "temperature_high_state_topic" => st.clone(),
                "temperature_high_state_template" => "{{ value_json.target_high if value_json.mode == 'heat_cool' else None }}",
                "temperature_high_command_topic" => format!("{set}target_high"),
            });
        }
        let has_fan = truthy(dev.get("has_fan"));
        if has_fan {
            climate.extend(fields! {
                "fan_modes" => vec!["auto", "on"],
                "fan_mode_state_topic" => st.clone(),
                "fan_mode_state_template" => tmpl("fan_mode"),
                "fan_mode_command_topic" => format!("{set}fan_mode"),
            });
        }
        add("climate", "thermostat", "", climate);

        let sensor = |add: &mut dyn FnMut(&str, &str, &str, Fields),
                      key: &str,
                      name: &str,
                      unit: &str,
                      class: &str,
                      extra: Fields| {
            let mut c = fields! {"value_template" => tmpl(key), "state_class" => "measurement"};
            if !unit.is_empty() {
                c.insert("unit_of_measurement".into(), unit.into());
            }
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            c.extend(extra);
            add("sensor", key, name, c);
        };
        let diag = || fields! {"entity_category" => "diagnostic"};
        sensor(&mut add, "current_temperature", "Temperature", "°C", "temperature", Fields::new());
        sensor(&mut add, "current_humidity", "Humidity", "%", "humidity", Fields::new());
        if crate::device::current().light {
            sensor(&mut add, "illuminance", "Illuminance", "lx", "illuminance", Fields::new());
        }
        sensor(&mut add, "backplate_temperature", "Backplate temperature", "°C", "temperature", diag());
        if self.sensor.get().is_some() {
            sensor(&mut add, "external_temperature", "External temperature", "°C", "temperature", diag());
        }
        if self.temperature_source().is_some() {
            add(
                "sensor",
                "temperature_source",
                "Temperature source",
                fields! {"value_template" => tmpl("temperature_source"), "entity_category" => "diagnostic", "icon" => "mdi:thermometer-lines"},
            );
        }
        sensor(&mut add, "battery", "Battery", "%", "battery", diag());
        sensor(&mut add, "battery_level", "Battery voltage", "V", "voltage", diag());
        sensor(
            &mut add,
            "rssi",
            "WiFi signal",
            "",
            "",
            fields! {"entity_category" => "diagnostic", "icon" => "mdi:wifi"},
        );
        add(
            "sensor",
            "time_to_target",
            "Time to temperature",
            fields! {"value_template" => tmpl("time_to_target"), "device_class" => "timestamp"},
        );
        let proximity = crate::device::current().proximity;
        let mut times = vec![("last_motion", "Last motion")];
        if proximity {
            times.push(("last_approach", "Last approach"));
        }
        for (key, name) in times {
            add("sensor", key, name, fields! {"value_template" => tmpl(key), "device_class" => "timestamp"});
        }
        add("sensor", "hvac_action", "HVAC action", fields! {"value_template" => tmpl("action"), "icon" => "mdi:hvac"});
        add(
            "sensor",
            "local_ip",
            "IP address",
            fields! {"value_template" => tmpl("local_ip"), "entity_category" => "diagnostic", "icon" => "mdi:ip-network"},
        );
        for (key, name, icon) in
            [("mqtt_reconnects", "MQTT reconnects", "mdi:connection"), ("wakes", "Wakes", "mdi:sleep-off")]
        {
            add(
                "sensor",
                key,
                name,
                fields! {"value_template" => tmpl(key), "state_class" => "total_increasing", "entity_category" => "diagnostic", "icon" => icon},
            );
        }
        add(
            "sensor",
            "asleep",
            "Time asleep",
            fields! {"value_template" => tmpl("asleep"), "unit_of_measurement" => "%", "state_class" => "measurement", "entity_category" => "diagnostic", "icon" => "mdi:sleep"},
        );
        add(
            "sensor",
            "mqtt_last_disconnect",
            "MQTT last disconnect",
            fields! {"value_template" => tmpl("mqtt_last_disconnect"), "entity_category" => "diagnostic", "icon" => "mdi:lan-disconnect"},
        );
        if truthy(dev.get("has_air_filter")) {
            sensor(
                &mut add,
                "filter_runtime_h",
                "Filter runtime",
                "h",
                "duration",
                fields! {"state_class" => "total_increasing", "entity_category" => "diagnostic"},
            );
        }

        let mut binary = |key: &str, name: &str, class: &str, extra: Fields| {
            let mut c = fields! {"value_template" => on_off(key)};
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            c.extend(extra);
            add("binary_sensor", key, name, c);
        };
        if can_heat {
            binary("heating", "Heating", "heat", Fields::new());
        }
        if can_cool {
            binary("cooling", "Cooling", "cold", Fields::new());
        }
        if has_fan {
            binary("fan_running", "Fan", "running", Fields::new());
        }
        for (key, name) in wired_stages(dev) {
            binary(key, name, "running", Fields::new());
        }
        binary("leaf", "Leaf", "", fields! {"icon" => "mdi:leaf"});
        binary("occupancy", "Occupancy", "occupancy", Fields::new());
        if proximity {
            binary("approach", "Approach", "occupancy", Fields::new());
        }
        binary("external_power", "External power", "plug", fields! {"entity_category" => "diagnostic"});
        binary("preconditioning_active", "Early-On active", "", fields! {"icon" => "mdi:clock-fast"});
        binary("sunlight_correction_active", "Sunblock active", "", fields! {"icon" => "mdi:weather-sunny"});
        binary("hvac_safety_shutoff_active", "Safety shutoff", "problem", fields! {"entity_category" => "diagnostic"});
        if truthy(dev.get("has_air_filter")) {
            binary(
                "filter_replacement_needed",
                "Filter replacement",
                "problem",
                fields! {"entity_category" => "diagnostic"},
            );
        }
        if truthy(dev.get("has_hot_water_control")) {
            binary("hot_water_active", "Hot water", "heat", Fields::new());
        }
        if truthy(dev.get("has_humidifier")) {
            binary("humidifier_state", "Humidifier", "running", Fields::new());
        }
        if truthy(dev.get("has_dehumidifier")) {
            binary("dehumidifier_state", "Dehumidifier", "running", Fields::new());
        }

        let sw = |add: &mut dyn FnMut(&str, &str, &str, Fields), key: &str, name: &str, icon: &str| {
            add(
                "switch",
                key,
                name,
                fields! {
                    "value_template" => on_off(key),
                    "command_topic" => format!("{set}{key}"),
                    "entity_category" => "config",
                    "icon" => icon,
                },
            );
        };
        for (key, name, icon) in
            [("schedule_enabled", "Schedule", "mdi:calendar-clock"), ("hold", "Timed hold", "mdi:timer-pause")]
        {
            add(
                "switch",
                key,
                name,
                fields! {
                    "value_template" => on_off(key), "command_topic" => format!("{set}{key}"), "icon" => icon,
                },
            );
        }
        add(
            "number",
            "hold_duration",
            "Hold duration",
            fields! {
                "value_template" => tmpl("hold_duration"), "command_topic" => format!("{set}hold_duration"),
                "min" => 1, "max" => 1440, "step" => 1, "unit_of_measurement" => "min", "mode" => "box",
                "icon" => "mdi:timer-edit-outline",
            },
        );
        add(
            "button",
            "hold_renew",
            "Start or renew hold",
            fields! {
                "command_topic" => format!("{set}hold"), "payload_press" => "ON", "icon" => "mdi:timer-refresh-outline",
            },
        );
        sw(&mut add, "learning_mode", "Auto-Schedule", "mdi:school");
        sw(&mut add, "auto_away_enable", "Home/Away Assist", "mdi:home-account");
        sw(&mut add, "sunlight_correction_enabled", "Sunblock", "mdi:weather-sunny");
        let boiler_state = self.opentherm.snapshot();
        // With True Radiant, Early-On is the cooling's alone.
        let radiant = boiler_state.true_radiant(dev);
        if can_cool || !radiant {
            sw(&mut add, "preconditioning_enabled", "Early-On", "mdi:clock-fast");
        }
        if radiant {
            sw(&mut add, "radiant_control_enabled", "True Radiant", "mdi:heating-coil");
        }
        if radiant && radiant_hours(dev).is_some() {
            let topic = "true_radiant_max_duration";
            add(
                "number",
                topic,
                "True Radiant early start limit",
                fields! {
                    "command_topic" => format!("{set}{topic}"), "value_template" => tmpl(topic),
                    "min" => 1, "max" => 5, "step" => 1, "mode" => "slider",
                    "unit_of_measurement" => "h", "device_class" => "duration", "entity_category" => "config",
                },
            );
        }
        if truthy(dev.get("has_hot_water_control")) {
            add(
                "switch",
                "hot_water_schedule",
                "Hot water schedule",
                fields! {
                    "value_template" => on_off("hot_water_schedule"),
                    "command_topic" => format!("{set}hot_water_schedule"),
                    "icon" => "mdi:water-boiler",
                },
            );
            add(
                "number",
                "hot_water_boost",
                "Hot water boost",
                fields! {
                    "value_template" => tmpl("hot_water_boost"),
                    "command_topic" => format!("{set}hot_water_boost"),
                    "min" => 0, "max" => HOT_WATER_BOOST_MAX_MINUTES, "step" => 1, "mode" => "box",
                    "unit_of_measurement" => "min",
                    "icon" => "mdi:water-boiler-alert",
                },
            );
        }
        if can_heat {
            sw(&mut add, "away_temperature_low_enabled", "Eco heat limit", "mdi:leaf");
        }
        if can_cool {
            sw(&mut add, "away_temperature_high_enabled", "Eco cool limit", "mdi:leaf");
        }

        let number_entity = |add: &mut dyn FnMut(&str, &str, &str, Fields),
                             key: &str,
                             name: &str,
                             min: f64,
                             max: f64,
                             step: f64,
                             unit: &str,
                             class: &str| {
            let mut c = fields! {
                "value_template" => tmpl(key),
                "command_topic" => format!("{set}{key}"),
                "min" => num(min),
                "max" => num(max),
                "step" => num(step),
                "unit_of_measurement" => unit,
                "entity_category" => "config",
                "mode" => "box",
            };
            // Home Assistant converts a temperature to its own unit system only with the class.
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            add("number", key, name, c);
        };
        if can_heat {
            number_entity(
                &mut add,
                "away_temperature_low",
                "Eco heat temperature",
                ECO_LOW.0,
                ECO_LOW.1,
                step,
                "°C",
                "temperature",
            );
        }
        if can_cool {
            number_entity(
                &mut add,
                "away_temperature_high",
                "Eco cool temperature",
                ECO_HIGH.0,
                ECO_HIGH.1,
                step,
                "°C",
                "temperature",
            );
        }
        if self.calibration.offered() {
            use crate::nlclient::calibration::{celsius, RANGE};
            // Not the temperature class: in °F it would show no offset as 32.
            let (min, max) = (celsius(*RANGE.start()), celsius(*RANGE.end()));
            number_entity(
                &mut add,
                "backplate_temperature_offset",
                "Backplate temperature offset",
                min,
                max,
                0.1,
                "°C",
                "",
            );
        }
        // The temperature lock: on once a PIN is set, and the range it keeps
        // the setpoint in (low and high the same keep one temperature).
        sw(&mut add, "temperature_lock", "Temperature lock", "mdi:lock");
        for (key, name) in
            [("temperature_lock_low", "Temperature lock low"), ("temperature_lock_high", "Temperature lock high")]
        {
            number_entity(&mut add, key, name, LOCK.0, LOCK.1, step, "°C", "temperature");
        }
        add(
            "text",
            "temperature_lock_pin",
            "Temperature lock PIN",
            // Never read back: its state stays empty, so the PIN sent isn't
            // kept as the entity's state.
            fields! {
                "value_template" => "{{ '' }}",
                "command_topic" => format!("{set}temperature_lock_pin"),
                "mode" => "password",
                "pattern" => "^([0-9]{4})?$",
                "min" => 0,
                "max" => 4,
                "entity_category" => "config",
                "icon" => "mdi:dialpad",
            },
        );
        // A heat pump's outdoor lockouts and Heat Pump Balance, as its
        // Equipment settings and Nest Sense offer them.
        if truthy(dev.get("has_heat_pump")) {
            sw(&mut add, "heat_pump_comp_threshold_enabled", "Compressor lockout", "mdi:heat-pump-outline");
            number_entity(
                &mut add,
                "heat_pump_comp_threshold",
                "Compressor lockout temperature",
                COMPRESSOR_LOCKOUT.0,
                COMPRESSOR_LOCKOUT.1,
                step,
                "°C",
                "temperature",
            );
            if truthy(dev.get("has_aux_heat")) {
                sw(&mut add, "heat_pump_aux_threshold_enabled", "Aux heat lockout", "mdi:radiator-disabled");
                number_entity(
                    &mut add,
                    "heat_pump_aux_threshold",
                    "Aux heat lockout temperature",
                    AUX_LOCKOUT.0,
                    AUX_LOCKOUT.1,
                    step,
                    "°C",
                    "temperature",
                );
                add(
                    "select",
                    "heatpump_savings",
                    "Heat Pump Balance",
                    fields! {
                        "value_template" => tmpl("heatpump_savings"),
                        "command_topic" => format!("{set}heatpump_savings"),
                        "options" => HEAT_PUMP_BALANCE.to_vec(),
                        "entity_category" => "config",
                        "icon" => "mdi:scale-balance",
                    },
                );
            }
        }
        if truthy(dev.get("has_emer_heat")) {
            add(
                "switch",
                "emer_heat_enable",
                "Emergency heat mode",
                fields! {
                    "value_template" => on_off("emer_heat_enable"),
                    "command_topic" => format!("{set}emer_heat_enable"),
                    "icon" => "mdi:fire-alert",
                },
            );
        }
        if truthy(dev.get("has_humidifier")) || truthy(dev.get("has_dehumidifier")) {
            number_entity(&mut add, "target_humidity", "Target humidity", 10.0, 60.0, 5.0, "%", "");
            sw(&mut add, "target_humidity_enabled", "Humidity control", "mdi:water-percent");
        }
        if truthy(dev.get("has_air_filter")) {
            sw(&mut add, "filter_reminder_enabled", "Filter reminder", "mdi:air-filter");
            add(
                "button",
                "filter_reset",
                "Reset filter",
                fields! {
                    "command_topic" => format!("{set}filter_reset"),
                    "entity_category" => "config",
                    "icon" => "mdi:air-filter",
                },
            );
        }
        if has_fan {
            add(
                "select",
                "fan_timer_duration",
                "Fan timer duration",
                fields! {
                    "value_template" => tmpl("fan_timer_duration"),
                    "command_topic" => format!("{set}fan_timer_duration"),
                    "options" => vec!["15", "30", "45", "60", "120", "240", "480", "720"],
                    "unit_of_measurement" => "min",
                    "entity_category" => "config",
                    "icon" => "mdi:fan-clock",
                },
            );
            sw(&mut add, "fan_schedule", "Fan schedule", "mdi:fan-auto");
            add(
                "select",
                "fan_schedule_minutes",
                "Fan schedule run time",
                fields! {
                    "value_template" => tmpl("fan_schedule_minutes"),
                    "command_topic" => format!("{set}fan_schedule_minutes"),
                    "options" => FAN_SCHEDULE_MINUTES.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                    "unit_of_measurement" => "min/h",
                    "entity_category" => "config",
                    "icon" => "mdi:fan-clock",
                },
            );
            let hours: Vec<String> = (0..24).map(|h| format!("{h:02}:00")).collect();
            for (key, name) in [("fan_schedule_start", "Fan schedule start"), ("fan_schedule_end", "Fan schedule end")]
            {
                add(
                    "select",
                    key,
                    name,
                    fields! {
                        "value_template" => tmpl(key),
                        "command_topic" => format!("{set}{key}"),
                        "options" => hours.clone(),
                        "entity_category" => "config",
                        "icon" => "mdi:clock-outline",
                    },
                );
            }
        }
        add(
            "select",
            "temperature_scale",
            "Temperature scale",
            fields! {
                "value_template" => tmpl("temperature_scale"),
                "command_topic" => format!("{set}temperature_scale"),
                "options" => vec!["C", "F"],
                "entity_category" => "config",
            },
        );
        number_entity(
            &mut add,
            "screen_timeout",
            "Screen timeout",
            *crate::nlclient::screen::SECONDS.start() as f64,
            *crate::nlclient::screen::SECONDS.end() as f64,
            5.0,
            "s",
            "",
        );
        sw(&mut add, "screen_always_on", "Screen always on", "mdi:monitor-shimmer");
        add(
            "number",
            "screen_brightness",
            "Screen brightness",
            fields! {
                "value_template" => tmpl("screen_brightness"),
                "command_topic" => format!("{set}screen_brightness"),
                "min" => num(*crate::nlclient::brightness::PERCENTS.start() as f64),
                "max" => num(*crate::nlclient::brightness::PERCENTS.end() as f64),
                "step" => num(1.0),
                "unit_of_measurement" => "%",
                "entity_category" => "config",
                "icon" => "mdi:brightness-6",
            },
        );
        sw(&mut add, "screen_brightness_auto", "Screen brightness auto", "mdi:brightness-auto");
        sw(&mut add, "stock_temperature_rounding", "Stock temperature rounding", "mdi:decimal-decrease");
        // The maintenance band, where the setup set nlclient up to take it:
        // each side's band, and whether it is the unit's own.
        if self.band.offered() {
            use crate::nlclient::band::{Side, HIGHEST, LOWEST};
            for (side, can, name) in [(Side::Heat, can_heat, "Heating band"), (Side::Cool, can_cool, "Cooling band")] {
                if !can {
                    continue;
                }
                add(
                    "number",
                    side.command(),
                    name,
                    fields! {
                        "value_template" => tmpl(side.command()),
                        "command_topic" => format!("{set}{}", side.command()),
                        "min" => num(LOWEST),
                        "max" => num(HIGHEST),
                        "step" => num(0.01),
                        "unit_of_measurement" => "°C",
                        "entity_category" => "config",
                        "icon" => "mdi:arrow-expand-vertical",
                    },
                );
                sw(&mut add, side.auto_command(), &format!("{name} auto"), "mdi:auto-mode");
            }
        }
        add(
            "button",
            "wake_screen",
            "Wake screen",
            fields! {
                "command_topic" => format!("{set}wake_screen"),
                "icon" => "mdi:gesture-tap-button",
            },
        );
        if self.motion.get().is_some() {
            add(
                "button",
                "motion",
                "Motion",
                fields! {
                    "command_topic" => format!("{set}motion"),
                    "icon" => "mdi:motion-sensor",
                },
            );
        }
        add(
            "button",
            "clear_schedule",
            "Clear Nest schedule",
            fields! {
                "command_topic" => format!("{set}clear_schedule"),
                "entity_category" => "config",
                "icon" => "mdi:calendar-remove",
            },
        );
        let menu = self.paired_menu();
        if menu.choices.len() > 1 {
            let options: Vec<_> = menu.choices.iter().map(|c| c.display()).collect();
            let labels: BTreeMap<_, _> = menu.choices.iter().map(|c| (&c.id, c.display())).collect();
            add(
                "select",
                "paired_sensor",
                "Temperature sensor",
                fields! {
                    "value_template" => format!("{{{{ ({}).get(value_json.paired_sensor, none) }}}}", serde_json::json!(labels)),
                    "command_topic" => format!("{set}paired_sensor"),
                    "options" => options,
                },
            );
        }
        if let Some(themes) = self.themes() {
            // Its options follow the themes folder: a theme added or removed
            // announces it again.
            let options: Vec<Value> = themes.offered().into_iter().map(|(_, label)| label.into()).collect();
            add(
                "select",
                "theme",
                "Home screen theme",
                fields! {
                    "value_template" => tmpl("theme"),
                    "command_topic" => format!("{set}theme"),
                    "options" => Value::Array(options),
                    "entity_category" => "config",
                    "icon" => "mdi:palette",
                },
            );
        }
        if let Some(updates) = self.updates() {
            // Install only on a unit that installs updates itself; elsewhere
            // the entity only tells of them.
            let can_install = updates.can_install();
            add(
                "update",
                "unfr0zen",
                "unfr0zen",
                fields! {
                    "state_topic" => format!("{}/update", self.mqtt.base),
                    "device_class" => "firmware",
                    "entity_category" => if can_install { "config" } else { "diagnostic" },
                    "title" => "unfr0zen",
                    "command_topic" => if can_install { format!("{set}update").into() } else { Value::Null },
                    "payload_install" => "install",
                },
            );
        }

        if boiler_state.compatible() {
            use crate::thermostat::opentherm::Kind;
            // The boiler is a device of its own, reached through the thermostat.
            let thermostat = device["name"].as_str().unwrap_or("Nest");
            let boiler = fields! {
                "name" => format!("{thermostat} OpenTherm Boiler"), "model" => "Boiler via Heat Link (OpenTherm)",
                "identifiers" => [format!("{id}_boiler")], "via_device" => id.as_str(),
            };
            if let Some((low, high)) = boiler_state.hot_water_limits(dev) {
                let telemetry = format!("{}/opentherm/state", self.mqtt.base);
                for (key, device_info) in [("dhw", device.clone()), ("boiler_dhw", boiler.clone())] {
                    add(
                        "climate",
                        key,
                        "Domestic hot water",
                        fields! {
                            "device" => Value::Object(device_info), "icon" => "mdi:faucet",
                            "state_topic" => Value::Null, "availability_topic" => Value::Null,
                            "availability" => serde_json::json!([
                                {"topic": format!("{}/availability", self.mqtt.base)},
                                {"topic": format!("{}/opentherm/availability", self.mqtt.base)}
                            ]), "availability_mode" => "all",
                            "modes" => ["heat"], "mode_state_topic" => st.clone(), "mode_state_template" => "heat",
                            "action_topic" => telemetry.clone(),
                            "action_template" => "{{ {true: 'heating', false: 'idle'}.get(value_json.get('hot_water'), 'None') }}",
                            "current_temperature_topic" => telemetry.clone(),
                            "current_temperature_template" => "{{ value_json.get('hot_water_temperature') }}",
                            "temperature_state_topic" => st.clone(), "temperature_state_template" => tmpl("opentherm_hot_water_target"),
                            "temperature_command_topic" => format!("{set}opentherm_hot_water_target"),
                            "temperature_unit" => "C", "temp_step" => 1, "precision" => num(0.1), "min_temp" => low, "max_temp" => high
                        },
                    );
                }
            }
            if let Some((_, low, high)) = boiler_state.live_supply {
                add(
                    "number",
                    "opentherm_live_supply_limit",
                    "Maximum supply temperature",
                    fields! {
                        "device"=>Value::Object(boiler.clone()), "entity_category"=>"config",
                        "command_topic"=>format!("{set}opentherm_live_supply_limit"), "value_template"=>tmpl("opentherm_live_supply_limit"),
                        "min"=>low,"max"=>high,"step"=>1,"unit_of_measurement"=>"°C","device_class"=>"temperature"
                    },
                );
            }
            if boiler_state.live_status.is_some() {
                add(
                    "sensor",
                    "opentherm_supply_write_status",
                    "Supply limit write status",
                    fields! {
                        "device"=>Value::Object(boiler.clone()),"entity_category"=>"diagnostic","value_template"=>tmpl("opentherm_supply_write_status")
                    },
                );
            }
            for metric in crate::thermostat::opentherm::METRICS {
                let key = format!("opentherm_{}", metric.key);
                let binary = matches!(metric.kind, Kind::Flag | Kind::Boolean);
                let value = format!("value_json.{}", metric.key);
                let template = if binary {
                    format!("{{{{ None if {value} is none else ('ON' if {value} else 'OFF') }}}}")
                } else {
                    format!("{{{{ {value} }}}}")
                };
                let mut extra = fields! {
                    "device" => Value::Object(boiler.clone()),
                    "state_topic" => format!("{}/opentherm/state", self.mqtt.base),
                    "value_template" => template,
                };
                if let Some(category) = metric.category {
                    extra.insert("entity_category".into(), category.into());
                }
                if metric.live() {
                    extra.insert("availability_topic".into(), Value::Null);
                    extra.insert(
                        "availability".into(),
                        serde_json::json!([
                            {"topic": format!("{}/availability", self.mqtt.base)},
                            {"topic": format!("{}/opentherm/availability", self.mqtt.base)}
                        ]),
                    );
                    extra.insert("availability_mode".into(), "all".into());
                }
                if !metric.unit.is_empty() {
                    extra.insert("unit_of_measurement".into(), metric.unit.into());
                }
                if !metric.class.is_empty() {
                    extra.insert("device_class".into(), metric.class.into());
                }
                if metric.kind == Kind::Counter {
                    extra.insert("state_class".into(), "total_increasing".into());
                } else if metric.measurement() {
                    extra.insert("state_class".into(), "measurement".into());
                }
                add(if binary { "binary_sensor" } else { "sensor" }, &key, metric.name, extra);
            }
        }

        // Each paired Nest Temperature Sensor is a device of its own, reached through the thermostat.
        for sensor in self.paired_sensors() {
            let serial = sensor.id.to_lowercase();
            let paired = fields! {
                "name" => format!("{} Temperature Sensor", sensor.label), "model" => "Nest Temperature Sensor",
                "manufacturer" => "Google Nest", "serial_number" => sensor.id.clone(),
                "identifiers" => [format!("{id}_sensor_{serial}")], "via_device" => id.as_str(),
            };
            let topic = format!("{}/sensors/{}", self.mqtt.base, sensor.id);
            for (key, name, unit, class, category) in SENSOR_ENTITIES {
                let mut extra = fields! {
                    "device" => Value::Object(paired.clone()), "state_topic" => topic.clone(),
                    "value_template" => tmpl(key), "device_class" => class,
                };
                if !unit.is_empty() {
                    extra.insert("unit_of_measurement".into(), unit.into());
                    extra.insert("state_class".into(), "measurement".into());
                }
                if let Some(category) = category {
                    extra.insert("entity_category".into(), category.into());
                }
                add("sensor", &format!("sensor_{serial}_{key}"), name, extra);
            }
        }

        if rename {
            self.rename(configs.into_keys(), root);
            return;
        }
        // Publish what changed; remove what the equipment no longer offers.
        let old = self.mqtt.announced.lock().unwrap().replace(configs.clone()).unwrap_or_default();
        if old.is_empty() {
            let selector = format!("{}/select/{id}/paired_sensor/config", self.mqtt.discovery);
            if !configs.contains_key(&selector) {
                self.publish(&selector, true, b"");
            }
            // Announced again below if offered; the next-start supply limit is gone.
            for key in ["opentherm_hot_water_target", "opentherm_boiler_dhw_target", "opentherm_supply_limit"] {
                self.publish(&format!("{}/number/{id}/{key}/config", self.mqtt.discovery), true, b"");
            }
            // Only the numeric boost entity owns this setting.
            for component in ["select", "switch"] {
                self.publish(&format!("{}/{component}/{id}/hot_water_boost/config", self.mqtt.discovery), true, b"");
            }
        }
        for topic in old.keys().filter(|t| !configs.contains_key(*t)) {
            self.publish(topic, true, b"");
        }
        let mut n = 0;
        for (topic, config) in &configs {
            if old.get(topic) != Some(config) {
                self.publish(topic, true, config.as_bytes());
                n += 1;
            }
        }
        if n > 0 {
            logf!("mqtt: announced {n} entities");
        }
        if connected {
            self.naming.lock().unwrap().announced_as_wanted();
        }
    }

    /// Removes the entities, so that Home Assistant takes the new root's IDs
    /// when they are announced again, after RENAME_WAIT.
    fn rename(&self, topics: impl Iterator<Item = String>, root: String) {
        self.mqtt.renaming.store(true, Ordering::Relaxed);
        *self.mqtt.announced.lock().unwrap() = None;
        if let Some(c) = self.mqtt.client.get() {
            for topic in topics {
                c.publish(&topic, b"", 1, true);
            }
        }
        logf!("mqtt: entity IDs move to {root}_*: entities removed from Home Assistant, announced again shortly");
        let me = self.me.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RENAME_WAIT).await;
            let Some(bridge) = me.upgrade() else {
                return;
            };
            // Disconnected meanwhile, the removal may not have arrived: it
            // is done again on connecting.
            if bridge.mqtt.client.get().is_some_and(|c| c.is_connected()) {
                bridge.naming.lock().unwrap().renamed();
            }
            bridge.mqtt.renaming.store(false, Ordering::Relaxed);
            bridge.publish_state();
        });
    }
}
