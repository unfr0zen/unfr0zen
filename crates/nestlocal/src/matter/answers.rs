//! What the unit's own clusters answer a controller, to tell rs-matter which attributes a change reaches. It reports
//! those alone: the whole node takes the better part of a minute per controller over Thread.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroU8;
use std::time::{Duration, Instant};

use rs_matter::crypto::Crypto;
use rs_matter::dm::clusters::decl::power_source::ClusterHandler as _;
use rs_matter::dm::clusters::decl::{general_diagnostics as gen_diag, thread_network_diagnostics as thread_diag};
use rs_matter::dm::clusters::time_sync::{self, ClusterHandler as _, TimeSyncHandler};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::{
    AsyncHandler, AttrChangeNotifier, AttrDetails, AttrId, Attribute, ClusterId, EndptId, EventEmitter, EventId,
    EventNumber, EventTLVWrite, HandlerContext, ImStats, LifecycleOp, MatchContext, Metadata, OperationContext,
    OwnAttrChangeNotifier, OwnEventEmitter, Quality, ReadContext, ReadReply, Reply, TransactionId,
};
use rs_matter::error::Error;
use rs_matter::im::EventPriority;
use rs_matter::persist::KvBlobStoreAccess;
use rs_matter::tlv::{TLVTag, TLVWrite, TagType, ToTLV};
use rs_matter::utils::epoch::UtcTime;
use rs_matter::utils::storage::pooled::ByteBuffers;
use rs_matter::utils::storage::WriteBuf;
use rs_matter::utils::sync::blocking::Mutex;

use super::changes::{Changed, Path, Seen};
use super::extras::Battery;
use super::switches::RECALLED;
use super::theme_deploy;
use super::Nest;

/// Each attribute's answer, hashed.
pub struct Answers(BTreeMap<(EndptId, ClusterId, AttrId), u64>);

/// More than any attribute holds, the schedules' included.
const LARGEST: usize = 64 * 1024;

/// About how long the unit's own read keeps everything else waiting at a time.
const AT_ONCE: Duration = Duration::from_millis(20);

const LOCAL_TIME: (ClusterId, AttrId) = (TimeSyncHandler::CLUSTER.id, time_sync::AttributeId::LocalTime as AttrId);
const ZONE: [(ClusterId, AttrId); 2] = [
    (TimeSyncHandler::CLUSTER.id, time_sync::AttributeId::TimeZone as AttrId),
    (TimeSyncHandler::CLUSTER.id, time_sync::AttributeId::DSTOffset as AttrId),
];

/// Thread's counters, which never stand still.
const COUNTERS: std::ops::RangeInclusive<AttrId> =
    thread_diag::AttributeId::DetachedRoleCount as AttrId..=thread_diag::AttributeId::RxErrOtherCount as AttrId;

/// Whether the unit tells of a change to the attribute. Of most on the root endpoint rs-matter does, of the scenes'
/// state switches.rs, and a controller asks for the reply to its theme request.
fn told_here(endpoint: EndptId, cluster: ClusterId, attr: &Attribute) -> bool {
    const INTERFACES: (ClusterId, AttrId) =
        (gen_diag::FULL_CLUSTER.id, gen_diag::AttributeId::NetworkInterfaces as AttrId);
    let this = (cluster, attr.id);
    let here = match endpoint {
        ROOT_ENDPOINT_ID if cluster == thread_diag::FULL_CLUSTER.id => !COUNTERS.contains(&attr.id),
        ROOT_ENDPOINT_ID => {
            cluster == Battery::CLUSTER.id || ZONE.contains(&this) || this == LOCAL_TIME || this == INTERFACES
        }
        _ => this != RECALLED && this != theme_deploy::REPLY,
    };
    here && !attr.is_system() && !attr.quality.contains(Quality::FIXED)
}

impl Answers {
    /// What the unit answers now.
    pub async fn read(im: &impl HandlerContext, nest: &Nest) -> Self {
        let attributes: Vec<AttrDetails> = im.metadata().access(|node| {
            let clusters = node.endpoints.iter().flat_map(|e| e.clusters.iter().map(|c| (e.id, c)));
            let attributes = clusters.flat_map(|(e, c)| c.attributes().map(move |a| (e, c.id, a)));
            attributes.filter(|(e, c, a)| told_here(*e, *c, a)).map(|(e, c, a)| details(e, c, a)).collect()
        });
        let mut buffer = vec![0; LARGEST];
        let mut answers = BTreeMap::new();
        let mut attributes = attributes.iter().peekable();
        while attributes.peek().is_some() {
            nest.hold_view();
            let began = Instant::now();
            while let Some(attr) = attributes.next_if(|_| began.elapsed() < AT_ONCE) {
                let mut answer = WriteBuf::new(&mut buffer);
                let read = im.handler().read(Own { im, attr }, Bare(&mut answer)).await;
                // Of the time, only whether the unit has it.
                let clock = (attr.cluster_id, attr.attr_id) == LOCAL_TIME;
                let shown = if clock { &[] } else { answer.as_slice() };
                let mut hasher = DefaultHasher::new();
                (shown, answer.as_slice().len(), read.err().map(|e| e.code() as u32)).hash(&mut hasher);
                answers.insert((attr.endpoint_id, attr.cluster_id, attr.attr_id), hasher.finish());
            }
            nest.view_moves();
            embassy_futures::yield_now().await;
        }
        Self(answers)
    }

    /// Takes the answers `now`, and says which may be news to a controller.
    pub fn take(&mut self, now: Self) -> Vec<Path> {
        let before = std::mem::replace(self, now).0;
        let differs = |attr: &(EndptId, ClusterId, AttrId)| before.get(attr) != self.0.get(attr);
        let on_root = |(cluster, attr)| (ROOT_ENDPOINT_ID, cluster, attr);
        let moved = ZONE.iter().any(|&zone| differs(&on_root(zone)));
        let news = self.0.keys().filter(|&attr| differs(attr) || moved && *attr == on_root(LOCAL_TIME));
        news.map(|&(endpoint, cluster, attr)| Path::Attr(endpoint, cluster, attr)).collect()
    }

    /// Forgets the answers of `paths`, which a controller may have read since.
    pub fn forget(&mut self, paths: &[Path]) {
        self.0.retain(|&(endpoint, cluster, attr), _| {
            !paths.contains(&Path::Attr(endpoint, cluster, attr)) && !paths.contains(&Path::Cluster(endpoint, cluster))
        });
    }
}

/// What controllers have of the unit, as far as it knows.
pub struct Told {
    seen: Seen,
    answers: Answers,
    /// Something changed during the last read, which may have been past it.
    passed: bool,
}

impl Told {
    pub async fn new(im: &impl HandlerContext, nest: &Nest) -> Self {
        Self { seen: Seen::of(nest), answers: Answers::read(im, nest).await, passed: true }
    }

    /// What to tell them after a change: of a value (`valued`), what changes.rs says it reaches, of anything else what
    /// the unit answers otherwise now. `more`: another change has come.
    pub async fn news(
        &mut self,
        im: &impl HandlerContext,
        nest: &Nest,
        valued: bool,
        more: impl Fn() -> bool,
    ) -> Vec<Path> {
        let now = Seen::of(nest);
        // Also of readings that moved too little to tell: a controller that subscribed since has them.
        if let Changed::Paths(moved) = self.seen.changes(&now, &nest.bridge.serial) {
            self.answers.forget(&moved);
        }
        if valued && !self.passed {
            if let Changed::Paths(reached) = self.seen.advance(now, &nest.bridge.serial) {
                return reached;
            }
        } else {
            self.seen = now;
        }
        let answers = Answers::read(im, nest).await;
        self.passed = more();
        self.answers.take(answers)
    }
}

fn details(endpoint_id: EndptId, cluster_id: ClusterId, attr: &Attribute) -> AttrDetails {
    AttrDetails {
        endpoint_id,
        cluster_id,
        attr_id: attr.id,
        list_index: None,
        list_chunked: false,
        fab_idx: 0,
        fab_filter: false,
        dataver: None,
        wildcard: true,
        array: attr.quality.contains(Quality::ARRAY),
        cluster_status: Mutex::new(Cell::new(None)),
    }
}

/// An answer without the path and the data version that go with it.
struct Bare<'a, 'b>(&'a mut WriteBuf<'b>);

impl ReadReply for Bare<'_, '_> {
    fn with_dataver(self, _: u32) -> Result<Option<impl Reply>, Error> {
        Ok(Some(self))
    }
}

impl Reply for Bare<'_, '_> {
    const TAG: TagType = TLVTag::Anonymous;

    fn set<T: ToTLV>(self, value: T) -> Result<(), Error> {
        Ok(value.to_tlv(&Self::TAG, self.0)?)
    }

    fn reset(&mut self) {
        self.0.reset();
    }

    fn writer(&mut self) -> impl TLVWrite + Send + '_ {
        &mut *self.0
    }

    fn complete(self) -> Result<(), Error> {
        Ok(())
    }
}

/// A read of the unit's own, by no controller.
struct Own<'a, C> {
    im: &'a C,
    attr: &'a AttrDetails,
}

impl<C: HandlerContext> ReadContext for Own<'_, C> {
    fn attr(&self) -> &AttrDetails {
        self.attr
    }
}

impl<C: HandlerContext> OperationContext for Own<'_, C> {
    fn transaction_id(&self) -> TransactionId {
        // That of no session.
        TransactionId::from_raw(u32::MAX)
    }
}

impl<C: HandlerContext> MatchContext for Own<'_, C> {
    fn endpt(&self) -> Option<EndptId> {
        Some(self.attr.endpoint_id)
    }

    fn cluster(&self) -> Option<ClusterId> {
        Some(self.attr.cluster_id)
    }
}

impl<C: HandlerContext> HandlerContext for Own<'_, C> {
    fn utc_time(&self) -> UtcTime {
        self.im.utc_time()
    }

    fn crypto(&self) -> impl Crypto + '_ {
        self.im.crypto()
    }

    fn kv(&self) -> impl KvBlobStoreAccess + '_ {
        self.im.kv()
    }

    fn metadata(&self) -> impl Metadata + '_ {
        self.im.metadata()
    }

    fn handler(&self) -> impl AsyncHandler + '_ {
        self.im.handler()
    }

    fn buffers(&self) -> impl ByteBuffers + '_ {
        self.im.buffers()
    }

    fn im_stats(&self) -> impl ImStats + '_ {
        self.im.im_stats()
    }

    fn notify_fabric_removed(&self, fabric: NonZeroU8) {
        self.im.notify_fabric_removed(fabric);
    }

    fn broadcast_lifecycle(&self, op: LifecycleOp) -> Result<(), Error> {
        self.im.broadcast_lifecycle(op)
    }
}

impl<C: HandlerContext> AttrChangeNotifier for Own<'_, C> {
    fn notify_attr_changed(&self, endpoint: EndptId, cluster: ClusterId, attr: AttrId) {
        self.im.notify_attr_changed(endpoint, cluster, attr);
    }

    fn notify_cluster_changed(&self, endpoint: EndptId, cluster: ClusterId) {
        self.im.notify_cluster_changed(endpoint, cluster);
    }

    fn notify_endpoint_changed(&self, endpoint: EndptId) {
        self.im.notify_endpoint_changed(endpoint);
    }

    fn notify_all_changed(&self) {
        self.im.notify_all_changed();
    }
}

impl<C: HandlerContext> OwnAttrChangeNotifier for Own<'_, C> {
    fn notify_own_attr_changed(&self, attr: AttrId) {
        self.im.notify_attr_changed(self.attr.endpoint_id, self.attr.cluster_id, attr);
    }

    fn notify_own_cluster_changed(&self) {
        self.im.notify_cluster_changed(self.attr.endpoint_id, self.attr.cluster_id);
    }

    fn notify_own_endpoint_changed(&self) {
        self.im.notify_endpoint_changed(self.attr.endpoint_id);
    }
}

impl<C: HandlerContext> EventEmitter for Own<'_, C> {
    fn emit_event<F>(
        &self,
        endpoint: EndptId,
        cluster: ClusterId,
        event: EventId,
        priority: EventPriority,
        write: F,
    ) -> Result<EventNumber, Error>
    where
        F: FnOnce(EventTLVWrite<'_>) -> Result<(), Error>,
    {
        self.im.emit_event(endpoint, cluster, event, priority, write)
    }
}

impl<C: HandlerContext> OwnEventEmitter for Own<'_, C> {
    fn emit_own_event<F>(&self, event: EventId, priority: EventPriority, write: F) -> Result<EventNumber, Error>
    where
        F: FnOnce(EventTLVWrite<'_>) -> Result<(), Error>,
    {
        self.im.emit_event(self.attr.endpoint_id, self.attr.cluster_id, event, priority, write)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rs_matter::crypto::default_crypto;
    use rs_matter::dm::clusters::decl::mode_select::AttributeId::CurrentMode;
    use rs_matter::dm::clusters::decl::relative_humidity_measurement::{
        AttributeId::MeasuredValue, ClusterHandler as _,
    };
    use rs_matter::dm::clusters::decl::thermostat::{AttributeId::SystemMode, ClusterHandler as _};
    use rs_matter::dm::clusters::identify::IdentifyHandler;
    use rs_matter::dm::clusters::scenes::ScenesState;
    use rs_matter::dm::devices::test::DAC_PRIVKEY;
    use rs_matter::dm::{Dataver, EmptyHandler, Node};
    use rs_matter::im::{InteractionModel, InteractionModelState};
    use rs_matter::persist::DirKvBlobStore;
    use rs_matter::transport::MatterBuffers;

    use super::super::thermostat::Thermostat;
    use super::super::{data_model, endpoints_for, extras, ota, switches, tests, time_zone, Shape, WakeScreen};
    use super::super::{Nest, THERMOSTAT};
    use super::*;
    use crate::fields;

    /// What the unit tells after each step, as it is asked for news of a value (true) or of anything (false).
    fn told(nest: &Arc<Nest>, steps: &[(&dyn Fn(), bool)]) -> Vec<Vec<Path>> {
        let (matter, crypto) = (tests::test_matter(), default_crypto(rand::rng(), DAC_PRIVKEY));
        let rand = crypto.rand().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let kv = matter.kv(DirKvBlobStore::new(dir.path().to_path_buf()));
        let (buffers, state): (MatterBuffers, InteractionModelState) =
            (MatterBuffers::new(), InteractionModelState::new());
        let (shape, scenes, ota) = (Shape::of(nest), ScenesState::new(), ota::Ota::new());
        let endpoints = endpoints_for(&shape, false, false);
        let served = Arc::new(extras::Switches { nest: nest.clone(), all: shape.switches.clone() });
        let recalled = switches::Recalled::new(&scenes);
        let handlers = switches::Handlers::new(rand, served, &recalled);
        let identify = IdentifyHandler::new_with(Dataver::new(0), WakeScreen(nest.clone()));
        let zones = time_zone::Zones(nest.clone());
        let model = data_model(
            matter,
            Node { endpoints: &endpoints },
            rand,
            nest.clone(),
            shape.equipment,
            shape.switches.clone(),
            &handlers,
            &scenes,
            &identify,
            EmptyHandler,
            &ota,
            &zones,
        );
        let im = InteractionModel::new(matter, &crypto, &buffers, model, &kv, &state);
        futures_lite::future::block_on(async {
            let mut told = Told::new(&im, nest).await;
            told.passed = false;
            let mut news = Vec::new();
            for (step, valued) in steps {
                step();
                news.push(told.news(&im, nest, *valued, || false).await);
            }
            news
        })
    }

    fn unit() -> Arc<Nest> {
        let equipment = fields! {"has_fan" => true, "can_heat" => true, "can_cool" => true, "current_humidity" => 41};
        let heating = fields! {"target_temperature_type" => "heat", "target_temperature" => 20.0, "can_heat" => true, "can_cool" => true};
        tests::nest(equipment, heating)
    }

    #[test]
    fn a_setting_is_told_of_where_it_shows_alone() {
        let nest = unit();
        let apply = |command, value| nest.apply(command, value).unwrap();
        let news = told(
            &nest,
            &[
                (&|| (), false),
                (&|| apply("screen_timeout", "45"), true),
                (&|| apply("mode", "cool"), true),
                (&|| apply("screen_timeout", "45"), true),
            ],
        );
        assert_eq!(news[0], [], "nothing changed");
        let [Path::Attr(extras::SCREEN_TIMEOUT, _, attr)] = news[1][..] else { panic!("{:?}", news[1]) };
        assert_eq!(attr, CurrentMode as AttrId);
        let mode = Path::Attr(THERMOSTAT, Thermostat::CLUSTER.id, SystemMode as AttrId);
        assert!(news[2].contains(&mode), "{:?}", news[2]);
        assert!(news[2].iter().all(|path| matches!(path, Path::Attr(THERMOSTAT, ..))), "{:?}", news[2]);
        assert_eq!(news[3], [], "as it was");
    }

    #[test]
    fn a_new_zone_moves_the_local_time() {
        let (zone, time) = (ZONE[0], LOCAL_TIME);
        let answers = |of_zone: u64| {
            let on_root =
                [(zone, of_zone), (time, 1)].map(|((cluster, attr), a)| ((ROOT_ENDPOINT_ID, cluster, attr), a));
            Answers(on_root.into_iter().collect())
        };
        let path = |(cluster, attr)| Path::Attr(ROOT_ENDPOINT_ID, cluster, attr);
        let mut told = answers(1);
        assert_eq!(told.take(answers(1)), []);
        assert_eq!(told.take(answers(2)), [path(zone), path(time)]);
    }

    #[test]
    fn a_reading_that_came_back_is_told_of_with_the_next_setting() {
        let nest = unit();
        let device = format!("device.{}", nest.bridge.serial);
        let humidity = |percent: f64| {
            nest.bridge.store.merge(&device, &fields! {"current_humidity" => percent}, 0, 0, true);
        };
        let of_humidity = |path: &Path| matches!(path, Path::Attr(THERMOSTAT, c, a) if *c == extras::Humidity::CLUSTER.id && *a == MeasuredValue as AttrId);
        for (moved, by_itself) in [(45.0, true), (41.4, false)] {
            humidity(41.0);
            let back = || {
                humidity(41.0);
                nest.apply("screen_timeout", if by_itself { "45" } else { "60" }).unwrap();
            };
            let news = told(&nest, &[(&|| humidity(moved), true), (&back, true)]);
            assert_eq!(!news[0].is_empty(), by_itself, "{moved}: {:?}", news[0]);
            assert!(news[1].iter().any(of_humidity), "{moved}: {:?}", news[1]);
        }
    }
}
