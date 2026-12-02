//! Preserve the thermostat's paired KR1s before nlclient reconciles its swarm.
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use nest_sensors::{Paired, Roster};
use serde_json::Value;

use super::{listed, nlsettings, structure_key, DEFAULT_WHERE};
use crate::{cloud::store::Store, fields, flags::Config, logf};

fn load(path: &Path) -> io::Result<Option<Roster>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut file: Roster =
        serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid paired sensor file"))?;
    file.validate()?;
    Ok(Some(file))
}

fn bucket(sensor: &Paired) -> String {
    format!("kryptonite.{}", sensor.id)
}

fn stand_in(config: &Config) -> String {
    super::read_identity(Path::new(&config.external_temperature_store))
        .map(|s| s.id)
        .unwrap_or_else(|| super::sensor_id(&config.serial))
}

fn escaped(s: &str) -> String {
    use std::fmt::Write;
    let mut value = String::new();
    for ch in s.chars() {
        match ch {
            '&' => value.push_str("&amp;"),
            '"' => value.push_str("&quot;"),
            '<' => value.push_str("&lt;"),
            '>' => value.push_str("&gt;"),
            ch if ch.is_ascii() => value.push(ch),
            ch => write!(value, "&#{};", u32::from(ch)).unwrap(),
        }
    }
    value
}

fn reconcile(path: &Path, mut stock: Roster, ours: &str) -> io::Result<Roster> {
    stock.sensors.retain(|s| s.id != ours);
    let mut roster = if let Some(mut saved) = load(path)? {
        let count = saved.sensors.len();
        for mut sensor in stock.sensors {
            if !saved.sensors.iter().any(|s| s.id == sensor.id) {
                sensor.enabled = false;
                saved.sensors.push(sensor);
            }
        }
        if saved.sensors.len() == count {
            return Ok(saved);
        }
        saved
    } else if stock.sensors.is_empty() {
        return Ok(stock);
    } else {
        stock
    };
    // Preserve every native key on disk before withdrawing any association.
    roster.validate()?;
    crate::system::durable::replace(path, &serde_json::to_vec_pretty(&roster)?, 0o600)?;
    Ok(roster)
}

pub fn prepare(config: &Config, capacity: usize, thermostat_room: Option<&str>) -> io::Result<()> {
    let path = Path::new(&config.sensors);
    let settings = Path::new(&config.settings);
    let original = fs::read(settings)?;
    let ours = stand_in(config);
    let roster = reconcile(path, Roster::capture(&original)?, &ours)?;
    let mut bytes = original.clone();
    let mut associated: Vec<String> =
        std::str::from_utf8(nlsettings::value(&bytes, "associated_rcs_sensors").unwrap_or_default())
            .map_err(io::Error::other)?
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    let ours_bucket = format!("kryptonite.{ours}");
    let unknown =
        associated.iter().filter(|id| **id != ours_bucket && !roster.sensors.iter().any(|s| bucket(s) == **id)).count();
    let mut slots = capacity.saturating_sub(unknown);
    for sensor in roster.sensors.iter().filter(|s| s.id != ours) {
        let id = bucket(sensor);
        if sensor.enabled && slots > 0 {
            slots -= 1;
            if !associated.contains(&id) {
                associated.push(id.clone());
            }
            let room = if sensor.room.is_empty() { thermostat_room.unwrap_or(DEFAULT_WHERE) } else { &sensor.room };
            for (field, value) in
                [("key", sensor.key.clone()), ("whereid", escaped(room)), ("desc", escaped(&sensor.label))]
            {
                bytes = nlsettings::set(&bytes, &format!("{id}.{field}"), &value)?;
            }
        } else {
            associated.retain(|x| *x != id);
            for field in ["key", "desc", "whereid"] {
                bytes = nlsettings::remove(&bytes, &format!("{id}.{field}"));
            }
        }
    }
    if !roster.sensors.is_empty() {
        let mut list = associated.join(",");
        if !list.is_empty() {
            list.push(',');
        }
        bytes = nlsettings::set(&bytes, "associated_rcs_sensors", &list)?;
    }
    if bytes != original {
        nlsettings::write(settings, &bytes)?;
    }
    Ok(())
}

pub type Keys = Arc<RwLock<BTreeMap<String, String>>>;

fn apply(store: &Store, serial: &str, roster: &Roster, ours: &str, slots: usize, keys: &Keys) {
    let Some(structure) = structure_key(store, serial) else { return };
    let settings = format!("rcs_settings.{serial}");
    let managed: Vec<_> = roster.sensors.iter().filter(|s| s.id != ours).map(bucket).collect();
    let ours_bucket = format!("kryptonite.{ours}");
    let other = listed(store.get(&settings).as_ref().and_then(|o| o.value.get("associated_rcs_sensors")))
        .into_iter()
        .filter(|v| v.as_str().is_some_and(|s| s != ours_bucket && !managed.iter().any(|id| id == s)))
        .count();
    let visible: Vec<_> =
        roster.sensors.iter().filter(|s| s.enabled && s.id != ours).take(slots.saturating_sub(other)).collect();
    *keys.write().unwrap() = visible.iter().map(|s| (s.id.clone(), s.key.clone())).collect();
    if managed.is_empty() {
        return;
    }
    let ids: Vec<Value> = visible.iter().map(|s| Value::from(bucket(s))).collect();
    let room = super::where_id(store, serial, None).unwrap_or_else(|| DEFAULT_WHERE.into());
    for s in visible {
        let where_id = if s.room.is_empty() { room.as_str() } else { s.room.as_str() };
        store.merge(
            &bucket(s),
            &fields! {
                "model" => "KR1",
                "serial_number" => s.id.as_str(),
                "where_id" => where_id,
                "description" => s.label.as_str(),
                "structure_id" => structure.trim_start_matches("structure."),
                "report_period_in_seconds" => 60,
            },
            0,
            0,
            false,
        );
    }
    for (key, field) in [(&structure, "swarm"), (&settings, "associated_rcs_sensors")] {
        let _ = store.update(key, 0, 0, false, |_, o| {
            let keep = |v: &Value| !managed.iter().any(|id| v == id) || ids.contains(v);
            let mut list = listed(o.value.get(field));
            list.retain(keep);
            for id in &ids {
                if !list.contains(id) {
                    list.push(id.clone());
                }
            }
            o.value.insert(field.into(), list.into());
            if key == &settings {
                if let Some(active) = o.value.get_mut("active_rcs_sensors").and_then(Value::as_array_mut) {
                    active.retain(keep);
                }
            }
            Ok(())
        });
    }
}

pub fn start(config: &Config, store: &Arc<Store>, slots: usize) -> Keys {
    let keys = Keys::default();
    let ours = stand_in(config);
    let serial = config.serial.clone();
    let path = std::path::PathBuf::from(&config.sensors);
    let stamp = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut modified = stamp(&path);
    let mut current = match load(&path) {
        Ok(Some(file)) => file,
        result => {
            if let Err(e) = result {
                logf!("paired sensors: {e}");
            }
            fs::read(&config.settings).and_then(|b| Roster::capture(&b)).unwrap_or_default()
        }
    };
    apply(store, &serial, &current, &ours, slots, &keys);
    let shared = keys.clone();
    let store = store.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let next = stamp(&path);
        if next == modified {
            continue;
        }
        modified = next;
        match load(&path).map(Option::unwrap_or_default) {
            Ok(file) if file != current => {
                apply(&store, &serial, &file, &ours, slots, &shared);
                current = file;
            }
            Ok(_) => {}
            Err(e) => logf!("paired sensors: {e}"),
        }
    });
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::store::tests::temp_store;
    #[test]
    fn capture_precedes_any_settings_edit_and_restores_missing_keys() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired.json");
        let settings = dir.path().join("settings.config");
        let mut config = crate::flags::parse(&[]).ok().unwrap();
        config.serial = "S".into();
        config.sensors = path.to_str().unwrap().into();
        config.settings = settings.to_str().unwrap().into();
        config.external_temperature_store = dir.path().join("identity").to_str().unwrap().into();
        let stock = br#"<settings>
  <s key="associated_rcs_sensors" value="kryptonite.18B4300000000000,"/>
  <s key="kryptonite.18B4300000000000.key" value="AAAAAAAAAAAAAAAAAAAAAA=="/>
</settings>
"#;
        fs::write(&settings, stock).unwrap();
        fs::write(&path, b"invalid").unwrap();
        assert!(prepare(&config, 6, Some("thermostat-room")).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"invalid");
        assert_eq!(fs::read(&settings).unwrap(), stock);
        fs::remove_file(&path).unwrap();
        prepare(&config, 6, Some("thermostat-room")).unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let archived = fs::read(&path).unwrap();
        prepare(&config, 0, None).unwrap();
        assert!(nlsettings::value(&fs::read(&settings).unwrap(), "kryptonite.18B4300000000000.key").is_none());
        assert_eq!(fs::read(&path).unwrap(), archived);
        fs::write(&settings, b"<settings>\n</settings>\n").unwrap();
        prepare(&config, 6, Some("thermostat-room")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), archived);
        assert_eq!(
            nlsettings::value(&fs::read(&settings).unwrap(), "kryptonite.18B4300000000000.key"),
            Some(&b"AAAAAAAAAAAAAAAAAAAAAA=="[..])
        );
        assert_eq!(
            nlsettings::value(&fs::read(&settings).unwrap(), "kryptonite.18B4300000000000.whereid"),
            Some(&b"thermostat-room"[..])
        );
        let empty = br#"{"sensors":[]}"#;
        fs::write(&path, empty).unwrap();
        let before = fs::read(&settings).unwrap();
        let partial = dir.path().join("paired.json.partial");
        fs::create_dir(&partial).unwrap();
        assert!(prepare(&config, 6, None).is_err());
        assert_eq!(fs::read(&settings).unwrap(), before);
        fs::remove_dir(partial).unwrap();
        for _ in 0..2 {
            prepare(&config, 6, None).unwrap();
            let data = fs::read(&settings).unwrap();
            assert!(!String::from_utf8(data).unwrap().contains("kryptonite.18B4300000000000"));
            let saved = load(&path).unwrap().unwrap();
            assert_eq!(saved.sensors.len(), 1);
            assert!(!saved.sensors[0].enabled);
            assert_eq!(saved.sensors[0].key, "AAAAAAAAAAAAAAAAAAAAAA==");
        }
    }

    #[test]
    fn labels_round_trip_through_stock_xml() {
        let label = "Büro & <客> \"A\"";
        let xml = format!(
            r#"<?xml version="1.0" encoding="ISO-8859-1"?><settings>
            <s key="kryptonite.18B4300000000000.key" value="AAAAAAAAAAAAAAAAAAAAAA=="/>
            <s key="kryptonite.18B4300000000000.desc" value="{}"/></settings>"#,
            escaped(label)
        );
        assert!(xml.is_ascii());
        assert_eq!(Roster::capture(xml.as_bytes()).unwrap().sensors[0].label, label);
    }

    #[test]
    fn malformed_roster_still_installs_and_withdraws_the_stand_in() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::flags::parse(&[]).ok().unwrap();
        config.serial = "S".into();
        config.state = dir.path().join("state").to_str().unwrap().into();
        config.sensors = dir.path().join("roster").to_str().unwrap().into();
        config.settings = dir.path().join("settings").to_str().unwrap().into();
        config.external_temperature_store = dir.path().join("identity").to_str().unwrap().into();
        fs::write(&config.settings, b"<settings>\n</settings>\n").unwrap();
        fs::write(&config.sensors, b"invalid").unwrap();
        let key = format!("kryptonite.{}.key", stand_in(&config));
        for enabled in [true, false] {
            config.external_temperature = enabled;
            crate::prepare_settings(&config);
            assert_eq!(nlsettings::value(&fs::read(&config.settings).unwrap(), &key).is_some(), enabled);
            assert_eq!(fs::read(&config.sensors).unwrap(), b"invalid");
        }
    }

    #[test]
    fn reserving_a_slot_only_advertises_five_keys_and_disabling_frees_a_slot() {
        let store = temp_store();
        store.merge("link.S", &fields! {"structure"=>"structure.home"}, 0, 0, false);
        let keys = Keys::default();
        let mut roster = Roster {
            sensors: (0..6)
                .map(|n| Paired {
                    id: format!("18B430000000000{n}"),
                    key: "AAAAAAAAAAAAAAAAAAAAAA==".into(),
                    label: String::new(),
                    room: String::new(),
                    enabled: true,
                })
                .collect(),
        };
        apply(&store, "S", &roster, "stand-in", 5, &keys);
        assert_eq!(keys.read().unwrap().len(), 5);
        assert!(!keys.read().unwrap().contains_key(&roster.sensors[5].id));
        let first = bucket(&roster.sensors[0]);
        super::super::select(&store, "S", &first);
        roster.sensors[0].enabled = false;
        apply(&store, "S", &roster, "stand-in", 5, &keys);
        assert!(!keys.read().unwrap().contains_key(&roster.sensors[0].id));
        assert!(keys.read().unwrap().contains_key(&roster.sensors[5].id));
        let rcs = store.get("rcs_settings.S").unwrap();
        assert_eq!(rcs.value["active_rcs_sensors"], serde_json::json!([]));
        assert_eq!(rcs.value["associated_rcs_sensors"].as_array().unwrap().len(), 5);
        assert_eq!(roster.sensors.len(), 6);
    }
}
