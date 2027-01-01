//! The subscriptions controllers had before the unit restarted. rs-matter
//! reports each once as it starts, and drops one whose report fails: its
//! controller, which still counts on it, then shows old values until its max
//! interval has run out. But a controller can be out of reach at first, while
//! the network comes up, or until it calls the unit where a firewall lets
//! only the controller open a connection.
//!
//! So that first report waits until its controller has a session with the
//! unit, whichever of them opened it. rs-matter's reporter joins a session
//! setup under way with the same node (CaseSetups): `hold` enters one for
//! each of these controllers before the reporter starts, and `release` ends
//! it. The reporter serves one subscription at a time, so the wait is short
//! once any controller with a subscription is there.
//!
//! A controller that has the unit at its address on Wi-Fi loses it as that
//! goes off, with Matter over Thread: the unit calls it again, the same way.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::future::Future;
use std::net::SocketAddr;
use std::num::NonZeroU8;
use std::time::Duration;

use embassy_futures::select::{select, Either};
use embassy_time::{Instant, Timer};
use rs_matter::crypto::Crypto;
use rs_matter::dm::ImStats;
use rs_matter::error::Error;
use rs_matter::persist::{
    KvBlobStore, KvBlobStoreAccess, KV_BUF_SIZE, PERSISTENT_SUBSCRIPTIONS_END, PERSISTENT_SUBSCRIPTIONS_START,
};
use rs_matter::sc::case::CaseInitiator;
use rs_matter::tlv::TLVElement;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::{Address, MatterRemoteService};
use rs_matter::transport::session::{Session, SessionMode};
use rs_matter::transport::{CaseSetupTurn, Transport};
use rs_matter::Matter;

use crate::logf;

/// How long the others are waited for once a controller has a session.
const GRACE: Duration = Duration::from_secs(30);
/// Between two calls to a controller: the first wait, doubled up to the last.
const RETRY: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(10 * 60);
/// How often the sessions are looked at for one the controller opened.
pub(super) const POLL: Duration = Duration::from_secs(1);
/// How long the released reports may take, those to absent controllers included.
pub const REPORTS: Duration = Duration::from_secs(5 * 60);

/// A controller with a subscription, by its fabric and node ID.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Subscriber {
    fabric: NonZeroU8,
    node: u64,
}

/// A subscription rs-matter stored.
#[derive(Clone)]
pub struct Stored {
    subscriber: Subscriber,
    id: u32,
    /// Its controller had it replace those before it.
    alone: bool,
    record: Vec<u8>,
}

/// The subscriptions in storage, in rs-matter's order.
fn stored(load: impl FnMut(u16) -> Option<Vec<u8>>) -> Vec<Stored> {
    let keys = PERSISTENT_SUBSCRIPTIONS_START..PERSISTENT_SUBSCRIPTIONS_END;
    keys.map_while(load).filter_map(subscription).collect()
}

/// The controllers of the stored subscriptions.
pub fn controllers(kv: &impl KvBlobStoreAccess) -> Vec<Subscriber> {
    let load = |key| kv.access(|store, buf| store.load(key, buf).ok().flatten().map(<[u8]>::to_vec));
    stored(load).iter().map(|stored| stored.subscriber).collect()
}

/// The controllers whose subscriptions rs-matter resumed as it started. It
/// leaves out one whose max interval it would no longer grant, which is removed
/// here. `subscribed` tells whether a node has a subscription.
pub fn resumed(kv: &impl KvBlobStoreAccess, subscribed: impl Fn(NonZeroU8, u64) -> bool) -> Vec<Subscriber> {
    kv.access(|store, buf| {
        let all = stored(|key| store.load(key, buf).ok().flatten().map(<[u8]>::to_vec));
        let has = |stored: &Stored| subscribed(stored.subscriber.fabric, stored.subscriber.node);
        let (resumed, refused): (Vec<_>, Vec<_>) = all.into_iter().partition(has);
        for (slot, key) in (PERSISTENT_SUBSCRIPTIONS_START..PERSISTENT_SUBSCRIPTIONS_END).enumerate() {
            let result = match resumed.get(slot) {
                _ if refused.is_empty() => break,
                Some(stored) => store.store(key, &stored.record, buf),
                None => store.remove(key, buf),
            };
            if let Err(e) = result {
                logf!("matter: cannot remove a subscription that is not resumed: {e:?}");
            }
        }
        resumed.iter().map(|stored| stored.subscriber).collect()
    })
}

/// The store, in which a subscription stays while it is reported. It is out of
/// rs-matter's table meanwhile, which is stored whole when a controller
/// subscribes, and once more, with none new, after rs-matter gave one up.
pub struct Kept<S> {
    store: S,
    /// The table as it was stored last, and as far as it is now.
    before: Vec<Stored>,
    now: Vec<Stored>,
}

impl<S: KvBlobStore> Kept<S> {
    pub fn new(mut store: S) -> Self {
        let mut buf = vec![0; KV_BUF_SIZE];
        let now = stored(|key| store.load(key, &mut buf).ok().flatten().map(<[u8]>::to_vec));
        Kept { store, before: Vec::new(), now }
    }

    /// Whether the key is one of the table's, which is stored from its first.
    fn is_subscription(&mut self, key: u16) -> bool {
        if key == PERSISTENT_SUBSCRIPTIONS_START {
            self.before = std::mem::take(&mut self.now);
        }
        (PERSISTENT_SUBSCRIPTIONS_START..PERSISTENT_SUBSCRIPTIONS_END).contains(&key)
    }

    /// One that is gone with a new one there, which did not replace it. Out of
    /// a full table one more is: the oldest of the fabric with the most.
    fn reported(&self) -> Option<Stored> {
        let has = |all: &[Stored], one: &Stored| all.iter().any(|other| other.record == one.record);
        let new = self.now.iter().find(|new| !has(&self.before, new))?;
        let replaced = |old: &Stored| new.alone && new.subscriber == old.subscriber;
        let of_its_fabric =
            |old: &Stored| self.before.iter().filter(|one| one.subscriber.fabric == old.subscriber.fabric).count();
        let gone = self.before.iter().filter(|old| !has(&self.now, old) && !replaced(old));
        gone.min_by_key(|old| (of_its_fabric(old), Reverse(old.id))).cloned()
    }
}

impl<S: KvBlobStore> KvBlobStore for Kept<S> {
    fn load<'a>(&mut self, key: u16, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, Error> {
        self.store.load(key, buf)
    }

    fn store(&mut self, key: u16, data: &[u8], buf: &mut [u8]) -> Result<(), Error> {
        if self.is_subscription(key) {
            self.now.extend(subscription(data.to_vec()));
        }
        self.store.store(key, data, buf)
    }

    /// The keys past the table's end are removed, and it has one fewer
    /// meanwhile.
    fn remove(&mut self, key: u16, buf: &mut [u8]) -> Result<(), Error> {
        if self.is_subscription(key) {
            if let Some(reported) = self.reported() {
                self.store.store(key, &reported.record, buf)?;
                self.now.push(reported);
                return Ok(());
            }
        }
        self.store.remove(key, buf)
    }
}

/// A stored subscription, by its record's fields: the fabric, the node, two
/// intervals, the request and the ID.
fn subscription(record: Vec<u8>) -> Option<Stored> {
    let fields = TLVElement::new(&record).structure().ok()?;
    let fabric = NonZeroU8::new(fields.ctx(0).ok()?.u8().ok()?)?;
    let subscriber = Subscriber { fabric, node: fields.ctx(1).ok()?.u64().ok()? };
    let keep_subscriptions = TLVElement::new(fields.ctx(4).ok()?.octets().ok()?).structure().ok()?.ctx(0).ok()?;
    let (id, alone) = (fields.ctx(5).ok()?.u32().ok()?, !keep_subscriptions.bool().ok()?);
    Some(Stored { subscriber, id, alone, record })
}

/// A session setup entered for a controller, which its reports wait for.
pub struct Held<'a> {
    subscriber: Subscriber,
    setup: CaseSetupTurn<'a>,
}

/// The controllers whose reports are held back, for the rest of the service.
#[derive(Default)]
pub struct Waiting {
    held: RefCell<Vec<Subscriber>>,
    until: Cell<Option<Instant>>,
    /// Those held since Wi-Fi last went off, but for the ones that got their
    /// report.
    called: RefCell<Vec<Subscriber>>,
}

impl Waiting {
    /// Has none of them called again as Wi-Fi goes off: one may be gone for
    /// good.
    pub fn forget(&self) {
        self.called.take();
    }

    /// Nor those with a stored subscription REPORTS after the release: they got
    /// their first report, without which rs-matter drops it, and may leave.
    /// `unreached` sees later ones fail.
    pub fn settle(&self, stored: &[Subscriber]) {
        self.called.borrow_mut().retain(|one| !stored.contains(one));
    }

    /// When the reports go out at the latest, which the unit has to be awake
    /// for: `release`'s timers do not wake it.
    pub fn until(&self) -> Option<Instant> {
        self.until.get()
    }

    /// Whether the node is a controller still waited for: an exchange with it
    /// would wait too.
    pub fn absent(&self, matter: &Matter<'_>, fabric: NonZeroU8, node: u64) -> bool {
        let subscriber = Subscriber { fabric, node };
        self.held.borrow().contains(&subscriber) && !has_session(matter, subscriber)
    }
}

/// The controllers to call as Wi-Fi goes off: those with a stored subscription
/// that used it last, and those held since it last went off that did or have no
/// session. Their sessions end, and all others over Wi-Fi.
pub fn left_on_wifi(matter: &Matter<'_>, waiting: &Waiting, stored: &[Subscriber]) -> Vec<Subscriber> {
    matter.with_state(|state| {
        let mut on_thread =
            |one: &Subscriber| state.sessions.get_for_node(one.fabric, one.node).map(|s| over_thread(s));
        let mut left = waiting.called.take();
        left.retain(|one| on_thread(one) != Some(true));
        left.extend(stored.iter().filter(|one| on_thread(one) == Some(false)));
        state
            .sessions
            .expire_where(|session| peer(session).is_some_and(|peer| !over_thread(session) || left.contains(&peer)));
        left
    })
}

/// Ends once a report has failed and, until `long` is over, no controller with
/// a stored subscription has got one.
pub async fn unreached(im: &impl ImStats, kv: &impl KvBlobStoreAccess, long: impl AsyncFn()) {
    loop {
        im.wait_report_failed().await;
        let one = || controllers(kv).iter().any(|one| im.has_subscription_for(one.fabric, one.node));
        if let Either::Second(()) = select(until(one), long()).await {
            return;
        }
    }
}

/// Holds back the reports to the controllers.
pub fn hold<'a>(matter: &'a Matter<'_>, waiting: &Waiting, controllers: Vec<Subscriber>) -> Vec<Held<'a>> {
    let mut subscribers = Vec::new();
    for subscriber in controllers {
        if !subscribers.contains(&subscriber) {
            subscribers.push(subscriber);
        }
    }
    waiting.held.replace(subscribers.clone());
    waiting.called.borrow_mut().extend(&subscribers);
    waiting.until.set(None);
    let setups = matter.transport().case_setups();
    subscribers
        .into_iter()
        .map(|subscriber| Held { subscriber, setup: setups.enter(subscriber.fabric, subscriber.node) })
        .collect()
}

/// Lets the reports to each controller go once it has a session, and all of
/// them after `limit`, or GRACE after any controller with a subscription,
/// resumed or new (`subscribed`), has one. rs-matter dates a report from
/// before its wait: `limit` has to end well within the subscriptions' max
/// interval, or they expire as they resume. `late` runs before the reports to
/// those not back go: one that comes back meanwhile still gets its own.
/// `over_thread` is `call`'s.
#[allow(clippy::too_many_arguments)]
pub async fn release<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    held: Vec<Held<'_>>,
    waiting: &Waiting,
    subscribed: impl Fn(NonZeroU8, u64) -> bool,
    limit: Duration,
    late: impl AsyncFn(),
    over_thread: &impl Fn(SocketAddr) -> Option<SocketAddr>,
) {
    release_within(matter, crypto, held, waiting, subscribed, limit, GRACE, late, over_thread).await;
}

#[allow(clippy::too_many_arguments)]
async fn release_within<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    held: Vec<Held<'_>>,
    waiting: &Waiting,
    subscribed: impl Fn(NonZeroU8, u64) -> bool,
    limit: Duration,
    grace: Duration,
    late: impl AsyncFn(),
    over_thread: &impl Fn(SocketAddr) -> Option<SocketAddr>,
) {
    if held.is_empty() {
        return;
    }
    let resumed = waiting.held.borrow().clone();
    let one_back =
        || sessions(matter).iter().any(|session| resumed.contains(session) || subscribed(session.fabric, session.node));
    let mut controllers: Vec<_> = held
        .into_iter()
        .map(|Held { subscriber, setup }| {
            Box::pin(async move {
                reach(matter, crypto, subscriber, over_thread).await;
                if has_session(matter, subscriber) {
                    logf!("matter: controller {:016X} is back; resuming its subscription", subscriber.node);
                    // Its report goes now, and with Wi-Fi going off halfway the subscription would end.
                    super::EXCHANGE_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                waiting.held.borrow_mut().retain(|held| *held != subscriber);
                drop(setup);
            })
        })
        .collect();
    let all = std::future::poll_fn(|cx| {
        controllers.retain_mut(|controller| controller.as_mut().poll(cx).is_pending());
        if controllers.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    });
    let enough = async {
        let end = after(limit);
        waiting.until.set(Some(end));
        if let Either::First(()) = select(until(one_back), Timer::at(end)).await {
            let end = end.min(after(grace));
            waiting.until.set(Some(end));
            Timer::at(end).await;
        }
        // One may have come since the last look.
        if waiting.held.borrow().iter().any(|subscriber| away(matter, *subscriber)) {
            late().await;
        }
    };
    select(all, enough).await;
    if !controllers.is_empty() {
        logf!("matter: {} controllers with a subscription are not back", controllers.len());
    }
    waiting.held.borrow_mut().clear();
    waiting.until.set(None);
}

/// Calls the controller until it has a session, which it may open itself, or its fabric is removed.
async fn reach<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    subscriber: Subscriber,
    over_thread: &impl Fn(SocketAddr) -> Option<SocketAddr>,
) {
    let mut wait = RETRY;
    while away(matter, subscriber) {
        // rs-matter logs why a call failed.
        let call = call(matter, crypto, subscriber.fabric, subscriber.node, over_thread);
        select(call, until(|| !away(matter, subscriber))).await;
        select(sleep(wait), until(|| !away(matter, subscriber))).await;
        wait = (wait * 2).min(RETRY_MAX);
    }
}

/// Opens a session to the controller at the addresses it announces, as
/// rs-matter does for a report, but within the setup `hold` entered, or
/// beside a session there is. `over_thread` gives an address the way over
/// Thread, tried first, where the kernel would take another.
pub(super) async fn call<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    fabric: NonZeroU8,
    node: u64,
    over_thread: impl Fn(SocketAddr) -> Option<SocketAddr>,
) -> Result<(), Error> {
    let compressed_fabric_id =
        matter.with_state(|state| state.fabrics.fabric(fabric).map(|fabric| fabric.compressed_fabric_id()))?;
    let service = MatterRemoteService::Operational { compressed_fabric_id, node_id: node };
    let controller = matter.transport().resolve(service, Transport::RESOLVE_TIMEOUT_MS).await?;
    let thread = controller.addrs.iter().find_map(|address| over_thread(*address));
    for address in thread.into_iter().chain(controller.addrs.iter().copied()) {
        let exchange = Exchange::initiate_plaintext(matter.transport(), &crypto, Address::Udp(address)).await?;
        let mrp = controller.peer_mrp_params();
        if CaseInitiator::perform(matter, exchange, &crypto, fabric, node, Some(&mrp)).await.is_ok() {
            break;
        }
    }
    Ok(())
}

/// Whether the controller is still waited for.
fn away(matter: &Matter<'_>, subscriber: Subscriber) -> bool {
    !has_session(matter, subscriber) && matter.with_state(|state| state.fabrics.get(subscriber.fabric).is_some())
}

fn has_session(matter: &Matter<'_>, subscriber: Subscriber) -> bool {
    matter.with_state(|state| state.sessions.get_for_node(subscriber.fabric, subscriber.node).is_some())
}

/// The nodes with a session that did not end.
fn sessions(matter: &Matter<'_>) -> Vec<Subscriber> {
    matter.with_state(|state| state.sessions.iter().filter(|session| !session.is_expired()).filter_map(peer).collect())
}

/// The node a session is with.
fn peer(session: &Session) -> Option<Subscriber> {
    match session.get_session_mode() {
        SessionMode::Case { fab_idx, .. } => Some(Subscriber { fabric: *fab_idx, node: session.get_peer_node_id()? }),
        _ => None,
    }
}

/// Whether the session's last message came over Thread, which its sender's flow
/// tells (udp.rs).
fn over_thread(session: &Session) -> bool {
    matches!(session.get_peer_addr().udp(), Some(SocketAddr::V6(peer)) if peer.flowinfo() != 0)
}

pub(super) async fn until(done: impl Fn() -> bool) {
    while !done() {
        sleep(POLL).await;
    }
}

/// On the clock that counts the time the unit sleeps (timer.rs).
pub(super) async fn sleep(time: Duration) {
    Timer::at(after(time)).await;
}

fn after(time: Duration) -> Instant {
    Instant::now() + embassy_time::Duration::from_millis(time.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv6Addr, SocketAddrV6};
    use std::pin::pin;

    use embassy_futures::select::{select3, select4};
    use rs_matter::acl::{AclEntry, AuthMode};
    use rs_matter::clusters;
    use rs_matter::crypto::test_only_crypto;
    use rs_matter::dm::clusters::desc::{ClusterHandler as _, DescHandler};
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::dm::{AttrChangeNotifier as _, EmptyHandler, Endpoint, Node, Privilege};
    use rs_matter::im::{
        AttrPath, IMStatusCode, ImClient, InteractionModel, InteractionModelState, OpCode, StatusResp,
        SubscribeOutcome, TxOutcome,
    };
    use rs_matter::persist::DirKvBlobStore;
    use rs_matter::respond::DefaultResponder;
    use rs_matter::sc::ExchangeInitiator as _;
    use rs_matter::transport::network::{NetworkReceive, NetworkSend, NoNetwork};
    use rs_matter::transport::session::ReservedSession;
    use rs_matter::transport::MatterBuffers;
    use rs_matter::utils::futures::Coalesce;

    use super::*;

    const UNIT: u64 = 1;
    const CONTROLLER: u64 = 2;
    const ANOTHER: u64 = 3;
    const FABRIC: NonZeroU8 = NonZeroU8::MIN;
    /// A node needs a cluster for its subscription to be accepted.
    const NODE: Node<'static> = Node { endpoints: &[Endpoint::new(0, &[], clusters!(DescHandler::CLUSTER))] };

    fn subscriber(node: u64) -> Subscriber {
        Subscriber { fabric: FABRIC, node }
    }

    /// One end of a network of two nodes.
    struct Wire {
        packets: async_channel::Receiver<Vec<u8>>,
        next: Option<Vec<u8>>,
    }

    struct Sender(async_channel::Sender<Vec<u8>>);

    fn wire() -> (Sender, Wire) {
        let (sender, packets) = async_channel::unbounded();
        (Sender(sender), Wire { packets, next: None })
    }

    fn address() -> Address {
        Address::Udp("127.0.0.1:5540".parse().unwrap())
    }

    impl NetworkSend for Sender {
        async fn send_to(&mut self, data: &[u8], _: Address) -> Result<(), Error> {
            let _ = self.0.try_send(data.to_vec());
            Ok(())
        }
    }

    impl NetworkReceive for Wire {
        async fn wait_available(&mut self) -> Result<(), Error> {
            if self.next.is_none() {
                self.next = self.packets.recv().await.ok();
            }
            Ok(())
        }

        async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), Error> {
            self.wait_available().await?;
            let packet = self.next.take().unwrap_or_default();
            buffer[..packet.len()].copy_from_slice(&packet);
            Ok((packet.len(), address()))
        }
    }

    fn node() -> Matter<'static> {
        let matter = Matter::new(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 0);
        matter.with_state(|state| {
            let mut everyone = AclEntry::new(None, Privilege::ADMIN, AuthMode::Case);
            everyone.add_subject(CONTROLLER).unwrap();
            everyone.add_subject(ANOTHER).unwrap();
            state.fabrics.add_with_post_init(|_| Ok(())).unwrap();
            state.fabrics.fabric_mut(FABRIC).unwrap().acl_add(everyone).unwrap();
        });
        matter
    }

    /// Gives both nodes the session a controller's call leaves them.
    fn connect(unit: &Matter<'_>, controller: &Matter<'_>) {
        connect_as(unit, controller, CONTROLLER);
    }

    fn connect_as(unit: &Matter<'_>, controller: &Matter<'_>, node: u64) {
        add_session(unit, UNIT, node, 1, address());
        add_session(controller, node, UNIT, 1, address());
    }

    fn add_session(matter: &Matter<'_>, local: u64, remote: u64, id: u16, from: Address) {
        let mut session = ReservedSession::reserve_now(matter.transport(), test_only_crypto()).unwrap();
        let mode = SessionMode::Case { fab_idx: FABRIC, cat_ids: Default::default() };
        session.update(local, remote, id, id, from, mode, None, None, None, None).unwrap();
        session.complete();
    }

    /// Subscribes to the unit as a controller does.
    async fn subscribe(controller: &Matter<'_>) {
        let exchange = Exchange::initiate(controller, test_only_crypto(), FABRIC, UNIT).await.unwrap();
        let mut sender = exchange.subscribe_sender().await.unwrap();
        let mut chunk = loop {
            match sender.tx().await.unwrap() {
                TxOutcome::BuildRequest(request) => {
                    sender = request
                        .keep_subs(true)
                        .and_then(|r| r.min_int_floor(0))
                        .and_then(|r| r.max_int_ceil(60))
                        .and_then(|r| r.attr_requests_from(&[AttrPath::default()]))
                        .and_then(|r| r.fabric_filtered(false))
                        .and_then(|r| r.end())
                        .unwrap();
                }
                TxOutcome::GotResponse(chunk) => break chunk,
            }
        };
        while let SubscribeOutcome::NextChunk(next) = chunk.complete().await.unwrap() {
            chunk = next;
        }
    }

    /// The opcode of the next message the unit opens an exchange for.
    async fn next_from_unit(controller: &Matter<'_>) -> u8 {
        let mut exchange = Exchange::accept(controller.transport()).await.unwrap();
        exchange.recv_fetch().await.unwrap();
        let opcode = exchange.rx().unwrap().meta().proto_opcode;
        exchange
            .send_with(|_, wb| {
                StatusResp::write(wb, IMStatusCode::Success)?;
                Ok(Some(OpCode::StatusResponse.into()))
            })
            .await
            .unwrap();
        opcode
    }

    /// Runs the unit from its storage, as after a start, beside `script`.
    fn run<T>(
        storage: &std::path::Path,
        unit: &Matter<'_>,
        controller: &Matter<'_>,
        script: impl Future<Output = T>,
    ) -> T {
        run_off_wifi(storage, unit, controller, std::future::pending(), script)
    }

    /// The same, where Wi-Fi goes off once `off` is through, and all of the unit changes.
    fn run_off_wifi<T>(
        storage: &std::path::Path,
        unit: &Matter<'_>,
        controller: &Matter<'_>,
        off: impl Future<Output = ()>,
        script: impl Future<Output = T>,
    ) -> T {
        let crypto = test_only_crypto();
        let buffers: MatterBuffers = MatterBuffers::new();
        let state: InteractionModelState = InteractionModelState::new();
        let kv = unit.kv(Kept::new(DirKvBlobStore::new(storage.to_path_buf())));
        let im = InteractionModel::new(unit, &crypto, &buffers, (NODE, EmptyHandler), &kv, &state);
        // A name nobody answers for is given up on after RESOLVE_TIMEOUT_MS.
        let _responder = unit.transport().mdns_responder();
        let waiting = Waiting::default();
        let responder = DefaultResponder::new(&im);
        let ((to_unit, unit_wire), (to_controller, controller_wire)) = (wire(), wire());
        futures_lite::future::block_on(async {
            im.startup().await.unwrap();
            let subscribed = |fabric, node| im.has_subscription_for(fabric, node);
            let held = hold(unit, &waiting, resumed(&kv, subscribed));
            let nodes = select4(
                unit.run(&crypto, to_controller, unit_wire, NoNetwork),
                controller.run(&crypto, to_unit, controller_wire, NoNetwork),
                responder.run::<4, 4>(),
                im.run(),
            );
            let limit = Duration::from_secs(60);
            let release = |held| release(unit, &crypto, held, &waiting, subscribed, limit, async || {}, &|_| None);
            let released = async {
                let back = async {
                    release(held).await;
                    std::future::pending::<()>().await;
                };
                select(back, off).await;
                let held = hold(unit, &waiting, left_on_wifi(unit, &waiting, &controllers(&kv)));
                im.notify_all_changed();
                release(held).await;
                std::future::pending::<()>().await;
            };
            match select3(nodes.coalesce(), released, script).await {
                embassy_futures::select::Either3::Third(result) => result,
                _ => panic!("the unit stopped"),
            }
        })
    }

    fn stored_subscription(storage: &std::path::Path) {
        let (unit, controller) = (node(), node());
        connect(&unit, &controller);
        run(storage, &unit, &controller, async {
            subscribe(&controller).await;
            // The unit stores it just after its answer.
            sleep(Duration::from_millis(200)).await;
        });
        let kv = unit.kv(DirKvBlobStore::new(storage.to_path_buf()));
        assert_eq!(controllers(&kv), [subscriber(CONTROLLER)]);
    }

    #[test]
    fn a_subscription_that_is_not_resumed_is_removed() {
        let storage = tempfile::tempdir().unwrap();
        stored_subscription(storage.path());
        let (unit, another) = (node(), node());
        run(storage.path(), &unit, &another, async {
            connect_as(&unit, &another, ANOTHER);
            subscribe(&another).await;
            sleep(Duration::from_millis(200)).await;
        });
        let kv = unit.kv(Kept::new(DirKvBlobStore::new(storage.path().to_path_buf())));
        assert_eq!(resumed(&kv, |_, _| true), [ANOTHER, CONTROLLER].map(subscriber));
        assert_eq!(resumed(&kv, |_, node| node == CONTROLLER), [subscriber(CONTROLLER)]);
        assert_eq!(controllers(&kv), [subscriber(CONTROLLER)]);
    }

    #[test]
    fn only_a_subscription_under_way_stays_stored() {
        // The fabric and the node, the same, the request, which keeps other subscriptions where its ID is even, and
        // the ID.
        let record = |node: u8, id: u8| {
            let request = [0x30, 4, 4, 0x15, if id.is_multiple_of(2) { 0x29 } else { 0x28 }, 0, 0x18];
            [&[0x15, 0x24, 0, node, 0x24, 1, node], &request[..], &[0x24, 5, id, 0x18]].concat()
        };
        // What is in storage once rs-matter has stored each of the tables, by node and ID.
        let kept = |tables: &[&[(u8, u8)]]| {
            let [in_one_run, with_restarts] = [false, true].map(|restarts| {
                let (storage, unit) = (tempfile::tempdir().unwrap(), node());
                let start = || unit.kv(Kept::new(DirKvBlobStore::new(storage.path().to_path_buf())));
                let mut kv = start();
                for table in tables {
                    if restarts {
                        kv = start();
                    }
                    kv.access(|store, buf| {
                        for (slot, key) in (PERSISTENT_SUBSCRIPTIONS_START..).take(9).enumerate() {
                            match table.get(slot) {
                                Some((node, id)) => store.store(key, &record(*node, *id), buf).unwrap(),
                                None => store.remove(key, buf).unwrap(),
                            }
                        }
                    });
                }
                let load = |key| kv.access(|store, buf| store.load(key, buf).unwrap().map(<[u8]>::to_vec));
                let ids = |stored: &Stored| (stored.subscriber.node as u8, stored.id as u8);
                stored(load).iter().map(ids).collect::<Vec<_>>()
            });
            assert_eq!(in_one_run, with_restarts);
            in_one_run
        };
        assert_eq!(kept(&[&[(2, 1)], &[(3, 3)]]), [(3, 3), (2, 1)], "another controller subscribed");
        assert_eq!(kept(&[&[(2, 1)], &[(2, 2)]]), [(2, 2), (2, 1)], "its own subscribed to more");
        assert_eq!(kept(&[&[(2, 1)], &[(2, 3)]]), [(2, 3)], "its own subscribed anew");
        assert_eq!(kept(&[&[(2, 1)], &[(2, 3)], &[(3, 5)]]), [(3, 5), (2, 3)], "and then another did");
        assert_eq!(kept(&[&[(2, 1), (3, 3)], &[(3, 3)]]), [(3, 3)], "rs-matter gave up on it");
        assert_eq!(kept(&[&[(2, 1)], &[(3, 3)], &[(3, 3)]]), [(3, 3)], "and did after another subscribed");
        let replaced = kept(&[&[(2, 1), (2, 2), (3, 3), (3, 4)], &[(3, 4), (2, 5)]]);
        assert_eq!(replaced, [(3, 4), (2, 5), (3, 3)], "another controller replaced its two with one");
        // Nine fill the table: another controller's new one puts out the oldest of the fabric with the most.
        let full: Vec<_> = (1..=9).map(|n| (2, 2 * n)).collect();
        let reported = (2, 4);
        let others: Vec<_> = full[2..].iter().copied().chain([(3, 19)]).collect();
        assert_eq!(kept(&[&full, &others]).last(), Some(&reported));
        let full: Vec<_> = [(4, 1)].into_iter().chain((1..=8).map(|n| (2, 2 * n))).collect();
        let others: Vec<_> = full[2..].iter().copied().chain([(3, 19)]).collect();
        assert_eq!(kept(&[&full, &others]).last(), Some(&(4, 1)));
    }

    /// The unit's own calls find no controller here: nothing resolves its name.
    #[test]
    fn a_controller_that_calls_long_after_a_restart_gets_its_subscriptions_report() {
        let storage = tempfile::tempdir().unwrap();
        stored_subscription(storage.path());
        let (unit, controller) = (node(), node());
        let report = run(storage.path(), &unit, &controller, async {
            sleep(Duration::from_millis(u64::from(Transport::RESOLVE_TIMEOUT_MS) + 1000)).await;
            connect(&unit, &controller);
            select(next_from_unit(&controller), sleep(Duration::from_secs(10))).await
        });
        assert!(matches!(report, Either::First(opcode) if opcode == OpCode::ReportData as u8), "{report:?}");
    }

    #[test]
    fn a_report_waits_for_the_controller_that_wifi_goes_off_on() {
        let storage = tempfile::tempdir().unwrap();
        let (unit, controller) = (node(), node());
        connect(&unit, &controller);
        let (off, is_off) = async_channel::bounded(1);
        let off_wifi = async { is_off.recv().await.unwrap() };
        run_off_wifi(storage.path(), &unit, &controller, off_wifi, async {
            subscribe(&controller).await;
            // The unit stores it just after its answer.
            sleep(Duration::from_millis(200)).await;
            off.send(()).await.unwrap();
            let early = select(next_from_unit(&controller), sleep(Duration::from_secs(3))).await;
            assert!(matches!(early, Either::Second(())), "{early:?}");
            add_session(&unit, UNIT, CONTROLLER, 2, address());
            add_session(&controller, CONTROLLER, UNIT, 2, address());
            let report = select(next_from_unit(&controller), sleep(Duration::from_secs(10))).await;
            assert!(matches!(report, Either::First(opcode) if opcode == OpCode::ReportData as u8), "{report:?}");
        });
    }

    #[test]
    fn a_controller_gone_for_good_is_called_as_wifi_goes_off_until_that_is_back_for_it() {
        let (unit, waiting) = (node(), Waiting::default());
        // As the unit starts, and with no answer then as Wi-Fi goes off.
        for _ in 0..2 {
            drop(hold(&unit, &waiting, vec![subscriber(99)]));
            assert_eq!(left_on_wifi(&unit, &waiting, &[]), [subscriber(99)]);
        }
        drop(hold(&unit, &waiting, vec![subscriber(99)]));
        waiting.forget();
        assert_eq!(left_on_wifi(&unit, &waiting, &[]), []);
    }

    #[test]
    fn a_controller_that_leaves_after_its_first_report_is_not_called() {
        for gets_it in [true, false] {
            let storage = tempfile::tempdir().unwrap();
            stored_subscription(storage.path());
            let (unit, controller) = (node(), node());
            let kv = unit.kv(DirKvBlobStore::new(storage.path().to_path_buf()));
            let waiting = Waiting::default();
            drop(hold(&unit, &waiting, controllers(&kv)));
            run(storage.path(), &unit, &controller, async {
                // One that is gone again does not know the session.
                add_session(&unit, UNIT, CONTROLLER, 1, address());
                if gets_it {
                    add_session(&controller, CONTROLLER, UNIT, 1, address());
                    next_from_unit(&controller).await;
                    sleep(Duration::from_millis(200)).await;
                } else {
                    let dropped = until(|| controllers(&kv).is_empty());
                    assert!(matches!(select(dropped, sleep(Duration::from_secs(60))).await, Either::First(())));
                }
            });
            unit.with_state(|state| state.sessions.expire_where(|_| true));
            waiting.settle(&controllers(&kv));
            let called = left_on_wifi(&unit, &waiting, &[]);
            assert_eq!(called.is_empty(), gets_it, "{called:?}");
        }
    }

    #[test]
    fn controllers_are_out_of_reach_once_none_gets_a_report_for_long() {
        struct Reports {
            failed: async_channel::Receiver<()>,
            /// The controller that got the last one.
            arrived: std::sync::atomic::AtomicU64,
        }
        impl ImStats for Reports {
            fn device_load(&self, _: Option<NonZeroU8>) -> rs_matter::dm::DeviceLoad {
                unreachable!()
            }
            fn has_subscription_for(&self, _: NonZeroU8, node: u64) -> bool {
                node == self.arrived.load(std::sync::atomic::Ordering::SeqCst)
            }
            async fn wait_report_failed(&self) {
                self.failed.recv().await.unwrap();
            }
            fn next_keep_alive_at(&self) -> Option<Instant> {
                None
            }
        }
        for (arrives, out_of_reach) in [(0, true), (CONTROLLER, false), (ANOTHER, false)] {
            let storage = tempfile::tempdir().unwrap();
            stored_subscription(storage.path());
            let (unit, another) = (node(), node());
            let kv = unit.kv(DirKvBlobStore::new(storage.path().to_path_buf()));
            let (fail, failed) = async_channel::unbounded();
            let reports = Reports { failed, arrived: 0.into() };
            fail.try_send(()).unwrap();
            let long = async || sleep(Duration::from_secs(3)).await;
            let script = async {
                sleep(Duration::from_millis(1200)).await;
                if arrives == ANOTHER {
                    connect_as(&unit, &another, ANOTHER);
                    subscribe(&another).await;
                }
                reports.arrived.store(arrives, std::sync::atomic::Ordering::SeqCst);
                sleep(Duration::from_secs(4)).await;
            };
            let ended = run(storage.path(), &unit, &another, async {
                matches!(select(unreached(&reports, &kv, long), script).await, Either::First(()))
            });
            assert_eq!(ended, out_of_reach, "{arrives}");
        }
    }

    #[test]
    fn a_controller_on_thread_is_not_called_as_wifi_goes_off() {
        let unit = node();
        let thread = Address::Udp(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 5540, 1, 0).into());
        let before = [(CONTROLLER, thread), (CONTROLLER, address()), (ANOTHER, address()), (ANOTHER, thread)];
        for (id, (node, from)) in (1..).zip(before) {
            add_session(&unit, UNIT, node, id, from);
        }
        let waiting = Waiting::default();
        // One without a session has left, or its next report opens one.
        let left = left_on_wifi(&unit, &waiting, &[99, CONTROLLER, ANOTHER].map(subscriber));
        assert_eq!(left, [subscriber(CONTROLLER)]);
        assert_eq!(sessions(&unit), [subscriber(ANOTHER)]);
        drop(hold(&unit, &waiting, [99, ANOTHER].map(subscriber).to_vec()));
        assert_eq!(left_on_wifi(&unit, &waiting, &[]), [subscriber(99)]);
    }

    #[test]
    fn an_absent_controller_holds_the_others_reports_only_briefly() {
        let (unit, controller) = (node(), node());
        let waiting = Waiting::default();
        let held = hold(&unit, &waiting, [99, CONTROLLER].map(subscriber).to_vec());
        let absent = |node| waiting.absent(&unit, FABRIC, node);
        assert!(absent(99) && absent(CONTROLLER) && !absent(UNIT));
        let (limit, grace) = (Duration::from_secs(3600), Duration::from_secs(2));
        futures_lite::future::block_on(async {
            let crypto = test_only_crypto();
            let held_back = Cell::new(false);
            let late = async || held_back.set(absent(99));
            let none = |_, _| false;
            let mut release = pin!(release_within(&unit, &crypto, held, &waiting, none, limit, grace, late, &|_| None));
            select(&mut release, sleep(Duration::from_millis(100))).await;
            let wake = waiting.until().expect("the unit wakes to give up");
            assert!(wake > after(limit - Duration::from_secs(5)));

            connect(&unit, &controller);
            assert!(absent(99) && !absent(CONTROLLER));
            select(&mut release, sleep(Duration::from_millis(1500))).await;
            assert!(waiting.until().expect("the unit wakes for the others") <= after(grace));
            assert!(!held_back.get());

            assert!(matches!(select(release, sleep(Duration::from_secs(5))).await, Either::First(())));
            assert!(held_back.get(), "told before the report goes");
        });
        assert!(waiting.until().is_none() && !absent(99));
        let setups = unit.transport().case_setups();
        assert!(matches!(setups.enter(FABRIC, 99), CaseSetupTurn::Establish(_)), "the reporter may try it itself");
    }

    #[test]
    fn the_controller_of_a_removed_fabric_is_not_away() {
        let unit = node();
        let waiting = Waiting::default();
        let held = hold(&unit, &waiting, vec![subscriber(99)]);
        unit.with_state(|state| state.fabrics.remove(FABRIC)).unwrap();
        let (crypto, limit) = (test_only_crypto(), Duration::from_secs(3600));
        let late = async || panic!("nobody is waited for");
        let release = release(&unit, &crypto, held, &waiting, |_, _| false, limit, late, &|_| None);
        let released = futures_lite::future::block_on(select(release, sleep(Duration::from_secs(5))));
        assert!(matches!(released, Either::First(())));
    }

    /// As a provider of updates may be.
    #[test]
    fn a_node_without_a_subscription_does_not_end_the_wait() {
        let (unit, controller) = (node(), node());
        connect(&unit, &controller);
        let waiting = Waiting::default();
        let held = hold(&unit, &waiting, vec![subscriber(99)]);
        let subscribed = Cell::new(false);
        futures_lite::future::block_on(async {
            let crypto = test_only_crypto();
            let (limit, grace) = (Duration::from_secs(3600), Duration::from_millis(10));
            let new = |_, node| node == CONTROLLER && subscribed.get();
            let late = async || {};
            let mut release = pin!(release_within(&unit, &crypto, held, &waiting, new, limit, grace, late, &|_| None));
            let early = select(&mut release, sleep(Duration::from_millis(1500))).await;
            assert!(matches!(early, Either::Second(())));
            subscribed.set(true);
            assert!(matches!(select(release, sleep(Duration::from_secs(5))).await, Either::First(())));
        });
    }
}
