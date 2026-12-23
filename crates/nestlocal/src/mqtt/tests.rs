use super::*;
use crate::cloud::store::tests::temp_store;
use crate::cloud::weather::Outdoor;
use crate::fields;
use crate::thermostat::bridge::tests::{obj, test_bridge};
use crate::thermostat::bridge::{state, switch_on};
use crate::thermostat::naming::Naming;
use serde_json::json;

#[test]
fn only_the_supply_limit_command_is_kept_from_retained_replays() {
    let b = test_bridge();
    assert!(b.supply_command("nestlocal/S/set/opentherm_live_supply_limit"));
    for topic in [
        "nestlocal/T/set/opentherm_live_supply_limit",
        "nestlocal/S/set/mode",
        "nestlocal/S/set/opentherm_hot_water_target",
        "homeassistant/status",
    ] {
        assert!(!b.supply_command(topic), "{topic}");
    }
}

#[test]
fn mqtt_targets_follow_the_active_eco_limits() {
    let b = test_bridge();
    let mut dev = obj(json!({
        "away_temperature_low": 16,
        "away_temperature_high": 29,
        "away_temperature_low_enabled": true,
        "away_temperature_high_enabled": true,
    }));
    let mut sh = obj(json!({
        "target_temperature": 22, "target_temperature_low": 20, "target_temperature_high": 24,
    }));
    for (mode, preset, cool_enabled, targets) in [
        ("range", "schedule", true, [json!(22), json!(20), json!(24)]),
        ("range", "manual-eco", true, [json!(22), json!(16), json!(29)]),
        ("range", "auto-eco", false, [json!(22), json!(16), Value::Null]),
        ("range", "schedule", false, [json!(22), json!(20), json!(24)]),
        ("heat", "manual-eco", true, [json!(16), json!(20), json!(24)]),
        ("cool", "manual-eco", true, [json!(29), json!(20), json!(24)]),
        ("cool", "manual-eco", false, [Value::Null, json!(20), json!(24)]),
    ] {
        dev.insert("eco".into(), json!({"mode": preset}));
        dev.insert("away_temperature_high_enabled".into(), cool_enabled.into());
        sh.insert("target_temperature_type".into(), mode.into());
        let shown = b.shown(&dev, &sh);
        for (key, target) in ["target", "target_low", "target_high"].into_iter().zip(targets) {
            assert_eq!(shown[key], target, "{mode}, {preset}, {key}");
        }
    }
}

#[test]
fn time_answers() {
    let b = test_bridge();
    let mut answered = b.mqtt.time_ok_rx.lock().unwrap().take().unwrap();
    let now = || format!("{:.3}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64());
    b.time_answer(&now()).unwrap();
    assert!(answered.try_recv().is_err(), "took an answer nobody asked for");
    *b.mqtt.time_asked.lock().unwrap() = Some(SystemTime::now() - Duration::from_secs(10));
    b.time_answer(&now()).unwrap();
    assert!(answered.try_recv().is_err(), "took a late answer");
    *b.mqtt.time_asked.lock().unwrap() = Some(SystemTime::now());
    b.time_answer(&now()).unwrap();
    assert!(answered.try_recv().is_ok(), "did not take a prompt answer");
    assert!(b.time_answer("unavailable").is_err(), "took a payload that is not a time");
}

#[test]
fn discovery_follows_the_equipment() {
    let b = test_bridge();
    let dev = obj(json!({"has_fan": true, "temperature_scale": "F", "model_version": "Display-3.4"}));
    let sh = obj(json!({"can_heat": true, "can_cool": false}));
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let climate: Value = serde_json::from_str(&configs["homeassistant/climate/nestlocal_s/thermostat/config"]).unwrap();
    assert_eq!(climate["modes"], json!(["off", "heat"]));
    assert_eq!(climate["precision"], json!(1), "the stock rounding, a whole °F");
    assert_eq!(climate["temp_step"], json!(1));
    assert_eq!(climate["name"], Value::Null);
    assert!(climate.get("state_topic").is_none() && climate.get("temperature_low_command_topic").is_none());
    assert!(configs.contains_key("homeassistant/binary_sensor/nestlocal_s/heating/config"));
    assert!(!configs.contains_key("homeassistant/binary_sensor/nestlocal_s/cooling/config"));
    assert!(configs.contains_key("homeassistant/select/nestlocal_s/fan_timer_duration/config"));
    let eco: Value =
        serde_json::from_str(&configs["homeassistant/number/nestlocal_s/away_temperature_low/config"]).unwrap();
    assert_eq!(
        (&eco["unit_of_measurement"], &eco["device_class"]),
        (&json!("°C"), &json!("temperature")),
        "Home Assistant shows it in its own unit"
    );
    assert_eq!(eco["step"], json!(1), "Home Assistant takes the step in its own unit");
    let precision = |dev: &Fields| {
        b.announce(dev, &sh);
        let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
        let climate: Value =
            serde_json::from_str(&configs["homeassistant/climate/nestlocal_s/thermostat/config"]).unwrap();
        climate["precision"].clone()
    };
    assert_eq!(precision(&obj(json!({"temperature_scale": "C"}))), json!(0.5), "the stock rounding, half a °C");
    b.apply("mqtt", "stock_temperature_rounding", "OFF").unwrap();
    assert_eq!(precision(&dev), json!(0.1), "without it, Home Assistant's finest");
}

#[test]
fn the_front_sensors_are_announced_and_shown() {
    // As a gen 3: firmware that reports tenths of lux, and no proximity sensor.
    let b = test_bridge();
    let dev = fields! {"backplate_mono_version" => "2.3.52"};
    b.announce(&dev, &Fields::new());
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let config = |kind: &str, key: &str| -> Value {
        serde_json::from_str(&configs[&format!("homeassistant/{kind}/nestlocal_s/{key}/config")]).unwrap()
    };
    let light = config("sensor", "illuminance");
    assert_eq!((&light["device_class"], &light["unit_of_measurement"]), (&json!("illuminance"), &json!("lx")));
    assert_eq!(config("sensor", "last_motion")["device_class"], json!("timestamp"));
    for (kind, key) in [("sensor", "last_approach"), ("binary_sensor", "approach")] {
        assert!(!configs.contains_key(&format!("homeassistant/{kind}/nestlocal_s/{key}/config")), "{key}");
    }

    let s = b.shown(&dev, &Fields::new());
    assert_eq!((&s["last_motion"], &s["illuminance"]), (&Value::Null, &Value::Null), "before any reading");
    assert_eq!(s["occupancy"], json!(false));
    assert!(!s.contains_key("approach") && !s.contains_key("last_approach"));
    let now = chrono::Utc::now().timestamp();
    b.occupancy.detected(now - 60);
    b.occupancy.sensed(None, Some(2503));
    let s = b.shown(&dev, &Fields::new());
    assert_eq!(s["occupancy"], json!(true));
    assert_eq!(s["last_motion"], crate::thermostat::bridge::rfc3339((now - 60) as f64));
    assert_eq!(s["illuminance"], json!(250.3));
    assert_eq!(b.shown(&Fields::new(), &Fields::new())["illuminance"], Value::Null, "no firmware reported");
}

#[test]
fn the_hot_water_schedule_shows_only_on_a_unit_with_hot_water() {
    let b = test_bridge();
    let sent = |b: &Bridge| b.mqtt.hot_water_times.lock().unwrap().clone();
    let interval = json!({"start_day": 0, "start_time": 21600, "end_day": 0, "end_time": 28800});
    b.store.merge(
        "custom_schedule.hotwater",
        &fields! {"mode" => "hotwater", "intervals" => json!([interval])},
        0,
        0,
        true,
    );
    b.publish_hot_water_times(&Fields::new());
    assert_eq!(sent(&b), None, "not remembered as sent while not connected");
    let (client, _connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    b.publish_hot_water_times(&Fields::new());
    assert_eq!(sent(&b).as_deref(), Some(""), "cleared without hot water control");
    b.publish_hot_water_times(&fields! {"has_hot_water_control" => true});
    let shown: Value = serde_json::from_str(&sent(&b).unwrap()).unwrap();
    assert_eq!(shown["days"]["mon"], json!([{"on": "06:00", "off": "08:00"}]));
    b.store.merge("custom_schedule.hotwater", &fields! {"mode" => "heat"}, 0, 0, true);
    b.publish_hot_water_times(&fields! {"has_hot_water_control" => true});
    assert_eq!(sent(&b).as_deref(), Some(""), "cleared without the schedule");
}

#[test]
fn the_schedule_topics_show_the_week_the_unit_has() {
    let b = test_bridge();
    let (client, mut connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    let day = |temp: f64| json!({"0": {"0": {"entry_type": "setpoint", "time": 23400, "temp": temp, "type": "HEAT"}}});
    let published = |b: &Bridge, c: &mut client::Connection| {
        b.publish_raw(&b.store.get("schedule.S").unwrap());
        client::Client::queued_publishes(c)
            .into_iter()
            .filter(|(t, _)| t == "nestlocal/S/schedule" || t == "nestlocal/S/heating_times")
            .collect::<Vec<_>>()
    };
    b.store.merge("schedule.S", &fields! {"schedule_mode" => "HEAT", "days" => day(20.0), "ver" => 2}, 0, 0, true);
    b.store.confirm("schedule.S", b.store.get("schedule.S").unwrap().revision);
    let unit = published(&b, &mut connection);
    assert_eq!(unit.len(), 2);
    b.store.merge("schedule.S", &fields! {"days" => day(22.0)}, 0, 0, false);
    assert_eq!(published(&b, &mut connection), unit, "a week the unit has yet to receive");
    b.store.confirm("schedule.S", b.store.get("schedule.S").unwrap().revision);
    let received = published(&b, &mut connection);
    assert_eq!(received.len(), 2, "not sent once the unit has it");
    assert_ne!(received, unit);
}

#[test]
fn the_same_state_is_not_sent_again() {
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    let (client, mut connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    let states = |c: &mut client::Connection| {
        client::Client::queued_publishes(c).into_iter().filter(|(t, _)| t == "nestlocal/S/state").count()
    };
    b.publish_state();
    assert_eq!(states(&mut connection), 1);
    b.publish_state();
    assert_eq!(states(&mut connection), 0, "sent again unchanged");
    b.mqtt.wakes.fetch_add(1, Ordering::Relaxed);
    b.publish_state();
    assert_eq!(states(&mut connection), 0, "sent for the wake count alone");
    b.store.merge("shared.S", &fields! {"target_temperature_low" => 19}, 0, 0, true);
    b.publish_state();
    assert_eq!(states(&mut connection), 1, "a change not sent");
    b.connected();
    assert_eq!(states(&mut connection), 1, "not sent again on connecting");
}

#[test]
fn readings_are_published_again_only_past_their_step() {
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    let (client, mut connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    let watcher = b.clone();
    b.store.watch(move |o| watcher.changed(o));
    b.connected();
    client::Client::queued_publishes(&mut connection);
    let sent = |c: &mut client::Connection| {
        let mut topics: Vec<_> = client::Client::queued_publishes(c).into_iter().map(|(t, _)| t).collect();
        topics.sort();
        topics
    };
    let device = |fields: Fields| {
        b.store.merge("device.S", &fields, 0, 0, true);
        b.publish_state();
    };
    device(fields! {"backplate_temperature" => 22.0, "current_humidity" => 41, "battery_level" => 3.9});
    assert_eq!(sent(&mut connection), ["nestlocal/S/raw/device", "nestlocal/S/state"]);
    device(fields! {"backplate_temperature" => 22.06, "current_humidity" => 41.4, "battery_level" => 3.901});
    assert!(sent(&mut connection).is_empty(), "readings that moved less than their step");
    device(fields! {"backplate_temperature" => 22.2});
    assert_eq!(sent(&mut connection), ["nestlocal/S/raw/device"], "the backplate's shown half degree held");
    device(fields! {"backplate_temperature" => 22.26});
    assert_eq!(sent(&mut connection), ["nestlocal/S/state"], "a new half degree");

    // A paired sensor: its temperature, not the time it last sent one.
    let sensor = |fields: Fields| b.store.merge("kryptonite.A", &fields, 0, 0, true);
    sensor(fields! {"current_temperature" => 21.0, "last_updated_at" => 1});
    assert_eq!(sent(&mut connection), ["nestlocal/S/raw/kryptonite"]);
    sensor(fields! {"current_temperature" => 21.04, "last_updated_at" => 2});
    assert!(sent(&mut connection).is_empty());
    sensor(fields! {"current_temperature" => 21.1, "last_updated_at" => 3});
    assert_eq!(sent(&mut connection), ["nestlocal/S/raw/kryptonite"]);
}

#[tokio::test]
async fn a_change_to_several_buckets_sends_one_state() {
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    let (client, mut connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    b.publish_state();
    client::Client::queued_publishes(&mut connection);
    let watcher = b.clone();
    b.store.watch(move |o| watcher.changed(o));
    tokio::spawn(b.clone().publish_changes());

    // As the unit's PUT merges them: one bucket at a time, nothing awaited.
    b.store.merge("device.S", &fields! {"fan_timer_duration" => 1800}, 0, 0, true);
    b.store.merge("shared.S", &fields! {"target_temperature_low" => 19}, 0, 0, true);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let topics: Vec<_> = client::Client::queued_publishes(&mut connection);
    let states: Vec<Value> = topics
        .iter()
        .filter(|(t, _)| t == "nestlocal/S/state")
        .map(|(_, p)| serde_json::from_slice(p).unwrap())
        .collect();
    assert_eq!(states.len(), 1, "{:?}", topics.iter().map(|(t, _)| t).collect::<Vec<_>>());
    assert_eq!((&states[0]["fan_timer_duration"], &states[0]["target_low"]), (&json!("30"), &json!(19)));
    assert!(topics.iter().any(|(t, _)| t == "nestlocal/S/raw/device"));
    assert!(topics.iter().any(|(t, _)| t == "nestlocal/S/raw/shared"));
}

#[test]
fn a_boost_stepping_down_or_ending_is_seen_once() {
    let now = chrono::Utc::now().timestamp();
    let boost = |left: i64| obj(json!({"hot_water_boost_time_to_end": now + left}));
    let mut seen = None;
    assert!(!boost_stepped(&boost(2220), &mut seen), "the first look");
    assert!(!boost_stepped(&boost(2210), &mut seen), "37 min shown still");
    assert!(boost_stepped(&boost(2160), &mut seen), "down to 36 min");
    assert!(!boost_stepped(&boost(2150), &mut seen));
    assert!(boost_stepped(&boost(-1), &mut seen), "ended");
    assert!(!boost_stepped(&Fields::new(), &mut seen), "none, as before");
}

#[test]
fn hot_water_controls_come_with_the_equipment_and_read_its_fields() {
    let announced = |dev: Fields| {
        let b = test_bridge();
        b.announce(&dev, &Fields::new());
        let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
        [("number", "hot_water_boost"), ("switch", "hot_water_schedule")]
            .map(|(component, key)| configs.keys().any(|t| t.contains(component) && t.contains(key)))
    };
    assert_eq!(announced(Fields::new()), [false, false]);
    assert_eq!(announced(obj(json!({"has_hot_water_control": true}))), [true, true]);

    let now = chrono::Utc::now().timestamp();
    let read = |dev: Value| {
        let s = state(&obj(dev), &Fields::new());
        (s["hot_water_boost"].as_i64().unwrap(), s["hot_water_schedule"].as_bool().unwrap())
    };
    assert_eq!(read(json!({})), (0, true), "a unit that has said nothing follows its schedule");
    assert_eq!(read(json!({"hot_water_mode": "off", "hot_water_boost_time_to_end": 0})), (0, false));
    for (left, shown) in [(60, 1), (90, 2), (1800, 30), (1830, 31), (2220, 37), (4500, 75), (90000, 1500)] {
        assert_eq!(read(json!({"hot_water_boost_time_to_end": now + left})).0, shown, "{left} s left");
    }
    assert_eq!(read(json!({"hot_water_boost_time_to_end": now - 5})).0, 0, "a boost that ended");
    assert!(switch_on(&obj(json!({"hot_water_boost_time_to_end": now + 60})), "hot_water_boost"));
    assert!(!switch_on(&obj(json!({"hot_water_mode": "off"})), "hot_water_schedule"));
    assert!(switch_on(&obj(json!({"learning_mode": true})), "learning_mode"));
}

/// Equipment with everything discovery can announce.
fn everything() -> (Fields, Fields) {
    (
        obj(json!({"has_fan": true, "has_air_filter": true, "has_hot_water_control": true, "has_humidifier": true,
                "has_dehumidifier": true, "has_x2_heat": true, "has_x3_heat": true, "has_aux_heat": true,
                "has_alt_heat": true, "has_x2_alt_heat": true, "has_emer_heat": true, "has_x2_cool": true,
                "has_x3_cool": true, "fan_timer_duration": 900, "filter_runtime_sec": 7200,
                "fan_mode": "duty-cycle", "fan_duty_cycle": 1800, "fan_duty_start_time": 0,
                "fan_duty_end_time": 82800, "temperature_scale": "C", "has_heat_pump": true,
                "heat_pump_aux_threshold": 4.5, "heat_pump_aux_threshold_enabled": true,
                "heat_pump_comp_threshold": -31.5, "heat_pump_comp_threshold_enabled": false,
                "heatpump_savings": "balanced", "emer_heat_enable": false})),
        obj(json!({"can_heat": true, "can_cool": true, "target_temperature_type": "range"})),
    )
}

#[test]
fn every_entity_reads_the_state_and_commands_what_commands_take() {
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    b.store.merge(
        "schedule.S",
        &fields! {"schedule_mode" => "RANGE", "days" => json!({"0":{"0":{"time":0,"temp-min":18,"temp-max":25}}})},
        0,
        0,
        true,
    );
    b.band.set_shown(Some(crate::nlclient::band::Shown { heat: Some(0.39), cool: Some(0.28) }));
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let s = b.shown(&dev, &sh);
    let mut ids = std::collections::BTreeSet::new();
    for (topic, config) in &configs {
        let c: Value = serde_json::from_str(config).unwrap();
        let id = c["unique_id"].as_str().unwrap();
        assert!(ids.insert(id.to_string()), "{topic}: unique_id {id} used twice");
        let component = topic.split('/').nth(1).unwrap();
        assert_eq!(c["default_entity_id"], json!(format!("{component}.{id}")), "{topic}");
        assert!(c.get("object_id").is_none(), "{topic}");
        let key = id.strip_prefix("nestlocal_s_").unwrap_or_else(|| panic!("{topic}: unique_id {id}"));
        assert!(topic.ends_with(&format!("/nestlocal_s/{key}/config")), "{topic}");
        assert_eq!(c["availability_topic"], json!("nestlocal/S/availability"), "{topic}");
        assert_eq!(c["qos"], json!(1), "{topic}: commands the broker queues while the unit is away");
        assert_eq!(c["device"]["identifiers"], json!(["nestlocal_s"]), "{topic}");
        for (k, v) in c.as_object().unwrap() {
            let Some(v) = v.as_str() else { continue };
            // Every key a template reads, the state has.
            for (i, _) in v.match_indices("value_json.") {
                let field: String = v[i + 11..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                assert!(s.contains_key(&field), "{topic}: {k} reads {field}, which the state lacks");
            }
            if k.ends_with("state_topic") {
                assert_eq!(v, "nestlocal/S/state", "{topic}: {k}");
            }
            // Every command topic names a command (for a payload the
            // entity would send).
            if k.ends_with("command_topic") {
                let name = v.strip_prefix("nestlocal/S/set/").unwrap_or_else(|| panic!("{topic}: {k} {v}"));
                let arg = match name {
                    "mode" => "heat",
                    "preset" => "eco",
                    "fan_mode" => "auto",
                    "fan_timer_duration" | "fan_schedule_minutes" | "hold_duration" => "30",
                    "fan_schedule_start" | "fan_schedule_end" => "07:00",
                    "temperature_scale" => "F",
                    "target_humidity" => "40",
                    "screen_timeout" | "screen_brightness" => "60",
                    "heat_band" | "cool_band" => "0.2",
                    "clear_schedule" | "wake_screen" | "motion" => "PRESS",
                    n if n.ends_with("_enabled") => "ON",
                    "away_temperature_high" => "28",
                    "heat_pump_aux_threshold" => "5",
                    "heat_pump_comp_threshold" => "-10",
                    "heatpump_savings" => "max-savings",
                    // Locking takes a PIN set first.
                    "temperature_lock" => "OFF",
                    "temperature_lock_pin" => "1234",
                    n if n.starts_with("target")
                        || n.starts_with("away_temperature_")
                        || n.starts_with("temperature_lock_") =>
                    {
                        "20"
                    }
                    _ => "ON",
                };
                if matches!(name, "hold" | "hold_duration" | "schedule_enabled" | "stock_temperature_rounding") {
                    let arg = c.get("payload_press").and_then(Value::as_str).unwrap_or(arg);
                    assert!(b.apply("test", name, arg).is_ok(), "{topic}: {name} {arg}");
                } else {
                    assert!(b.fields(name, arg).is_ok(), "{topic}: {k} {name} {arg}: {:?}", b.fields(name, arg));
                }
            }
        }
    }
    // Every select's options are ones its command takes, and the state
    // shows the unit's own value as one of them.
    for (topic, config) in configs.iter().filter(|(topic, _)| topic.starts_with("homeassistant/select/")) {
        let select: Value = serde_json::from_str(config).unwrap();
        let name = select["command_topic"].as_str().unwrap().strip_prefix("nestlocal/S/set/").unwrap();
        let options = select["options"].as_array().unwrap();
        for option in options {
            assert!(b.fields(name, option.as_str().unwrap()).is_ok(), "{topic}: {option}");
        }
        assert!(options.contains(&s[name]), "{topic}: state {}", s[name]);
    }
    assert_eq!(s["filter_runtime_h"], json!(2));
}

#[test]
fn only_controls_and_readings_of_the_home_have_no_category() {
    let b = test_bridge();
    let (dev, sh) = everything();
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let mut keys: std::collections::BTreeMap<_, Vec<_>> = Default::default();
    for (topic, config) in &configs {
        let c: Value = serde_json::from_str(config).unwrap();
        let (component, key) = (topic.split('/').nth(1).unwrap(), topic.split('/').nth(3).unwrap());
        let category = c.get("entity_category").and_then(Value::as_str).unwrap_or("");
        assert!(
            category != "config" || !["sensor", "binary_sensor"].contains(&component),
            "{topic}: Home Assistant refuses a config sensor"
        );
        assert!(
            category != "diagnostic" || ["sensor", "binary_sensor"].contains(&component),
            "{topic}: a control is no diagnostic"
        );
        assert!(c["device_class"] != "problem" || category == "diagnostic", "{topic}: a fault is a diagnostic");
        if category.is_empty() && !["sensor", "binary_sensor"].contains(&component) {
            keys.entry(component.to_string()).or_default().push(key.to_string());
        }
    }
    assert_eq!(
        json!(keys),
        json!({
            "button": ["hold_renew", "wake_screen"],
            "climate": ["thermostat"],
            "number": ["hold_duration", "hot_water_boost"],
            "switch": ["emer_heat_enable", "hold", "hot_water_schedule", "schedule_enabled"],
        }),
        "the controls; the converter's test lists Zigbee2MQTT's"
    );
}

#[test]
fn the_themes_are_a_select_whose_options_follow_the_folder() {
    let b = test_bridge();
    let (dev, sh) = everything();
    let themes = Arc::new(crate::nlclient::theme::Catalog::default());
    b.attach_themes(themes.clone());
    let select = |b: &Bridge| -> Value {
        *b.mqtt.announced.lock().unwrap() = None;
        b.announce(&dev, &sh);
        let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
        serde_json::from_str(&configs["homeassistant/select/nestlocal_s/theme/config"]).unwrap()
    };
    assert_eq!(select(&b)["options"], json!([]), "none known before the theme thread reports");
    // The test catalog is filled as the theme thread fills it.
    let offered = |extra: bool| {
        let mut v = vec![("stock".to_string(), "Stock".to_string()), ("lcd".to_string(), "LCD".to_string())];
        if extra {
            v.push(("analog".to_string(), "Analog".to_string()));
        }
        v
    };
    crate::nlclient::theme::tests::set(&themes, offered(false), "lcd");
    let config = select(&b);
    assert_eq!(config["options"], json!(["Stock", "LCD"]));
    assert_eq!(config["command_topic"], json!("nestlocal/S/set/theme"));
    let s = b.shown(&dev, &sh);
    assert_eq!(s["theme"], json!("LCD"));
    assert_eq!(s["themes"], json!([{"id": "stock", "label": "Stock"}, {"id": "lcd", "label": "LCD"}]));
    assert!(config["options"].as_array().unwrap().contains(&s["theme"]));
    crate::nlclient::theme::tests::set(&themes, offered(true), "lcd");
    assert_eq!(select(&b)["options"], json!(["Stock", "LCD", "Analog"]), "a theme added is offered");
    crate::nlclient::theme::tests::set(&themes, vec![("stock".to_string(), "Stock".to_string())], "lcd");
    let config = select(&b);
    let s = b.shown(&dev, &sh);
    assert_eq!(config["options"], json!(["Stock"]));
    assert_eq!(s["theme"], json!("Stock"));
    assert!(config["options"].as_array().unwrap().contains(&s["theme"]));
}

#[test]
fn the_maintenance_band_is_offered_for_each_side_the_unit_does_once_it_takes_one() {
    use crate::nlclient::band::{Shown, Side};
    let b = test_bridge();
    let (dev, mut sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    let announced = |b: &Bridge, sh: &Fields| {
        *b.mqtt.announced.lock().unwrap() = None;
        b.announce(&dev, sh);
        let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
        configs.keys().filter(|topic| topic.contains("_band")).cloned().collect::<Vec<_>>()
    };
    assert!(announced(&b, &sh).is_empty(), "nlclient not set up to take a band");
    assert!(!b.shown(&dev, &sh).contains_key("heat_band"));
    assert!(b.apply("test", "heat_band", "0.28").is_err(), "nor a band set for it");
    assert!(!b.store.get("device.S").unwrap().value.contains_key(Side::Heat.field()));

    b.band.set_shown(Some(Shown { heat: Some(0.39), cool: None }));
    assert_eq!(
        announced(&b, &sh),
        [
            "homeassistant/number/nestlocal_s/cool_band/config",
            "homeassistant/number/nestlocal_s/heat_band/config",
            "homeassistant/switch/nestlocal_s/cool_band_auto/config",
            "homeassistant/switch/nestlocal_s/heat_band_auto/config",
        ]
    );
    sh.insert("can_cool".into(), false.into());
    assert_eq!(
        announced(&b, &sh),
        ["homeassistant/number/nestlocal_s/heat_band/config", "homeassistant/switch/nestlocal_s/heat_band_auto/config"]
    );

    // Auto: the band in force, while there is one.
    let state = |b: &Bridge| {
        let s = b.shown(&b.store.get("device.S").unwrap().value, &sh);
        [&s["heat_band"], &s["heat_band_auto"], &s["cool_band"], &s["cool_band_auto"]].map(Value::clone)
    };
    assert_eq!(state(&b), [json!(0.39), json!(true), Value::Null, json!(true)]);
    // Set: the band set, applied or not.
    b.apply("test", "heat_band", "0.2").unwrap();
    assert_eq!(state(&b), [json!(0.2), json!(false), Value::Null, json!(true)]);
    let dev = b.store.get("device.S").unwrap().value;
    assert_eq!((&dev[Side::Heat.field()], &dev[Side::Heat.auto_field()]), (&json!(0.2), &json!(false)));
    // Leaving auto keeps the band in force.
    b.apply("test", "cool_band_auto", "ON").unwrap();
    b.band.set_shown(Some(Shown { heat: Some(0.2), cool: Some(0.28) }));
    b.apply("test", "cool_band_auto", "OFF").unwrap();
    assert_eq!(state(&b), [json!(0.2), json!(false), json!(0.28), json!(false)]);
    assert!(b.apply("test", "heat_band", "0.9").is_err());
}

#[test]
fn the_state_shows_the_brightness_the_unit_shows_else_the_fields() {
    let b = test_bridge();
    let dev = obj(json!({crate::nlclient::brightness::PERCENT: 30, crate::nlclient::brightness::AUTO: false}));
    let shown = |b: &Bridge| {
        let s = b.shown(&dev, &Fields::new());
        (s["screen_brightness"].clone(), s["screen_brightness_auto"].clone())
    };
    assert_eq!(shown(&b), (json!(30), json!(false)));
    b.brightness.set_shown(Some(crate::nlclient::brightness::Shown::Auto));
    assert_eq!(shown(&b), (json!(30), json!(true)));
    b.brightness.set_shown(Some(crate::nlclient::brightness::Shown::Percent(90)));
    assert_eq!(shown(&b), (json!(90), json!(false)));
    assert_eq!(b.shown(&Fields::new(), &Fields::new())["screen_brightness"], json!(90));
    b.brightness.set_shown(None);
    assert_eq!(b.shown(&Fields::new(), &Fields::new())["screen_brightness"], Value::Null, "nothing set or shown");
    assert_eq!(b.shown(&Fields::new(), &Fields::new())["screen_brightness_auto"], json!(true));
}

#[test]
fn the_state_shows_the_battery_percentage_and_outside_power() {
    let b = test_bridge();
    let shown = |b: &Bridge, dev: &Fields| {
        let s = b.shown(dev, &Fields::new());
        (s["battery"].clone(), s["external_power"].clone())
    };
    assert_eq!(shown(&b, &Fields::new()), (Value::Null, Value::Null), "nothing reported or read");
    let dev = obj(json!({"battery_level": 3.7}));
    b.power.set(Some(true));
    assert_eq!(shown(&b, &dev), (json!(50), json!(true)));
    b.power.set(Some(false));
    assert_eq!(shown(&b, &dev), (json!(50), json!(false)));
    let (dev, sh) = everything();
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let battery: Value = serde_json::from_str(&configs["homeassistant/sensor/nestlocal_s/battery/config"]).unwrap();
    assert_eq!((&battery["device_class"], &battery["unit_of_measurement"]), (&json!("battery"), &json!("%")));
    let plug: Value =
        serde_json::from_str(&configs["homeassistant/binary_sensor/nestlocal_s/external_power/config"]).unwrap();
    assert_eq!(plug["device_class"], json!("plug"));
}

#[test]
fn number_entities_offer_what_their_commands_take() {
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    b.store.merge(
        "schedule.S",
        &fields! {"schedule_mode" => "RANGE", "days" => json!({"0":{"0":{"time":0,"temp-min":18,"temp-max":25}}})},
        0,
        0,
        true,
    );
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let numbers: Vec<Value> = configs
        .iter()
        .filter(|(topic, _)| topic.starts_with("homeassistant/number/"))
        .map(|(_, c)| serde_json::from_str(c).unwrap())
        .collect();
    assert_eq!(numbers.len(), 11);
    for c in numbers {
        let name = c["command_topic"].as_str().unwrap().strip_prefix("nestlocal/S/set/").unwrap();
        let (min, max) = (c["min"].as_f64().unwrap(), c["max"].as_f64().unwrap());
        for (v, ok) in [(min, true), (max, true), (min - 0.5, false), (max + 0.5, false)] {
            let accepted = if name == "hold_duration" {
                b.apply("test", name, &v.to_string()).is_ok()
            } else {
                b.fields(name, &v.to_string()).is_ok()
            };
            assert_eq!(accepted, ok, "{name} {v}");
        }
    }
}

/// The next PUBLISH the loopback broker gets that matches: its topic,
/// payload and retain flag.
async fn published(
    broker: &mut tokio::net::TcpStream,
    buf: &mut bytes::BytesMut,
    want: impl Fn(&str, &[u8]) -> bool,
) -> (String, Vec<u8>, bool) {
    let read = async {
        loop {
            let (header, body) = client::tests::read_packet(broker, buf).await;
            if header >> 4 != 3 {
                continue;
            }
            let (topic, payload) = client::tests::publish_of(header, &body);
            if want(&topic, &payload) {
                return (topic, payload, header & 1 == 1);
            }
        }
    };
    // Generous: a loaded CI runner can stall for seconds; a publish that comes passes at once.
    tokio::time::timeout(Duration::from_secs(30), read).await.expect("no such publish")
}

#[test]
fn opentherm_has_separate_state_and_discovery() {
    use crate::nlclient::eventlog::Reader;
    let b = test_bridge();
    let dev = Fields::new();
    let sh = Fields::new();
    b.announce(&dev, &sh);
    assert!(!b.mqtt.announced.lock().unwrap().as_ref().unwrap().keys().any(|t| t.contains("/opentherm_")));
    let now = chrono::Utc::now();
    let logged = now.format("%Y-%m-%dT%H:%M:%S");
    b.opentherm.line(&format!(
        r#"{logged} %RemoteModulatingBoilerInfo {{"fields":[{{"name":"OpenThermCapable","type":"boolean"}}]}}"#
    ));
    b.opentherm.line(&format!("{logged} RemoteModulatingBoilerInfo true"));
    b.opentherm.line(&format!(
        r#"{logged} %RemoteModulatingBoilerDiag {{"fields":[{{"name":"Timestamp","type":"integer"}},{{"name":"SourceOn","type":["integer","null"]}},{{"name":"BoilerSupplyWaterOutTemp","type":["decimal","null"]}}]}}"#
    ));
    b.opentherm.line(&format!("{logged} RemoteModulatingBoilerDiag {} 1 55.5", now.timestamp()));
    b.opentherm.tick(now.timestamp());
    let snapshot = b.opentherm.snapshot();
    assert!(snapshot.online);
    assert_eq!(snapshot.values["flow_temperature"], json!(55.5));
    assert!(snapshot.values["pressure"].is_null());
    assert!(!b.shown(&dev, &sh).contains_key("flow_temperature"));
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    assert_eq!(
        configs.keys().filter(|t| t.contains("/opentherm_")).count(),
        crate::thermostat::opentherm::METRICS.len()
    );
    let config: Value =
        serde_json::from_str(&configs["homeassistant/binary_sensor/nestlocal_s/opentherm_flame/config"]).unwrap();
    assert_eq!(config["device"]["identifiers"], json!(["nestlocal_s_boiler"]));
    assert_eq!(config["device"]["name"], "Nest Thermostat OpenTherm Boiler");
    assert_eq!(config["device"]["model"], "Boiler via Heat Link (OpenTherm)");
    assert_eq!(config["device"]["via_device"], "nestlocal_s");
    assert_eq!(config["state_topic"], "nestlocal/S/opentherm/state");
    assert_eq!(config["availability_mode"], "all");
    assert!(config.get("command_topic").is_none());
    assert!(config.get("availability_topic").is_none());
    let counter: Value =
        serde_json::from_str(&configs["homeassistant/sensor/nestlocal_s/opentherm_burner_hours/config"]).unwrap();
    assert_eq!(counter["state_class"], "total_increasing");
    assert_eq!(counter["availability_topic"], "nestlocal/S/availability");

    let fields = [
        ("OpenThermCapable", "boolean"),
        ("DomesticHotWaterCapable", "integer"),
        ("DomesticHotWaterTankless", "integer"),
        ("DomesticHotWaterMinSetpoint", "decimal"),
        ("DomesticHotWaterMaxSetpoint", "decimal"),
    ]
    .map(|(name, ty)| json!({"name": name, "type": ty}));
    b.opentherm.line(&format!("{logged} %RemoteModulatingBoilerInfo {}", json!({"fields": fields})));
    b.opentherm.line(&format!("{logged} RemoteModulatingBoilerInfo true 1 1 35 72"));
    b.opentherm.tick(now.timestamp());
    let dev = fields! {
        "has_hot_water_temperature" => true, "hot_water_temperature" => 50,
        "radiant_control_enabled" => true, "max_nighttime_preconditioning_seconds" => 3600
    };
    b.store.merge("device.S", &dev, 0, 0, true);
    b.announce(&dev, &sh);
    let radiant: Value = serde_json::from_str(
        &b.mqtt.announced.lock().unwrap().as_ref().unwrap()
            ["homeassistant/number/nestlocal_s/true_radiant_max_duration/config"],
    )
    .unwrap();
    assert_eq!(radiant["mode"], "slider");
    assert_eq!(
        (radiant["min"].as_i64(), radiant["max"].as_i64(), radiant["step"].as_i64()),
        (Some(1), Some(5), Some(1))
    );
    for key in ["dhw", "boiler_dhw"] {
        let topic = format!("homeassistant/climate/nestlocal_s/{key}/config");
        let config: Value = serde_json::from_str(&b.mqtt.announced.lock().unwrap().as_ref().unwrap()[&topic]).unwrap();
        assert!(config["device"].get("sw_version").is_none());
        assert!(!config["device"].get("model").is_some_and(Value::is_null));
        assert_eq!(config["name"], "Domestic hot water");
        assert_eq!(config["current_temperature_topic"], "nestlocal/S/opentherm/state");
        assert_eq!(config["temperature_state_topic"], "nestlocal/S/state");
        assert_eq!(config["temperature_command_topic"], "nestlocal/S/set/opentherm_hot_water_target");
        assert_eq!((config["min_temp"].as_i64(), config["max_temp"].as_i64()), (Some(35), Some(72)));
    }
    b.apply("mqtt", "opentherm_hot_water_target", "52.0").unwrap();
    assert_eq!(b.store.get("device.S").unwrap().value["hot_water_temperature"], 52);
    for target in [35, 72] {
        b.apply("mqtt", "opentherm_hot_water_target", &target.to_string()).unwrap();
        assert_eq!(b.store.get("device.S").unwrap().value["hot_water_temperature"], target);
    }
    for invalid in ["52.5", "34", "73"] {
        assert!(b.apply("mqtt", "opentherm_hot_water_target", invalid).is_err());
    }
    b.opentherm.line(&format!("{logged} RemoteModulatingBoilerInfo true 1 1 null null"));
    b.opentherm.tick(now.timestamp());
    b.announce(&dev, &sh);
    for key in ["dhw", "boiler_dhw"] {
        let topic = format!("homeassistant/climate/nestlocal_s/{key}/config");
        let config: Value = serde_json::from_str(&b.mqtt.announced.lock().unwrap().as_ref().unwrap()[&topic]).unwrap();
        assert_eq!((config["min_temp"].as_i64(), config["max_temp"].as_i64()), (Some(40), Some(65)));
    }
    b.apply("mqtt", "opentherm_hot_water_target", "65").unwrap();
    assert!(b.apply("mqtt", "opentherm_hot_water_target", "66").is_err());
}

#[tokio::test]
async fn numeric_boost_discovery_retires_legacy_control_types() {
    let b = test_bridge();
    b.store.merge("device.S", &fields! {"has_hot_water_control" => true}, 0, 0, true);
    b.store.merge("shared.S", &Fields::new(), 0, 0, true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker = client::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
    b.run(&broker, "", "", None, false);
    let (mut conn, _) = listener.accept().await.unwrap();
    let mut buf = bytes::BytesMut::new();
    client::tests::read_packet(&mut conn, &mut buf).await;
    tokio::io::AsyncWriteExt::write_all(&mut conn, client::tests::CONNACK).await.unwrap();
    let (_, payload, retain) =
        published(&mut conn, &mut buf, |t, _| t == "homeassistant/number/nestlocal_s/opentherm_supply_limit/config")
            .await;
    assert!(payload.is_empty() && retain, "the next-start supply limit is removed");
    let (_, payload, retain) =
        published(&mut conn, &mut buf, |t, _| t == "homeassistant/select/nestlocal_s/hot_water_boost/config").await;
    assert!(payload.is_empty() && retain);
    let (_, payload, retain) =
        published(&mut conn, &mut buf, |t, _| t == "homeassistant/switch/nestlocal_s/hot_water_boost/config").await;
    assert!(payload.is_empty() && retain);
    let (_, payload, retain) =
        published(&mut conn, &mut buf, |t, _| t == "homeassistant/number/nestlocal_s/hot_water_boost/config").await;
    let config: Value = serde_json::from_slice(&payload).unwrap();
    assert!(retain);
    assert_eq!(
        (config["min"].as_i64(), config["max"].as_i64(), config["step"].as_i64()),
        (Some(0), Some(120), Some(1))
    );
    assert_eq!(config["command_topic"], "nestlocal/S/set/hot_water_boost");
    assert!(config.get("options").is_none());
}

#[test]
fn discovery_takes_the_names_given() {
    let named =
        Naming::load("/nonexistent/nestlocal-ha.json", "S", Some("Nest FamRm".into()), Some("nest_famrm".into()));
    let b =
        Bridge::new("nestlocal", "homeassistant", "S", temp_store(), Arc::new(Outdoor::default()), None, false, named);
    let (dev, sh) = everything();
    // Not connected: nothing to remove the old entities from, so nothing is announced.
    b.announce(&dev, &sh);
    assert!(b.mqtt.announced.lock().unwrap().is_none());
    let wanted = b.naming.lock().unwrap().wanted.clone();
    b.naming.lock().unwrap().announced = wanted;
    b.announce(&dev, &sh);
    let configs = b.mqtt.announced.lock().unwrap().clone().unwrap();
    let climate: Value = serde_json::from_str(&configs["homeassistant/climate/nestlocal_s/thermostat/config"]).unwrap();
    assert_eq!(climate["default_entity_id"], json!("climate.nest_famrm_thermostat"));
    assert_eq!(climate["unique_id"], json!("nestlocal_s_thermostat"), "Home Assistant's entity stays the same one");
    assert_eq!(climate["device"]["name"], json!("Nest FamRm"));
    assert_eq!(climate["device"]["identifiers"], json!(["nestlocal_s"]));
}

#[tokio::test]
async fn a_new_root_removes_the_entities_then_announces_them_again() {
    let dir = std::env::temp_dir().join(format!("nestlocal-rename-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("ha.json").to_string_lossy().into_owned();
    let _ = std::fs::remove_file(&store);
    let named = Naming::load(&store, "S", None, Some("nest_famrm".into()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b =
        Bridge::new("nestlocal", "homeassistant", "S", temp_store(), Arc::new(Outdoor::default()), None, false, named);
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    let broker = client::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
    b.run(&broker, "", "", None, false);
    let (mut conn, _) = listener.accept().await.unwrap();
    let mut buf = bytes::BytesMut::new();
    client::tests::read_packet(&mut conn, &mut buf).await; // CONNECT
    tokio::io::AsyncWriteExt::write_all(&mut conn, client::tests::CONNACK).await.unwrap();

    let climate = "homeassistant/climate/nestlocal_s/thermostat/config";
    let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == climate).await;
    assert!(payload.is_empty() && retain, "the old entity is not removed first");
    assert!(std::fs::read(&store).is_err(), "the new root is saved before Home Assistant has it");
    let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == climate).await;
    assert!(retain);
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap()["default_entity_id"],
        json!("climate.nest_famrm_thermostat")
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({"device": "Nest Thermostat", "root": "nest_famrm", "unconfirmed": true, "matter_label": null})
    );

    // Home Assistant starts: it may have missed that, so it is done again.
    let set = |topic: &str, payload: &[u8]| client::tests::publish_packet(topic, payload);
    tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
    let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == climate).await;
    assert!(payload.is_empty(), "not removed again for a Home Assistant that may have missed it");
    let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == climate).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap()["default_entity_id"],
        json!("climate.nest_famrm_thermostat")
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert_eq!(saved["unconfirmed"], json!(false));

    // Once it surely has it, a restart only announces.
    tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
    let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == climate).await;
    assert!(!payload.is_empty(), "removed again after Home Assistant had it");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn bridge_over_a_loopback_broker() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    let broker = client::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
    b.run(&broker, "", "", None, false);
    let (mut conn, _) = listener.accept().await.unwrap();
    let mut buf = bytes::BytesMut::new();
    client::tests::read_packet(&mut conn, &mut buf).await; // CONNECT
    tokio::io::AsyncWriteExt::write_all(&mut conn, client::tests::CONNACK).await.unwrap();

    // On connecting: availability (offline: no nlclient to vouch for the
    // unit), discovery and the state, all retained.
    let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/availability").await;
    assert_eq!((payload.as_slice(), retain), (&b"offline"[..], true));
    let cooling = "homeassistant/binary_sensor/nestlocal_s/cooling/config";
    let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == cooling).await;
    assert!(retain && !payload.is_empty());
    let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/state").await;
    assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["mode"], json!("heat_cool"));

    // A command changes the bucket; the bridge publishes the bucket and
    // the state again.
    let set = |topic: &str, payload: &[u8]| client::tests::publish_packet(topic, payload);
    tokio::io::AsyncWriteExt::write_all(&mut conn, &set("nestlocal/S/set/target_low", b" 18.7 \n")).await.unwrap();
    let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/raw/shared").await;
    let raw: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!((&raw["target_temperature_low"], &raw["target_change_pending"]), (&json!(18.5), &json!(true)));

    // Equipment that can no longer cool: its entities are removed.
    tokio::io::AsyncWriteExt::write_all(&mut conn, &set("nestlocal/S/set/raw/shared", br#"{"can_cool": false}"#))
        .await
        .unwrap();
    let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == cooling).await;
    assert!(payload.is_empty() && retain, "cooling entity not removed");
    // Home Assistant back: everything announced again, the unchanged too.
    tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
    let (_, payload, _) =
        published(&mut conn, &mut buf, |t, _| t == "homeassistant/binary_sensor/nestlocal_s/leaf/config").await;
    assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["unique_id"], json!("nestlocal_s_leaf"));
}

#[test]
fn paired_sensor_discovery_and_commands_follow_the_live_roster() {
    use crate::sensor::paired::offer;
    let b = test_bridge();
    let a = "18B4300000000001";
    let other = "18B4300000000002";
    let announced = || {
        b.announce(&fields! {}, &fields! {});
        let configs = b.mqtt.announced.lock().unwrap();
        let (_, config) = configs.as_ref()?.iter().find(|(key, _)| key.ends_with("/paired_sensor/config"))?;
        Some(serde_json::from_str::<Value>(config).unwrap())
    };
    assert!(announced().is_none());
    offer(&b, &[(a, "Bedroom")]);
    assert_eq!(announced().unwrap()["options"], json!([format!("Bedroom [{a}]"), "Backplate"]));
    offer(&b, &[(a, "Bedroom"), (other, "Bedroom")]);
    let discovery = announced().unwrap();
    let command = discovery["command_topic"].as_str().unwrap();
    assert_eq!(command, "nestlocal/S/set/paired_sensor");
    assert_eq!(discovery["options"], json!([format!("Bedroom [{a}]"), format!("Bedroom [{other}]"), "Backplate"]));
    assert_eq!(b.shown(&fields! {}, &fields! {})["paired_sensor"], "backplate");
    b.message(command, a.to_ascii_lowercase().as_bytes());
    assert_eq!(b.shown(&fields! {}, &fields! {})["paired_sensor"], a);
    b.message(command, discovery["options"][1].as_str().unwrap().as_bytes());
    assert_eq!(b.shown(&fields! {}, &fields! {})["paired_sensor"], other);
    assert_eq!(
        b.shown(&fields! {}, &fields! {})["paired_sensors"],
        json!([{"id":a,"label":"Bedroom"},{"id":other,"label":"Bedroom"},{"id":"backplate","label":"Backplate"}])
    );
    offer(&b, &[(a, "Office")]);
    assert_eq!(b.shown(&fields! {}, &fields! {})["paired_sensor"], "backplate");
    assert_eq!(announced().unwrap()["options"], json!([format!("Office [{a}]"), "Backplate"]));
    // No description: named after its room, the thermostat's when it has none of its own.
    offer(&b, &[(a, "")]);
    assert_eq!(announced().unwrap()["options"], json!([format!("Living Room [{a}]"), "Backplate"]));
    assert_eq!(b.paired_sensors()[0].label, "Living Room");
    offer(&b, &[]);
    assert!(announced().is_none());
    assert!(!b.shown(&fields! {}, &fields! {}).contains_key("paired_sensors"));
    assert!(b.apply("mqtt", "paired_sensor", other).is_err());
}

#[test]
fn external_and_official_sensors_follow_live_file_changes() {
    use crate::thermostat::bridge::tests::{eventually, external_sensor};
    let b = test_bridge();
    let dir = tempfile::tempdir().unwrap();
    let sensor = external_sensor(&b, dir.path());
    let external = sensor.bucket.strip_prefix("kryptonite.").unwrap();
    let mut config = crate::flags::parse(&[]).ok().unwrap();
    config.serial.clone_from(&b.serial);
    config.sensors = dir.path().join("sensors.json").to_str().unwrap().into();
    config.external_temperature_store = dir.path().join("identity").to_str().unwrap().into();
    config.settings = dir.path().join("settings").to_str().unwrap().into();
    crate::sensor::paired::start(&config, &b.store, 5);
    let ids = || b.paired_menu().choices.into_iter().map(|c| c.id).collect::<Vec<_>>();
    let selected = || b.shown(&fields! {}, &fields! {})["paired_sensor"].clone();
    assert_eq!(ids(), [external, "backplate"]);
    b.command("paired_sensor", b"backplate");
    b.command("external_temperature", b"20");
    assert_eq!(selected(), "backplate", "an incoming reading must respect the explicit selection");
    b.command("paired_sensor", external.as_bytes());
    assert_eq!(selected(), external);
    let official = "18B4300000000001";
    std::fs::write(
        &config.sensors,
        json!({"sensors":[{"id":official,"label":"Hall","key":"AAAAAAAAAAAAAAAAAAAAAA=="}]}).to_string(),
    )
    .unwrap();
    eventually(|| ids() == [official, external, "backplate"]);
    b.command("paired_sensor", official.as_bytes());
    assert_eq!(selected(), official);
    std::fs::write(
        &config.settings,
        format!(
            r#"<settings>
  <s key="associated_rcs_sensors" value="kryptonite.{official},"/>
  <s key="kryptonite.{official}.key" value="AAAAAAAAAAAAAAAAAAAAAA=="/>
</settings>"#
        ),
    )
    .unwrap();
    std::fs::remove_file(&config.sensors).unwrap();
    eventually(|| std::path::Path::new(&config.sensors).exists());
    assert_eq!(ids(), [official, external, "backplate"]);
    assert_eq!(selected(), official);
    std::fs::write(&config.sensors, r#"{"sensors":[]}"#).unwrap();
    eventually(|| ids() == [external, "backplate"]);
    assert_eq!(selected(), "backplate");
    assert!(b.apply("mqtt", "paired_sensor", official).is_err());
}

#[test]
fn retained_theme_deployment_commands_are_not_replayed() {
    let b = test_bridge();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    b.mqtt.theme_install.set(tx).unwrap();
    let topic = "nestlocal/S/set/theme_install";
    let payload = br#"{"op":"status","job":"00000000-0000-0000-0000-000000000001"}"#;
    client::Handler::message(&*b, topic, payload, true);
    assert!(rx.try_recv().is_err());
    client::Handler::message(&*b, topic, payload, false);
    assert_eq!(rx.try_recv().unwrap().request["op"], "status");
}

#[test]
fn non_mqtt_theme_requests_use_the_same_bounded_worker() {
    let b = test_bridge();
    let (tx, worker) = std::sync::mpsc::sync_channel(1);
    b.mqtt.theme_install.set(tx).unwrap();
    let request = serde_json::json!({"op":"inventory"});
    let reply = b.submit_theme_request(request.clone()).unwrap();
    assert!(b.submit_theme_request(request.clone()).is_err());
    let job = worker.recv().unwrap();
    assert_eq!(job.request, request);
    let inventory = serde_json::json!({"protocol":1,"active":"stock"});
    job.reply.unwrap().send(inventory.clone()).unwrap();
    assert_eq!(reply.recv().unwrap(), inventory);
    assert!(b.submit_theme_request(request).is_ok());
}

#[test]
fn deployment_capability_is_cleared_only_if_themes_are_disabled() {
    let topic = "nestlocal/S/theme_install/inventory";
    for enabled in [false, true] {
        let b = test_bridge();
        let (client, mut connection) = client::Client::connected_for_tests();
        let _ = b.mqtt.client.set(client);
        b.mqtt.themes_enabled.store(enabled, Ordering::Relaxed);
        b.connected();
        if enabled {
            assert!(connection.queued_publish(topic).is_none(), "do not clear while waiting for enabled themes");
            b.attach_themes(Arc::new(crate::nlclient::theme::Catalog::default()));
            let (payload, qos, retained) = connection.queued_publish(topic).unwrap();
            let inventory: Value = serde_json::from_slice(&payload).unwrap();
            assert!(retained && qos == 1 && inventory["protocol"] == 1);
        } else {
            assert_eq!(connection.queued_publish(topic), Some((Vec::new(), 1, true)));
        }
    }
}

#[test]
fn each_paired_sensor_is_a_device_with_its_own_state_until_it_is_gone() {
    use crate::nlclient::eventlog::Reader;
    let b = test_bridge();
    let (dev, sh) = everything();
    b.store.merge("device.S", &dev, 0, 0, true);
    b.store.merge("shared.S", &sh, 0, 0, true);
    let (client, mut connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    let id = "18B4300000000001";
    b.store.merge(&format!("kryptonite.{id}"), &fields! {"description" => "Hall"}, 0, 0, true);
    let mut associate = |sensors: Vec<&str>| {
        b.store.merge("rcs_settings.S", &fields! {"associated_rcs_sensors" => sensors}, 0, 0, true);
        b.publish_state();
        client::Client::queued_publishes(&mut connection)
    };
    let now = chrono::Utc::now();
    b.readings.line(&format!(
        "{} KR1Data \"kryptonite.{id}\" 20.8 20.8 20.8 20.8 20.8 87 1334 -71",
        now.format("%Y-%m-%dT%H:%M:%S")
    ));

    let sent = associate(vec!["kryptonite.18B4300000000001"]);
    let state = sent.iter().find(|(t, _)| t == "nestlocal/S/sensors/18B4300000000001").expect("its state");
    let state: Value = serde_json::from_slice(&state.1).unwrap();
    assert_eq!((state["name"].clone(), state["temperature"].clone()), (json!("Hall"), json!(20.8)));
    assert_eq!((state["battery"].clone(), state["rssi"].clone()), (json!(87), json!(-71)));
    let config = sent
        .iter()
        .find(|(t, _)| t == "homeassistant/sensor/nestlocal_s/sensor_18b4300000000001_temperature/config")
        .expect("its temperature entity");
    let config: Value = serde_json::from_slice(&config.1).unwrap();
    assert_eq!(config["device"]["name"], "Hall Temperature Sensor");
    assert_eq!(config["device"]["serial_number"], id);
    assert_eq!(config["device"]["via_device"], "nestlocal_s");
    assert_eq!(config["state_topic"], "nestlocal/S/sensors/18B4300000000001");

    let sent = associate(vec![]);
    let cleared: Vec<_> = sent.iter().filter(|(_, payload)| payload.is_empty()).map(|(t, _)| t.as_str()).collect();
    assert!(cleared.contains(&"nestlocal/S/sensors/18B4300000000001"), "{cleared:?}");
    assert!(cleared.contains(&"homeassistant/sensor/nestlocal_s/sensor_18b4300000000001_battery/config"));
}

#[test]
fn a_sensor_gone_since_an_earlier_run_loses_its_retained_state_and_entities() {
    let b = test_bridge();
    let (client, mut connection) = client::Client::connected_for_tests();
    let _ = b.mqtt.client.set(client);
    let retained = |id: &str| b.message(&format!("nestlocal/S/sensors/{id}"), br#"{"temperature":20.8}"#);
    retained("18B4300000000009");
    assert!(client::Client::queued_publishes(&mut connection).is_empty(), "left alone before the list is known");
    b.store.merge(
        "rcs_settings.S",
        &fields! {"associated_rcs_sensors" => vec!["kryptonite.18B4300000000001"]},
        0,
        0,
        true,
    );
    retained("18B4300000000001");
    assert!(client::Client::queued_publishes(&mut connection).is_empty(), "a paired sensor's is kept");
    retained("18B4300000000009");
    let cleared: Vec<_> = client::Client::queued_publishes(&mut connection)
        .into_iter()
        .filter(|(_, payload)| payload.is_empty())
        .map(|(topic, _)| topic)
        .collect();
    assert!(cleared.contains(&"nestlocal/S/sensors/18B4300000000009".to_string()));
    assert!(cleared.contains(&"homeassistant/sensor/nestlocal_s/sensor_18b4300000000009_last_seen/config".to_string()));
    assert_eq!(cleared.len(), 5);
}

#[test]
fn the_calibration_is_offered_where_nlclient_takes_it_and_the_backplate_stays_its_own() {
    use crate::nlclient::calibration::FIELD;
    let b = test_bridge();
    let (mut dev, sh) = everything();
    dev.insert("backplate_temperature".into(), json!(24.0));
    b.store.merge("device.S", &dev, 0, 0, true);
    let topic = "homeassistant/number/nestlocal_s/backplate_temperature_offset/config";
    let announced = |b: &Bridge| {
        *b.mqtt.announced.lock().unwrap() = None;
        b.announce(&dev, &sh);
        b.mqtt.announced.lock().unwrap().clone().unwrap().contains_key(topic)
    };
    let state = |b: &Bridge| b.shown(&b.store.get("device.S").unwrap().value, &sh);
    assert!(!announced(&b) && !state(&b).contains_key("backplate_temperature_offset"));
    assert!(b.apply("test", "backplate_temperature_offset", "1").is_err());

    b.calibration.update(Some("812 0 0"));
    assert!(announced(&b));
    assert_eq!(state(&b)["backplate_temperature_offset"], json!(0));
    b.apply("test", "backplate_temperature_offset", "-1.5").unwrap();
    assert_eq!(b.store.get("device.S").unwrap().value[FIELD], json!(-1.5));
    assert_eq!(state(&b)["backplate_temperature_offset"], json!(-1.5));
    assert!(b.apply("test", "backplate_temperature_offset", "5.1").is_err());

    // nlclient's bucket has the corrected reading, its state file the backplate's.
    b.calibration.update(Some("812 -15 2550"));
    assert_eq!(state(&b)["backplate_temperature"], json!(25.5));
    b.calibration.update(Some("812 0 0"));
    assert_eq!(state(&b)["backplate_temperature"], json!(25.5), "the bucket's still has the offset");
    let own = crate::fields! {"backplate_temperature" => 25.4};
    b.store.merge("device.S", &own, 0, 0, true);
    assert_eq!(state(&b)["backplate_temperature"], b.shown(&own, &sh)["backplate_temperature"]);
}
