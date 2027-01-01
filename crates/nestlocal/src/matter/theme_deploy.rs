//! Theme deployment over a vendor-specific cluster on the theme endpoint.
//!
//! A controller writes request frames to the cluster's Request attribute, or
//! to the octet string of CHIP's Unit Testing cluster beside it, and reads the
//! reply from Response. The stock Matter server writes only clusters it has a
//! model for, and it has one for Unit Testing; it reads any cluster.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rs_matter::acl::{Accessor, AuthMode};
use rs_matter::dm::{
    Access, Attribute, Cluster, Dataver, Handler, MatchContext, NonBlockingHandler, OperationContext, Quality,
    ReadContext, ReadReply, Reply, WriteContext,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::Octets;
use rs_matter::with;
use rs_matter::Matter;

use crate::nlclient::theme_install::ThemeWire;
use crate::thermostat::bridge::Bridge;

const ID: u32 = (crate::update::package::VENDOR as u32) << 16 | 0xfc01;
const MAX_FRAME: usize = 768;
const MAX_PEERS: usize = 4;
const IDLE: Duration = Duration::from_secs(120);
const PROTOCOL: u32 = 0;
const REQUEST: u32 = 1;
const RESPONSE: u32 = 2;
/// Each controller has its own.
pub const REPLY: (u32, u32) = (ID, RESPONSE);
/// The inventory's revision, reported as it changes (theme_install::inventory_revision).
const REVISION: u32 = 3;

/// CHIP's Unit Testing cluster (test-cluster.xml), with only its octet string.
const MAILBOX_ID: u32 = 0xfff1_fc05;
const OCTET_STRING: u32 = 0x0019;

pub const MAILBOX: Cluster<'static> = Cluster {
    id: MAILBOX_ID,
    revision: 1,
    feature_map: 0,
    // Readable, always empty, as a controller expects of a writable attribute.
    attributes: rs_matter::attributes!(Attribute::new(OCTET_STRING, Access::WO.union(Access::RV), Quality::NONE)),
    commands: &[],
    events: &[],
    with_attrs: with!(all),
    with_cmds: with!(all),
    with_events: with!(all),
};

pub const CLUSTER: Cluster<'static> = Cluster {
    id: ID,
    revision: 1,
    feature_map: 0,
    attributes: rs_matter::attributes!(
        Attribute::new(PROTOCOL, Access::RV, Quality::NONE),
        Attribute::new(REQUEST, Access::WO, Quality::NONE),
        Attribute::new(RESPONSE, Access::RV, Quality::NONE),
        Attribute::new(REVISION, Access::RV, Quality::NONE),
    ),
    commands: &[],
    events: &[],
    with_attrs: with!(all),
    with_cmds: with!(all),
    with_events: with!(all),
};

type Peer = (u64, u64); // compressed fabric ID and operational node ID

fn peer<'a>(ctx: &impl OperationContext, matter: &'a Matter<'a>) -> Result<Peer, Error> {
    let accessor = Accessor::for_operation(ctx, matter)?;
    if accessor.auth_mode() != Some(AuthMode::Case) {
        return Err(ErrorCode::UnsupportedAccess.into());
    }
    let node = accessor.peer_node_id().ok_or(ErrorCode::UnsupportedAccess)?;
    let fabric = accessor.fab_idx()?;
    let id = matter.with_state(|s| s.fabrics.get(fabric).map(|f| f.compressed_fabric_id()));
    Ok((id.ok_or(ErrorCode::UnsupportedAccess)?, node))
}

struct Mailbox {
    peer: Peer,
    wire: ThemeWire,
    response: Vec<u8>,
    touched: Instant,
}

#[derive(Default)]
struct Mailboxes(Vec<Mailbox>);

impl Mailboxes {
    fn response(&mut self, peer: Peer, now: Instant) -> &[u8] {
        self.0.retain(|box_| now.duration_since(box_.touched) < IDLE);
        if let Some(box_) = self.0.iter_mut().find(|box_| box_.peer == peer) {
            box_.touched = now;
            &box_.response
        } else {
            &[]
        }
    }

    fn exchange(
        &mut self,
        peer: Peer,
        now: Instant,
        request: &[u8],
        exchange: impl FnOnce(&ThemeWire, &[u8]) -> Vec<u8>,
    ) -> Result<(), Error> {
        if request.len() > MAX_FRAME {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.0.retain(|box_| now.duration_since(box_.touched) < IDLE);
        let index = if let Some(index) = self.0.iter().position(|box_| box_.peer == peer) {
            index
        } else {
            if self.0.len() >= MAX_PEERS {
                return Err(ErrorCode::Busy.into());
            }
            self.0.push(Mailbox { peer, wire: ThemeWire::default(), response: Vec::new(), touched: now });
            self.0.len() - 1
        };
        let box_ = &mut self.0[index];
        let response = exchange(&box_.wire, request);
        if response.len() > MAX_FRAME {
            return Err(ErrorCode::ConstraintError.into());
        }
        box_.response = response;
        box_.touched = now;
        Ok(())
    }
}

pub struct Deploy<'a> {
    dataver: Dataver,
    matter: &'a Matter<'a>,
    bridge: Arc<Bridge>,
    mailboxes: Mutex<Mailboxes>,
}

impl<'a> Deploy<'a> {
    pub fn new(dataver: Dataver, matter: &'a Matter<'a>, bridge: Arc<Bridge>) -> Self {
        Self { dataver, matter, bridge, mailboxes: Mutex::new(Mailboxes::default()) }
    }
}

impl Handler for Deploy<'_> {
    fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), Error> {
        let asked = ctx.attr();
        let Some(out) = reply.with_dataver(self.dataver.get())? else { return Ok(()) };
        if asked.cluster_id == MAILBOX_ID {
            return match asked.attr_id {
                _ if asked.is_system() => MAILBOX.read(asked, out),
                OCTET_STRING => out.set(Octets::new(&[])),
                _ => Err(ErrorCode::AttributeNotFound.into()),
            };
        }
        if asked.is_system() {
            return CLUSTER.read(asked, out);
        }
        match asked.attr_id {
            PROTOCOL => out.set(1u8),
            REVISION => {
                out.set(self.bridge.themes().map_or(0, |c| crate::nlclient::theme_install::inventory_revision(c)))
            }
            RESPONSE => {
                let peer = peer(&ctx, self.matter)?;
                let mut mailboxes = self.mailboxes.lock().unwrap();
                out.set(Octets::new(mailboxes.response(peer, Instant::now())))
            }
            _ => Err(ErrorCode::AttributeNotFound.into()),
        }
    }

    fn write(&self, ctx: impl WriteContext) -> Result<(), Error> {
        let attr = ctx.attr();
        if !matches!((attr.cluster_id, attr.attr_id), (ID, REQUEST) | (MAILBOX_ID, OCTET_STRING)) {
            return Err(ErrorCode::AttributeNotFound.into());
        }
        ctx.attr().check_dataver(self.dataver.get())?;
        let peer = peer(&ctx, self.matter)?;
        let request = ctx.data().octets()?;
        self.mailboxes
            .lock()
            .unwrap()
            .exchange(peer, Instant::now(), request, |wire, bytes| wire.exchange(&self.bridge, bytes, MAX_FRAME))?;
        self.dataver.changed();
        Ok(())
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        if matches!(ctx.cluster(), None | Some(ID) | Some(MAILBOX_ID)) {
            self.dataver.changed();
        }
    }
}

impl NonBlockingHandler for Deploy<'_> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_attribute_acl_requires_operate_for_writes() {
        use rs_matter::dm::Privilege;
        let access = |id| CLUSTER.attributes.iter().find(|a| a.id == id).unwrap().access;
        for id in [PROTOCOL, RESPONSE] {
            assert!(access(id).is_ok(Access::READ, Privilege::VIEW));
            assert!(!access(id).is_ok(Access::WRITE, Privilege::ADMIN));
        }
        assert!(!access(REQUEST).is_ok(Access::READ, Privilege::ADMIN));
        assert!(!access(REQUEST).is_ok(Access::WRITE, Privilege::VIEW));
        assert!(access(REQUEST).is_ok(Access::WRITE, Privilege::OPERATE));
        assert!(access(REQUEST).is_ok(Access::WRITE, Privilege::ADMIN));
        let mailbox = MAILBOX.attributes.iter().find(|a| a.id == OCTET_STRING).unwrap().access;
        assert!(mailbox.is_ok(Access::READ, Privilege::VIEW));
        assert!(!mailbox.is_ok(Access::WRITE, Privilege::VIEW));
        assert!(mailbox.is_ok(Access::WRITE, Privilege::OPERATE));
    }

    #[test]
    fn mailbox_preserves_real_wire_fragment_acknowledgements() {
        let bridge = crate::thermostat::bridge::tests::test_bridge();
        let mut boxes = Mailboxes::default();
        let now = Instant::now();
        let owner = (1, 1);
        let fragment = [1, 42, 0, 0, 0, 0, 0, 0, b'{'];
        for peer in [owner, (1, 2)] {
            boxes.exchange(peer, now, &fragment, |wire, req| wire.exchange(&bridge, req, MAX_FRAME)).unwrap();
            assert_eq!(boxes.response(peer, now), &[1, 42, 0, 0, 0, 1, 0]);
        }
        let wrong_offset = [1, 42, 0, 0, 0, 2, 0, 0, b'x'];
        boxes.exchange(owner, now, &wrong_offset, |wire, req| wire.exchange(&bridge, req, MAX_FRAME)).unwrap();
        assert_eq!(boxes.response(owner, now), &[0x7f, 42, 0, 0, 0, 4]);
        assert_eq!(boxes.response((1, 2), now), &[1, 42, 0, 0, 0, 1, 0]);
    }

    #[test]
    fn peer_replies_do_not_cross_fabrics_or_nodes() {
        let mut boxes = Mailboxes::default();
        let now = Instant::now();
        for (peer, value) in [((1, 1), b"a"), ((1, 2), b"b"), ((2, 1), b"c")] {
            boxes.exchange(peer, now, value, |_, req| req.to_vec()).unwrap();
        }
        assert_eq!(boxes.response((1, 1), now), b"a");
        assert_eq!(boxes.response((1, 2), now), b"b");
        assert_eq!(boxes.response((2, 1), now), b"c");
        assert_eq!(boxes.response((2, 2), now), b"");
    }

    #[test]
    fn mailbox_capacity_frame_bounds_and_idle_expiry() {
        let mut boxes = Mailboxes::default();
        let now = Instant::now();
        for i in 0..MAX_PEERS {
            boxes.exchange((1, i as u64), now, &[1], |_, req| req.to_vec()).unwrap();
        }
        assert!(boxes.exchange((2, 1), now, &[1], |_, _| unreachable!()).is_err());
        assert!(boxes.exchange((1, 0), now, &[0; MAX_FRAME + 1], |_, _| unreachable!()).is_err());
        let later = now + IDLE;
        assert!(boxes.response((1, 0), later).is_empty());
        boxes.exchange((2, 1), later, &[2], |_, req| req.to_vec()).unwrap();
        assert_eq!(boxes.response((2, 1), later), &[2]);
    }
}
