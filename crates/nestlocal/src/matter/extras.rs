//! Everything beside the Thermostat cluster, each on the endpoint Home
//! Assistant reads it from: humidity and the display's °C/°F on the
//! thermostat's own; the battery on the root endpoint; the backplate
//! temperature, the fan, the fan timer, the fan schedule and the unit's
//! switches on endpoints of their own, each named by a fixed label
//! (ha_entitylabel, which Home Assistant names the test vendor's entities by).

use std::sync::Arc;

use rs_matter::dm::clusters::decl::globals::{
    LabelStructArrayBuilder, LabelStructBuilder, ModeOptionStructArrayBuilder, ModeOptionStructBuilder,
};
use rs_matter::dm::clusters::decl::{
    device_energy_management, device_energy_management_mode, fan_control, fixed_label, illuminance_measurement,
    mode_select, occupancy_sensing, on_off, power_source, relative_humidity_measurement, temperature_measurement,
    thermostat_user_interface_configuration as ui_config,
};
use rs_matter::dm::{ArrayAttributeRead, Cluster, Dataver, InvokeContext, ReadContext, WriteContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::im::PowerMilliW;
use rs_matter::tlv::{Nullable, TLVBuilderParent, ToTLVArrayBuilder, ToTLVBuilder, Utf8StrBuilder};
use rs_matter::with;

use super::{failed, Nest};
use crate::thermostat::bridge;

pub const TRUE_RADIANT: u16 = 75;
pub const LIVE_SUPPLY_LIMIT: u16 = 79;
pub const DHW_TARGET: u16 = 77;
pub const RADIANT_DURATION: u16 = 76;
pub const BACKPLATE: u16 = 2;

pub const BOILER_TEMPERATURES: &[(u16, &str, &str)] = &[
    (64, "flow_temperature", "Boiler flow temperature"),
    (65, "return_temperature", "Boiler return temperature"),
    (66, "hot_water_temperature", "Boiler hot water temperature"),
    (67, "outdoor_temperature", "Boiler outdoor temperature"),
    (68, "requested_flow_temperature", "Requested boiler flow"),
    (69, "max_supply_temperature", "Maximum supply temperature"),
    (70, "controller_boiler_temperature", "Controller boiler temperature"),
    (71, "heating_min_setpoint", "Minimum heating setpoint"),
    (72, "heating_max_setpoint", "Maximum heating setpoint"),
    (73, "hot_water_min_setpoint", "Minimum hot water setpoint"),
    (74, "hot_water_max_setpoint", "Maximum hot water setpoint"),
];
pub const FAN: u16 = 4;
pub const FAN_TIMER: u16 = 5;
pub const EXTERNAL_TEMPERATURE: u16 = 6;
pub const TEMPERATURE_SOURCE: u16 = 7;
pub const PAIRED_SENSOR: u16 = 9;
/// The first switch's endpoint; the others follow.
pub const SWITCHES: u16 = 10;
/// The hot water switches' endpoints, past the others: a Heat Link can
/// report hot water after Matter starts, and its switches must not move
/// the others, whose endpoints Home Assistant then drops.
pub const HOT_WATER_SWITCHES: u16 = 30;
/// The hot water boost's length, after its switches.
pub const HOT_WATER_BOOST: u16 = 32;
/// The fan schedule's run time; its start and end follow. Past the switches.
pub const FAN_SCHEDULE: u16 = 40;
pub const SCHEDULE_ENABLED: u16 = 43;
pub const HOLD: u16 = 44;
pub const HOLD_DURATION: u16 = 45;
pub const SCREEN_ALWAYS_ON: u16 = 46;
pub const SCREEN_BRIGHTNESS_AUTO: u16 = 47;
pub const SCREEN_TIMEOUT: u16 = 48;
pub const SCREEN_BRIGHTNESS: u16 = 49;
/// The home screen theme, with -themes.
pub const THEME: u16 = 50;
/// Motion seen elsewhere, where the unit has a backplate UART for it.
pub const MOTION: u16 = 51;
/// A heat pump's settings: Heat Pump Balance, the aux heat lockout (with
/// aux heat) and the compressor lockout, as choices; emergency heat mode,
/// wired, a switch.
pub const HEAT_PUMP_BALANCE: u16 = 52;
pub const AUX_LOCKOUT: u16 = 53;
pub const COMPRESSOR_LOCKOUT: u16 = 54;
pub const EMERGENCY_HEAT: u16 = 55;
/// The temperature lock's range: its low, then its high, as choices. The
/// lock itself is the thermostat's keypad lockout (Display).
pub const LOCK_LOW: u16 = 56;
pub const LOCK_HIGH: u16 = 57;
/// The unit's own sensors: its motion sensors (PIR), its proximity sensor
/// (active infrared; the gen 1 alone), each an occupancy sensor, and its
/// light sensor (gen 3, Thermostat E).
pub const MOTION_SENSOR: u16 = 58;
pub const APPROACH_SENSOR: u16 = 59;
pub const LIGHT_SENSOR: u16 = 60;
/// The maintenance band of each side the unit can do, as choices, where the
/// setup set nlclient up to take it: heating's, then cooling's.
pub const HEAT_BAND: u16 = 61;
pub const COOL_BAND: u16 = 62;

/// The screen timeout's choices, seconds: presets of MQTT's number.
const SCREEN_SECONDS: [i64; 8] = [10, 15, 30, 45, 60, 120, 300, 600];

const HOLD_MINUTES: [u16; 15] = [1, 5, 10, 15, 30, 45, 60, 90, 120, 180, 240, 360, 480, 720, 1440];

/// The fan timer's choices, minutes, as MQTT's select has them.
const FAN_TIMER_MINUTES: [u32; 8] = [15, 30, 45, 60, 120, 240, 480, 720];

/// A switch: its endpoint, the command (and device field) it sets, its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    pub endpoint: u16,
    pub key: &'static str,
    pub name: &'static str,
}

pub const RADIANT_SWITCH: Switch =
    Switch { endpoint: TRUE_RADIANT, key: "radiant_control_enabled", name: "True Radiant" };

/// The switches this unit's equipment has, as MQTT discovery offers them.
pub fn switches(nest: &Nest) -> Vec<Switch> {
    let view = nest.view();
    let mut all = vec![
        ("learning_mode", "Auto-Schedule"),
        ("auto_away_enable", "Home/Away Assist"),
        ("sunlight_correction_enabled", "Sunblock"),
        ("preconditioning_enabled", "Early-On"),
    ];
    if view.shared_flag("can_heat") {
        all.push(("away_temperature_low_enabled", "Eco heat limit"));
    }
    if view.shared_flag("can_cool") {
        all.push(("away_temperature_high_enabled", "Eco cool limit"));
    }
    if view.device_flag("has_humidifier") || view.device_flag("has_dehumidifier") {
        all.push(("target_humidity_enabled", "Humidity control"));
    }
    if view.device_flag("has_air_filter") {
        all.push(("filter_reminder_enabled", "Filter reminder"));
        // Reads off: turning it on says the filter was changed.
        all.push(("filter_reset", "Filter reset"));
    }
    // Last, so the endpoints of the switches before it stay as paired.
    if view.device_flag("has_fan") {
        all.push(("fan_schedule", "Fan schedule"));
    }
    let mut switches: Vec<_> =
        all.into_iter().zip(SWITCHES..).map(|((key, name), endpoint)| Switch { endpoint, key, name }).collect();
    if view.device_flag("has_hot_water_control") {
        let hot_water = [("hot_water_boost", "Hot water boost"), ("hot_water_schedule", "Hot water schedule")];
        switches.extend(hot_water.into_iter().zip(HOT_WATER_SWITCHES..).map(|((key, name), endpoint)| Switch {
            endpoint,
            key,
            name,
        }));
    }
    switches.extend([
        Switch { endpoint: HOLD, key: "hold", name: "Hold" },
        Switch { endpoint: SCREEN_ALWAYS_ON, key: "screen_always_on", name: "Screen always on" },
        Switch { endpoint: SCREEN_BRIGHTNESS_AUTO, key: "screen_brightness_auto", name: "Screen brightness auto" },
    ]);
    // Reads off: turning it on reports motion to the unit (thermostat/motion.rs).
    if nest.bridge.motion.get().is_some() {
        switches.push(Switch { endpoint: MOTION, key: "motion", name: "Motion" });
    }
    if view.device_flag("has_emer_heat") {
        switches.push(Switch { endpoint: EMERGENCY_HEAT, key: "emer_heat_enable", name: "Emergency heat mode" });
    }
    if nest.bridge.opentherm.snapshot().true_radiant(&view.dev) {
        switches.push(RADIANT_SWITCH);
    }
    switches
}

macro_rules! dataver {
    () => {
        fn dataver(&self) -> u32 {
            self.dataver.get()
        }

        fn dataver_changed(&self) {
            self.dataver.changed();
        }
    };
}

/// The names of the endpoints that are not the thermostat.
pub struct Labels {
    pub dataver: Dataver,
    pub names: Vec<(u16, &'static str)>,
}

impl fixed_label::ClusterHandler for Labels {
    const CLUSTER: Cluster<'static> = fixed_label::FULL_CLUSTER.with_attrs(with!(required));

    dataver!();

    fn label_list<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<LabelStructArrayBuilder<P>, LabelStructBuilder<P>>,
    ) -> Result<P, Error> {
        let endpoint = ctx.attr().endpoint_id;
        let name = self.names.iter().find(|(e, _)| *e == endpoint).map(|(_, n)| *n);
        match (builder, name) {
            (ArrayAttributeRead::ReadAll(array), Some(name)) => {
                array.push()?.label("ha_entitylabel")?.value(name)?.end()?.end()
            }
            (ArrayAttributeRead::ReadAll(array), None) => array.end(),
            (ArrayAttributeRead::ReadOne(0, item), Some(name)) => item.label("ha_entitylabel")?.value(name)?.end(),
            (ArrayAttributeRead::ReadOne(..), _) => Err(ErrorCode::ConstraintError.into()),
            (ArrayAttributeRead::ReadNone(array), _) => array.end(),
        }
    }
}

/// The room's humidity, on the thermostat's endpoint (the climate entity's
/// current humidity, and a sensor).
pub struct Humidity {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl relative_humidity_measurement::ClusterHandler for Humidity {
    const CLUSTER: Cluster<'static> = relative_humidity_measurement::FULL_CLUSTER.with_attrs(with!(required));

    dataver!();

    fn measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        let humidity = self.nest.view().device_number("current_humidity");
        Ok(Nullable::new(humidity.map(|h| (h * 100.0).round() as u16)))
    }

    fn min_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(0))
    }

    fn max_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(10000))
    }
}

/// The unit's display in °C or °F, and its keypad lockout: the temperature
/// lock, which takes a PIN set first (MQTT, Zigbee, or the unit).
pub struct Display {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl ui_config::ClusterHandler for Display {
    const CLUSTER: Cluster<'static> = ui_config::FULL_CLUSTER.with_attrs(with!(required));

    dataver!();

    fn temperature_display_mode(&self, _ctx: impl ReadContext) -> Result<ui_config::TemperatureDisplayModeEnum, Error> {
        Ok(if self.nest.view().device_str("temperature_scale") == "F" {
            ui_config::TemperatureDisplayModeEnum::Fahrenheit
        } else {
            ui_config::TemperatureDisplayModeEnum::Celsius
        })
    }

    fn set_temperature_display_mode(
        &self,
        _ctx: impl WriteContext,
        value: ui_config::TemperatureDisplayModeEnum,
    ) -> Result<(), Error> {
        let scale = match value {
            ui_config::TemperatureDisplayModeEnum::Fahrenheit => "F",
            ui_config::TemperatureDisplayModeEnum::Celsius => "C",
        };
        self.nest.apply("temperature_scale", scale).map_err(failed)
    }

    fn keypad_lockout(&self, _ctx: impl ReadContext) -> Result<ui_config::KeypadLockoutEnum, Error> {
        Ok(if self.nest.view().device_flag(crate::thermostat::commands::LOCK_ON) {
            ui_config::KeypadLockoutEnum::Lockout1
        } else {
            ui_config::KeypadLockoutEnum::NoLockout
        })
    }

    fn set_keypad_lockout(&self, _ctx: impl WriteContext, value: ui_config::KeypadLockoutEnum) -> Result<(), Error> {
        let on = !matches!(value, ui_config::KeypadLockoutEnum::NoLockout);
        self.nest.apply("temperature_lock", if on { "ON" } else { "OFF" }).map_err(failed)
    }
}

/// The backplate's own temperature sensor.
pub struct Backplate {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl temperature_measurement::ClusterHandler for Backplate {
    const CLUSTER: Cluster<'static> = temperature_measurement::FULL_CLUSTER.with_attrs(with!(required));

    dataver!();

    fn measured_value(&self, ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        if let Some(&(_, key, _)) = BOILER_TEMPERATURES.iter().find(|x| x.0 == ctx.attr().endpoint_id) {
            let value = self
                .nest
                .bridge
                .opentherm
                .snapshot()
                .values
                .get(key)
                .and_then(|v| v.as_f64())
                .map(|c| (c * 100.0).round())
                .filter(|v| (-27315.0..=32767.0).contains(v));
            return Ok(Nullable::new(value.map(|v| v as i16)));
        }
        Ok(Nullable::new(self.nest.view().shown_centi("backplate_temperature")))
    }

    fn min_measured_value(&self, ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::new((ctx.attr().endpoint_id == BACKPLATE).then_some(-1000)))
    }

    fn max_measured_value(&self, ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::new((ctx.attr().endpoint_id == BACKPLATE).then_some(6000)))
    }
}

/// What the unit's motion sensors saw: occupied for 15 minutes after the
/// last motion (thermostat/occupancy.rs), as the Thermostat's Occupancy.
pub struct Motion {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl occupancy_sensing::ClusterHandler for Motion {
    const CLUSTER: Cluster<'static> = occupancy_sensing::FULL_CLUSTER
        .with_features(occupancy_sensing::Feature::PASSIVE_INFRARED.bits())
        .with_attrs(with!(required));

    dataver!();

    fn occupancy(&self, _ctx: impl ReadContext) -> Result<occupancy_sensing::OccupancyBitmap, Error> {
        Ok(occupied(self.nest.bridge.occupancy.seen().occupied))
    }

    fn occupancy_sensor_type(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<occupancy_sensing::OccupancySensorTypeEnum, Error> {
        Ok(occupancy_sensing::OccupancySensorTypeEnum::PIR)
    }

    fn occupancy_sensor_type_bitmap(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<occupancy_sensing::OccupancySensorTypeBitmap, Error> {
        Ok(occupancy_sensing::OccupancySensorTypeBitmap::PIR)
    }
}

/// Someone close to the unit, from its proximity sensor (the gen 1's):
/// occupied for 15 minutes after. Its OccupancySensorType is PIR, as the cluster has it for
/// an active infrared sensor.
pub struct Approach {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl occupancy_sensing::ClusterHandler for Approach {
    const CLUSTER: Cluster<'static> = occupancy_sensing::FULL_CLUSTER
        .with_features(occupancy_sensing::Feature::ACTIVE_INFRARED.bits())
        .with_attrs(with!(required));

    dataver!();

    fn occupancy(&self, _ctx: impl ReadContext) -> Result<occupancy_sensing::OccupancyBitmap, Error> {
        Ok(occupied(self.nest.bridge.occupancy.seen().approached))
    }

    fn occupancy_sensor_type(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<occupancy_sensing::OccupancySensorTypeEnum, Error> {
        Ok(occupancy_sensing::OccupancySensorTypeEnum::PIR)
    }

    fn occupancy_sensor_type_bitmap(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<occupancy_sensing::OccupancySensorTypeBitmap, Error> {
        Ok(occupancy_sensing::OccupancySensorTypeBitmap::PIR)
    }
}

fn occupied(on: bool) -> occupancy_sensing::OccupancyBitmap {
    if on {
        occupancy_sensing::OccupancyBitmap::OCCUPIED
    } else {
        occupancy_sensing::OccupancyBitmap::empty()
    }
}

/// The light, from the unit's light sensor (thermostat/light.rs); null before
/// its first reading, or where its scale is not known.
pub struct Light {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl illuminance_measurement::ClusterHandler for Light {
    const CLUSTER: Cluster<'static> = illuminance_measurement::FULL_CLUSTER.with_attrs(with!(required));

    dataver!();

    fn measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        let reading = self.nest.bridge.occupancy.seen().light;
        let lux = reading.and_then(|r| crate::thermostat::light::lux(&self.nest.view().dev, r));
        Ok(Nullable::new(lux.map(crate::thermostat::occupancy::measured_illuminance)))
    }

    fn min_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::new(Some(1)))
    }

    fn max_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::new(Some(0xFFFE)))
    }
}

/// The display's battery, charged from the wiring or USB: its voltage and
/// charge, and whether it powers the unit now (Active) or stands by while
/// outside power does (Standby).
pub struct Battery {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl power_source::ClusterHandler for Battery {
    const CLUSTER: Cluster<'static> = power_source::FULL_CLUSTER
        .with_features(power_source::Feature::BATTERY.bits() | power_source::Feature::RECHARGEABLE.bits())
        .with_attrs(with!(
            required;
            power_source::AttributeId::BatVoltage
                | power_source::AttributeId::BatPercentRemaining
                | power_source::AttributeId::BatChargeLevel
                | power_source::AttributeId::BatReplacementNeeded
                | power_source::AttributeId::BatReplaceability
                | power_source::AttributeId::BatChargeState
                | power_source::AttributeId::BatFunctionalWhileCharging
        ));

    dataver!();

    fn status(&self, _ctx: impl ReadContext) -> Result<power_source::PowerSourceStatusEnum, Error> {
        Ok(match self.nest.bridge.power.external() {
            Some(true) => power_source::PowerSourceStatusEnum::Standby,
            _ => power_source::PowerSourceStatusEnum::Active,
        })
    }

    fn order(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(0)
    }

    fn description<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("Battery")?)
    }

    /// Empty: on the root endpoint, the battery powers the whole node.
    fn endpoint_list<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: ArrayAttributeRead<ToTLVArrayBuilder<P, u16>, ToTLVBuilder<P, u16>>,
    ) -> Result<P, Error> {
        match builder {
            ArrayAttributeRead::ReadAll(array) | ArrayAttributeRead::ReadNone(array) => Ok(array.end()?),
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
        }
    }

    fn bat_voltage(&self, _ctx: impl ReadContext) -> Result<Nullable<u32>, Error> {
        let volts = self.nest.view().device_number("battery_level");
        Ok(Nullable::new(volts.map(|v| (v * 1000.0).round() as u32)))
    }

    /// Percent, in halves.
    fn bat_percent_remaining(&self, _ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        let volts = self.nest.view().device_number("battery_level");
        Ok(Nullable::new(volts.map(|v| crate::system::power::percent(v) * 2)))
    }

    fn bat_charge_level(&self, _ctx: impl ReadContext) -> Result<power_source::BatChargeLevelEnum, Error> {
        use crate::system::power::{charge, Charge};
        Ok(match self.nest.view().device_number("battery_level").map(charge) {
            Some(Charge::Critical) => power_source::BatChargeLevelEnum::Critical,
            Some(Charge::Low) => power_source::BatChargeLevelEnum::Warning,
            Some(Charge::Ok) | None => power_source::BatChargeLevelEnum::OK,
        })
    }

    /// Charging while outside power is on, until full.
    fn bat_charge_state(&self, _ctx: impl ReadContext) -> Result<power_source::BatChargeStateEnum, Error> {
        let full =
            self.nest.view().device_number("battery_level").is_some_and(|v| crate::system::power::percent(v) == 100);
        Ok(match self.nest.bridge.power.external() {
            Some(true) if full => power_source::BatChargeStateEnum::IsAtFullCharge,
            Some(true) => power_source::BatChargeStateEnum::IsCharging,
            Some(false) => power_source::BatChargeStateEnum::IsNotCharging,
            None => power_source::BatChargeStateEnum::Unknown,
        })
    }

    fn bat_functional_while_charging(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(true)
    }

    fn bat_replacement_needed(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(false)
    }

    fn bat_replaceability(&self, _ctx: impl ReadContext) -> Result<power_source::BatReplaceabilityEnum, Error> {
        Ok(power_source::BatReplaceabilityEnum::NotReplaceable)
    }
}

/// The fan: on runs it for the fan timer's duration; off leaves it to the
/// heating and cooling (MQTT's fan mode on and auto).
pub struct Fan {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl Fan {
    fn on(&self) -> bool {
        self.nest.view().state_str("fan_mode") == "on"
    }

    fn set(&self, on: bool) -> Result<(), Error> {
        self.nest.apply("fan_mode", if on { "on" } else { "auto" }).map_err(failed)
    }
}

impl fan_control::ClusterHandler for Fan {
    const CLUSTER: Cluster<'static> = fan_control::FULL_CLUSTER.with_attrs(with!(required));

    dataver!();

    fn fan_mode(&self, _ctx: impl ReadContext) -> Result<fan_control::FanModeEnum, Error> {
        Ok(if self.on() { fan_control::FanModeEnum::High } else { fan_control::FanModeEnum::Off })
    }

    fn set_fan_mode(&self, _ctx: impl WriteContext, value: fan_control::FanModeEnum) -> Result<(), Error> {
        // OffHigh, and On, which the spec makes the highest speed.
        match value {
            fan_control::FanModeEnum::Off => self.set(false),
            fan_control::FanModeEnum::High | fan_control::FanModeEnum::On => self.set(true),
            _ => Err(ErrorCode::ConstraintError.into()),
        }
    }

    fn fan_mode_sequence(&self, _ctx: impl ReadContext) -> Result<fan_control::FanModeSequenceEnum, Error> {
        Ok(fan_control::FanModeSequenceEnum::OffHigh)
    }

    fn percent_setting(&self, _ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        Ok(Nullable::some(if self.on() { 100 } else { 0 }))
    }

    fn set_percent_setting(&self, _ctx: impl WriteContext, value: Nullable<u8>) -> Result<(), Error> {
        self.set(value.into_option().is_some_and(|p| p > 0))
    }

    fn percent_current(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(if self.nest.view().state_flag("fan_running") { 100 } else { 0 })
    }

    fn handle_step(&self, _ctx: impl InvokeContext, _request: fan_control::StepRequest<'_>) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

/// How long the fan runs when turned on.
pub struct FanTimer {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl mode_select::ClusterHandler for FanTimer {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("Fan timer duration")?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        macro_rules! option {
            ($b:expr, $i:expr, $minutes:expr) => {
                $b.label(&format!("{} min", $minutes))?.mode($i as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for (i, minutes) in FAN_TIMER_MINUTES.iter().enumerate() {
                    array = option!(array.push()?, i, minutes)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) if (i as usize) < FAN_TIMER_MINUTES.len() => {
                option!(item, i, FAN_TIMER_MINUTES[i as usize])
            }
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        let minutes = self.nest.view().device_number("fan_timer_duration").map_or(15.0, |s| s / 60.0);
        let nearest = FAN_TIMER_MINUTES
            .iter()
            .enumerate()
            .min_by_key(|(_, m)| ((**m as f64) - minutes).abs() as u64)
            .map_or(0, |(i, _)| i);
        Ok(nearest as u8)
    }

    fn handle_change_to_mode(
        &self,
        _ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        let minutes = FAN_TIMER_MINUTES.get(request.new_mode()? as usize).ok_or(ErrorCode::ConstraintError)?;
        self.nest.apply("fan_timer_duration", &minutes.to_string()).map_err(failed)
    }
}

/// Common hold lengths and a fixed Custom duration mode. Exact minutes are
/// available through Thermostat's TemperatureSetpointHoldDuration.
pub struct HoldDuration {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl HoldDuration {
    fn set(&self, mode: u8) -> Result<(), Error> {
        let minutes = match HOLD_MINUTES.get(usize::from(mode)) {
            Some(minutes) => *minutes,
            // Custom duration keeps the duration in force: a preset is left
            // alone, a custom one renews an active hold.
            None if usize::from(mode) == HOLD_MINUTES.len() => {
                let current = self.nest.bridge.schedule_status().hold_minutes;
                if HOLD_MINUTES.contains(&current) {
                    return Ok(());
                }
                current
            }
            None => return Err(ErrorCode::ConstraintError.into()),
        };
        self.nest.apply("hold_duration", &minutes.to_string()).map_err(failed)
    }
}

impl mode_select::ClusterHandler for HoldDuration {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("Hold duration")?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let label = |i: usize| match HOLD_MINUTES.get(i) {
            Some(minutes) => format!("{minutes} min"),
            None => "Custom duration".to_string(),
        };
        macro_rules! option {
            ($b:expr, $i:expr) => {
                $b.label(&label($i))?.mode($i as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for i in 0..=HOLD_MINUTES.len() {
                    array = option!(array.push()?, i)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) if usize::from(i) <= HOLD_MINUTES.len() => {
                option!(item, usize::from(i))
            }
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        let minutes = self.nest.bridge.schedule_status().hold_minutes;
        Ok(HOLD_MINUTES.iter().position(|m| *m == minutes).unwrap_or(HOLD_MINUTES.len()) as u8)
    }

    fn handle_change_to_mode(
        &self,
        _ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        self.set(request.new_mode()?)
    }
}

/// Compatibility presets for hot water boosts. Water Heater Management
/// accepts arbitrary durations; a non-preset countdown reads Custom duration.
pub struct HotWaterBoost {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl HotWaterBoost {
    const CUSTOM: u8 = (bridge::HOT_WATER_BOOST_MINUTES.len() + 1) as u8;

    fn mode(&self) -> u8 {
        bridge::hot_water_boost(&self.nest.view().dev).map_or(0, |minutes| {
            bridge::HOT_WATER_BOOST_MINUTES.iter().position(|m| *m == minutes).map_or(Self::CUSTOM, |i| (i + 1) as u8)
        })
    }
}

impl mode_select::ClusterHandler for HotWaterBoost {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("Hot water boost")?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let label = |i: usize| match i {
            0 => "Off".to_string(),
            i if i == Self::CUSTOM as usize => "Custom duration".to_string(),
            i => format!("{} min", bridge::HOT_WATER_BOOST_MINUTES[i - 1]),
        };
        let modes = Self::CUSTOM as usize + 1;
        macro_rules! option {
            ($b:expr, $i:expr) => {
                $b.label(&label($i))?.mode($i as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for i in 0..modes {
                    array = option!(array.push()?, i)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) if (i as usize) < modes => option!(item, i as usize),
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.mode())
    }

    fn handle_change_to_mode(
        &self,
        _ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        // Custom duration keeps the boost, or none, in force.
        let mode = request.new_mode()?;
        if mode == Self::CUSTOM {
            return Ok(());
        }
        let arg = match mode as usize {
            0 => "0".to_string(),
            i => bridge::HOT_WATER_BOOST_MINUTES.get(i - 1).ok_or(ErrorCode::ConstraintError)?.to_string(),
        };
        self.nest.apply("hot_water_boost", &arg).map_err(failed)
    }
}

/// The stand-in sensor's reading (sensor/), as a choice of temperatures: the
/// one writable number every Matter controller offers. Choosing one again is a
/// new reading, which keeps the sensor fresh.
pub struct ExternalTemperature {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

const EXTERNAL_LOWEST: f64 = 5.0;
const EXTERNAL_STEP: f64 = 0.5;
const EXTERNAL_MODES: u16 = 61;
/// What the choice shows until a reading comes: 20 °C.
const EXTERNAL_NO_READING: u8 = 30;

fn external_mode(celsius: f64) -> u8 {
    (((celsius - EXTERNAL_LOWEST) / EXTERNAL_STEP).round()).clamp(0.0, f64::from(EXTERNAL_MODES - 1)) as u8
}

fn external_celsius(mode: u8) -> Option<f64> {
    (u16::from(mode) < EXTERNAL_MODES).then(|| EXTERNAL_LOWEST + f64::from(mode) * EXTERNAL_STEP)
}

impl mode_select::ClusterHandler for ExternalTemperature {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("External temperature")?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        macro_rules! option {
            ($b:expr, $mode:expr) => {
                $b.label(&format!("{:.1} °C", external_celsius($mode).unwrap_or_default()))?
                    .mode($mode)?
                    .semantic_tags()?
                    .end()?
                    .end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for mode in 0..EXTERNAL_MODES {
                    array = option!(array.push()?, mode as u8)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) if i < EXTERNAL_MODES => option!(item, i as u8),
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.nest.external_reading().map_or(EXTERNAL_NO_READING, external_mode))
    }

    fn handle_change_to_mode(
        &self,
        _ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        let celsius = external_celsius(request.new_mode()?).ok_or(ErrorCode::ConstraintError)?;
        self.nest.apply("external_temperature", &celsius.to_string()).map_err(failed)
    }
}

/// The regulating source (endpoint 7) and the temperature sensor selector (endpoint 9).
pub struct TemperatureSource {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

const TEMPERATURE_SOURCES: [&str; 3] = ["backplate", "external", "sensor"];

impl TemperatureSource {
    fn source_mode(&self) -> u8 {
        TEMPERATURE_SOURCES.iter().position(|s| Some(*s) == self.nest.temperature_source()).unwrap_or(0) as u8
    }
}

impl mode_select::ClusterHandler for TemperatureSource {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set(if ctx.attr().endpoint_id == PAIRED_SENSOR {
            "Temperature sensor"
        } else {
            "Temperature source"
        })?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        macro_rules! option {
            ($b:expr, $mode:expr, $label:expr) => {
                $b.label($label)?.mode($mode as u8)?.semantic_tags()?.end()?.end()
            };
        }
        let options: Vec<(u8, String)> = if ctx.attr().endpoint_id == PAIRED_SENSOR {
            self.nest.bridge.paired_menu().choices.iter().map(|c| (c.mode, c.display())).collect()
        } else {
            TEMPERATURE_SOURCES.iter().enumerate().map(|(i, label)| (i as u8, (*label).into())).collect()
        };
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for (mode, label) in &options {
                    array = option!(array.push()?, *mode, label)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) => match options.get(usize::from(i)) {
                Some((mode, label)) => option!(item, *mode, label),
                None => Err(ErrorCode::ConstraintError.into()),
            },
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        if ctx.attr().endpoint_id == PAIRED_SENSOR {
            let menu = self.nest.bridge.paired_menu();
            return menu
                .choices
                .iter()
                .find(|c| Some(&c.id) == menu.selected.as_ref())
                .map(|c| c.mode)
                .ok_or(ErrorCode::InvalidInState.into());
        }
        Ok(self.source_mode())
    }

    fn handle_change_to_mode(
        &self,
        ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        let mode = request.new_mode()?;
        let endpoint = ctx.cmd().endpoint_id;
        if endpoint == PAIRED_SENSOR {
            let menu = self.nest.bridge.paired_menu();
            let choice = menu.choices.iter().find(|c| c.mode == mode).ok_or(ErrorCode::ConstraintError)?;
            return self.nest.apply("paired_sensor", &choice.id).map_err(failed);
        }
        if mode == self.source_mode() {
            Ok(())
        } else {
            Err(ErrorCode::InvalidAction.into())
        }
    }
}

/// The fan schedule's run time (minutes per hour), start and end (hours of
/// the day), on FAN_SCHEDULE and the two endpoints after it, with the choices
/// MQTT's selects offer.
pub struct FanSchedule {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

/// One of the fan schedule's settings: its name, the command that sets it,
/// and its choices, each a label and the argument the command takes.
struct ScheduleSetting {
    name: &'static str,
    command: &'static str,
    first_mode: u8,
    choices: Vec<(String, String)>,
}

impl FanSchedule {
    fn setting(&self, endpoint: u16) -> Result<ScheduleSetting, Error> {
        let hours = |name, command| ScheduleSetting {
            name,
            command,
            first_mode: 0,
            choices: (0..24).map(|h| (format!("{h:02}:00"), h.to_string())).collect(),
        };
        match endpoint {
            DHW_TARGET | LIVE_SUPPLY_LIMIT => {
                let (name, command, low, high) = if endpoint == DHW_TARGET {
                    let (low, high) = self
                        .nest
                        .bridge
                        .opentherm
                        .snapshot()
                        .hot_water_limits(&self.nest.view().dev)
                        .ok_or(ErrorCode::InvalidInState)?;
                    ("DHW Target Temperature", "opentherm_hot_water_target", low, high)
                } else {
                    let (_, low, high) =
                        self.nest.bridge.opentherm.snapshot().live_supply.ok_or(ErrorCode::InvalidInState)?;
                    ("Maximum supply temperature", "opentherm_live_supply_limit", low as i32, high as i32)
                };
                Ok(ScheduleSetting {
                    name,
                    command,
                    first_mode: low as u8,
                    choices: (low..=high).map(|c| (format!("{c} °C"), c.to_string())).collect(),
                })
            }
            RADIANT_DURATION => Ok(ScheduleSetting {
                name: "True Radiant Max Duration",
                command: "true_radiant_max_duration",
                first_mode: 0,
                choices: (0..=5).map(|h| (format!("{h} h"), h.to_string())).collect(),
            }),
            FAN_SCHEDULE => Ok(ScheduleSetting {
                name: "Fan schedule run time",
                command: "fan_schedule_minutes",
                first_mode: 0,
                choices: bridge::FAN_SCHEDULE_MINUTES.iter().map(|m| (format!("{m} min/h"), m.to_string())).collect(),
            }),
            e if e == FAN_SCHEDULE + 1 => Ok(hours("Fan schedule start", "fan_schedule_start")),
            e if e == FAN_SCHEDULE + 2 => Ok(hours("Fan schedule end", "fan_schedule_end")),
            _ => Err(ErrorCode::NotFound.into()),
        }
    }

    fn mode(&self, endpoint: u16) -> Result<u8, Error> {
        let view = self.nest.view();
        let hour = |field: &str| view.device_number(field).map_or(0, |s| (s / 3600.0) as u8 % 24);
        match endpoint {
            LIVE_SUPPLY_LIMIT => self
                .nest
                .bridge
                .opentherm
                .snapshot()
                .live_supply
                .map(|s| s.0 as u8)
                .ok_or(ErrorCode::InvalidInState.into()),
            DHW_TARGET => {
                let (low, high) = self
                    .nest
                    .bridge
                    .opentherm
                    .snapshot()
                    .hot_water_limits(&view.dev)
                    .ok_or(ErrorCode::InvalidInState)?;
                let target = view.device_number("hot_water_temperature").ok_or(ErrorCode::InvalidInState)?;
                if target.fract() != 0.0 || !(f64::from(low)..=f64::from(high)).contains(&target) {
                    return Err(ErrorCode::InvalidInState.into());
                }
                Ok(target as u8)
            }
            RADIANT_DURATION => {
                if !self.nest.bridge.opentherm.snapshot().true_radiant(&view.dev) {
                    return Err(ErrorCode::InvalidInState.into());
                }
                bridge::radiant_hours(&view.dev).ok_or(ErrorCode::InvalidInState.into())
            }
            FAN_SCHEDULE => {
                let minutes = view.device_number("fan_duty_cycle").map_or(60.0, |s| s / 60.0);
                Ok(bridge::FAN_SCHEDULE_MINUTES
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, m)| ((**m as f64) - minutes).abs() as u64)
                    .map_or(0, |(i, _)| i as u8))
            }
            e if e == FAN_SCHEDULE + 1 => Ok(hour("fan_duty_start_time")),
            e if e == FAN_SCHEDULE + 2 => Ok(hour("fan_duty_end_time")),
            _ => Err(ErrorCode::NotFound.into()),
        }
    }
}

impl mode_select::ClusterHandler for FanSchedule {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set(self.setting(ctx.attr().endpoint_id)?.name)?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let setting = self.setting(ctx.attr().endpoint_id)?;
        let first = setting.first_mode;
        let choices = setting.choices;
        macro_rules! option {
            ($b:expr, $mode:expr, $label:expr) => {
                $b.label($label)?.mode($mode as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for (mode, (label, _)) in choices.iter().enumerate() {
                    array = option!(array.push()?, first + mode as u8, label)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) => match choices.get(usize::from(i)) {
                Some((label, _)) => option!(item, first + i as u8, label),
                None => Err(ErrorCode::ConstraintError.into()),
            },
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        self.mode(ctx.attr().endpoint_id)
    }

    fn handle_change_to_mode(
        &self,
        ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        let setting = self.setting(ctx.cmd().endpoint_id)?;
        let (_, arg) = setting
            .choices
            .get(usize::from(request.new_mode()?.checked_sub(setting.first_mode).ok_or(ErrorCode::ConstraintError)?))
            .ok_or(ErrorCode::ConstraintError)?;
        self.nest.apply(setting.command, arg).map_err(failed)
    }
}

/// The maintenance band's endpoints: a side's while the unit takes a band of
/// its owner's (nlclient/band.rs) and can do that side.
pub fn bands(nest: &Nest) -> Vec<u16> {
    if !nest.bridge.band.offered() {
        return Vec::new();
    }
    let view = nest.view();
    [(HEAT_BAND, "can_heat"), (COOL_BAND, "can_cool")]
        .into_iter()
        .filter(|(_, can)| view.shared_flag(can))
        .map(|(endpoint, _)| endpoint)
        .collect()
}

/// The screen's timeout and brightness, as presets of MQTT's numbers (any
/// other value reads Custom), the home screen theme, and each side's
/// maintenance band: Auto (the unit's own), the presets of the unit's scale
/// (band::PRESETS_CELSIUS or band::PRESETS_FAHRENHEIT), or Custom.
pub struct Screen {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

/// One of these settings: its name, its choices (a label, and the command
/// and argument that pick it; Custom has none), and the one current.
struct ScreenSetting {
    name: &'static str,
    choices: Vec<(String, Option<(&'static str, String)>)>,
    current: usize,
}

impl ScreenSetting {
    /// Presets of `command` as (label, value), then Custom, current while
    /// `value` is no preset.
    fn presets<T: PartialEq + ToString>(
        name: &'static str,
        command: &'static str,
        presets: Vec<(String, T)>,
        value: Option<T>,
    ) -> Self {
        let current = presets.iter().position(|(_, v)| value.as_ref() == Some(v)).unwrap_or(presets.len());
        let mut choices: Vec<_> =
            presets.into_iter().map(|(label, v)| (label, Some((command, v.to_string())))).collect();
        choices.push(("Custom".to_string(), None));
        ScreenSetting { name, choices, current }
    }
}

impl Screen {
    fn setting(&self, endpoint: u16) -> Result<ScreenSetting, Error> {
        match endpoint {
            SCREEN_TIMEOUT => {
                let label = |s: i64| if s < 60 { format!("{s} s") } else { format!("{} min", s / 60) };
                let presets = SCREEN_SECONDS.iter().map(|s| (label(*s), *s)).collect();
                let seconds = crate::nlclient::screen::seconds(&self.nest.view().dev);
                Ok(ScreenSetting::presets("Screen timeout", "screen_timeout", presets, Some(seconds)))
            }
            SCREEN_BRIGHTNESS => {
                let presets = crate::nlclient::brightness::PERCENTS.step_by(10).map(|p| (format!("{p}%"), p)).collect();
                Ok(ScreenSetting::presets("Screen brightness", "screen_brightness", presets, self.nest.brightness().0))
            }
            THEME => {
                let themes = self.nest.bridge.themes().ok_or(ErrorCode::NotFound)?;
                let (offered, shown) = (themes.offered(), themes.shown());
                let current = offered.iter().position(|(_, label)| *label == shown).unwrap_or(0);
                let choices = offered.into_iter().map(|(id, label)| (label, Some(("theme", id)))).collect();
                Ok(ScreenSetting { name: "Home screen theme", choices, current })
            }
            HEAT_BAND | COOL_BAND => {
                use crate::nlclient::band::{self, Side};
                let (side, name) =
                    if endpoint == HEAT_BAND { (Side::Heat, "Heating band") } else { (Side::Cool, "Cooling band") };
                let view = self.nest.view();
                let (set, auto) = band::reported(&view.dev, side, self.nest.bridge.band.shown());
                let fahrenheit = view.device_str("temperature_scale") == "F";
                let presets = if fahrenheit { band::PRESETS_FAHRENHEIT } else { band::PRESETS_CELSIUS };
                let presets = presets.iter().map(|b| (band::preset_label(*b, fahrenheit), *b)).collect();
                let mut setting = ScreenSetting::presets(name, side.command(), presets, set);
                setting.choices.insert(0, ("Auto".to_string(), Some((side.auto_command(), "ON".to_string()))));
                setting.current = if auto { 0 } else { setting.current + 1 };
                Ok(setting)
            }
            _ => Err(ErrorCode::NotFound.into()),
        }
    }

    fn set(&self, endpoint: u16, mode: u8) -> Result<(), Error> {
        let setting = self.setting(endpoint)?;
        let mode = usize::from(mode);
        match setting.choices.get(mode) {
            Some((_, Some((command, arg)))) => self.nest.apply(command, arg).map_err(failed),
            // Custom is set from MQTT, Zigbee or the unit: picking it keeps the value in force.
            Some((_, None)) => Ok(()),
            None => Err(ErrorCode::ConstraintError.into()),
        }
    }
}

impl mode_select::ClusterHandler for Screen {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set(self.setting(ctx.attr().endpoint_id)?.name)?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let choices = self.setting(ctx.attr().endpoint_id)?.choices;
        macro_rules! option {
            ($b:expr, $mode:expr, $label:expr) => {
                $b.label($label)?.mode($mode as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for (mode, (label, _)) in choices.iter().enumerate() {
                    array = option!(array.push()?, mode, label)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) => match choices.get(usize::from(i)) {
                Some((label, _)) => option!(item, i, label),
                None => Err(ErrorCode::ConstraintError.into()),
            },
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.setting(ctx.attr().endpoint_id)?.current as u8)
    }

    fn handle_change_to_mode(
        &self,
        ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        self.set(ctx.cmd().endpoint_id, request.new_mode()?)
    }
}

/// Which of a heat pump's settings the unit has: the compressor lockout with
/// a heat pump, Heat Pump Balance and the aux heat lockout with aux heat too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeatPump {
    pub compressor: bool,
    pub aux: bool,
}

impl HeatPump {
    pub fn of(nest: &Nest) -> Self {
        let view = nest.view();
        let compressor = view.device_flag("has_heat_pump");
        HeatPump { compressor, aux: compressor && view.device_flag("has_aux_heat") }
    }

    /// Its endpoints, ascending.
    pub fn endpoints(self) -> Vec<u16> {
        let mut out = Vec::new();
        if self.aux {
            out.extend([HEAT_PUMP_BALANCE, AUX_LOCKOUT]);
        }
        if self.compressor {
            out.push(COMPRESSOR_LOCKOUT);
        }
        out
    }
}

/// A lockout's choices, whole °C: none first, then its range.
const AUX_LOCKOUT_DEGREES: std::ops::RangeInclusive<i16> = -17..=32;
const COMPRESSOR_LOCKOUT_DEGREES: std::ops::RangeInclusive<i16> = -31..=0;
const BALANCE_LABELS: [&str; 4] = ["Off", "Max comfort", "Balanced", "Max savings"];

/// Heat Pump Balance and the two outdoor lockouts as choices. A lockout's
/// first choice turns it off (the unit's Equipment screen's "always"); the
/// others set its temperature and turn it on. The unit's own temperature
/// reads as the nearest choice.
pub struct HeatPumpSettings {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

/// One of them: its name, its choices' labels, and the one current.
struct HeatPumpSetting {
    name: &'static str,
    labels: Vec<String>,
    current: usize,
}

impl HeatPumpSettings {
    fn lockout(endpoint: u16) -> Option<(&'static str, std::ops::RangeInclusive<i16>)> {
        match endpoint {
            AUX_LOCKOUT => Some(("heat_pump_aux_threshold", AUX_LOCKOUT_DEGREES)),
            COMPRESSOR_LOCKOUT => Some(("heat_pump_comp_threshold", COMPRESSOR_LOCKOUT_DEGREES)),
            _ => None,
        }
    }

    fn setting(&self, endpoint: u16) -> Result<HeatPumpSetting, Error> {
        let view = self.nest.view();
        if endpoint == HEAT_PUMP_BALANCE {
            let level = view.state_str("heatpump_savings");
            let current = crate::thermostat::commands::HEAT_PUMP_BALANCE.iter().position(|l| *l == level).unwrap_or(0);
            let labels = BALANCE_LABELS.iter().map(|l| l.to_string()).collect();
            return Ok(HeatPumpSetting { name: "Heat Pump Balance", labels, current });
        }
        let (key, degrees) = Self::lockout(endpoint).ok_or(ErrorCode::NotFound)?;
        let name = if endpoint == AUX_LOCKOUT { "Aux heat lockout" } else { "Compressor lockout" };
        let mut labels = vec!["No lockout".to_string()];
        labels.extend(degrees.clone().map(|c| format!("{c} °C")));
        let current = if view.state_flag(&format!("{key}_enabled")) {
            let celsius = view.shown_centi(key).map_or(0.0, |c| f64::from(c) / 100.0);
            let nearest = (celsius.round() as i16).clamp(*degrees.start(), *degrees.end());
            usize::try_from(nearest - degrees.start()).unwrap_or(0) + 1
        } else {
            0
        };
        Ok(HeatPumpSetting { name, labels, current })
    }

    fn set(&self, endpoint: u16, mode: u8) -> Result<(), Error> {
        let mode = usize::from(mode);
        if endpoint == HEAT_PUMP_BALANCE {
            let level = crate::thermostat::commands::HEAT_PUMP_BALANCE.get(mode).ok_or(ErrorCode::ConstraintError)?;
            return self.nest.apply("heatpump_savings", level).map_err(failed);
        }
        let (key, degrees) = Self::lockout(endpoint).ok_or(ErrorCode::NotFound)?;
        let enabled = format!("{key}_enabled");
        if mode == 0 {
            return self.nest.apply(&enabled, "OFF").map_err(failed);
        }
        let celsius = degrees.clone().nth(mode - 1).ok_or(ErrorCode::ConstraintError)?;
        self.nest.apply(key, &celsius.to_string()).map_err(failed)?;
        self.nest.apply(&enabled, "ON").map_err(failed)
    }
}

impl mode_select::ClusterHandler for HeatPumpSettings {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set(self.setting(ctx.attr().endpoint_id)?.name)?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        let labels = self.setting(ctx.attr().endpoint_id)?.labels;
        macro_rules! option {
            ($b:expr, $mode:expr, $label:expr) => {
                $b.label($label)?.mode($mode as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for (mode, label) in labels.iter().enumerate() {
                    array = option!(array.push()?, mode, label)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) => match labels.get(usize::from(i)) {
                Some(label) => option!(item, i, label),
                None => Err(ErrorCode::ConstraintError.into()),
            },
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.setting(ctx.attr().endpoint_id)?.current as u8)
    }

    fn handle_change_to_mode(
        &self,
        ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        self.set(ctx.cmd().endpoint_id, request.new_mode()?)
    }
}

/// The temperature lock's range as choices, whole °C within the setpoints'.
/// The unit's own temperature reads as the nearest choice.
pub struct LockRange {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

/// Its choices' temperatures, °C.
fn lock_degrees() -> std::ops::RangeInclusive<i16> {
    let (low, high) = crate::thermostat::commands::LOCK;
    (low.ceil() as i16)..=(high.floor() as i16)
}

impl LockRange {
    fn command(endpoint: u16) -> Result<(&'static str, &'static str, &'static str), Error> {
        match endpoint {
            LOCK_LOW => Ok(("temperature_lock_low", "temperature_lock_low", "Temperature lock low")),
            LOCK_HIGH => Ok(("temperature_lock_high", "temperature_lock_high", "Temperature lock high")),
            _ => Err(ErrorCode::NotFound.into()),
        }
    }

    fn current(&self, endpoint: u16) -> Result<u8, Error> {
        let (_, state, _) = Self::command(endpoint)?;
        let degrees = lock_degrees();
        let celsius = self.nest.view().shown_centi(state).map_or(f64::from(*degrees.start()), |c| f64::from(c) / 100.0);
        let nearest = (celsius.round() as i16).clamp(*degrees.start(), *degrees.end());
        Ok(u8::try_from(nearest - degrees.start()).unwrap_or(0))
    }

    fn set(&self, endpoint: u16, mode: u8) -> Result<(), Error> {
        let (command, _, _) = Self::command(endpoint)?;
        let celsius = lock_degrees().nth(usize::from(mode)).ok_or(ErrorCode::ConstraintError)?;
        self.nest.apply(command, &celsius.to_string()).map_err(failed)
    }
}

impl mode_select::ClusterHandler for LockRange {
    const CLUSTER: Cluster<'static> =
        mode_select::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!(mode_select::CommandId::ChangeToMode));

    dataver!();

    fn description<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set(Self::command(ctx.attr().endpoint_id)?.2)?)
    }

    fn standard_namespace(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::none())
    }

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<
            mode_select::ModeOptionStructArrayBuilder<P>,
            mode_select::ModeOptionStructBuilder<P>,
        >,
    ) -> Result<P, Error> {
        Self::command(ctx.attr().endpoint_id)?;
        let labels: Vec<String> = lock_degrees().map(|c| format!("{c} °C")).collect();
        macro_rules! option {
            ($b:expr, $mode:expr, $label:expr) => {
                $b.label($label)?.mode($mode as u8)?.semantic_tags()?.end()?.end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                for (mode, label) in labels.iter().enumerate() {
                    array = option!(array.push()?, mode, label)?;
                }
                array.end()
            }
            ArrayAttributeRead::ReadOne(i, item) => match labels.get(usize::from(i)) {
                Some(label) => option!(item, i, label),
                None => Err(ErrorCode::ConstraintError.into()),
            },
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        self.current(ctx.attr().endpoint_id)
    }

    fn handle_change_to_mode(
        &self,
        ctx: impl InvokeContext,
        request: mode_select::ChangeToModeRequest<'_>,
    ) -> Result<(), Error> {
        self.set(ctx.cmd().endpoint_id, request.new_mode()?)
    }
}

/// Whether the unit follows its saved schedule, as a Device Energy
/// Management Mode cluster: Off leaves scheduling off indefinitely, Schedule
/// resumes the saved week.
pub struct Schedule {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl Schedule {
    fn set(&self, mode: u8) -> Result<(), Error> {
        let on = match mode {
            0 => false,
            1 => true,
            _ => return Err(ErrorCode::ConstraintError.into()),
        };
        self.nest.apply("schedule_enabled", if on { "ON" } else { "OFF" }).map_err(failed)
    }
}

impl device_energy_management_mode::ClusterHandler for Schedule {
    const CLUSTER: Cluster<'static> = device_energy_management_mode::FULL_CLUSTER
        .with_attrs(with!(required))
        .with_cmds(with!(device_energy_management_mode::CommandId::ChangeToMode));

    dataver!();

    fn supported_modes<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: ArrayAttributeRead<ModeOptionStructArrayBuilder<P>, ModeOptionStructBuilder<P>>,
    ) -> Result<P, Error> {
        use device_energy_management_mode::ModeTag;
        macro_rules! option {
            ($b:expr, $label:expr, $mode:expr, $tag:expr) => {
                $b.label($label)?
                    .mode($mode)?
                    .mode_tags()?
                    .push()?
                    .mfg_code(None)?
                    .value($tag as u16)?
                    .end()?
                    .end()?
                    .end()
            };
        }
        match builder {
            ArrayAttributeRead::ReadAll(mut array) => {
                array = option!(array.push()?, "Off", 0, ModeTag::NoOptimization)?;
                array = option!(array.push()?, "Schedule", 1, ModeTag::DeviceOptimization)?;
                array.end()
            }
            ArrayAttributeRead::ReadOne(0, item) => option!(item, "Off", 0, ModeTag::NoOptimization),
            ArrayAttributeRead::ReadOne(1, item) => option!(item, "Schedule", 1, ModeTag::DeviceOptimization),
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(array) => array.end(),
        }
    }

    fn current_mode(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.nest.view().switch_on("schedule_enabled") as u8)
    }

    fn handle_change_to_mode<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        request: device_energy_management_mode::ChangeToModeRequest<'_>,
        response: device_energy_management_mode::ChangeToModeResponseBuilder<P>,
    ) -> Result<P, Error> {
        // Mode Base's statuses: 0 success, 1 unsupported mode, 2 generic
        // failure. StatusText is mandatory when not successful, pinned empty.
        let status = match request.new_mode()? {
            mode @ (0 | 1) => self.set(mode).map_or(2, |()| 0),
            _ => 1,
        };
        response.status(status)?.status_text((status != 0).then_some(""))?.end()
    }
}

/// The thermostat as the energy-managed appliance the Device Energy
/// Management device type requires alongside Schedule's Mode cluster; this
/// bridge offers no power-adjustment feature, so every attribute is fixed.
pub struct EnergyManagement {
    pub dataver: Dataver,
}

impl device_energy_management::ClusterHandler for EnergyManagement {
    const CLUSTER: Cluster<'static> =
        device_energy_management::FULL_CLUSTER.with_attrs(with!(required)).with_cmds(with!());

    dataver!();

    fn esa_type(&self, _ctx: impl ReadContext) -> Result<device_energy_management::ESATypeEnum, Error> {
        Ok(device_energy_management::ESATypeEnum::SpaceHeatingCooling)
    }

    fn esa_can_generate(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(false)
    }

    fn esa_state(&self, _ctx: impl ReadContext) -> Result<device_energy_management::ESAStateEnum, Error> {
        Ok(device_energy_management::ESAStateEnum::Online)
    }

    fn abs_min_power(&self, _ctx: impl ReadContext) -> Result<PowerMilliW, Error> {
        Ok(0)
    }

    fn abs_max_power(&self, _ctx: impl ReadContext) -> Result<PowerMilliW, Error> {
        Ok(0)
    }

    fn handle_power_adjust_request(
        &self,
        _ctx: impl InvokeContext,
        _request: device_energy_management::PowerAdjustRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_cancel_power_adjust_request(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_start_time_adjust_request(
        &self,
        _ctx: impl InvokeContext,
        _request: device_energy_management::StartTimeAdjustRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_pause_request(
        &self,
        _ctx: impl InvokeContext,
        _request: device_energy_management::PauseRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_resume_request(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_modify_forecast_request(
        &self,
        _ctx: impl InvokeContext,
        _request: device_energy_management::ModifyForecastRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_request_constraint_based_forecast(
        &self,
        _ctx: impl InvokeContext,
        _request: device_energy_management::RequestConstraintBasedForecastRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_cancel_request(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_power_range_adjust_request(
        &self,
        _ctx: impl InvokeContext,
        _request: device_energy_management::PowerRangeAdjustRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_cancel_power_range_adjust_request(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

/// The unit's on/off settings, a switch each.
pub struct Switches {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
    pub all: Vec<Switch>,
}

impl Switches {
    fn key(&self, endpoint: u16) -> Result<&'static str, Error> {
        self.all.iter().find(|s| s.endpoint == endpoint).map(|s| s.key).ok_or_else(|| ErrorCode::NotFound.into())
    }

    fn is_on(&self, key: &str) -> bool {
        match key {
            "screen_brightness_auto" => self.nest.brightness().1,
            _ => self.nest.view().switch_on(key),
        }
    }

    fn set(&self, endpoint: u16, on: Option<bool>) -> Result<(), Error> {
        let key = self.key(endpoint)?;
        let on = on.unwrap_or_else(|| !self.is_on(key));
        self.nest.apply(key, if on { "ON" } else { "OFF" }).map_err(failed)
    }
}

impl on_off::ClusterHandler for Switches {
    const CLUSTER: Cluster<'static> = on_off::FULL_CLUSTER
        .with_attrs(with!(required))
        .with_cmds(with!(on_off::CommandId::Off | on_off::CommandId::On | on_off::CommandId::Toggle));

    dataver!();

    fn on_off(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        let endpoint = ctx.attr().endpoint_id;
        if endpoint == TRUE_RADIANT && !self.nest.bridge.opentherm.snapshot().true_radiant(&self.nest.view().dev) {
            return Err(ErrorCode::InvalidInState.into());
        }
        Ok(self.is_on(self.key(endpoint)?))
    }

    fn handle_on(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.set(ctx.cmd().endpoint_id, Some(true))
    }

    fn handle_off(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.set(ctx.cmd().endpoint_id, Some(false))
    }

    fn handle_toggle(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.set(ctx.cmd().endpoint_id, None)
    }

    fn handle_off_with_effect(
        &self,
        _ctx: impl InvokeContext,
        _request: on_off::OffWithEffectRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_on_with_recall_global_scene(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_on_with_timed_off(
        &self,
        _ctx: impl InvokeContext,
        _request: on_off::OnWithTimedOffRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

#[cfg(test)]
mod external_tests {
    use super::*;

    #[test]
    fn the_choices_cover_room_temperatures_by_half_degrees() {
        assert_eq!(external_celsius(0), Some(5.0));
        assert_eq!(external_celsius(33), Some(21.5));
        assert_eq!(external_celsius(60), Some(35.0));
        assert_eq!(external_celsius(61), None);
        assert_eq!(external_mode(21.5), 33);
        assert_eq!(external_mode(21.6), 33);
        assert_eq!(external_mode(-3.0), 0);
        assert_eq!(external_mode(40.0), 60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::json::Fields;
    use crate::fields;
    use crate::matter::tests::{ctx, field, nest};
    use device_energy_management_mode::ClusterHandler as _;
    use fan_control::ClusterHandler as _;
    use fixed_label::ClusterHandler as _;
    use mode_select::ClusterHandler as _;
    use on_off::ClusterHandler as _;
    use power_source::ClusterHandler as _;
    use relative_humidity_measurement::ClusterHandler as _;
    use rs_matter::dm::clusters::decl::globals::{LabelStruct, ModeOptionStruct};
    use rs_matter::tlv::{TLVArray, TLVElement, TLVTag, TLVWriteParent};
    use rs_matter::utils::storage::WriteBuf;
    use serde_json::Value;
    use temperature_measurement::ClusterHandler as _;
    use ui_config::ClusterHandler as _;

    #[test]
    fn schedule_offers_off_and_schedule_and_answers_each_change_with_its_status() {
        let unit = nest(
            fields! {"hold" => false, "schedule_enabled" => false},
            fields! {"can_heat" => true, "target_temperature_type" => "heat", "target_temperature" => 21},
        );
        let week =
            serde_json::json!({"0": {"1": {"entry_type": "setpoint", "time": 23400, "temp": 20.5, "type": "HEAT"}}});
        unit.bridge.store.merge(
            &format!("schedule.{}", unit.bridge.serial),
            &fields! {"schedule_mode" => "HEAT", "days" => week},
            0,
            0,
            true,
        );
        let schedule = Schedule { dataver: Dataver::new(0), nest: unit.clone() };
        let mut buf = [0u8; 256];
        let mut wb = WriteBuf::new(&mut buf);
        let array =
            ModeOptionStructArrayBuilder::new(TLVWriteParent::new("test", &mut wb), &TLVTag::Anonymous).unwrap();
        schedule.supported_modes(ctx(SCHEDULE_ENABLED), ArrayAttributeRead::ReadAll(array)).unwrap();
        let len = wb.get_tail();
        let modes: TLVArray<ModeOptionStruct> = TLVArray::new(TLVElement::new(&buf[..len])).unwrap();
        let modes: Vec<_> = modes
            .iter()
            .map(|m| {
                let m = m.unwrap();
                let tags: Vec<_> = m.mode_tags().unwrap().iter().map(|t| t.unwrap().value().unwrap()).collect();
                (m.label().unwrap().to_owned(), m.mode().unwrap(), tags)
            })
            .collect();
        use device_energy_management_mode::ModeTag;
        assert_eq!(
            modes,
            [
                ("Off".to_owned(), 0, vec![ModeTag::NoOptimization as u16]),
                ("Schedule".to_owned(), 1, vec![ModeTag::DeviceOptimization as u16])
            ]
        );

        let change = |schedule: &Schedule, mode: u8| {
            let tlv = [0x15, 0x24, 0x00, mode, 0x18];
            let mut buf = [0u8; 64];
            let mut wb = WriteBuf::new(&mut buf);
            let response = device_energy_management_mode::ChangeToModeResponseBuilder::new(
                TLVWriteParent::new("test", &mut wb),
                &TLVTag::Anonymous,
            )
            .unwrap();
            schedule
                .handle_change_to_mode(
                    ctx(SCHEDULE_ENABLED),
                    device_energy_management_mode::ChangeToModeRequest::new(TLVElement::new(&tlv)),
                    response,
                )
                .unwrap();
            let len = wb.get_tail();
            device_energy_management_mode::ChangeToModeResponse::new(TLVElement::new(&buf[..len])).status().unwrap()
        };
        assert_eq!(change(&schedule, 0), 0);
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 0);
        assert_eq!(change(&schedule, 1), 0);
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 1);
        assert_eq!(change(&schedule, 2), 1, "no such mode");
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 1);
        let unready = Schedule {
            dataver: Dataver::new(0),
            nest: Arc::new(Nest { bridge: crate::thermostat::bridge::tests::test_bridge() }),
        };
        assert_eq!(change(&unready, 0), 2, "a unit without its device bucket fails");
    }

    fn code(result: Result<(), Error>) -> ErrorCode {
        result.expect_err("accepted").code()
    }

    #[test]
    fn radiant_and_dhw_require_a_live_opentherm_heat_link() {
        use super::super::water_heater::HotWater;
        use crate::nlclient::eventlog::Reader;
        use rs_matter::dm::clusters::decl::thermostat::ClusterHandler as _;
        let unit = nest(
            fields! {
                "heater_delivery" => "radiator", "radiant_control_enabled" => false,
                "max_nighttime_preconditioning_seconds" => 3600,
                "has_hot_water_temperature" => true, "hot_water_temperature" => 50
            },
            fields! {"can_heat" => true},
        );
        let watch = &unit.bridge.opentherm;
        let ids = || crate::matter::Shape::of(&unit).endpoints(false, false);
        assert!(!ids().contains(&TRUE_RADIANT));
        assert!(unit.apply("radiant_control_enabled", "ON").is_err());
        let now = chrono::Utc::now();
        let at = now.format("%Y-%m-%dT%H:%M:%S");
        let schema = serde_json::json!({"fields": [
            {"name":"OpenThermCapable","type":"boolean"}, {"name":"DomesticHotWaterCapable","type":"integer"},
            {"name":"DomesticHotWaterTankless","type":"integer"}, {"name":"DomesticHotWaterMinSetpoint","type":"decimal"},
            {"name":"DomesticHotWaterMaxSetpoint","type":"decimal"}]});
        watch.line(&format!("{at} %RemoteModulatingBoilerInfo {schema}"));
        watch.line(&format!("{at} RemoteModulatingBoilerInfo true 1 1 28 72"));
        watch.line(&format!(r#"{at} %RemoteModulatingBoilerDiag {{"fields":[{{"name":"Timestamp","type":"integer"}},{{"name":"SourceOn","type":"integer"}}]}}"#));
        watch.line(&format!("{at} RemoteModulatingBoilerDiag {} 1", now.timestamp()));
        watch.tick(now.timestamp());
        for ep in [TRUE_RADIANT, RADIANT_DURATION, DHW_TARGET] {
            assert!(ids().contains(&ep), "{ep}");
        }
        let settings = FanSchedule { dataver: Dataver::new(0), nest: unit.clone() };
        let target = settings.setting(DHW_TARGET).unwrap();
        assert_eq!((target.first_mode, target.choices.len()), (28, 45));
        assert_eq!(settings.mode(DHW_TARGET).unwrap(), 50);
        let heater = HotWater::new(Dataver::new(0), super::super::tests::test_matter(), unit.clone());
        assert_eq!(heater.abs_min_heat_setpoint_limit(ctx(8)).unwrap(), 2800);
        assert_eq!(heater.abs_max_heat_setpoint_limit(ctx(8)).unwrap(), 7200);
        assert_eq!(heater.min_heat_setpoint_limit(ctx(8)).unwrap(), 2800);
        assert_eq!(heater.max_heat_setpoint_limit(ctx(8)).unwrap(), 7200);
        unit.apply("radiant_control_enabled", "ON").unwrap();
        unit.apply("true_radiant_max_duration", "4").unwrap();
        unit.apply("opentherm_hot_water_target", "51").unwrap();
        assert_eq!(settings.mode(RADIANT_DURATION).unwrap(), 4);
        assert_eq!(settings.mode(DHW_TARGET).unwrap(), 51);
        watch.line(&format!("{at} RemoteModulatingBoilerInfo true 1 1 null null"));
        watch.tick(now.timestamp());
        let target = settings.setting(DHW_TARGET).unwrap();
        assert_eq!((target.first_mode, target.choices.len()), (40, 26));
        assert_eq!(heater.abs_min_heat_setpoint_limit(ctx(8)).unwrap(), 4000);
        assert_eq!(heater.abs_max_heat_setpoint_limit(ctx(8)).unwrap(), 6500);
        watch.tick(now.timestamp() + 901);
        for (command, arg) in [
            ("radiant_control_enabled", "OFF"),
            ("true_radiant_max_duration", "1"),
            ("opentherm_hot_water_target", "50"),
        ] {
            assert!(unit.apply(command, arg).is_err());
        }
    }

    #[test]
    fn the_screen_timeout_and_brightness_are_presets_else_custom() {
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true});
        let screen = Screen { dataver: Dataver::new(0), nest: unit.clone() };
        let timeout = screen.setting(SCREEN_TIMEOUT).unwrap();
        let labels: Vec<_> = timeout.choices.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["10 s", "15 s", "30 s", "45 s", "1 min", "2 min", "5 min", "10 min", "Custom"]);
        assert_eq!(timeout.current, 2, "nlclient's own 30 s");
        screen.set(SCREEN_TIMEOUT, 6).unwrap();
        assert_eq!(field(&unit, "device", crate::nlclient::screen::TIMEOUT), Value::from(300));
        assert_eq!(screen.setting(SCREEN_TIMEOUT).unwrap().current, 6);
        screen.set(SCREEN_TIMEOUT, 8).unwrap();
        assert_eq!(screen.setting(SCREEN_TIMEOUT).unwrap().current, 6, "Custom keeps the timeout in force");
        unit.apply("screen_timeout", "95").unwrap();
        assert_eq!(screen.setting(SCREEN_TIMEOUT).unwrap().current, 8);
        screen.set(SCREEN_TIMEOUT, 8).unwrap();
        assert_eq!(code(screen.set(SCREEN_TIMEOUT, 9)), ErrorCode::ConstraintError);

        let brightness = screen.setting(SCREEN_BRIGHTNESS).unwrap();
        assert_eq!(brightness.choices.len(), 12);
        assert_eq!((brightness.choices[3].0.as_str(), brightness.current), ("30%", 11), "unset reads Custom");
        screen.set(SCREEN_BRIGHTNESS, 3).unwrap();
        assert_eq!(field(&unit, "device", crate::nlclient::brightness::PERCENT), Value::from(30));
        assert_eq!(screen.setting(SCREEN_BRIGHTNESS).unwrap().current, 3);
        assert_eq!(code(screen.set(THEME, 0)), ErrorCode::NotFound, "no themes without -themes");
    }

    #[test]
    fn each_sides_band_is_auto_a_choice_in_the_units_scale_or_custom() {
        use crate::nlclient::band::{Shown, Side};
        let unit = nest(fields! {}, fields! {"can_heat" => true});
        assert_eq!(bands(&unit), Vec::<u16>::new(), "none until nlclient takes a band");
        unit.bridge.band.set_shown(Some(Shown { heat: Some(0.28), cool: None }));
        assert_eq!(bands(&unit), [HEAT_BAND], "none for a side the unit cannot do");
        let screen = Screen { dataver: Dataver::new(0), nest: unit.clone() };
        let heat = screen.setting(HEAT_BAND).unwrap();
        let labels: Vec<_> = heat.choices.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["Auto", "0.2 °C", "0.3 °C", "0.4 °C", "0.5 °C", "0.8 °C", "Custom"]);
        assert_eq!((heat.name, heat.current), ("Heating band", 0), "auto, whatever band is in force");

        screen.set(HEAT_BAND, 4).unwrap();
        assert_eq!(field(&unit, "device", Side::Heat.field()), Value::from(0.5));
        assert_eq!(field(&unit, "device", Side::Heat.auto_field()), Value::Bool(false));
        assert_eq!(screen.setting(HEAT_BAND).unwrap().current, 4);
        screen.set(HEAT_BAND, 6).unwrap();
        assert_eq!(screen.setting(HEAT_BAND).unwrap().current, 4, "Custom keeps the band in force");
        unit.apply("heat_band", "0.33").unwrap();
        assert_eq!(screen.setting(HEAT_BAND).unwrap().current, 6);
        screen.set(HEAT_BAND, 6).unwrap();
        assert_eq!(field(&unit, "device", Side::Heat.field()), Value::from(0.33), "Custom keeps it");
        screen.set(HEAT_BAND, 0).unwrap();
        assert_eq!(field(&unit, "device", Side::Heat.auto_field()), Value::Bool(true));
        assert_eq!(screen.setting(HEAT_BAND).unwrap().current, 0);
        assert_eq!(code(screen.set(HEAT_BAND, 7)), ErrorCode::ConstraintError);

        // A unit showing °F offers °F's choices, each set in °C.
        unit.apply("temperature_scale", "F").unwrap();
        screen.set(HEAT_BAND, 4).unwrap();
        assert_eq!(field(&unit, "device", Side::Heat.field()), Value::from(0.56));
        let heat = screen.setting(HEAT_BAND).unwrap();
        let labels: Vec<_> = heat.choices.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["Auto", "0.3 °F", "0.5 °F", "0.7 °F", "1 °F", "1.5 °F", "Custom"]);
        assert_eq!(heat.current, 4);
        unit.apply("heat_band", "0.5").unwrap();
        assert_eq!(screen.setting(HEAT_BAND).unwrap().current, 6, "a °C choice is Custom in °F");

        let unit = nest(fields! {}, fields! {"can_heat" => true, "can_cool" => true});
        unit.bridge.band.set_shown(Some(Shown::default()));
        assert_eq!(bands(&unit), [HEAT_BAND, COOL_BAND]);
        let screen = Screen { dataver: Dataver::new(0), nest: unit.clone() };
        screen.set(COOL_BAND, 1).unwrap();
        assert_eq!(field(&unit, "device", Side::Cool.field()), Value::from(0.2));
        let cool = screen.setting(COOL_BAND).unwrap();
        assert_eq!((cool.name, cool.current), ("Cooling band", 1));
        assert_eq!(screen.setting(HEAT_BAND).unwrap().current, 0, "each side its own");
    }

    #[test]
    fn every_band_choice_reaches_nlclient_and_reads_back_to_the_hundredth() {
        use crate::nlclient::band::{self, Side};
        for (scale, presets) in [("C", band::PRESETS_CELSIUS), ("F", band::PRESETS_FAHRENHEIT)] {
            let unit = nest(fields! {"temperature_scale" => scale}, fields! {"can_heat" => true});
            unit.bridge.band.set_shown(Some(band::Shown::default()));
            let screen = Screen { dataver: Dataver::new(0), nest: unit.clone() };
            for (i, preset) in presets.into_iter().enumerate() {
                let mode = i + 1;
                screen.set(HEAT_BAND, mode as u8).unwrap();
                assert_eq!(field(&unit, "device", Side::Heat.field()), Value::from(preset), "{scale} {preset}");
                let hundredths = (preset * 100.0).round() as u32;
                assert_eq!(band::request(&unit.view().dev), format!("{hundredths} 0\n"), "{scale} {preset}");
                // In force as nlclient reports it, in hundredths: still that choice.
                let shown = band::parse_state(&format!("1 {hundredths} 0 {hundredths} 0"));
                unit.bridge.band.set_shown(shown);
                assert_eq!(shown.and_then(|s| s.heat), Some(preset), "{scale} {preset}");
                assert_eq!(screen.setting(HEAT_BAND).unwrap().current, mode, "{scale} {preset}");
            }
        }
    }

    #[test]
    fn heat_pump_lockouts_and_balance_are_choices() {
        let dev = fields! {"has_heat_pump" => true, "has_aux_heat" => true, "has_emer_heat" => true,
        "heat_pump_aux_threshold" => 2.77779, "heat_pump_aux_threshold_enabled" => true,
        "heat_pump_comp_threshold" => -31.5, "heat_pump_comp_threshold_enabled" => false,
        "heatpump_savings" => "balanced"};
        let unit = nest(dev, fields! {"can_heat" => true});
        assert_eq!(HeatPump::of(&unit).endpoints(), [HEAT_PUMP_BALANCE, AUX_LOCKOUT, COMPRESSOR_LOCKOUT]);
        assert_eq!(switches(&unit).last().map(|s| (s.endpoint, s.key)), Some((EMERGENCY_HEAT, "emer_heat_enable")));
        let hp = HeatPumpSettings { dataver: Dataver::new(0), nest: unit.clone() };

        let balance = hp.setting(HEAT_PUMP_BALANCE).unwrap();
        assert_eq!((balance.labels.len(), balance.current), (4, 2));
        let aux = hp.setting(AUX_LOCKOUT).unwrap();
        assert_eq!((aux.labels[0].as_str(), aux.labels[1].as_str(), aux.labels.len()), ("No lockout", "-17 °C", 51));
        assert_eq!(aux.labels[aux.current], "3 °C", "the unit's 37 °F, nearest");
        let compressor = hp.setting(COMPRESSOR_LOCKOUT).unwrap();
        assert_eq!((compressor.labels[1].as_str(), compressor.labels.len(), compressor.current), ("-31 °C", 33, 0));

        // A temperature turns its lockout on, and Balance off with the aux one.
        hp.set(AUX_LOCKOUT, 22).unwrap();
        assert_eq!(field(&unit, "device", "heat_pump_aux_threshold").as_f64(), Some(4.0));
        assert_eq!(field(&unit, "device", "heatpump_savings"), Value::from("off"));
        hp.set(COMPRESSOR_LOCKOUT, 32).unwrap();
        assert_eq!(field(&unit, "device", "heat_pump_comp_threshold").as_f64(), Some(0.0));
        assert_eq!(field(&unit, "device", "heat_pump_comp_threshold_enabled"), Value::from(true));
        assert_eq!(hp.setting(COMPRESSOR_LOCKOUT).unwrap().current, 32);
        hp.set(AUX_LOCKOUT, 0).unwrap();
        assert_eq!(field(&unit, "device", "heat_pump_aux_threshold_enabled"), Value::from(false));
        assert_eq!(hp.setting(AUX_LOCKOUT).unwrap().current, 0);
        hp.set(HEAT_PUMP_BALANCE, 3).unwrap();
        assert_eq!(field(&unit, "device", "heatpump_savings"), Value::from("max-savings"));
        assert_eq!(code(hp.set(COMPRESSOR_LOCKOUT, 33)), ErrorCode::ConstraintError);
        assert_eq!(code(hp.set(HEAT_PUMP_BALANCE, 4)), ErrorCode::ConstraintError);

        // A heat pump without aux heat has the compressor's lockout alone.
        let unit = nest(fields! {"has_heat_pump" => true}, fields! {"can_heat" => true});
        assert_eq!(HeatPump::of(&unit).endpoints(), [COMPRESSOR_LOCKOUT]);
        assert_eq!(HeatPump::of(&nest(fields! {}, fields! {})).endpoints(), Vec::<u16>::new());
    }

    #[test]
    fn the_theme_is_a_choice_of_the_themes_offered() {
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true});
        let themes = Arc::new(crate::nlclient::theme::Catalog::default());
        unit.bridge.attach_themes(themes.clone());
        let offered = vec![("stock".to_string(), "Nest".to_string()), ("lcd".to_string(), "LCD".to_string())];
        crate::nlclient::theme::tests::set(&themes, offered, "lcd");
        let screen = Screen { dataver: Dataver::new(0), nest: unit };
        let theme = screen.setting(THEME).unwrap();
        assert_eq!(
            theme.choices,
            [
                ("Nest".to_string(), Some(("theme", "stock".to_string()))),
                ("LCD".to_string(), Some(("theme", "lcd".to_string())))
            ]
        );
        assert_eq!(theme.current, 1);
        assert_eq!(code(screen.set(THEME, 2)), ErrorCode::ConstraintError);
        // A theme is picked as MQTT's set/theme picks it: by id or label,
        // through the settings screen, which the host has none of.
        assert!(screen.nest.apply("theme", "missing").unwrap_err().contains("no theme \"missing\""));
        if let Err(e) = screen.nest.apply("theme", "stock") {
            assert!(!e.contains("unknown command"), "{e}");
        }
    }

    #[test]
    fn screen_brightness_auto_is_a_switch_reading_what_the_unit_shows() {
        let unit = nest(crate::fields! {}, crate::fields! {"can_heat" => true});
        let switches = Switches { dataver: Dataver::new(0), all: switches(&unit), nest: unit.clone() };
        assert!(switches.on_off(ctx(SCREEN_BRIGHTNESS_AUTO)).unwrap(), "an unset preference is automatic");
        switches.set(SCREEN_BRIGHTNESS_AUTO, Some(false)).unwrap();
        assert_eq!(field(&unit, "device", crate::nlclient::brightness::AUTO), Value::Bool(false));
        assert!(!switches.on_off(ctx(SCREEN_BRIGHTNESS_AUTO)).unwrap());
        switches.set(SCREEN_BRIGHTNESS_AUTO, Some(true)).unwrap();
        assert_eq!(field(&unit, "device", crate::nlclient::brightness::AUTO), Value::Bool(true));
        assert!(switches.on_off(ctx(SCREEN_BRIGHTNESS_AUTO)).unwrap());
        unit.bridge.brightness.set_shown(Some(crate::nlclient::brightness::Shown::Percent(70)));
        assert!(!switches.on_off(ctx(SCREEN_BRIGHTNESS_AUTO)).unwrap(), "the unit's own choice wins");
        switches.set(SCREEN_ALWAYS_ON, None).unwrap();
        assert!(switches.on_off(ctx(SCREEN_ALWAYS_ON)).unwrap());
    }

    #[test]
    fn switches_follow_the_equipment_on_consecutive_endpoints_but_hot_waters() {
        let keys = |dev: Fields, sh: Fields| {
            let all = switches(&nest(dev, sh));
            assert_eq!(
                all[all.len() - 3..].iter().map(|s| (s.endpoint, s.key)).collect::<Vec<_>>(),
                [(44, "hold"), (46, "screen_always_on"), (47, "screen_brightness_auto")]
            );
            all[..all.len() - 3].iter().map(|s| (s.endpoint, s.key)).collect::<Vec<_>>()
        };
        let common = [
            (10, "learning_mode"),
            (11, "auto_away_enable"),
            (12, "sunlight_correction_enabled"),
            (13, "preconditioning_enabled"),
        ];
        assert_eq!(keys(fields! {}, fields! {}), common);
        assert_eq!(keys(fields! {}, fields! {"can_cool" => true})[4..], [(14, "away_temperature_high_enabled")]);
        assert_eq!(
            keys(fields! {"has_dehumidifier" => true}, fields! {"can_heat" => true, "can_cool" => true})[4..],
            [
                (14, "away_temperature_low_enabled"),
                (15, "away_temperature_high_enabled"),
                (16, "target_humidity_enabled")
            ]
        );
        // Hot water's switches on endpoints of their own, past the others.
        assert_eq!(
            keys(fields! {"has_hot_water_control" => true}, fields! {"can_heat" => true})[4..],
            [(14, "away_temperature_low_enabled"), (30, "hot_water_boost"), (31, "hot_water_schedule")]
        );
        assert_eq!(
            keys(fields! {"has_air_filter" => true}, fields! {})[4..],
            [(14, "filter_reminder_enabled"), (15, "filter_reset")]
        );
        // The fan schedule's switch comes last.
        assert_eq!(
            keys(fields! {"has_air_filter" => true, "has_fan" => true}, fields! {})[4..],
            [(14, "filter_reminder_enabled"), (15, "filter_reset"), (16, "fan_schedule")]
        );
    }

    #[test]
    fn fan_schedule_shows_and_sets_its_run_time_start_and_end() {
        let schedule = FanSchedule {
            dataver: Dataver::new(0),
            nest: nest(
                fields! {"fan_duty_cycle" => 1800,
                "fan_duty_start_time" => 25_200, "fan_duty_end_time" => 82_800},
                fields! {},
            ),
        };
        assert_eq!([40, 41, 42].map(|e| schedule.current_mode(ctx(e)).unwrap()), [1, 7, 23]);
        let change = |endpoint: u16, mode: u8| {
            schedule.handle_change_to_mode(
                ctx(endpoint),
                mode_select::ChangeToModeRequest::new(TLVElement::new(&[0x15, 0x24, 0x00, mode, 0x18])),
            )
        };
        change(40, 3).unwrap();
        change(41, 0).unwrap();
        change(42, 12).unwrap();
        assert_eq!(field(&schedule.nest, "device", "fan_duty_cycle").as_f64(), Some(3600.0));
        assert_eq!(field(&schedule.nest, "device", "fan_duty_start_time").as_f64(), Some(0.0));
        assert_eq!(field(&schedule.nest, "device", "fan_duty_end_time").as_f64(), Some(43_200.0));
        assert_eq!(code(change(40, 4)), ErrorCode::ConstraintError);
        assert_eq!(code(change(42, 24)), ErrorCode::ConstraintError);
        assert_eq!(code(change(43, 0)), ErrorCode::NotFound);
        // A unit that has said nothing: always on, all day.
        let fresh = FanSchedule { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {}) };
        assert_eq!([40, 41, 42].map(|e| fresh.current_mode(ctx(e)).unwrap()), [3, 0, 0]);
    }

    #[test]
    fn the_filter_reset_switch_reads_off_and_resets_when_turned_on() {
        let unit = nest(fields! {"has_air_filter" => true, "filter_changed_date" => 0}, fields! {});
        let s = Switches { dataver: Dataver::new(0), nest: unit.clone(), all: switches(&unit) };
        s.handle_off(ctx(15)).unwrap();
        assert_eq!(field(&unit, "device", "filter_changed_date").as_f64(), Some(0.0));
        s.handle_on(ctx(15)).unwrap();
        let changed = field(&unit, "device", "filter_changed_date").as_f64().unwrap() as i64;
        assert!((chrono::Utc::now().timestamp() - changed).abs() <= 2);
        assert!(!s.on_off(ctx(15)).unwrap());
        s.handle_on(ctx(14)).unwrap();
        assert_eq!(field(&unit, "device", "filter_reminder_enabled"), Value::Bool(true));
    }

    #[test]
    fn the_motion_switch_reads_off_and_reports_motion_when_turned_on() {
        use std::sync::atomic::Ordering;
        let unit = nest(fields! {}, fields! {});
        assert!(switches(&unit).iter().all(|s| s.key != "motion"), "no backplate UART");
        let (motion, sent) = crate::thermostat::motion::counting();
        let _ = unit.bridge.motion.set(motion);
        let s = Switches { dataver: Dataver::new(0), nest: unit.clone(), all: switches(&unit) };
        assert_eq!(s.all.last(), Some(&Switch { endpoint: MOTION, key: "motion", name: "Motion" }));
        s.handle_off(ctx(MOTION)).unwrap();
        assert_eq!(sent.load(Ordering::Relaxed), 0);
        s.handle_on(ctx(MOTION)).unwrap();
        assert_eq!(sent.load(Ordering::Relaxed), 1);
        assert!(!s.on_off(ctx(MOTION)).unwrap());
    }

    #[test]
    fn native_schedule_controls_share_state_and_report_exact_duration() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let unit = nest(
            fields! {"hold" => false, "schedule_enabled" => false},
            fields! {"can_heat" => true, "target_temperature_type" => "heat", "target_temperature" => 21},
        );
        let key = format!("schedule.{}", unit.bridge.serial);
        unit.bridge.store.merge(&key, &fields! {"schedule_mode" => "HEAT", "days" => serde_json::json!({"0": {"1": {"entry_type": "setpoint", "time": 23400, "temp": 20.5, "type": "HEAT"}}})}, 0, 0, true);
        let changes = Arc::new(AtomicUsize::new(0));
        let changed = changes.clone();
        unit.bridge.store.watch(move |_| {
            changed.fetch_add(1, Ordering::SeqCst);
        });
        let switches = Switches { dataver: Dataver::new(0), nest: unit.clone(), all: switches(&unit) };
        let duration = HoldDuration { dataver: Dataver::new(0), nest: unit.clone() };
        let schedule = Schedule { dataver: Dataver::new(0), nest: unit.clone() };
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 1);
        for (mode, minutes) in HOLD_MINUTES.iter().enumerate() {
            duration.set(mode as u8).unwrap();
            assert_eq!(unit.bridge.schedule_status().hold_minutes, *minutes);
            assert_eq!(duration.current_mode(ctx(HOLD_DURATION)).unwrap(), mode as u8);
        }
        unit.apply("hold_duration", "37").unwrap();
        assert_eq!(duration.current_mode(ctx(HOLD_DURATION)).unwrap(), 15);
        let read_modes = || {
            let mut buf = [0u8; 1024];
            let mut wb = WriteBuf::new(&mut buf);
            duration
                .supported_modes(
                    ctx(HOLD_DURATION),
                    ArrayAttributeRead::ReadAll(
                        mode_select::ModeOptionStructArrayBuilder::new(
                            TLVWriteParent::new("test", &mut wb),
                            &TLVTag::Anonymous,
                        )
                        .unwrap(),
                    ),
                )
                .unwrap();
            let len = wb.get_tail();
            let modes: TLVArray<'_, mode_select::ModeOptionStruct<'_>> =
                TLVArray::new(TLVElement::new(&buf[..len])).unwrap();
            modes
                .iter()
                .map(|mode| {
                    let mode = mode.unwrap();
                    (mode.mode().unwrap(), mode.label().unwrap().to_string())
                })
                .collect::<Vec<_>>()
        };
        let modes = read_modes();
        assert_eq!(modes.len(), 16);
        assert_eq!(modes[15], (15, "Custom duration".to_string()));
        duration.set(15).unwrap();
        let before = changes.load(Ordering::SeqCst);
        assert_eq!(code(duration.set(16)), ErrorCode::ConstraintError);
        assert_eq!(unit.bridge.schedule_status().hold_minutes, 37);
        assert_eq!(changes.load(Ordering::SeqCst), before);
        unit.bridge.control_schedule("hold", "ON", chrono::Utc::now().timestamp() - 60).unwrap();
        let expiry = unit.bridge.schedule_status().hold_until.unwrap();
        switches.handle_on(ctx(HOLD)).unwrap();
        assert!(unit.bridge.schedule_status().hold_until.unwrap() >= expiry + 60);
        assert!(switches.on_off(ctx(HOLD)).unwrap());
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 0);
        schedule.set(0).unwrap();
        assert_eq!(unit.bridge.schedule_status().hold_until, None);
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 0);
        switches.handle_on(ctx(HOLD)).unwrap();
        switches.handle_off(ctx(HOLD)).unwrap();
        assert_eq!(schedule.current_mode(ctx(SCHEDULE_ENABLED)).unwrap(), 1);
        assert!(!switches.on_off(ctx(HOLD)).unwrap());
        assert!(changes.load(Ordering::SeqCst) > before);
        let before = changes.load(Ordering::SeqCst);
        unit.apply("hold_duration", "38").unwrap();
        assert_eq!(duration.current_mode(ctx(HOLD_DURATION)).unwrap(), 15);
        assert_eq!(read_modes(), modes);
        assert!(changes.load(Ordering::SeqCst) > before);
        unit.bridge.control_schedule("hold", "ON", chrono::Utc::now().timestamp() - 60).unwrap();
        let expiry = unit.bridge.schedule_status().hold_until.unwrap();
        duration.set(15).unwrap();
        assert_eq!(unit.bridge.schedule_status().hold_minutes, 38);
        assert!(unit.bridge.schedule_status().hold_until.unwrap() >= expiry + 60);
        duration.set(0).unwrap();
        assert_eq!(read_modes(), modes);
        let before = changes.load(Ordering::SeqCst);
        let expiry = unit.bridge.schedule_status().hold_until;
        duration.set(15).unwrap();
        assert_eq!(unit.bridge.schedule_status().hold_minutes, 1);
        assert_eq!(unit.bridge.schedule_status().hold_until, expiry);
        assert_eq!(changes.load(Ordering::SeqCst), before);
    }

    #[test]
    fn each_switch_sets_its_own_setting() {
        let unit = nest(fields! {"learning_mode" => true, "auto_away_enable" => false}, fields! {});
        let s = Switches { dataver: Dataver::new(0), nest: unit.clone(), all: switches(&unit) };
        assert!(s.on_off(ctx(10)).unwrap());
        assert!(!s.on_off(ctx(11)).unwrap());
        s.handle_off(ctx(10)).unwrap();
        s.handle_on(ctx(11)).unwrap();
        assert_eq!(field(&unit, "device", "learning_mode"), Value::Bool(false));
        assert_eq!(field(&unit, "device", "auto_away_enable"), Value::Bool(true));
        s.handle_toggle(ctx(12)).unwrap();
        assert!(s.on_off(ctx(12)).unwrap());
        s.handle_toggle(ctx(12)).unwrap();
        assert!(!s.on_off(ctx(12)).unwrap());
        // An endpoint past this unit's switches.
        assert_eq!(code(s.handle_on(ctx(14))), ErrorCode::NotFound);
        assert_eq!(s.on_off(ctx(14)).expect_err("read").code(), ErrorCode::NotFound);
    }

    #[test]
    fn sensors_in_their_clusters_units() {
        let unit = nest(
            fields! {"current_humidity" => 41.26, "backplate_temperature" => 22.137,
            "battery_level" => 3.9215},
            fields! {},
        );
        let humidity = Humidity { dataver: Dataver::new(0), nest: unit.clone() };
        assert_eq!(humidity.measured_value(ctx(1)).unwrap(), Nullable::some(4126));
        // The backplate's own reading, to the half degree as the unit shows it.
        let backplate = Backplate { dataver: Dataver::new(0), nest: unit.clone() };
        assert_eq!(backplate.measured_value(ctx(2)).unwrap(), Nullable::some(2200));
        let battery = Battery { dataver: Dataver::new(0), nest: unit };
        assert_eq!(battery.bat_voltage(ctx(0)).unwrap(), Nullable::some(3922));

        let unit = nest(fields! {}, fields! {});
        assert_eq!(
            Humidity { dataver: Dataver::new(0), nest: unit.clone() }.measured_value(ctx(1)).unwrap(),
            Nullable::none()
        );
        assert_eq!(
            Backplate { dataver: Dataver::new(0), nest: unit.clone() }.measured_value(ctx(2)).unwrap(),
            Nullable::none()
        );
        assert_eq!(Battery { dataver: Dataver::new(0), nest: unit }.bat_voltage(ctx(0)).unwrap(), Nullable::none());
    }

    #[test]
    fn the_front_sensors_read_as_occupancy_and_light_sensors() {
        use illuminance_measurement::ClusterHandler as _;
        use occupancy_sensing::ClusterHandler as _;
        let unit = nest(fields! {"backplate_mono_version" => "2.3.52"}, fields! {});
        let motion = Motion { dataver: Dataver::new(0), nest: unit.clone() };
        let approach = Approach { dataver: Dataver::new(0), nest: unit.clone() };
        let light = Light { dataver: Dataver::new(0), nest: unit.clone() };
        let empty = occupancy_sensing::OccupancyBitmap::empty();
        assert_eq!(motion.occupancy(ctx(MOTION_SENSOR)).unwrap(), empty);
        assert_eq!(approach.occupancy(ctx(APPROACH_SENSOR)).unwrap(), empty);
        assert_eq!(light.measured_value(ctx(LIGHT_SENSOR)).unwrap(), Nullable::none());
        assert_eq!(
            motion.occupancy_sensor_type_bitmap(ctx(MOTION_SENSOR)).unwrap(),
            occupancy_sensing::OccupancySensorTypeBitmap::PIR
        );

        let now = chrono::Utc::now().timestamp();
        unit.bridge.occupancy.detected(now);
        unit.bridge.occupancy.sensed(Some(now), Some(1000));
        let occupied = occupancy_sensing::OccupancyBitmap::OCCUPIED;
        assert_eq!(motion.occupancy(ctx(MOTION_SENSOR)).unwrap(), occupied);
        assert_eq!(approach.occupancy(ctx(APPROACH_SENSOR)).unwrap(), occupied);
        assert_eq!(light.measured_value(ctx(LIGHT_SENSOR)).unwrap(), Nullable::some(20001));
    }

    #[test]
    fn battery_status_and_charge_follow_outside_power() {
        use power_source::BatChargeStateEnum::{IsAtFullCharge, IsCharging, IsNotCharging, Unknown};
        use power_source::PowerSourceStatusEnum::{Active, Standby};
        for (volts, external, status, charge, half_percent) in [
            (3.92, Some(true), Standby, IsAtFullCharge, 200),
            (3.7, Some(true), Standby, IsCharging, 100),
            (3.7, Some(false), Active, IsNotCharging, 100),
            (3.7, None, Active, Unknown, 100),
        ] {
            let unit = nest(fields! {"battery_level" => volts}, fields! {});
            unit.bridge.power.set(external);
            let battery = Battery { dataver: Dataver::new(0), nest: unit };
            assert_eq!(battery.status(ctx(0)).unwrap(), status, "{volts} {external:?}");
            assert_eq!(battery.bat_charge_state(ctx(0)).unwrap(), charge, "{volts} {external:?}");
            assert_eq!(battery.bat_percent_remaining(ctx(0)).unwrap(), Nullable::some(half_percent));
        }
        let battery = Battery { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {}) };
        assert_eq!(battery.bat_percent_remaining(ctx(0)).unwrap(), Nullable::none());
    }

    #[test]
    fn battery_charge_level_by_voltage() {
        use power_source::BatChargeLevelEnum::{Critical, Warning, OK};
        for (volts, want) in [
            (Some(3.2), Critical),
            (Some(3.499), Critical),
            (Some(3.5), Warning),
            (Some(3.599), Warning),
            (Some(3.6), OK),
            (Some(3.95), OK),
            (None, OK),
        ] {
            let dev = volts.map_or_else(Fields::new, |v| fields! {"battery_level" => v});
            let battery = Battery { dataver: Dataver::new(0), nest: nest(dev, fields! {}) };
            assert_eq!(battery.bat_charge_level(ctx(0)).unwrap(), want, "{volts:?}");
        }
    }

    #[test]
    fn the_battery_powers_the_whole_node() {
        let battery = Battery { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {}) };
        let mut buf = [0u8; 16];
        let mut wb = WriteBuf::new(&mut buf);
        let array = ToTLVArrayBuilder::new(TLVWriteParent::new("test", &mut wb), &TLVTag::Anonymous).unwrap();
        battery.endpoint_list(ctx(0), ArrayAttributeRead::ReadAll(array)).unwrap();
        let len = wb.get_tail();
        let list: TLVArray<'_, u16> = TLVArray::new(TLVElement::new(&buf[..len])).unwrap();
        assert_eq!(list.iter().count(), 0, "an empty EndpointList stands for the whole node");
    }

    #[test]
    fn display_scale_round_trips() {
        use ui_config::TemperatureDisplayModeEnum::{Celsius, Fahrenheit};
        let display = Display { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {}) };
        assert_eq!(display.temperature_display_mode(ctx(1)).unwrap(), Celsius);
        display.set_temperature_display_mode(ctx(1), Fahrenheit).unwrap();
        assert_eq!(field(&display.nest, "device", "temperature_scale"), Value::from("F"));
        assert_eq!(display.temperature_display_mode(ctx(1)).unwrap(), Fahrenheit);
        display.set_temperature_display_mode(ctx(1), Celsius).unwrap();
        assert_eq!(display.temperature_display_mode(ctx(1)).unwrap(), Celsius);
    }

    #[test]
    fn the_keypad_lockout_is_the_temperature_lock_and_its_range_is_choices() {
        use ui_config::KeypadLockoutEnum::{Lockout1, Lockout3, NoLockout};
        let unit =
            nest(fields! {"temperature_lock_low_temp" => 20, "temperature_lock_high_temp" => 22.22223}, fields! {});
        let display = Display { dataver: Dataver::new(0), nest: unit.clone() };
        assert_eq!(display.keypad_lockout(ctx(1)).unwrap(), NoLockout);
        // Locking takes a PIN set first.
        assert_eq!(code(display.set_keypad_lockout(ctx(1), Lockout1)), ErrorCode::ConstraintError);
        unit.apply("temperature_lock_pin", "4321").unwrap();
        display.set_keypad_lockout(ctx(1), Lockout3).unwrap();
        assert_eq!(field(&unit, "device", "temperature_lock"), Value::from(true));
        assert_eq!(display.keypad_lockout(ctx(1)).unwrap(), Lockout1);
        display.set_keypad_lockout(ctx(1), NoLockout).unwrap();
        assert_eq!(field(&unit, "device", "temperature_lock"), Value::from(false));

        let range = LockRange { dataver: Dataver::new(0), nest: unit.clone() };
        // Whole °C from 5 to 35; the unit's own 22.2 °C reads as 22.
        assert_eq!((lock_degrees().count(), *lock_degrees().start()), (31, 5));
        assert_eq!((range.current(LOCK_LOW).unwrap(), range.current(LOCK_HIGH).unwrap()), (15, 17));
        range.set(LOCK_HIGH, 19).unwrap();
        assert_eq!(field(&unit, "device", "temperature_lock_high_temp").as_f64(), Some(24.0));
        assert_eq!(code(range.set(LOCK_LOW, 20)), ErrorCode::ConstraintError, "above the high");
        range.set(LOCK_LOW, 19).unwrap();
        assert_eq!(field(&unit, "device", "temperature_lock_low_temp").as_f64(), Some(24.0));
        assert_eq!(code(range.set(LOCK_HIGH, 31)), ErrorCode::ConstraintError);
        assert_eq!(code(range.set(LOCK_HIGH - 2, 1)), ErrorCode::NotFound);
    }

    #[test]
    fn fan_on_runs_the_timer_and_off_leaves_it_to_the_equipment() {
        use fan_control::FanModeEnum::{High, Off};
        let fan = Fan { dataver: Dataver::new(0), nest: nest(fields! {"fan_timer_duration" => 1800}, fields! {}) };
        assert_eq!((fan.fan_mode(ctx(4)).unwrap(), fan.percent_setting(ctx(4)).unwrap()), (Off, Nullable::some(0)));
        fan.set_fan_mode(ctx(4), High).unwrap();
        let timeout = field(&fan.nest, "device", "fan_timer_timeout").as_f64().unwrap();
        let ahead = timeout - chrono::Utc::now().timestamp() as f64;
        assert!((1795.0..=1801.0).contains(&ahead), "fan on for {ahead} s, want the timer's 1800");
        assert_eq!((fan.fan_mode(ctx(4)).unwrap(), fan.percent_setting(ctx(4)).unwrap()), (High, Nullable::some(100)));
        fan.set_fan_mode(ctx(4), Off).unwrap();
        assert_eq!(field(&fan.nest, "device", "fan_timer_timeout").as_f64(), Some(0.0));
        assert_eq!(fan.fan_mode(ctx(4)).unwrap(), Off);

        for (percent, on) in [
            (Nullable::some(1), true),
            (Nullable::some(0), false),
            (Nullable::some(100), true),
            (Nullable::none(), false),
        ] {
            fan.set_percent_setting(ctx(4), percent.clone()).unwrap();
            assert_eq!(fan.fan_mode(ctx(4)).unwrap() == High, on, "{percent:?}");
        }
    }

    #[test]
    fn fan_modes_outside_off_high_are_refused() {
        use fan_control::FanModeEnum::{Auto, High, Low, Medium, Off, On, Smart};
        let fan = Fan { dataver: Dataver::new(0), nest: nest(fields! {"fan_timer_duration" => 1800}, fields! {}) };
        for mode in [Low, Medium, Auto, Smart] {
            assert_eq!(
                fan.set_fan_mode(ctx(4), mode).expect_err("accepted").code(),
                ErrorCode::ConstraintError,
                "{mode:?}"
            );
            assert_eq!(fan.fan_mode(ctx(4)).unwrap(), Off);
        }
        assert_eq!(field(&fan.nest, "device", "fan_timer_timeout"), serde_json::Value::Null);
        // On is High at its one speed.
        fan.set_fan_mode(ctx(4), On).unwrap();
        assert_eq!(fan.fan_mode(ctx(4)).unwrap(), High);
    }

    #[test]
    fn fan_running_is_what_the_equipment_does() {
        let fan = Fan { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {"hvac_fan_state" => true}) };
        assert_eq!(fan.percent_current(ctx(4)).unwrap(), 100);
        assert_eq!(fan.fan_mode(ctx(4)).unwrap(), fan_control::FanModeEnum::Off);
        let fan = Fan { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {"hvac_fan_state" => false}) };
        assert_eq!(fan.percent_current(ctx(4)).unwrap(), 0);
    }

    #[test]
    fn fan_timer_shows_the_nearest_choice_and_sets_minutes() {
        for (seconds, mode) in [
            (None, 0),
            (Some(900.0), 0),
            (Some(1500.0), 1),
            (Some(2700.0), 2),
            (Some(5400.0), 3),
            (Some(28800.0), 6),
            (Some(86400.0), 7),
            (Some(60.0), 0),
        ] {
            let dev = seconds.map_or_else(Fields::new, |s| fields! {"fan_timer_duration" => s});
            let timer = FanTimer { dataver: Dataver::new(0), nest: nest(dev, fields! {}) };
            assert_eq!(timer.current_mode(ctx(5)).unwrap(), mode, "{seconds:?} s");
        }
        let timer =
            FanTimer { dataver: Dataver::new(0), nest: nest(fields! {"fan_timer_duration" => 900}, fields! {}) };
        let change = |mode: u8| {
            timer.handle_change_to_mode(
                ctx(5),
                mode_select::ChangeToModeRequest::new(TLVElement::new(&[0x15, 0x24, 0x00, mode, 0x18])),
            )
        };
        for mode in 0..FAN_TIMER_MINUTES.len() as u8 {
            change(mode).unwrap();
            assert_eq!(
                field(&timer.nest, "device", "fan_timer_duration").as_f64(),
                Some(f64::from(FAN_TIMER_MINUTES[mode as usize] * 60))
            );
            assert_eq!(timer.current_mode(ctx(5)).unwrap(), mode);
        }
        assert_eq!(code(change(FAN_TIMER_MINUTES.len() as u8)), ErrorCode::ConstraintError);
        assert_eq!(timer.current_mode(ctx(5)).unwrap(), 7);
    }

    #[test]
    fn hot_water_presets_do_not_misreport_nonpreset_boosts() {
        let now = chrono::Utc::now().timestamp();
        for (left, mode) in [
            (None, 0),
            (Some(-5), 0),
            (Some(600), 4),
            (Some(1800), 1),
            (Some(2220), 4),
            (Some(3600), 2),
            (Some(7200), 3),
        ] {
            let dev = left.map_or_else(
                || fields! {"has_hot_water_control" => true},
                |l| fields! {"has_hot_water_control" => true, "hot_water_boost_time_to_end" => now + l},
            );
            let boost = HotWaterBoost { dataver: Dataver::new(0), nest: nest(dev, fields! {}) };
            assert_eq!(boost.current_mode(ctx(HOT_WATER_BOOST)).unwrap(), mode, "{left:?} s left");
        }
        let boost = HotWaterBoost {
            dataver: Dataver::new(0),
            nest: nest(fields! {"has_hot_water_control" => true}, fields! {}),
        };
        let change = |mode: u8| {
            boost.handle_change_to_mode(
                ctx(HOT_WATER_BOOST),
                mode_select::ChangeToModeRequest::new(TLVElement::new(&[0x15, 0x24, 0x00, mode, 0x18])),
            )
        };
        let left = || field(&boost.nest, "device", "hot_water_boost_time_to_end").as_f64().unwrap() - now as f64;
        // Mode 2 boosts an hour; mode 0 ends it.
        change(2).unwrap();
        assert!((3598.0..=3602.0).contains(&left()), "{}", left());
        assert_eq!(boost.current_mode(ctx(HOT_WATER_BOOST)).unwrap(), 2);
        change(0).unwrap();
        assert_eq!(field(&boost.nest, "device", "hot_water_boost_time_to_end").as_f64(), Some(0.0));
        assert_eq!(boost.current_mode(ctx(HOT_WATER_BOOST)).unwrap(), 0);
        let before = field(&boost.nest, "device", "hot_water_boost_time_to_end");
        change(4).unwrap();
        assert_eq!(field(&boost.nest, "device", "hot_water_boost_time_to_end"), before, "Custom keeps the boost");
        assert_eq!(code(change(5)), ErrorCode::ConstraintError);
        boost.nest.apply("hot_water_boost", "37").unwrap();
        let end = field(&boost.nest, "device", "hot_water_boost_time_to_end");
        assert_eq!(boost.current_mode(ctx(HOT_WATER_BOOST)).unwrap(), 4);
        change(4).unwrap();
        assert_eq!(
            field(&boost.nest, "device", "hot_water_boost_time_to_end"),
            end,
            "selecting the current custom state never renews a boost"
        );
        let read_modes = || {
            let mut buf = [0u8; 512];
            let mut wb = WriteBuf::new(&mut buf);
            boost
                .supported_modes(
                    ctx(HOT_WATER_BOOST),
                    ArrayAttributeRead::ReadAll(
                        mode_select::ModeOptionStructArrayBuilder::new(
                            TLVWriteParent::new("test", &mut wb),
                            &TLVTag::Anonymous,
                        )
                        .unwrap(),
                    ),
                )
                .unwrap();
            let len = wb.get_tail();
            let modes: TLVArray<'_, mode_select::ModeOptionStruct<'_>> =
                TLVArray::new(TLVElement::new(&buf[..len])).unwrap();
            modes
                .iter()
                .map(|m| {
                    let m = m.unwrap();
                    (m.mode().unwrap(), m.label().unwrap().to_string())
                })
                .collect::<Vec<_>>()
        };
        let modes = read_modes();
        assert_eq!(
            modes,
            [(0, "Off"), (1, "30 min"), (2, "60 min"), (3, "120 min"), (4, "Custom duration")]
                .map(|(id, label)| (id, label.to_string()))
        );
        boost.nest.apply("hot_water_boost", "75").unwrap();
        assert_eq!(read_modes(), modes, "SupportedModes is fixed");
    }

    #[test]
    fn temperature_source_shows_the_regulating_sensor_and_refuses_another() {
        let source = TemperatureSource { dataver: Dataver::new(0), nest: nest(fields! {}, fields! {}) };
        let change = |mode: u8| {
            source.handle_change_to_mode(
                ctx(7),
                mode_select::ChangeToModeRequest::new(TLVElement::new(&[0x15, 0x24, 0x00, mode, 0x18])),
            )
        };
        assert_eq!(source.current_mode(ctx(7)).unwrap(), 0);
        change(0).unwrap();
        assert_eq!(code(change(1)), ErrorCode::InvalidAction);
        assert_eq!(source.current_mode(ctx(7)).unwrap(), 0);
    }

    #[test]
    fn paired_sensor_modes_survive_roster_edits_and_follow_native_choices() {
        use crate::sensor::paired::offer;
        let unit = nest(fields! {}, fields! {});
        let bridge = &unit.bridge;
        let source = TemperatureSource { dataver: Dataver::new(0), nest: unit.clone() };
        let descriptor = || super::super::Shape::of(&unit).endpoints(false, false).contains(&PAIRED_SENSOR);
        let mode = || source.current_mode(ctx(PAIRED_SENSOR)).unwrap();
        let change = |mode| {
            source.handle_change_to_mode(
                ctx(PAIRED_SENSOR),
                mode_select::ChangeToModeRequest::new(TLVElement::new(&[0x15, 0x24, 0x00, mode, 0x18])),
            )
        };
        let a = ("18B4300000000001", "Office");
        let b = ("18B4300000000002", "Bedroom");
        let c = ("18B4300000000003", "Hall");
        assert!(!descriptor());
        offer(bridge, &[a, b]);
        assert!(descriptor());
        assert_eq!(mode(), 0);
        let native = "kryptonite.18B430000000000F";
        bridge.store.merge(&format!("rcs_settings.{}", bridge.serial), &fields! {
            "associated_rcs_sensors" => [format!("kryptonite.{}", a.0), format!("kryptonite.{}", b.0), native.into()],
            "active_rcs_sensors" => [native],
        }, 0, 0, true);
        assert_eq!(source.current_mode(ctx(PAIRED_SENSOR)).unwrap_err().code(), ErrorCode::InvalidInState);
        change(2).unwrap();
        assert_eq!(bridge.paired_menu().selected.as_deref(), Some(b.0));
        offer(bridge, &[c, b]);
        assert_eq!(mode(), 2);
        assert_eq!(code(change(1)), ErrorCode::ConstraintError);
        bridge.store.merge(
            &format!("rcs_settings.{}", bridge.serial),
            &fields! {"active_rcs_sensors"=>[format!("kryptonite.{}", c.0)]},
            0,
            0,
            true,
        );
        assert_eq!(mode(), 3);
        offer(bridge, &[c]);
        assert!(descriptor());
        change(0).unwrap();
        assert_eq!(bridge.paired_menu().selected.as_deref(), Some("backplate"));
        offer(bridge, &[]);
        assert!(descriptor());
        assert_eq!(mode(), 0);
        change(0).unwrap();
        assert!(change(3).is_err());
        let dir = tempfile::tempdir().unwrap();
        crate::thermostat::bridge::tests::external_sensor(bridge, dir.path());
        assert!(descriptor());
        change(255).unwrap();
        assert_eq!(mode(), 255);
        offer(bridge, &[b]);
        change(2).unwrap();
        assert_eq!(mode(), 2);
        change(0).unwrap();
        assert_eq!(mode(), 0);
    }

    #[test]
    fn labels_name_each_endpoint_beside_the_thermostat() {
        let labels = Labels {
            dataver: Dataver::new(0),
            names: vec![(BACKPLATE, "Backplate temperature"), (SWITCHES, "Auto-Schedule")],
        };
        let read = |endpoint: u16| {
            let mut buf = [0u8; 128];
            let mut wb = WriteBuf::new(&mut buf);
            let array = LabelStructArrayBuilder::new(TLVWriteParent::new("test", &mut wb), &TLVTag::Anonymous).unwrap();
            labels.label_list(ctx(endpoint), ArrayAttributeRead::ReadAll(array)).unwrap();
            let len = wb.get_tail();
            let list: TLVArray<'_, LabelStruct<'_>> = TLVArray::new(TLVElement::new(&buf[..len])).unwrap();
            list.iter()
                .map(|l| {
                    let l = l.unwrap();
                    (l.label().unwrap().to_string(), l.value().unwrap().to_string())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(read(SWITCHES), [("ha_entitylabel".to_string(), "Auto-Schedule".to_string())]);
        assert_eq!(read(BACKPLATE)[0].1, "Backplate temperature");
        assert!(read(SWITCHES + 1).is_empty());
    }
}
