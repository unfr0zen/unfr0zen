//! Which attributes a change reaches. Readings the unit takes on its own
//! change every few minutes (its battery, humidity, backplate and room
//! temperatures) and each would otherwise mark every attribute of every
//! cluster changed, so every subscription would carry the whole node over
//! Wi-Fi. A change to those alone marks only the clusters that read them,
//! once it reaches thermostat/report.rs's step from the value last
//! reported, and a change to nothing Matter reads marks nothing. Anything
//! else marks everything, as before.
//!
//! A cluster outside these tables reads none of the fields in them: Humidity
//! reads device.current_humidity, Backplate the state's backplate_temperature
//! (on its own endpoint), Battery device.battery_level, Thermostat's
//! LocalTemperature the state's current_temperature, and ExternalTemperature
//! the stand-in sensor's reading. The test `the_narrowed_fields_are_read_only_where_listed`
//! holds the clusters to that. What the unit's front sensors show
//! (thermostat/occupancy.rs) reaches the Thermostat's Occupancy and the
//! sensor endpoints alone, the light once it moves past its step.

use std::collections::BTreeMap;

use rs_matter::dm::clusters::decl::bridged_device_basic_information::ClusterHandler as _;
use rs_matter::dm::clusters::decl::illuminance_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::mode_select::ClusterHandler as _;
use rs_matter::dm::clusters::decl::occupancy_sensing::ClusterHandler as _;
use rs_matter::dm::clusters::decl::power_source::ClusterHandler as _;
use rs_matter::dm::clusters::decl::relative_humidity_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::temperature_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::thermostat::{self as thermostat_cluster, ClusterHandler as _};
use rs_matter::dm::{AttrChangeNotifier, AttrId, ClusterId, EndptId};

use super::extras::{
    Approach, Backplate, Battery, ExternalTemperature, Humidity, Light, Motion, APPROACH_SENSOR, BACKPLATE, BATTERY,
    EXTERNAL_TEMPERATURE, LIGHT_SENSOR, MOTION_SENSOR,
};
use super::thermostat::Thermostat;
use super::{Nest, THERMOSTAT};
use crate::cloud::json::Fields;
use crate::thermostat::occupancy::light_moved;
use crate::thermostat::report::{held, moved};

/// What changed, as rs-matter takes it: an attribute, or a whole cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Path {
    Attr(EndptId, ClusterId, AttrId),
    Cluster(EndptId, ClusterId),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Changed {
    Paths(Vec<Path>),
    All,
}

/// A device bucket field the unit changes on its own, and what reads it:
/// the backplate's reading is read rounded, through the state.
fn device_field(field: &str) -> Option<Vec<Path>> {
    Some(match field {
        "current_humidity" => vec![Path::Cluster(THERMOSTAT, Humidity::CLUSTER.id)],
        "backplate_temperature" => vec![],
        "battery_level" => vec![Path::Cluster(BATTERY, Battery::CLUSTER.id)],
        _ => return None,
    })
}

fn local_temperature() -> Path {
    Path::Attr(THERMOSTAT, Thermostat::CLUSTER.id, thermostat_cluster::AttributeId::LocalTemperature as AttrId)
}

/// What the front sensors' clusters read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sensed {
    occupied: bool,
    approached: bool,
    light: Option<u32>,
}

/// A state field, and what reads it. The state copies the device fields
/// above under their own names (no cluster reads those copies but the
/// rounded backplate_temperature), and shows the regulating sensor's
/// temperature as current_temperature.
fn state_field(field: &str) -> Option<Vec<Path>> {
    match field {
        "current_temperature" => Some(vec![local_temperature()]),
        "backplate_temperature" => Some(vec![Path::Cluster(BACKPLATE, Backplate::CLUSTER.id)]),
        "current_humidity" | "battery_level" | "battery" => Some(vec![]),
        _ => None,
    }
}

/// What Matter reads, as of the last change it was told of.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    /// Every bucket, by key.
    objects: BTreeMap<String, Fields>,
    /// The state the clusters read (Nest::view).
    state: Fields,
    external: Option<f64>,
    source: Option<&'static str>,
    sensed: Sensed,
    /// Each paired sensor's endpoint, name, temperature and battery (sensors.rs).
    sensors: Vec<(u16, Option<SensorSeen>)>,
}

/// A paired sensor's name, temperature and battery.
type SensorSeen = (String, Option<f64>, Option<i64>);

impl Seen {
    pub fn of(nest: &Nest) -> Self {
        Seen {
            objects: nest.bridge.store.all().into_iter().map(|o| (o.key.clone(), o.shown().clone())).collect(),
            state: nest.view().state,
            external: nest.external_reading(),
            source: nest.temperature_source(),
            sensed: {
                let seen = nest.bridge.occupancy.seen();
                Sensed { occupied: seen.occupied, approached: seen.approached, light: seen.light }
            },
            sensors: super::sensors::endpoints(nest)
                .into_iter()
                .map(|e| {
                    let sensor = super::sensors::sensor(nest, e);
                    (e, sensor.map(|s| (s.label, s.reading.map(|r| r.temperature), s.reading.and_then(|r| r.battery))))
                })
                .collect(),
        }
    }

    /// Takes `now` as what Matter reads, its readings that moved less than
    /// their step held at what was last reported, and says what changed.
    pub fn advance(&mut self, mut now: Seen, serial: &str) -> Changed {
        for key in [format!("device.{serial}"), format!("shared.{serial}")] {
            if let (Some(before), Some(after)) = (self.objects.get(&key), now.objects.get(&key)) {
                let after = held(before, after);
                now.objects.insert(key, after);
            }
        }
        now.state = held(&self.state, &now.state);
        let as_number = |v: Option<f64>| v.map(serde_json::Value::from);
        if !moved("external_temperature", as_number(self.external).as_ref(), as_number(now.external).as_ref()) {
            now.external = self.external;
        }
        if !light_moved(self.sensed.light, now.sensed.light) {
            now.sensed.light = self.sensed.light;
        }
        let changed = self.changes(&now, serial);
        *self = now;
        changed
    }

    /// What changed from `self` to `now`, on the unit `serial`.
    fn changes(&self, now: &Seen, serial: &str) -> Changed {
        let mut paths = Vec::new();
        if self.source != now.source {
            return Changed::All;
        }
        if self.external != now.external {
            paths.push(Path::Cluster(EXTERNAL_TEMPERATURE, ExternalTemperature::CLUSTER.id));
        }
        if self.sensed.occupied != now.sensed.occupied {
            let occupancy = thermostat_cluster::AttributeId::Occupancy as AttrId;
            paths.push(Path::Attr(THERMOSTAT, Thermostat::CLUSTER.id, occupancy));
            paths.push(Path::Cluster(MOTION_SENSOR, Motion::CLUSTER.id));
        }
        if self.sensed.approached != now.sensed.approached {
            paths.push(Path::Cluster(APPROACH_SENSOR, Approach::CLUSTER.id));
        }
        if self.sensed.light != now.sensed.light {
            paths.push(Path::Cluster(LIGHT_SENSOR, Light::CLUSTER.id));
        }
        let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) =
            (self.sensors.iter().cloned().collect(), now.sensors.iter().cloned().collect());
        for endpoint in before.keys().chain(after.keys()) {
            if before.get(endpoint) != after.get(endpoint) {
                for cluster in [
                    super::sensors::Info::CLUSTER.id,
                    super::sensors::Temperature::CLUSTER.id,
                    super::sensors::Battery::CLUSTER.id,
                ] {
                    paths.push(Path::Cluster(*endpoint, cluster));
                }
            }
        }
        let (device, shared) = (format!("device.{serial}"), format!("shared.{serial}"));
        let empty = Fields::new();
        for key in self.objects.keys().chain(now.objects.keys()) {
            let (before, after) = (self.objects.get(key), now.objects.get(key));
            if before == after {
                continue;
            }
            let (before, after) = (before.unwrap_or(&empty), after.unwrap_or(&empty));
            if *key == device {
                for field in differing(before, after) {
                    match device_field(field) {
                        Some(reached) => paths.extend(reached),
                        None => return Changed::All,
                    }
                }
            } else if *key == shared {
                // Read through the state's current_temperature.
                if differing(before, after).any(|f| f != "current_temperature") {
                    return Changed::All;
                }
            } else if !key.starts_with("kryptonite.") {
                // A paired sensor's bucket: Matter reads its temperature
                // through the state alone.
                return Changed::All;
            }
        }
        for field in differing(&self.state, &now.state) {
            match state_field(field) {
                Some(reached) => paths.extend(reached),
                None => return Changed::All,
            }
        }
        paths.sort();
        paths.dedup();
        Changed::Paths(paths)
    }
}

fn differing<'a>(before: &'a Fields, after: &'a Fields) -> impl Iterator<Item = &'a str> {
    let changed = |k: &&'a String| before.get(k.as_str()) != after.get(k.as_str());
    let gone = before.keys().filter(move |k| !after.contains_key(k.as_str()));
    after.keys().filter(changed).chain(gone).map(String::as_str)
}

/// Tells the subscriptions what changed.
pub fn notify(notifier: &impl AttrChangeNotifier, changed: &Changed) {
    match changed {
        Changed::All => notifier.notify_all_changed(),
        Changed::Paths(paths) => {
            for path in paths {
                match *path {
                    Path::Attr(e, c, a) => notifier.notify_attr_changed(e, c, a),
                    Path::Cluster(e, c) => notifier.notify_cluster_changed(e, c),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;

    fn seen(dev: Fields, sh: Fields, state: Fields) -> Seen {
        let mut objects = BTreeMap::new();
        objects.insert("device.S".to_string(), dev);
        objects.insert("shared.S".to_string(), sh);
        Seen { objects, state, external: None, source: Some("backplate"), sensed: Sensed::default(), sensors: vec![] }
    }

    fn base() -> Seen {
        seen(
            fields! {"current_humidity" => 41, "battery_level" => 3.9, "backplate_temperature" => 22.1, "target_temperature" => 20},
            fields! {"current_temperature" => 21.0, "target_temperature" => 20},
            fields! {"current_temperature" => 21.0, "current_humidity" => 41, "battery" => 90, "mode" => "heat"},
        )
    }

    #[test]
    fn a_paired_sensors_reading_reaches_its_own_endpoint_alone() {
        let mut before = base();
        before.sensors = vec![(101, Some(("Hall".into(), Some(20.8), Some(100)))), (102, None)];
        let mut now = before.clone();
        now.sensors[0] = (101, Some(("Hall".into(), Some(20.9), Some(100))));
        use super::super::sensors::{Battery, Info, Temperature};
        assert_eq!(
            before.changes(&now, "S"),
            Changed::Paths(vec![
                Path::Cluster(101, Battery::CLUSTER.id),
                Path::Cluster(101, Info::CLUSTER.id),
                Path::Cluster(101, Temperature::CLUSTER.id),
            ])
        );
    }

    #[test]
    fn nothing_changed_reaches_nothing() {
        assert_eq!(base().changes(&base(), "S"), Changed::Paths(vec![]));
    }

    #[test]
    fn the_units_own_readings_reach_only_their_clusters() {
        let mut now = base();
        now.objects.get_mut("device.S").unwrap().insert("battery_level".into(), 3.93.into());
        now.state.insert("battery".into(), 91.into());
        assert_eq!(base().changes(&now, "S"), Changed::Paths(vec![Path::Cluster(BATTERY, Battery::CLUSTER.id)]));

        let mut now = base();
        now.objects.get_mut("device.S").unwrap().insert("current_humidity".into(), 46.into());
        now.state.insert("current_humidity".into(), 46.into());
        assert_eq!(base().changes(&now, "S"), Changed::Paths(vec![Path::Cluster(THERMOSTAT, Humidity::CLUSTER.id)]));

        let mut now = base();
        now.objects.get_mut("shared.S").unwrap().insert("current_temperature".into(), 21.5.into());
        now.state.insert("current_temperature".into(), 21.5.into());
        assert_eq!(base().changes(&now, "S"), Changed::Paths(vec![local_temperature()]));
    }

    #[test]
    fn the_front_sensors_reach_only_their_clusters_and_the_light_past_its_step() {
        let occupancy =
            Path::Attr(THERMOSTAT, Thermostat::CLUSTER.id, thermostat_cluster::AttributeId::Occupancy as AttrId);
        let mut seen = base();
        let mut now = base();
        now.sensed.occupied = true;
        assert_eq!(
            seen.advance(now.clone(), "S"),
            Changed::Paths(vec![occupancy, Path::Cluster(MOTION_SENSOR, Motion::CLUSTER.id)])
        );
        now.sensed.approached = true;
        now.sensed.light = Some(200);
        assert_eq!(
            seen.advance(now.clone(), "S"),
            Changed::Paths(vec![
                Path::Cluster(APPROACH_SENSOR, Approach::CLUSTER.id),
                Path::Cluster(LIGHT_SENSOR, Light::CLUSTER.id)
            ])
        );
        now.sensed.light = Some(210);
        assert_eq!(seen.advance(now.clone(), "S"), Changed::Paths(vec![]), "under a tenth");
        now.sensed.light = Some(230);
        assert_eq!(seen.advance(now, "S"), Changed::Paths(vec![Path::Cluster(LIGHT_SENSOR, Light::CLUSTER.id)]));
    }

    #[test]
    fn a_paired_sensors_bucket_reaches_what_its_temperature_does() {
        let mut before = base();
        before.objects.insert("kryptonite.A".into(), fields! {"current_temperature" => 22.3, "last_updated_at" => 1});
        let mut now = before.clone();
        now.objects.insert("kryptonite.A".into(), fields! {"current_temperature" => 22.2, "last_updated_at" => 2});
        assert_eq!(before.changes(&now, "S"), Changed::Paths(vec![]), "not regulating: no attribute moves");
        now.state.insert("current_temperature".into(), 22.2.into());
        assert_eq!(before.changes(&now, "S"), Changed::Paths(vec![local_temperature()]));
    }

    #[test]
    fn the_external_sensor_reaches_its_endpoint_and_a_new_source_everything() {
        let mut now = base();
        now.external = Some(22.3);
        assert_eq!(
            base().changes(&now, "S"),
            Changed::Paths(vec![Path::Cluster(EXTERNAL_TEMPERATURE, ExternalTemperature::CLUSTER.id)])
        );
        now.source = Some("external");
        assert_eq!(base().changes(&now, "S"), Changed::All);
    }

    #[test]
    fn readings_reach_their_cluster_once_past_their_step_from_the_last_report() {
        let mut seen = base();
        let step = |seen: &mut Seen, humidity: f64, volts: f64| {
            let mut now = seen.clone();
            now.objects.get_mut("device.S").unwrap().insert("current_humidity".into(), humidity.into());
            now.objects.get_mut("device.S").unwrap().insert("battery_level".into(), volts.into());
            seen.advance(now, "S")
        };
        let humidity = Changed::Paths(vec![Path::Cluster(THERMOSTAT, Humidity::CLUSTER.id)]);
        assert_eq!(step(&mut seen, 41.5, 3.901), Changed::Paths(vec![]));
        assert_eq!(step(&mut seen, 41.8, 3.902), Changed::Paths(vec![]), "a drift counts from 41");
        assert_eq!(step(&mut seen, 42.0, 3.903), humidity);
        assert_eq!(seen.objects["device.S"]["current_humidity"], serde_json::json!(42.0));
        assert_eq!(seen.objects["device.S"]["battery_level"], serde_json::json!(3.9), "held as reported");
        let mut now = seen.clone();
        now.external = Some(20.0);
        assert_eq!(
            seen.advance(now.clone(), "S"),
            Changed::Paths(vec![Path::Cluster(EXTERNAL_TEMPERATURE, ExternalTemperature::CLUSTER.id)])
        );
        now.external = Some(20.04);
        assert_eq!(seen.advance(now, "S"), Changed::Paths(vec![]));
    }

    #[test]
    fn the_backplate_reaches_its_cluster_through_its_shown_half_degree() {
        let mut before = base();
        before.state.insert("backplate_temperature".into(), 22.0.into());
        let mut now = before.clone();
        now.objects.get_mut("device.S").unwrap().insert("backplate_temperature".into(), 22.2.into());
        assert_eq!(before.changes(&now, "S"), Changed::Paths(vec![]), "the bucket's reading alone");
        now.state.insert("backplate_temperature".into(), 22.5.into());
        assert_eq!(before.changes(&now, "S"), Changed::Paths(vec![Path::Cluster(BACKPLATE, Backplate::CLUSTER.id)]));
    }

    #[test]
    fn anything_else_reaches_everything() {
        let mut now = base();
        now.objects.get_mut("device.S").unwrap().insert("target_temperature".into(), 21.into());
        assert_eq!(base().changes(&now, "S"), Changed::All, "another device field");
        let mut now = base();
        now.objects.get_mut("device.S").unwrap().insert("battery_level".into(), 3.8.into());
        now.state.insert("battery_low".into(), true.into());
        assert_eq!(base().changes(&now, "S"), Changed::All, "a state field derived from a reading");
        let mut now = base();
        now.objects.get_mut("device.S").unwrap().remove("current_humidity");
        now.objects.get_mut("shared.S").unwrap().insert("target_temperature".into(), 21.into());
        assert_eq!(base().changes(&now, "S"), Changed::All, "another shared field");
        let mut now = base();
        now.objects.insert("schedule.S".into(), fields! {"days" => 1});
        assert_eq!(base().changes(&now, "S"), Changed::All, "another bucket");
        let mut now = base();
        now.state.insert("mode".into(), "cool".into());
        assert_eq!(base().changes(&now, "S"), Changed::All, "the state alone");
    }

    /// The clusters' code, before its tests: each narrowed field is read
    /// only by the cluster the tables above give it.
    #[test]
    fn the_narrowed_fields_are_read_only_where_listed() {
        let sources = [
            ("extras", include_str!("extras.rs")),
            ("thermostat", include_str!("thermostat.rs")),
            ("water_heater", include_str!("water_heater.rs")),
            ("boiler", include_str!("boiler.rs")),
            ("schedules", include_str!("schedules.rs")),
            ("mod", include_str!("mod.rs")),
        ];
        let code = |text: &'static str| text.split("\nmod tests {").next().unwrap();
        // Where each one is read: the cluster's impl, by its first line.
        let readers = [
            ("\"current_humidity\"", "impl relative_humidity_measurement::ClusterHandler for Humidity"),
            ("\"backplate_temperature\"", "impl temperature_measurement::ClusterHandler for Backplate"),
            ("\"battery_level\"", "impl power_source::ClusterHandler for Battery"),
            ("\"current_temperature\"", "impl ClusterHandler for Thermostat<'_>"),
            // The state's copy of battery_level: read by no cluster.
            ("\"battery\"", "no cluster"),
            ("external_reading()", "impl mode_select::ClusterHandler for ExternalTemperature"),
        ];
        for (needle, reader) in readers {
            for (file, text) in sources {
                let code = code(text);
                for (at, _) in code.match_indices(needle) {
                    let enclosing = code[..at].rfind("\nimpl ").map(|i| code[i + 1..].lines().next().unwrap());
                    assert_eq!(
                        enclosing.map(|l| l.trim_end_matches(" {")),
                        Some(reader),
                        "{needle} read in matter/{file}.rs outside the cluster changes.rs gives it"
                    );
                }
            }
        }
    }
}
