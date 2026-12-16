//! Paired KR1 identities shared by the thermostat and offline backup reader.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io;

#[derive(Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct Roster {
    pub sensors: Vec<Paired>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub struct Paired {
    pub id: String,
    pub key: String,
    #[serde(default)]
    pub room: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

fn enabled() -> bool {
    true
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.starts_with("18B430") && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn canonical_key(key: &str) -> Option<String> {
    let bytes = if key.len() == 32 { hex::decode(key).ok()? } else { STANDARD.decode(key).ok()? };
    (bytes.len() == 16).then(|| STANDARD.encode(bytes))
}

/// The stock rooms, by the annotation number in the low 32 bits of their where UUIDs.
const ROOMS: [&str; 27] = [
    "Entryway",
    "Basement",
    "Hallway",
    "Den",
    "Attic",
    "Master Bedroom",
    "Downstairs",
    "Garage",
    "Kids Room",
    "Bathroom",
    "Kitchen",
    "Family Room",
    "Living Room",
    "Bedroom",
    "Office",
    "Upstairs",
    "Dining Room",
    "Backyard",
    "Driveway",
    "Front Yard",
    "Outside",
    "Guest House",
    "Shed",
    "Deck",
    "Patio",
    "",
    "Guest Room",
];

/// Stock room annotations occupy the low 32 bits of this family of where UUIDs.
fn room_id(room: &str) -> Option<String> {
    let room = room.trim();
    if room.is_empty() {
        return Some(String::new());
    }
    if let Ok(id) = uuid::Uuid::parse_str(room) {
        return Some(id.to_string());
    }
    let index = if let Some(number) = room.strip_prefix("ANNOTATION_") {
        u32::from_str_radix(number, 16).ok()?
    } else {
        ROOMS.iter().position(|name| name.eq_ignore_ascii_case(room))? as u32
    };
    Some(uuid::Uuid::from_u128(0x1_0000_0000 + u128::from(index)).to_string())
}

/// The name a stock room's where UUID shows on the thermostat. A room named
/// in the Nest app has no name the unit keeps.
pub fn room_name(where_id: &str) -> Option<&'static str> {
    let index = uuid::Uuid::parse_str(where_id).ok()?.as_u128().checked_sub(0x1_0000_0000)?;
    ROOMS.get(usize::try_from(index).ok()?).copied().filter(|name| !name.is_empty())
}

impl Roster {
    pub fn validate(&mut self) -> io::Result<()> {
        let mut ids = HashSet::new();
        for sensor in &mut self.sensors {
            sensor.id.make_ascii_uppercase();
            if !valid_id(&sensor.id) || !ids.insert(sensor.id.clone()) {
                return Err(io::Error::other("invalid or duplicate KR1 id"));
            }
            sensor.room = room_id(&sensor.room).ok_or_else(|| io::Error::other("unknown KR1 room"))?;
            if sensor.label.chars().any(char::is_control) {
                return Err(io::Error::other("invalid sensor label"));
            }
            sensor.key = canonical_key(&sensor.key).ok_or_else(|| io::Error::other("invalid KR1 key"))?;
        }
        Ok(())
    }

    /// Read complete settings, including stock files declared as ISO-8859-1.
    pub fn capture(bytes: &[u8]) -> io::Result<Self> {
        let latin1;
        let xml = match std::str::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                latin1 = bytes.iter().map(|&b| char::from(b)).collect::<String>();
                &latin1
            }
        };
        let doc = roxmltree::Document::parse(xml).map_err(|_| io::Error::other("invalid settings XML"))?;
        let root = doc.root_element();
        if !root.has_tag_name("settings") {
            return Err(io::Error::other("expected nlclient settings"));
        }
        let values: BTreeMap<_, _> = root
            .children()
            .filter(|n| n.has_tag_name("s"))
            .filter_map(|n| Some((n.attribute("key")?, n.attribute("value")?)))
            .collect();
        let associated = values.get("associated_rcs_sensors").copied().unwrap_or_default();
        let mut sensors = Vec::new();
        for (field, key) in &values {
            let Some(bucket) = field.strip_suffix(".key") else { continue };
            let Some(id) = bucket.strip_prefix("kryptonite.") else { continue };
            let id = id.to_ascii_uppercase();
            if !valid_id(&id) {
                continue;
            }
            let Some(key) = canonical_key(key) else { continue };
            let attr = |name| values.get(format!("{bucket}.{name}").as_str()).copied().unwrap_or_default().to_owned();
            sensors.push(Paired {
                id,
                key,
                room: room_id(&attr("whereid")).unwrap_or_default(),
                label: attr("desc"),
                enabled: associated.split(',').any(|s| s.trim().eq_ignore_ascii_case(bucket)),
            });
        }
        Ok(Self { sensors })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn room_names_and_cloud_annotations_select_the_same_stock_room() {
        let expected = Some("00000000-0000-0000-0000-000100000005".to_owned());
        assert_eq!(room_id("Master Bedroom"), expected);
        assert_eq!(room_id("ANNOTATION_00000005"), expected);
        assert_eq!(room_id("ANNOTATION_00000105").as_deref(), Some("00000000-0000-0000-0000-000100000105"));
        assert_eq!(room_id("ANNOTATION_FFFFFFFF").as_deref(), Some("00000000-0000-0000-0000-0001ffffffff"));
        assert_eq!(room_id("unknown"), None);
    }
    #[test]
    fn room_name_reads_only_stock_rooms() {
        assert_eq!(room_name("00000000-0000-0000-0000-000100000004"), Some("Attic"));
        assert_eq!(room_name(&room_id("Guest Room").unwrap()), Some("Guest Room"));
        assert_eq!(room_name("00000000-0000-0000-0000-000100000019"), None);
        assert_eq!(room_name("00000000-0000-0000-0000-000100000105"), None);
        assert_eq!(room_name("00000000-0000-0000-0000-000000000004"), None);
        assert_eq!(room_name("ANNOTATION_00000004"), None);
    }
    #[test]
    fn capture_keeps_only_complete_pairings_and_decodes_xml() {
        let xml = br#"<settings><s key="kryptonite.18B4300000000001.desc" value="Bed &amp; Bath"/>
        <s key="kryptonite.18B4300000000001.key" value="00112233445566778899aabbccddeeff"/>
        <s key="kryptonite.18B4300000000002.key" value="123"/>
        <s key="associated_rcs_sensors" value="kryptonite.18b4300000000001,"/>
        <s key="kryptonite.18B4300000000003.key" value="00112233445566778899aabbccddeeff"/></settings>"#;
        let roster = Roster::capture(xml).unwrap();
        assert_eq!(roster.sensors.len(), 2);
        assert!(roster.sensors[0].enabled);
        assert!(!roster.sensors[1].enabled);
        assert_eq!(roster.sensors[0].label, "Bed & Bath");
        assert_eq!(roster.sensors[0].key, "ABEiM0RVZneImaq7zN3u/w==");
        assert!(Roster::capture(&xml[..xml.len() - 1]).is_err());
    }
}
