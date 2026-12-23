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

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::num::NonZeroU8;
use std::time::Duration;

use embassy_futures::select::{select, Either};
use embassy_time::{Instant, Timer};
use rs_matter::crypto::Crypto;
use rs_matter::error::Error;
use rs_matter::persist::{KvBlobStoreAccess, PERSISTENT_SUBSCRIPTIONS_END, PERSISTENT_SUBSCRIPTIONS_START};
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
const POLL: Duration = Duration::from_secs(1);
/// How long the released reports may take, failed ones included.
const REPORTS: Duration = Duration::from_secs(2 * 60);

/// A controller with a subscription, by its fabric and node ID.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Subscriber {
    fabric: NonZeroU8,
    node: u64,
}

/// A subscription rs-matter stored.
pub struct Stored {
    subscriber: Subscriber,
    record: Vec<u8>,
}

/// The subscriptions in storage, in rs-matter's order, and the first free key.
fn stored(kv: &impl KvBlobStoreAccess) -> (Vec<Stored>, u16) {
    let mut found = Vec::new();
    for key in PERSISTENT_SUBSCRIPTIONS_START..PERSISTENT_SUBSCRIPTIONS_END {
        let Some(record) = kv.access(|store, buf| store.load(key, buf).ok().flatten().map(<[u8]>::to_vec)) else {
            return (found, key);
        };
        if let Some(subscriber) = subscriber(&record) {
            found.push(Stored { subscriber, record });
        }
    }
    (found, PERSISTENT_SUBSCRIPTIONS_END)
}

/// The stored subscriptions rs-matter resumes: it leaves out one whose max
/// interval it would no longer grant. `subscribed` tells whether a node has a
/// subscription.
pub fn resumed(kv: &impl KvBlobStoreAccess, subscribed: impl Fn(NonZeroU8, u64) -> bool) -> Vec<Stored> {
    let mut found = stored(kv).0;
    found.retain(|Stored { subscriber, .. }| subscribed(subscriber.fabric, subscriber.node));
    found
}

/// Stores again those of `resumed` that rs-matter removed though it still has
/// them: it stores its whole table when a controller subscribes, and the one
/// whose report waits is out of the table meanwhile. A controller with as many
/// as before has replaced its own.
pub async fn keep(kv: &impl KvBlobStoreAccess, resumed: &[Stored], subscribed: impl Fn(NonZeroU8, u64) -> bool) {
    let live = |stored: &Stored| subscribed(stored.subscriber.fabric, stored.subscriber.node);
    select(until(|| resumed.iter().all(live)), sleep(REPORTS)).await;
    let (now, free) = stored(kv);
    let count = |all: &[Stored], of: &Stored| all.iter().filter(|one| one.subscriber == of.subscriber).count();
    let lost = resumed.iter().filter(|old| {
        live(old) && count(&now, old) < count(resumed, old) && !now.iter().any(|new| new.record == old.record)
    });
    for (key, lost) in (free..PERSISTENT_SUBSCRIPTIONS_END).zip(lost) {
        if let Err(e) = kv.access(|store, buf| store.store(key, &lost.record, buf)) {
            logf!("matter: cannot store controller {:016X}'s subscription: {e:?}", lost.subscriber.node);
        }
    }
}

/// The controller of a stored subscription: its record's first two fields.
fn subscriber(record: &[u8]) -> Option<Subscriber> {
    let fields = TLVElement::new(record).structure().ok()?;
    let fabric = NonZeroU8::new(fields.ctx(0).ok()?.u8().ok()?)?;
    Some(Subscriber { fabric, node: fields.ctx(1).ok()?.u64().ok()? })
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
}

impl Waiting {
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

/// Holds back the reports of the `resumed` subscriptions.
pub fn hold<'a>(matter: &'a Matter<'_>, waiting: &Waiting, resumed: &[Stored]) -> Vec<Held<'a>> {
    let mut subscribers = Vec::new();
    for Stored { subscriber, .. } in resumed {
        if !subscribers.contains(subscriber) {
            subscribers.push(*subscriber);
        }
    }
    waiting.held.replace(subscribers.clone());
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
/// interval, or they expire as they resume.
pub async fn release<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    held: Vec<Held<'_>>,
    waiting: &Waiting,
    subscribed: impl Fn(NonZeroU8, u64) -> bool,
    limit: Duration,
) {
    release_within(matter, crypto, held, waiting, subscribed, limit, GRACE).await;
}

async fn release_within<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    held: Vec<Held<'_>>,
    waiting: &Waiting,
    subscribed: impl Fn(NonZeroU8, u64) -> bool,
    limit: Duration,
    grace: Duration,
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
                reach(matter, crypto, subscriber).await;
                logf!("matter: controller {:016X} is back; resuming its subscription", subscriber.node);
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
    };
    select(all, enough).await;
    if !controllers.is_empty() {
        logf!("matter: {} controllers with a subscription are not back", controllers.len());
    }
    waiting.held.borrow_mut().clear();
    waiting.until.set(None);
}

/// Calls the controller until it has a session, which it may open itself.
async fn reach<C: Crypto + Copy>(matter: &Matter<'_>, crypto: C, subscriber: Subscriber) {
    let mut wait = RETRY;
    while !has_session(matter, subscriber) {
        // rs-matter logs why a call failed.
        select(call(matter, crypto, subscriber), until(|| has_session(matter, subscriber))).await;
        select(sleep(wait), until(|| has_session(matter, subscriber))).await;
        wait = (wait * 2).min(RETRY_MAX);
    }
}

/// Opens a session to the controller at the addresses it announces, as
/// rs-matter does for a report, but within the setup `hold` entered.
async fn call<C: Crypto + Copy>(matter: &Matter<'_>, crypto: C, subscriber: Subscriber) -> Result<(), Error> {
    let Subscriber { fabric, node } = subscriber;
    let compressed_fabric_id =
        matter.with_state(|state| state.fabrics.fabric(fabric).map(|fabric| fabric.compressed_fabric_id()))?;
    let service = MatterRemoteService::Operational { compressed_fabric_id, node_id: node };
    let controller = matter.transport().resolve(service, Transport::RESOLVE_TIMEOUT_MS).await?;
    for address in &controller.addrs {
        let exchange = Exchange::initiate_plaintext(matter.transport(), &crypto, Address::Udp(*address)).await?;
        let mrp = controller.peer_mrp_params();
        if CaseInitiator::perform(matter, exchange, &crypto, fabric, node, Some(&mrp)).await.is_ok() {
            break;
        }
    }
    Ok(())
}

fn has_session(matter: &Matter<'_>, subscriber: Subscriber) -> bool {
    matter.with_state(|state| state.sessions.get_for_node(subscriber.fabric, subscriber.node).is_some())
}

/// The nodes with a session.
fn sessions(matter: &Matter<'_>) -> Vec<Subscriber> {
    matter.with_state(|state| {
        let node = |session: &Session| match session.get_session_mode() {
            SessionMode::Case { fab_idx, .. } => {
                Some(Subscriber { fabric: *fab_idx, node: session.get_peer_node_id()? })
            }
            _ => None,
        };
        state.sessions.iter().filter_map(node).collect()
    })
}

pub(super) async fn until(done: impl Fn() -> bool) {
    while !done() {
        sleep(POLL).await;
    }
}

/// On the clock that counts the time the unit sleeps (timer.rs).
async fn sleep(time: Duration) {
    Timer::at(after(time)).await;
}

fn after(time: Duration) -> Instant {
    Instant::now() + embassy_time::Duration::from_millis(time.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use embassy_futures::select::{select3, select4};
    use rs_matter::acl::{AclEntry, AuthMode};
    use rs_matter::clusters;
    use rs_matter::crypto::test_only_crypto;
    use rs_matter::dm::clusters::desc::{ClusterHandler as _, DescHandler};
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::dm::{EmptyHandler, Endpoint, ImStats as _, Node, Privilege};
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
    const FABRIC: NonZeroU8 = NonZeroU8::MIN;
    /// A node needs a cluster for its subscription to be accepted.
    const NODE: Node<'static> = Node { endpoints: &[Endpoint::new(0, &[], clusters!(DescHandler::CLUSTER))] };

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
            state.fabrics.add_with_post_init(|_| Ok(())).unwrap();
            state.fabrics.fabric_mut(FABRIC).unwrap().acl_add(everyone).unwrap();
        });
        matter
    }

    /// Gives both nodes the session a controller's call leaves them.
    fn connect(unit: &Matter<'_>, controller: &Matter<'_>) {
        for (matter, local, remote) in [(unit, UNIT, CONTROLLER), (controller, CONTROLLER, UNIT)] {
            let mut session = ReservedSession::reserve_now(matter.transport(), test_only_crypto()).unwrap();
            let mode = SessionMode::Case { fab_idx: FABRIC, cat_ids: Default::default() };
            session.update(local, remote, 1, 1, address(), mode, None, None, None, None).unwrap();
            session.complete();
        }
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
        let crypto = test_only_crypto();
        let buffers: MatterBuffers = MatterBuffers::new();
        let state: InteractionModelState = InteractionModelState::new();
        let kv = unit.kv(DirKvBlobStore::new(storage.to_path_buf()));
        let im = InteractionModel::new(unit, &crypto, &buffers, (NODE, EmptyHandler), &kv, &state);
        // A name nobody answers for is given up on after RESOLVE_TIMEOUT_MS.
        let _responder = unit.transport().mdns_responder();
        let waiting = Waiting::default();
        let responder = DefaultResponder::new(&im);
        let ((to_unit, unit_wire), (to_controller, controller_wire)) = (wire(), wire());
        futures_lite::future::block_on(async {
            im.startup().await.unwrap();
            let subscribed = |fabric, node| im.has_subscription_for(fabric, node);
            let resumed = resumed(&kv, subscribed);
            let held = hold(unit, &waiting, &resumed);
            let nodes = select4(
                unit.run(&crypto, to_controller, unit_wire, NoNetwork),
                controller.run(&crypto, to_unit, controller_wire, NoNetwork),
                responder.run::<4, 4>(),
                im.run(),
            );
            let released = async {
                release(unit, &crypto, held, &waiting, subscribed, Duration::from_secs(60)).await;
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
        let subscribers = |stored: Vec<Stored>| stored.iter().map(|stored| stored.subscriber).collect::<Vec<_>>();
        assert_eq!(subscribers(resumed(&kv, |_, _| true)), [Subscriber { fabric: FABRIC, node: CONTROLLER }]);
        assert_eq!(subscribers(resumed(&kv, |_, _| false)), [], "rs-matter does not resume it");
    }

    #[test]
    fn a_subscription_dropped_from_storage_while_it_waited_is_stored_again() {
        let storage = tempfile::tempdir().unwrap();
        stored_subscription(storage.path());
        let unit = node();
        let kv = unit.kv(DirKvBlobStore::new(storage.path().to_path_buf()));
        let before = resumed(&kv, |_, _| true);
        let remove = || kv.access(|store, buf| store.remove(PERSISTENT_SUBSCRIPTIONS_START, buf)).unwrap();
        let after_keep = |live: bool| {
            // The first look at it is enough here: `until` finds it live, or the test does not wait.
            futures_lite::future::block_on(select(keep(&kv, &before, |_, _| live), sleep(POLL)));
            stored(&kv).0.into_iter().map(|stored| stored.record).collect::<Vec<_>>()
        };
        assert_eq!(after_keep(true), [before[0].record.clone()], "still there: not stored twice");
        remove();
        assert_eq!(after_keep(true), [before[0].record.clone()]);
        remove();
        assert!(after_keep(false).is_empty(), "rs-matter gave up on it");
    }

    #[test]
    fn each_subscription_of_a_controller_is_kept_unless_it_replaced_it() {
        let record = |id: u8| {
            // The fabric, the node and the ID, as rs-matter writes them.
            let record = vec![0x15, 0x24, 0, 1, 0x24, 1, CONTROLLER as u8, 0x24, 5, id, 0x18];
            Stored { subscriber: subscriber(&record).unwrap(), record }
        };
        let kept = |resumed: &[u8], now: &[u8]| {
            let storage = tempfile::tempdir().unwrap();
            let unit = node();
            let kv = unit.kv(DirKvBlobStore::new(storage.path().to_path_buf()));
            for (key, id) in (PERSISTENT_SUBSCRIPTIONS_START..).zip(now) {
                kv.access(|store, buf| store.store(key, &record(*id).record, buf)).unwrap();
            }
            let resumed: Vec<_> = resumed.iter().map(|id| record(*id)).collect();
            futures_lite::future::block_on(keep(&kv, &resumed, |_, _| true));
            stored(&kv).0.iter().map(|stored| stored.record[9]).collect::<Vec<_>>()
        };
        assert_eq!(kept(&[1, 2], &[2]), [2, 1]);
        assert_eq!(kept(&[1], &[3]), [3], "subscribed anew");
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
    fn an_absent_controller_holds_the_others_reports_only_briefly() {
        let (unit, controller) = (node(), node());
        let waiting = Waiting::default();
        let resumed =
            [99, CONTROLLER].map(|node| Stored { subscriber: Subscriber { fabric: FABRIC, node }, record: vec![] });
        let held = hold(&unit, &waiting, &resumed);
        let absent = |node| waiting.absent(&unit, FABRIC, node);
        assert!(absent(99) && absent(CONTROLLER) && !absent(UNIT));
        let (limit, grace) = (Duration::from_secs(3600), Duration::from_secs(2));
        futures_lite::future::block_on(async {
            let crypto = test_only_crypto();
            let mut release = pin!(release_within(&unit, &crypto, held, &waiting, |_, _| false, limit, grace));
            select(&mut release, sleep(Duration::from_millis(100))).await;
            let wake = waiting.until().expect("the unit wakes to give up");
            assert!(wake > after(limit - Duration::from_secs(5)));

            connect(&unit, &controller);
            assert!(absent(99) && !absent(CONTROLLER));
            select(&mut release, sleep(Duration::from_millis(1500))).await;
            assert!(waiting.until().expect("the unit wakes for the others") <= after(grace));

            assert!(matches!(select(release, sleep(Duration::from_secs(5))).await, Either::First(())));
        });
        assert!(waiting.until().is_none() && !absent(99));
        let setups = unit.transport().case_setups();
        assert!(matches!(setups.enter(FABRIC, 99), CaseSetupTurn::Establish(_)), "the reporter may try it itself");
    }

    /// As a provider of updates may be.
    #[test]
    fn a_node_without_a_subscription_does_not_end_the_wait() {
        let (unit, controller) = (node(), node());
        connect(&unit, &controller);
        let waiting = Waiting::default();
        let absent = Stored { subscriber: Subscriber { fabric: FABRIC, node: 99 }, record: vec![] };
        let held = hold(&unit, &waiting, &[absent]);
        let subscribed = Cell::new(false);
        futures_lite::future::block_on(async {
            let crypto = test_only_crypto();
            let (limit, grace) = (Duration::from_secs(3600), Duration::from_millis(10));
            let new = |_, node| node == CONTROLLER && subscribed.get();
            let mut release = pin!(release_within(&unit, &crypto, held, &waiting, new, limit, grace));
            let early = select(&mut release, sleep(Duration::from_millis(1500))).await;
            assert!(matches!(early, Either::Second(())));
            subscribed.set(true);
            assert!(matches!(select(release, sleep(Duration::from_secs(5))).await, Either::First(())));
        });
    }
}
