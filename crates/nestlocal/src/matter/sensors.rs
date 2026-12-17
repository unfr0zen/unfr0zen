//! Each paired Nest Temperature Sensor as a bridged device: an aggregator on
//! endpoint AGGREGATOR, and under it the sensor in slot N (its stable number
//! in the sensor selection, 1 to 254) on endpoint AGGREGATOR + N, with its
//! name, serial number and reachability, its temperature and its battery.
//! The external temperature's stand-in is not one of them.

use std::sync::Arc;

use rs_matter::dm::clusters::decl::{
    bridged_device_basic_information as bridged, power_source, temperature_measurement,
};
use rs_matter::dm::clusters::desc::PartsMatcher;
use rs_matter::dm::{ArrayAttributeRead, Cluster, Dataver, EndptId, InvokeContext, ReadContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::{Nullable, TLVBuilderParent, ToTLVArrayBuilder, ToTLVBuilder, Utf8StrBuilder};
use rs_matter::with;

use super::Nest;
use crate::thermostat::bridge::PairedSensor;

pub const AGGREGATOR: u16 = 100;
const LAST: u16 = AGGREGATOR + 254;

/// The sensors' endpoints, ascending: those of sensors gone since stay,
/// unreachable, until nestlocal restarts.
pub fn endpoints(nest: &Nest) -> Vec<u16> {
    nest.bridge.sensor_slots().into_iter().map(|slot| AGGREGATOR + u16::from(slot)).collect()
}

/// The sensor on `endpoint`.
pub fn sensor(nest: &Nest, endpoint: EndptId) -> Option<PairedSensor> {
    let slot = u8::try_from(endpoint.checked_sub(AGGREGATOR)?).ok()?;
    nest.bridge.paired_sensor_slots().into_iter().find(|(s, _)| *s == slot).map(|(_, sensor)| sensor)
}

/// Descriptor's PartsList on every endpoint but the root: the sensors'
/// endpoints on the aggregator, none elsewhere.
#[derive(Debug)]
pub struct Parts;

impl PartsMatcher for Parts {
    fn matches(&self, our_endpoint: EndptId, endpoint: EndptId) -> bool {
        our_endpoint == AGGREGATOR && (AGGREGATOR + 1..=LAST).contains(&endpoint)
    }
}

pub static PARTS: Parts = Parts;

fn found(sensor: Option<PairedSensor>) -> Result<PairedSensor, Error> {
    sensor.ok_or_else(|| ErrorCode::EndpointNotFound.into())
}

/// Who the sensor is, and whether it reports.
pub struct Info {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl bridged::ClusterHandler for Info {
    const CLUSTER: Cluster<'static> = bridged::FULL_CLUSTER
        .with_attrs(with!(
            required;
            bridged::AttributeId::VendorName
                | bridged::AttributeId::ProductName
                | bridged::AttributeId::NodeLabel
                | bridged::AttributeId::SerialNumber
                | bridged::AttributeId::UniqueID
        ))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn vendor_name<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("Google Nest")?)
    }

    fn product_name<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(builder.set("Nest Temperature Sensor")?)
    }

    fn node_label<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        let sensor = found(sensor(&self.nest, ctx.attr().endpoint_id))?;
        let label = format!("{} Temperature Sensor", sensor.label);
        Ok(builder.set(&label[..label.floor_char_boundary(32)])?)
    }

    fn serial_number<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(builder.set(&found(sensor(&self.nest, ctx.attr().endpoint_id))?.id)?)
    }

    fn unique_id<P: TLVBuilderParent>(&self, ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set(&found(sensor(&self.nest, ctx.attr().endpoint_id))?.id)?)
    }

    fn reachable(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(sensor(&self.nest, ctx.attr().endpoint_id).is_some_and(|s| s.reading.is_some()))
    }

    fn handle_keep_active(
        &self,
        _ctx: impl InvokeContext,
        _request: bridged::KeepActiveRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

/// The sensor's temperature, null while it is silent.
pub struct Temperature {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl temperature_measurement::ClusterHandler for Temperature {
    // The 1.6 revision; rs-matter declares an older one.
    const CLUSTER: Cluster<'static> =
        temperature_measurement::FULL_CLUSTER.with_revision(6).with_attrs(with!(required));

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn measured_value(&self, ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        let reading = sensor(&self.nest, ctx.attr().endpoint_id).and_then(|s| s.reading);
        let centi = reading.map(|r| (r.temperature * 100.0).round()).filter(|v| (-27315.0..=32767.0).contains(v));
        Ok(Nullable::new(centi.map(|v| v as i16)))
    }

    fn min_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::new(None))
    }

    fn max_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::new(None))
    }
}

/// The sensor's replaceable battery.
pub struct Battery {
    pub dataver: Dataver,
    pub nest: Arc<Nest>,
}

impl Battery {
    fn percent(&self, endpoint: EndptId) -> Option<u8> {
        let battery = sensor(&self.nest, endpoint)?.reading?.battery?;
        u8::try_from(battery.clamp(0, 100)).ok()
    }
}

impl power_source::ClusterHandler for Battery {
    const CLUSTER: Cluster<'static> = power_source::FULL_CLUSTER
        .with_features(power_source::Feature::BATTERY.bits() | power_source::Feature::REPLACEABLE.bits())
        .with_attrs(with!(
            required;
            power_source::AttributeId::BatPercentRemaining
                | power_source::AttributeId::BatChargeLevel
                | power_source::AttributeId::BatReplacementNeeded
                | power_source::AttributeId::BatReplaceability
                | power_source::AttributeId::BatReplacementDescription
                | power_source::AttributeId::BatQuantity
        ));

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn status(&self, ctx: impl ReadContext) -> Result<power_source::PowerSourceStatusEnum, Error> {
        Ok(match self.percent(ctx.attr().endpoint_id) {
            Some(_) => power_source::PowerSourceStatusEnum::Active,
            None => power_source::PowerSourceStatusEnum::Unspecified,
        })
    }

    fn order(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(0)
    }

    fn description<P: TLVBuilderParent>(&self, _ctx: impl ReadContext, builder: Utf8StrBuilder<P>) -> Result<P, Error> {
        Ok(builder.set("Battery")?)
    }

    /// It powers the sensor on its own endpoint.
    fn endpoint_list<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<ToTLVArrayBuilder<P, u16>, ToTLVBuilder<P, u16>>,
    ) -> Result<P, Error> {
        let endpoint = ctx.attr().endpoint_id;
        match builder {
            ArrayAttributeRead::ReadAll(array) => Ok(array.push(&endpoint)?.end()?),
            ArrayAttributeRead::ReadOne(0, item) => Ok(item.set(&endpoint)?),
            ArrayAttributeRead::ReadOne(..) => Err(ErrorCode::ConstraintError.into()),
            ArrayAttributeRead::ReadNone(array) => Ok(array.end()?),
        }
    }

    /// Percent, in halves.
    fn bat_percent_remaining(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        Ok(Nullable::new(self.percent(ctx.attr().endpoint_id).map(|p| p * 2)))
    }

    fn bat_charge_level(&self, ctx: impl ReadContext) -> Result<power_source::BatChargeLevelEnum, Error> {
        Ok(match self.percent(ctx.attr().endpoint_id) {
            Some(p) if p <= 5 => power_source::BatChargeLevelEnum::Critical,
            Some(p) if p <= 15 => power_source::BatChargeLevelEnum::Warning,
            _ => power_source::BatChargeLevelEnum::OK,
        })
    }

    fn bat_replacement_needed(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(self.percent(ctx.attr().endpoint_id).is_some_and(|p| p <= 15))
    }

    fn bat_replaceability(&self, _ctx: impl ReadContext) -> Result<power_source::BatReplaceabilityEnum, Error> {
        Ok(power_source::BatReplaceabilityEnum::UserReplaceable)
    }

    /// The sensor takes one CR2 lithium cell.
    fn bat_replacement_description<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(builder.set("CR2")?)
    }

    fn bat_quantity(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(1)
    }
}
