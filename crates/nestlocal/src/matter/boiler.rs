//! Every boiler reading (opentherm::METRICS), one attribute each, in a
//! cluster of the node's vendor on the first boiler endpoint, for controllers
//! that want more than the standard temperature endpoints show.
use std::sync::Arc;

use rs_matter::dm::{Cluster, Dataver, Handler, MatchContext, NonBlockingHandler, ReadContext, ReadReply, Reply};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::Nullable;
use rs_matter::with;
use serde_json::Value;

use crate::thermostat::opentherm::{Kind, Watch, MATTER_ATTRIBUTES, METRICS};

pub const ENDPOINT: u16 = 64;
const ID: u32 = (crate::update::package::VENDOR as u32) << 16 | 0xfc00;
pub const CLUSTER: Cluster<'static> = Cluster {
    id: ID,
    revision: 1,
    feature_map: 0,
    attributes: MATTER_ATTRIBUTES,
    commands: &[],
    events: &[],
    with_attrs: with!(all),
    with_cmds: with!(all),
    with_events: with!(all),
};

pub struct Boiler {
    pub dataver: Dataver,
    pub watch: Arc<Watch>,
}

impl Handler for Boiler {
    fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), Error> {
        let asked = ctx.attr();
        let Some(out) = reply.with_dataver(self.dataver.get())? else { return Ok(()) };
        if asked.is_system() {
            return CLUSTER.read(asked, out);
        }
        let Some(metric) = METRICS.iter().find(|m| m.attribute == asked.attr_id) else {
            return Err(ErrorCode::AttributeNotFound.into());
        };
        // A reading not taken, or gone stale, is null.
        let shown = self.watch.snapshot();
        let reading = shown.values.get(metric.key).unwrap_or(&Value::Null);
        match metric.kind {
            Kind::Decimal => out.set(Nullable::new(reading.as_f64())),
            Kind::Integer | Kind::Counter => out.set(Nullable::new(reading.as_i64())),
            Kind::Flag | Kind::Boolean => out.set(Nullable::new(reading.as_bool())),
            Kind::Timestamp => out.set(Nullable::new(reading.as_str())),
        }
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        if matches!(ctx.cluster(), None | Some(ID)) {
            self.dataver.changed();
        }
    }
}

impl NonBlockingHandler for Boiler {}
