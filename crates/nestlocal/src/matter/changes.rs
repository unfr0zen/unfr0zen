//! Which attributes a change reaches. Readings the unit takes on its own
//! change every few minutes (its battery, humidity, backplate and room
//! temperatures). A change to those alone marks only the clusters that read them,
//! once it reaches thermostat/report.rs's step from the value last
//! reported, and a change to nothing Matter reads marks nothing. So do the
//! setpoints and the relays, which change with each adjustment and each
//! heating cycle: they mark only the attributes that read them. After
//! anything else the unit reads its own clusters, and marks what answers
//! otherwise than before (answers.rs).
//!
//! A cluster outside these tables reads none of the fields in them: Humidity
//! reads device.current_humidity, Backplate the state's backplate_temperature
//! (on its own endpoint), Battery (on the root endpoint)
//! device.battery_level, Thermostat's LocalTemperature the state's
//! current_temperature, its occupied setpoints the state's target, target_low
//! and target_high, its SetpointChange attributes the bridge's last change,
//! its ThermostatRunningState the state's action,
//! fan_running, heat_stage_2 and cool_stage_2, its calibration the state's
//! backplate_temperature_offset, Fan's PercentCurrent fan_running, and ExternalTemperature the stand-in sensor's reading. The
//! shared bucket's setpoints and relays reach the clusters through the state
//! alone. The test `the_narrowed_fields_are_read_only_where_listed` holds the
//! clusters to that. What the unit's front sensors show
//! (thermostat/occupancy.rs) reaches the Thermostat's Occupancy and the
//! sensor endpoints alone, the light once it moves past its step.

use std::collections::BTreeMap;

use rs_matter::dm::clusters::decl::bridged_device_basic_information::ClusterHandler as _;
use rs_matter::dm::clusters::decl::fan_control::{self, ClusterHandler as _};
use rs_matter::dm::clusters::decl::illuminance_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::mode_select::ClusterHandler as _;
use rs_matter::dm::clusters::decl::occupancy_sensing::ClusterHandler as _;
use rs_matter::dm::clusters::decl::power_source::ClusterHandler as _;
use rs_matter::dm::clusters::decl::relative_humidity_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::temperature_measurement::ClusterHandler as _;
use rs_matter::dm::clusters::decl::thermostat::{self as thermostat_cluster, ClusterHandler as _};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::{AttrChangeNotifier, AttrId, ClusterId, EndptId};

use super::extras::{
    Approach, Backplate, Battery, ExternalTemperature, Fan, Humidity, Light, Motion, RemoteStatus, APPROACH_SENSOR,
    BACKPLATE, EXTERNAL_TEMPERATURE, FAN, LIGHT_SENSOR, MOTION_SENSOR, REMOTE_STATUS,
};
use super::thermostat::Thermostat;
use super::{Nest, THERMOSTAT};
use crate::cloud::json::Fields;
use crate::thermostat::bridge::{COOL_STAGES, HEAT_STAGES};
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
    /// Every attribute may have.
    All,
}

/// A device bucket field the unit changes on its own, and what reads it:
/// the backplate's reading is read through the state.
fn device_field(field: &str) -> Option<Vec<Path>> {
    Some(match field {
        "current_humidity" => vec![Path::Cluster(THERMOSTAT, Humidity::CLUSTER.id)],
        "backplate_temperature" => vec![],
        "battery_level" => vec![Path::Cluster(ROOT_ENDPOINT_ID, Battery::CLUSTER.id)],
        // Read by no cluster, nor are the state's copies.
        "leaf" | "leaf_threshold_heat" | "leaf_threshold_cool" | "time_to_target" | "fan_current_speed" => vec![],
        "preconditioning_active" | "sunlight_correction_active" | "heatpump_setback_active" => vec![],
        "rssi" | "local_ip" | "filter_runtime_sec" => vec![],
        _ => return None,
    })
}

/// A shared bucket field the clusters read only through the state, whose
/// changes say what they reach, if at all.
fn read_through_state(field: &str) -> bool {
    matches!(
        field,
        "current_temperature"
            | "target_temperature"
            | "target_temperature_low"
            | "target_temperature_high"
            | "target_change_pending"
            | "hvac_fan_state"
    ) || HEAT_STAGES.iter().chain(COOL_STAGES).any(|stage| stage.1 == field)
}

fn thermostat_attr(attr: thermostat_cluster::AttributeId) -> Path {
    Path::Attr(THERMOSTAT, Thermostat::CLUSTER.id, attr as AttrId)
}

/// The backplate's offset.
fn offset() -> Path {
    thermostat_attr(thermostat_cluster::AttributeId::LocalTemperatureCalibration)
}

fn local_temperature() -> Path {
    thermostat_attr(thermostat_cluster::AttributeId::LocalTemperature)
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
/// backplate_temperature), and shows the regulating sensor's
/// temperature as current_temperature.
fn state_field(field: &str) -> Option<Vec<Path>> {
    use thermostat_cluster::AttributeId::{
        OccupiedCoolingSetpoint, OccupiedHeatingSetpoint, SetpointChangeAmount, SetpointChangeSource,
        SetpointChangeSourceTimestamp, ThermostatRunningState,
    };
    match field {
        "current_temperature" => Some(vec![local_temperature()]),
        "backplate_temperature" => Some(vec![Path::Cluster(BACKPLATE, Backplate::CLUSTER.id)]),
        "backplate_temperature_offset" => Some(vec![offset()]),
        "current_humidity" | "battery_level" | "battery" | "leaf" | "time_to_target" => Some(vec![]),
        "preconditioning_active" | "sunlight_correction_active" | "heatpump_setback_active" => Some(vec![]),
        "rssi" | "local_ip" | "filter_runtime_sec" | "filter_runtime_h" => Some(vec![]),
        // Either setpoint moves the other when the dead band keeps them apart.
        "target" | "target_low" | "target_high" => {
            Some(vec![thermostat_attr(OccupiedHeatingSetpoint), thermostat_attr(OccupiedCoolingSetpoint)])
        }
        "setpoint_change_source" => Some(vec![thermostat_attr(SetpointChangeSource)]),
        "setpoint_change_amount" => Some(vec![thermostat_attr(SetpointChangeAmount)]),
        "setpoint_change_time" => Some(vec![thermostat_attr(SetpointChangeSourceTimestamp)]),
        "action" | "heat_stage_2" | "cool_stage_2" => Some(vec![thermostat_attr(ThermostatRunningState)]),
        "fan_running" => Some(vec![
            thermostat_attr(ThermostatRunningState),
            Path::Attr(FAN, Fan::CLUSTER.id, fan_control::AttributeId::PercentCurrent as AttrId),
        ]),
        "heating" | "cooling" => Some(vec![]),
        _ if HEAT_STAGES.iter().chain(COOL_STAGES).any(|stage| stage.0 == field) => Some(vec![]),
        _ => None,
    }
}

/// What Matter reads, as of the last change it was told of.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    /// Every bucket, by key.
    objects: BTreeMap<String, Fields>,
    /// Each bucket's state kept outside its values that Matter reads: the
    /// schedules' names and handles, and the paired sensors' mode labels.
    local: BTreeMap<String, Local>,
    /// The state the clusters read (Nest::view).
    state: Fields,
    external: Option<f64>,
    outdoor: Option<f64>,
    remote: usize,
    source: Option<&'static str>,
    sensed: Sensed,
    /// Each paired sensor's endpoint, name, temperature and battery (sensors.rs).
    sensors: Vec<(u16, Option<SensorSeen>)>,
}

/// A paired sensor's name, temperature and battery.
type SensorSeen = (String, Option<f64>, Option<i64>);

type Local = (Option<crate::thermostat::schedule::Catalog>, Vec<crate::sensor::paired::Slot>);

impl Seen {
    pub fn of(nest: &Nest) -> Self {
        Seen {
            objects: nest.bridge.store.all().into_iter().map(|o| (o.key.clone(), o.shown().clone())).collect(),
            local: nest
                .bridge
                .store
                .all()
                .into_iter()
                .filter(|o| o.local_schedules.is_some() || !o.paired_modes.is_empty())
                .map(|o| (o.key, (o.local_schedules, o.paired_modes)))
                .collect(),
            state: nest.view().state.clone(),
            external: nest.external_reading(),
            outdoor: nest.outdoor_temperature(),
            remote: nest.remote_status(),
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
    pub fn advance(&mut self, now: Seen, serial: &str) -> Changed {
        let mut reported = now.clone();
        for key in [format!("device.{serial}"), format!("shared.{serial}")] {
            if let (Some(before), Some(after)) = (self.objects.get(&key), reported.objects.get(&key)) {
                let after = held(before, after);
                reported.objects.insert(key, after);
            }
        }
        reported.state = held(&self.state, &reported.state);
        let as_number = |v: Option<f64>| v.map(serde_json::Value::from);
        if !moved("external_temperature", as_number(self.external).as_ref(), as_number(now.external).as_ref()) {
            reported.external = self.external;
        }
        if !moved("external_temperature", as_number(self.outdoor).as_ref(), as_number(now.outdoor).as_ref()) {
            reported.outdoor = self.outdoor;
        }
        if !light_moved(self.sensed.light, now.sensed.light) {
            reported.sensed.light = self.sensed.light;
        }
        let changed = self.changes(&reported, serial);
        // Then the held readings are told of too.
        *self = if changed == Changed::All { now } else { reported };
        changed
    }

    /// What changed from `self` to `now`, on the unit `serial`.
    pub fn changes(&self, now: &Seen, serial: &str) -> Changed {
        let mut paths = Vec::new();
        if self.source != now.source || self.local != now.local {
            return Changed::All;
        }
        if self.external != now.external {
            paths.push(Path::Cluster(EXTERNAL_TEMPERATURE, ExternalTemperature::CLUSTER.id));
        }
        if self.outdoor != now.outdoor {
            paths.push(thermostat_attr(thermostat_cluster::AttributeId::OutdoorTemperature));
        }
        if self.remote != now.remote {
            paths.push(Path::Cluster(REMOTE_STATUS, RemoteStatus::CLUSTER.id));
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
                if differing(before, after).any(|f| !read_through_state(f)) {
                    return Changed::All;
                }
            } else if !key.starts_with("kryptonite.") && differing(before, after).any(|f| f != "sensor_insights") {
                // A paired sensor's bucket: Matter reads its temperature
                // through the state alone, and no statistics of it.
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
pub fn notify(notifier: &impl AttrChangeNotifier, paths: &[Path]) {
    for path in paths {
        match *path {
            Path::Attr(e, c, a) => notifier.notify_attr_changed(e, c, a),
            Path::Cluster(e, c) => notifier.notify_cluster_changed(e, c),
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
        Seen {
            objects,
            local: BTreeMap::new(),
            state,
            outdoor: None,
            external: None,
            remote: 0,
            source: Some("backplate"),
            sensed: Sensed::default(),
            sensors: vec![],
        }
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
        assert_eq!(
            base().changes(&now, "S"),
            Changed::Paths(vec![Path::Cluster(ROOT_ENDPOINT_ID, Battery::CLUSTER.id)])
        );

        let mut now = base();
        now.objects.get_mut("device.S").unwrap().insert("current_humidity".into(), 46.into());
        now.state.insert("current_humidity".into(), 46.into());
        assert_eq!(base().changes(&now, "S"), Changed::Paths(vec![Path::Cluster(THERMOSTAT, Humidity::CLUSTER.id)]));

        let mut now = base();
        now.objects.get_mut("shared.S").unwrap().insert("current_temperature".into(), 21.5.into());
        now.state.insert("current_temperature".into(), 21.5.into());
        assert_eq!(base().changes(&now, "S"), Changed::Paths(vec![local_temperature()]));
    }

    /// `base()`, heating and cooling in range mode, with `edit` made to its
    /// buckets and the state they give.
    fn unit(edit: impl FnOnce(&mut Fields, &mut Fields)) -> Seen {
        let mut seen = base();
        let mut device = seen.objects.remove("device.S").unwrap();
        let mut shared = seen.objects.remove("shared.S").unwrap();
        shared.extend(fields! {
            "target_temperature_type" => "range", "can_heat" => true, "can_cool" => true,
            "target_temperature" => 21.0, "target_temperature_low" => 19.0, "target_temperature_high" => 24.0
        });
        edit(&mut device, &mut shared);
        seen.state = crate::thermostat::bridge::state(&device, &shared);
        seen.objects.insert("device.S".into(), device);
        seen.objects.insert("shared.S".into(), shared);
        seen
    }

    #[test]
    fn a_setpoint_reaches_only_the_occupied_setpoints() {
        use thermostat_cluster::AttributeId::{OccupiedCoolingSetpoint, OccupiedHeatingSetpoint};
        let setpoints =
            Changed::Paths(vec![thermostat_attr(OccupiedCoolingSetpoint), thermostat_attr(OccupiedHeatingSetpoint)]);
        let before = unit(|_, _| {});
        for field in ["target_temperature", "target_temperature_low", "target_temperature_high"] {
            let now = unit(|_, shared| {
                shared.insert(field.into(), 22.5.into());
            });
            assert_eq!(before.changes(&now, "S"), setpoints, "{field}");
        }
    }

    #[test]
    fn a_setpoint_the_unit_changes_reaches_only_what_tells_of_it() {
        use thermostat_cluster::AttributeId::{
            OccupiedCoolingSetpoint, OccupiedHeatingSetpoint, SetpointChangeAmount, SetpointChangeSource,
            SetpointChangeSourceTimestamp,
        };
        let unit = crate::matter::tests::nest(
            fields! {"leaf_threshold_heat" => 20.39, "fan_current_speed" => "stage1"},
            fields! {"can_heat" => true, "target_temperature_type" => "heat", "target_temperature" => 21.5},
        );
        let store = &unit.bridge.store;
        store.merge("shared.S", &fields! {"target_change_pending" => true}, 0, 0, true);
        let mut seen = Seen::of(&unit);
        store.merge("device.S", &fields! {"leaf_threshold_heat" => 18.89, "fan_current_speed" => "off"}, 0, 0, true);
        let target = fields! {"target_temperature" => 20.0, "target_change_pending" => false};
        store.merge("shared.S", &target, 0, 0, true);
        let attributes = [
            OccupiedCoolingSetpoint,
            OccupiedHeatingSetpoint,
            SetpointChangeSource,
            SetpointChangeAmount,
            SetpointChangeSourceTimestamp,
        ];
        assert_eq!(seen.advance(Seen::of(&unit), "S"), Changed::Paths(attributes.map(thermostat_attr).to_vec()));
    }

    #[test]
    fn a_relay_reaches_only_the_running_state_and_the_fan_current() {
        use thermostat_cluster::AttributeId::ThermostatRunningState;
        let before = unit(|_, _| {});
        let relays = HEAT_STAGES.iter().chain(COOL_STAGES).map(|stage| stage.1).chain(["hvac_fan_state"]);
        for field in relays {
            let now = unit(|_, shared| {
                shared.insert(field.into(), true.into());
            });
            let mut expected = vec![thermostat_attr(ThermostatRunningState)];
            if field == "hvac_fan_state" {
                expected.push(Path::Attr(FAN, Fan::CLUSTER.id, fan_control::AttributeId::PercentCurrent as AttrId));
            }
            assert_eq!(before.changes(&now, "S"), Changed::Paths(expected), "{field}");
        }
    }

    #[test]
    fn native_telemetry_no_cluster_reads_reaches_nothing() {
        let before = unit(|_, _| {});
        let now = unit(|device, _| {
            device.extend(fields! {"leaf" => true, "fan_current_speed" => 2, "time_to_target" => 4_102_444_800i64});
            device.extend(fields! {"rssi" => -60, "local_ip" => "", "filter_runtime_sec" => 7200});
            device.extend(fields! {"leaf_threshold_heat" => 18.89, "leaf_threshold_cool" => 25.5});
            device.extend(fields! {"preconditioning_active" => true, "sunlight_correction_active" => true});
            device.extend(fields! {"heatpump_setback_active" => true});
        });
        let copied = ["leaf", "time_to_target", "rssi", "local_ip", "filter_runtime_sec", "filter_runtime_h"];
        let active = ["preconditioning_active", "sunlight_correction_active", "heatpump_setback_active"];
        for field in copied.into_iter().chain(active) {
            assert_ne!(before.state.get(field), now.state.get(field), "the state copies {field}");
        }
        assert_eq!(before.changes(&now, "S"), Changed::Paths(vec![]));
    }

    #[test]
    fn a_paired_sensors_statistics_reach_nothing_and_its_choice_everything() {
        let unit = |active: &[&str], difference: i64| {
            let mut seen = base();
            let settings = fields! {"active_rcs_sensors" => active, "sensor_insights" => vec![difference]};
            seen.objects.insert("rcs_settings.S".into(), settings);
            seen
        };
        let before = unit(&[], -1);
        assert_eq!(before.changes(&unit(&[], 11), "S"), Changed::Paths(vec![]));
        assert_eq!(before.changes(&unit(&["kryptonite.A"], 11), "S"), Changed::All);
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
    fn an_offset_set_elsewhere_reports_its_attribute_alone() {
        let with = |offset: f64| {
            let mut seen = base();
            seen.state.insert("backplate_temperature_offset".into(), offset.into());
            seen
        };
        assert_eq!(with(0.5).changes(&with(-2.0), "S"), Changed::Paths(vec![offset()]));
        assert_eq!(with(0.5).changes(&with(0.5), "S"), Changed::Paths(vec![]));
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
        assert_eq!(seen.advance(now.clone(), "S"), Changed::Paths(vec![]));
        let outdoor = thermostat_attr(thermostat_cluster::AttributeId::OutdoorTemperature);
        now.outdoor = Some(12.0);
        assert_eq!(seen.advance(now.clone(), "S"), Changed::Paths(vec![outdoor]));
        now.outdoor = Some(12.04);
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
        now.objects.get_mut("shared.S").unwrap().insert("target_temperature_type".into(), "cool".into());
        assert_eq!(base().changes(&now, "S"), Changed::All, "another shared field");
        let mut now = base();
        now.objects.insert("schedule.S".into(), fields! {"days" => 1});
        assert_eq!(base().changes(&now, "S"), Changed::All, "another bucket");
        let mut now = base();
        now.state.insert("mode".into(), "cool".into());
        assert_eq!(base().changes(&now, "S"), Changed::All, "the state alone");
    }

    #[test]
    fn a_full_report_moves_the_readings_baseline_to_what_it_sent() {
        let mut seen = base();
        let mut now = base();
        now.objects.get_mut("shared.S").unwrap().insert("current_temperature".into(), 21.08.into());
        now.state.insert("current_temperature".into(), 21.08.into());
        assert_eq!(seen.advance(now.clone(), "S"), Changed::Paths(vec![]), "under its step: held");
        now.state.insert("mode".into(), "cool".into());
        assert_eq!(seen.advance(now.clone(), "S"), Changed::All, "sends 21.08");
        now.objects.get_mut("shared.S").unwrap().insert("current_temperature".into(), 20.98.into());
        now.state.insert("current_temperature".into(), 20.98.into());
        assert_eq!(seen.advance(now, "S"), Changed::Paths(vec![local_temperature()]), "0.1 from what was sent");
    }

    #[test]
    fn renaming_a_saved_schedule_reaches_everything() {
        use crate::thermostat::schedule::{Catalog, SavedWeek};
        let unit = crate::matter::tests::nest(fields! {}, fields! {"can_heat" => true});
        let name = |name: &str| {
            unit.bridge
                .store
                .update("schedule.S", 0, 0, false, |_, o| {
                    let week = SavedWeek { name: Some(name.into()), bucket: Fields::new() };
                    o.local_schedules = Some(Catalog { named: [("s1".into(), week)].into(), ..Default::default() });
                    Ok(())
                })
                .unwrap();
        };
        name("Weekdays");
        let mut seen = Seen::of(&unit);
        name("Workdays");
        let now = Seen::of(&unit);
        assert_eq!((&seen.objects, &seen.state), (&now.objects, &now.state), "the buckets' values are unchanged");
        assert_eq!(seen.advance(now, "S"), Changed::All);
    }

    #[test]
    fn renaming_a_paired_sensor_reaches_everything() {
        let unit = crate::matter::tests::nest(fields! {}, fields! {"can_heat" => true});
        crate::sensor::paired::offer(&unit.bridge, &[("18B4300000000001", "Hall")]);
        let label = || unit.bridge.paired_menu().choices[0].display();
        assert_eq!(label(), "Hall [18B4300000000001]");
        let mut seen = Seen::of(&unit);
        crate::sensor::paired::offer(&unit.bridge, &[("18B4300000000001", "Landing")]);
        assert_eq!(label(), "Landing [18B4300000000001]", "the paired sensor mode select's label");
        let now = Seen::of(&unit);
        assert_eq!(seen.advance(now, "S"), Changed::All);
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
        const THERMOSTAT_READS: &[&str] = &["impl ClusterHandler for Thermostat<'_>"];
        // The occupied setpoints, through Thermostat::occupied; its writes too.
        const SETPOINT_READS: &[&str] = &["impl<'a> Thermostat<'a>", "impl ClusterHandler for Thermostat<'_>"];
        const NO_CLUSTER: &[&str] = &[];
        // Where each one is read: the cluster's impl, by its first line.
        let mut readers: Vec<(String, &[&str])> = vec![
            ("\"current_humidity\"".into(), &["impl relative_humidity_measurement::ClusterHandler for Humidity"]),
            ("\"backplate_temperature\"".into(), &["impl temperature_measurement::ClusterHandler for Backplate"]),
            ("\"battery_level\"".into(), &["impl power_source::ClusterHandler for Battery"]),
            ("\"current_temperature\"".into(), THERMOSTAT_READS),
            ("\"backplate_temperature_offset\"".into(), THERMOSTAT_READS),
            // The state's copy of battery_level: read by no cluster.
            ("\"battery\"".into(), NO_CLUSTER),
            ("external_reading()".into(), &["impl mode_select::ClusterHandler for ExternalTemperature"]),
            ("\"target\"".into(), SETPOINT_READS),
            ("\"target_low\"".into(), SETPOINT_READS),
            ("\"target_high\"".into(), SETPOINT_READS),
            ("setpoint_change()".into(), THERMOSTAT_READS),
            ("\"action\"".into(), THERMOSTAT_READS),
            ("\"heat_stage_2\"".into(), THERMOSTAT_READS),
            ("\"cool_stage_2\"".into(), THERMOSTAT_READS),
            (
                "\"fan_running\"".into(),
                &["impl fan_control::ClusterHandler for Fan", "impl ClusterHandler for Thermostat<'_>"],
            ),
        ];
        // Read through the state, or by no cluster at all.
        let unread = ["target_temperature", "target_temperature_low", "target_temperature_high", "hvac_fan_state"]
            .into_iter()
            .chain(["leaf", "leaf_threshold_heat", "leaf_threshold_cool", "time_to_target", "fan_current_speed"])
            .chain(["preconditioning_active", "sunlight_correction_active", "heatpump_setback_active"])
            .chain(["target_change_pending", "sensor_insights"])
            .chain(["rssi", "local_ip", "filter_runtime_sec", "filter_runtime_h"])
            .chain(HEAT_STAGES.iter().chain(COOL_STAGES).flat_map(|stage| [stage.1, stage.0]))
            .filter(|field| !["heat_stage_2", "cool_stage_2"].contains(field));
        readers.extend(unread.map(|field| (format!("\"{field}\""), NO_CLUSTER)));
        for (needle, allowed) in &readers {
            for (file, text) in sources {
                let code = code(text);
                for (at, _) in code.match_indices(needle.as_str()) {
                    let enclosing = code[..at].rfind("\nimpl").map(|i| code[i + 1..].lines().next().unwrap());
                    let enclosing = enclosing.map(|l| l.trim_end_matches(" {"));
                    assert!(
                        enclosing.is_some_and(|reader| allowed.contains(&reader)),
                        "{needle} read in matter/{file}.rs by {enclosing:?}, outside what changes.rs gives it"
                    );
                }
            }
        }
    }
}
