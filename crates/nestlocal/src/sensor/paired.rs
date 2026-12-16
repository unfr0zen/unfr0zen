//! Preserve the thermostat's paired KR1s before nlclient reconciles its swarm.
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use nest_sensors::{Paired, Roster};
use serde::{Deserialize, Serialize};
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
        // A tier change resets nlclient's native RCS associations. Start
        // nlclient in the tier /entry will advertise.
        bytes = nlsettings::set(&bytes, "cz_tier", crate::cloud::TIER_NAME)?;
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

/// The paired sensor stock nlclient regulated with, for a store nestlocal has
/// just created: the one its sensor manager file (`rcsmanager.json`) selects,
/// or with no such file the first one its settings associate. 6.5-14 on
/// Nest's service keeps no such file: the service sends its choice at every
/// start. A file selecting anything else keeps the backplate.
pub fn stock_choice(store: &Store, serial: &str, settings: &Path, manager: &Path) -> Option<String> {
    let paired = listed(store.get(&format!("rcs_settings.{serial}"))?.value.get("associated_rcs_sensors"));
    let paired = |bucket: &str| paired.iter().any(|v| v == bucket);
    if let Ok(bytes) = fs::read(manager) {
        let state: Value = serde_json::from_slice(&bytes).ok()?;
        let bucket = state.get("active_sensors")?.as_str()?;
        return (state.get("selected_sensor_type")?.as_str()? == "SINGLE_KRYPTONITE" && paired(bucket))
            .then(|| bucket.to_owned());
    }
    let bytes = fs::read(settings).ok()?;
    let associated = std::str::from_utf8(nlsettings::value(&bytes, "associated_rcs_sensors")?).ok()?;
    associated.split(',').find(|bucket| paired(bucket)).map(str::to_owned)
}

pub type Keys = Arc<RwLock<BTreeMap<String, String>>>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Slot {
    id: String,
    // None reserves the mode number while the sensor is unavailable.
    label: Option<String>,
}

#[derive(Serialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    #[serde(skip)]
    pub mode: u8,
}

impl Choice {
    /// Matter mode labels fit 64 bytes. The serial distinguishes even identical room names.
    pub fn display(&self) -> String {
        if self.id == "backplate" {
            return self.label.clone();
        }
        if self.label.is_empty() {
            return self.id.clone();
        }
        let label = &self.label[..self.label.floor_char_boundary(45)];
        format!("{label} [{}]", self.id)
    }
}

pub struct Menu {
    pub choices: Vec<Choice>,
    pub selected: Option<String>,
}

impl Menu {
    fn from_settings(o: &crate::cloud::store::Object, external: Option<&str>) -> Self {
        let associated = listed(o.value.get("associated_rcs_sensors"));
        let mut choices: Vec<_> = o
            .paired_modes
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                let label = slot.label.as_ref()?;
                let bucket = format!("kryptonite.{}", slot.id);
                if Some(bucket.as_str()) == external || !associated.iter().any(|s| s == &bucket) {
                    return None;
                }
                Some(Choice { id: slot.id.clone(), label: label.clone(), mode: u8::try_from(i + 1).ok()? })
            })
            .collect();
        if let Some(id) =
            external.filter(|bucket| associated.iter().any(|s| s == bucket)).and_then(|s| s.strip_prefix("kryptonite."))
        {
            // The physical sensors keep their assigned modes 1 through 254.
            choices.push(Choice { id: id.into(), label: "External thermometer".into(), mode: u8::MAX });
        }
        choices.push(Choice { id: "backplate".into(), label: "Backplate".into(), mode: 0 });
        let active = o
            .value
            .get("active_rcs_sensors")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .filter(|bucket| associated.iter().any(|s| s == bucket))
            .and_then(|s| s.strip_prefix("kryptonite."))
            .unwrap_or("backplate");
        let selected = choices.iter().find(|c| c.id == active).map(|c| c.id.clone());
        Self { choices, selected }
    }
}

impl crate::thermostat::bridge::Bridge {
    pub fn paired_menu(&self) -> Menu {
        let settings = self.store.get(&format!("rcs_settings.{}", self.serial)).unwrap_or_default();
        Menu::from_settings(&settings, self.sensor.get().map(|s| s.bucket.as_str()))
    }

    pub fn select_paired(&self, id: &str) -> Result<(), String> {
        let sensor = self.sensor.get();
        let mut deferred = None;
        self.store.update(&format!("rcs_settings.{}", self.serial), 0, 0, false, |_, o| {
            let menu = Menu::from_settings(o, sensor.map(|s| s.bucket.as_str()));
            let choice = menu
                .choices
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(id) || c.display() == id)
                .ok_or("temperature sensor unavailable")?;
            o.backplate_selected = choice.id == "backplate";
            let bucket = format!("kryptonite.{}", choice.id);
            deferred = sensor.filter(|s| {
                s.bucket == bucket
                    && s.select_after_delivery.get().is_some()
                    && menu.selected.as_ref() != Some(&choice.id)
            });
            let active = (!o.backplate_selected && deferred.is_none()).then_some(bucket);
            o.value.extend(fields! {
                "active_rcs_sensors" => active.into_iter().collect::<Vec<_>>(),
                "rcs_control_setting" => if o.backplate_selected {"OFF"} else {"OVERRIDE"},
                "multiroom_active" => false,
                "thermostat_alert" => "OFF",
            });
            Ok(())
        })?;
        if let Some(sensor) = deferred {
            sensor.select_when_ready(&self.store, &self.serial);
        }
        Ok(())
    }
}

/// A sensor's name as the unit shows it: its description, else its stock
/// room's name, else empty.
pub fn name(description: &str, where_id: &str) -> String {
    if description.is_empty() {
        nest_sensors::room_name(where_id).unwrap_or_default().to_owned()
    } else {
        description.to_owned()
    }
}

/// `visible`: each shown sensor's id and name.
fn update_slots(slots: &mut Vec<Slot>, visible: &[(&str, String)]) {
    for slot in slots.iter_mut() {
        slot.label = visible.iter().find(|(id, _)| *id == slot.id).map(|(_, label)| label.clone());
    }
    for (id, label) in visible {
        if !slots.iter().any(|slot| slot.id == *id) {
            let slot = Slot { id: (*id).to_owned(), label: Some(label.clone()) };
            if slots.len() < 254 {
                slots.push(slot);
            } else if let Some(free) = slots.iter_mut().find(|s| s.label.is_none()) {
                *free = slot;
            }
        }
    }
}

fn apply(store: &Store, serial: &str, roster: &Roster, ours: &str, slots: usize, keys: &Keys) -> Result<usize, String> {
    let structure = structure_key(store, serial).ok_or("missing sensor structure")?;
    let settings = format!("rcs_settings.{serial}");
    let mut managed: Vec<_> = roster.sensors.iter().filter(|s| s.id != ours).map(bucket).collect();
    if let Some(previous) = store.get(&settings) {
        managed.extend(previous.paired_modes.iter().map(|s| format!("kryptonite.{}", s.id)));
    }
    let ours_bucket = format!("kryptonite.{ours}");
    let other = listed(store.get(&settings).as_ref().and_then(|o| o.value.get("associated_rcs_sensors")))
        .into_iter()
        .filter(|v| v.as_str().is_some_and(|s| s != ours_bucket && !managed.iter().any(|id| id == s)))
        .count();
    let mut enabled = roster.sensors.iter().filter(|s| s.enabled && s.id != ours);
    let visible: Vec<_> = enabled.by_ref().take(slots.saturating_sub(other)).collect();
    if managed.is_empty() {
        keys.write().unwrap().clear();
        return Ok(0);
    }
    let ids: Vec<Value> = visible.iter().map(|s| Value::from(bucket(s))).collect();
    let room = super::where_id(store, serial, None).unwrap_or_else(|| DEFAULT_WHERE.into());
    let mut named = Vec::with_capacity(visible.len());
    for s in &visible {
        let where_id = if s.room.is_empty() { room.as_str() } else { s.room.as_str() };
        let mut fields = fields! {
            "model" => "KR1",
            "serial_number" => s.id.as_str(),
            "where_id" => where_id,
            "description" => s.label.as_str(),
            "structure_id" => structure.trim_start_matches("structure."),
            "report_period_in_seconds" => 60,
        };
        // nlclient's Sensors menu refuses a sensor whose last_updated_at is
        // missing or over a day old, until it hears the sensor itself; the
        // service would have kept the time of its last reading.
        if store.get(&bucket(s)).is_none_or(|o| o.shown().get("last_updated_at").is_none_or(Value::is_null)) {
            fields.insert("last_updated_at".into(), chrono::Utc::now().timestamp().into());
        }
        store.merge(&bucket(s), &fields, 0, 0, false);
        named.push((s.id.as_str(), name(&s.label, where_id)));
    }
    for (key, field) in [(&structure, "swarm"), (&settings, "associated_rcs_sensors")] {
        store.update(key, 0, 0, false, |_, o| {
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
                update_slots(&mut o.paired_modes, &named);
                if let Some(active) = o.value.get_mut("active_rcs_sensors").and_then(Value::as_array_mut) {
                    let was_active = !active.is_empty();
                    active.retain(keep);
                    if was_active && active.is_empty() {
                        o.value.insert("rcs_control_setting".into(), "OFF".into());
                    }
                }
            }
            Ok(())
        })?;
    }
    *keys.write().unwrap() = visible.iter().map(|s| (s.id.clone(), s.key.clone())).collect();
    Ok(enabled.count())
}

fn runtime_roster(path: &Path, settings: &Path, ours: &str) -> io::Result<Roster> {
    let stock = match fs::read(settings) {
        Ok(bytes) => Roster::capture(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Roster::default(),
        Err(e) => return Err(e),
    };
    reconcile(path, stock, ours)
}

pub fn start(config: &Config, store: &Arc<Store>, slots: usize) -> Keys {
    let keys = Keys::default();
    let ours = stand_in(config);
    let serial = config.serial.clone();
    let path = std::path::PathBuf::from(&config.sensors);
    let stamp = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(p).ok()?;
        Some((m.ino(), m.len(), m.modified().ok()?))
    };
    let mut modified = stamp(&path);
    let settings = std::path::PathBuf::from(&config.settings);
    let mut current = runtime_roster(&path, &settings, &ours).unwrap_or_else(|e| {
        logf!("paired sensors: {e}");
        fs::read(&settings)
            .ok()
            .and_then(|b| Roster::capture(&b).ok())
            .or_else(|| load(&path).ok().flatten())
            .unwrap_or_default()
    });
    let shared = keys.clone();
    let stand_in_id = ours.clone();
    let apply_roster = move |store: &Store, roster: &Roster, path: &Path| {
        match apply(store, &serial, roster, &stand_in_id, slots, &shared) {
            Ok(0) => {}
            Ok(n) => {
                let why = if slots == 0 {
                    "nlclient cannot hear paired sensors in this Bluetooth mode"
                } else {
                    "no free slots"
                };
                logf!("paired sensors: {why}. Enabled sensors skipped: {n}. Sensor file: {}", path.display());
            }
            Err(e) => {
                logf!("paired sensors: {e}");
                return false;
            }
        }
        true
    };
    let mut applied = apply_roster(store, &current, &path);
    let store = Arc::downgrade(store);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let Some(store) = store.upgrade() else { break };
        let next = stamp(&path);
        if next != modified {
            match runtime_roster(&path, &settings, &ours) {
                Ok(file) if file != current => {
                    current = file;
                    applied = false;
                }
                Ok(_) => {}
                Err(e) => {
                    logf!("paired sensors: {e}");
                    continue;
                }
            }
            modified = next;
        }
        if !applied {
            applied = apply_roster(&store, &current, &path);
        }
    });
    keys
}

#[cfg(test)]
pub fn offer(bridge: &crate::thermostat::bridge::Bridge, ids: &[(&str, &str)]) {
    bridge.store.merge(&format!("link.{}", bridge.serial), &fields! {"structure"=>"structure.home"}, 0, 0, false);
    let roster = Roster {
        sensors: ids
            .iter()
            .map(|&(id, label)| Paired {
                id: id.into(),
                label: label.into(),
                key: "AAAAAAAAAAAAAAAAAAAAAA==".into(),
                room: String::new(),
                enabled: true,
            })
            .collect(),
    };
    apply(&bridge.store, &bridge.serial, &roster, "stand-in", 6, &Keys::default()).unwrap();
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
  <s key="cz_tier" value="production"/>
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
        assert_eq!(nlsettings::value(&fs::read(&settings).unwrap(), "cz_tier"), Some(&b"local"[..]));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let archived = fs::read(&path).unwrap();
        prepare(&config, 0, None).unwrap();
        assert!(nlsettings::value(&fs::read(&settings).unwrap(), "kryptonite.18B4300000000000.key").is_none());
        assert_eq!(fs::read(&path).unwrap(), archived);
        fs::write(&settings, b"<settings>\n</settings>\n").unwrap();
        prepare(&config, 6, Some("thermostat-room")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), archived);
        assert_eq!(nlsettings::value(&fs::read(&settings).unwrap(), "cz_tier"), Some(&b"local"[..]));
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
    fn no_pairings_leave_the_native_tier_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::flags::parse(&[]).ok().unwrap();
        config.serial = "S".into();
        config.sensors = dir.path().join("paired.json").to_str().unwrap().into();
        config.settings = dir.path().join("settings.config").to_str().unwrap().into();
        config.external_temperature_store = dir.path().join("identity").to_str().unwrap().into();
        let stock = br#"<settings><s key="cz_tier" value="production"/></settings>"#;
        fs::write(&config.settings, stock).unwrap();
        prepare(&config, 6, None).unwrap();
        assert_eq!(fs::read(&config.settings).unwrap(), stock);
    }

    #[test]
    fn only_an_enabled_physical_sensor_needs_the_relay() {
        let store = temp_store();
        store.merge("link.S", &fields! {"structure"=>"structure.home"}, 0, 0, false);
        let keys = Keys::default();
        let entry = |id: &str, enabled: bool| serde_json::json!({"id": id, "key": "AAAAAAAAAAAAAAAAAAAAAA==", "enabled": enabled});
        let ours = "18B4300000000000";
        let physical = "18B4300000000001";
        for (sensors, slots, wanted) in [
            (vec![entry(ours, true)], 5, false),
            (vec![entry(ours, true), entry(physical, true)], 5, true),
            (vec![entry(physical, true)], 0, false),
            (vec![entry(physical, true)], 6, true),
            (vec![entry(physical, false)], 6, false),
        ] {
            let roster = serde_json::from_value(serde_json::json!({"sensors": sensors})).unwrap();
            apply(&store, "S", &roster, ours, slots, &keys).unwrap();
            assert_eq!(!keys.read().unwrap().is_empty(), wanted);
        }
    }

    fn paired(id: &str, label: &str, room: &str) -> Paired {
        Paired {
            id: id.into(),
            key: "AAAAAAAAAAAAAAAAAAAAAA==".into(),
            label: label.into(),
            room: room.into(),
            enabled: true,
        }
    }

    #[test]
    fn a_new_sensor_bucket_gets_a_reading_time_and_keeps_the_one_it_has() {
        let store = temp_store();
        store.merge("link.S", &fields! {"structure"=>"structure.home"}, 0, 0, false);
        let roster = Roster { sensors: vec![paired("18B4300000000001", "", "")] };
        let at = |store: &Store| store.get("kryptonite.18B4300000000001").unwrap().shown()["last_updated_at"].clone();
        let before = chrono::Utc::now().timestamp();
        apply(&store, "S", &roster, "stand-in", 6, &Keys::default()).unwrap();
        assert!(at(&store).as_i64().unwrap() >= before);
        store.merge("kryptonite.18B4300000000001", &fields! {"last_updated_at" => 5}, 0, 0, true);
        apply(&store, "S", &roster, "stand-in", 6, &Keys::default()).unwrap();
        assert_eq!(at(&store), 5);
    }

    #[test]
    fn a_sensor_without_a_description_is_named_after_its_stock_room() {
        let store = temp_store();
        store.merge("link.S", &fields! {"structure"=>"structure.home"}, 0, 0, false);
        let attic = "00000000-0000-0000-0000-000100000004";
        let roster = Roster {
            sensors: vec![
                paired("18B4300000000001", "", attic),
                paired("18B4300000000002", "Hall", attic),
                paired("18B4300000000003", "", "00000000-0000-0000-0000-000100000105"),
            ],
        };
        apply(&store, "S", &roster, "stand-in", 6, &Keys::default()).unwrap();
        let menu = Menu::from_settings(&store.get("rcs_settings.S").unwrap(), None);
        let shown: Vec<_> = menu.choices.iter().map(Choice::display).collect();
        assert_eq!(shown, ["Attic [18B4300000000001]", "Hall [18B4300000000002]", "18B4300000000003", "Backplate"]);
        assert_eq!(store.get("kryptonite.18B4300000000001").unwrap().shown()["description"], "");
    }

    #[test]
    fn the_stock_choice_is_the_managers_paired_sensor_else_the_first_associated() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, manager) = (dir.path().join("settings.config"), dir.path().join("rcsmanager.json"));
        let store = temp_store();
        let choice = |store: &Store| stock_choice(store, "S", &settings, &manager);
        fs::write(&settings, r#"<settings><s key="associated_rcs_sensors" value="kryptonite.18B4300000000009,kryptonite.18B4300000000002,kryptonite.18B4300000000001,"/></settings>"#).unwrap();
        assert_eq!(choice(&store), None, "no sensors of its own yet");
        store.merge("link.S", &fields! {"structure"=>"structure.home"}, 0, 0, false);
        let roster = Roster { sensors: vec![paired("18B4300000000001", "", ""), paired("18B4300000000002", "", "")] };
        apply(&store, "S", &roster, "18B4300000000009", 6, &Keys::default()).unwrap();
        assert_eq!(choice(&store).as_deref(), Some("kryptonite.18B4300000000002"), "the stand-in is not paired");
        let record = |kind: &str, active: &str| {
            fs::write(&manager, serde_json::json!({"selected_sensor_type": kind, "active_sensors": active}).to_string())
                .unwrap()
        };
        record("SINGLE_KRYPTONITE", "kryptonite.18B4300000000001");
        assert_eq!(choice(&store).as_deref(), Some("kryptonite.18B4300000000001"));
        record("BACKPLATE", "");
        assert_eq!(choice(&store), None);
        record("SINGLE_KRYPTONITE", "kryptonite.18B4300000000009");
        assert_eq!(choice(&store), None);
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
        assert_eq!(apply(&store, "S", &roster, "stand-in", 0, &keys).unwrap(), 6);
        assert_eq!(apply(&store, "S", &roster, "stand-in", 5, &keys).unwrap(), 1);
        assert_eq!(keys.read().unwrap().len(), 5);
        assert!(!keys.read().unwrap().contains_key(&roster.sensors[5].id));
        let first = bucket(&roster.sensors[0]);
        super::super::select(&store, "S", &first);
        roster.sensors[0].enabled = false;
        assert_eq!(apply(&store, "S", &roster, "stand-in", 5, &keys).unwrap(), 0);
        assert!(!keys.read().unwrap().contains_key(&roster.sensors[0].id));
        assert!(keys.read().unwrap().contains_key(&roster.sensors[5].id));
        let rcs = store.get("rcs_settings.S").unwrap();
        assert_eq!(rcs.value["active_rcs_sensors"], serde_json::json!([]));
        assert_eq!(rcs.value["associated_rcs_sensors"].as_array().unwrap().len(), 5);
        assert_eq!(roster.sensors.len(), 6);
    }
}
