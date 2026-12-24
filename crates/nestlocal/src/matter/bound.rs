//! A Matter temperature sensor bound to the thermostat. A controller writes
//! the thermostat endpoint's Binding a node and an endpoint serving
//! Temperature Measurement; the unit opens a CASE session to that node,
//! subscribes to its MeasuredValue, and gives every reading to the external
//! temperature, as set/external_temperature does: the reading counts for 30
//! minutes, the first one selects the external sensor, and the unit falls
//! back to its backplate when they stop. No controller is in the loop once
//! the binding is written.
//!
//! The subscription is made again whenever it falls silent for longer than
//! the interval the sensor committed to, and follows the binding list: an
//! entry removed is forgotten, and the sensor's next report for it is
//! refused, which ends the subscription on its side. With several sensors
//! bound, the latest reading counts.

use std::num::NonZeroU8;
use std::sync::{Arc, Mutex};

use embassy_time::{Duration, Instant, Timer};
use rs_matter::crypto::Crypto;
use rs_matter::dm::clusters::binding::Bindings;
use rs_matter::error::Error;
use rs_matter::im::{
    AttrPath, GenericPath, IMStatusCode, ImClient as _, ReportContext, ReportDataHandler, ReportDataResp,
    SubscribeOutcome, TxOutcome,
};
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::tlv::Nullable;
use rs_matter::transport::exchange::Exchange;
use rs_matter::Matter;

use super::{Nest, THERMOSTAT};
use crate::logf;

/// The cluster the thermostat is a client of, through its bindings.
pub const TEMPERATURE_MEASUREMENT: u32 = 0x0402;
const MEASURED_VALUE: u32 = 0x0000;
/// The bindings the node keeps, across fabrics: a few for each.
pub const BINDINGS: usize = 16;
/// The bounds the sensor's reports are asked to keep, in seconds: no more
/// often than a paired sensor's beacon, the unit sleeping in between.
const MIN_INTERVAL: u16 = 60;
const MAX_INTERVAL: u16 = 300;
/// How long past its committed interval a silent subscription is kept.
const GRACE: Duration = Duration::from_secs(60);
/// How often the bindings are looked at again.
const CHECK: Duration = Duration::from_secs(5);
/// The wait after a failed subscription, doubled up to the longest.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_LONGEST: Duration = Duration::from_secs(600);

pub type Registry = Bindings<BINDINGS>;

/// A sensor the thermostat is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub fabric: NonZeroU8,
    pub node: u64,
    pub endpoint: u16,
}

/// The unicast bindings on the thermostat endpoint that can name a
/// temperature sensor, each once.
pub fn targets(bindings: &Registry) -> Vec<Target> {
    let mut all = Vec::new();
    for b in (0..bindings.len()).filter_map(|i| bindings.get(i)) {
        if b.local_endpoint != THERMOSTAT || b.cluster.is_some_and(|c| c != TEMPERATURE_MEASUREMENT) {
            continue;
        }
        let (Some(node), Some(endpoint)) = (b.node, b.endpoint) else { continue };
        let target = Target { fabric: b.fab_idx, node, endpoint };
        if !all.contains(&target) {
            all.push(target);
        }
    }
    all
}

/// A subscription the sensor accepted.
struct Live {
    target: Target,
    id: u32,
    /// The longest the sensor goes without a report.
    max_interval: Duration,
    heard: Instant,
    /// Its last reading, °C, given again with each report so that it keeps
    /// counting while the room's temperature holds.
    reading: Option<f64>,
}

/// The subscriptions established, which reports are checked against.
#[derive(Default)]
pub struct Subscriptions(Mutex<Vec<Live>>);

impl Subscriptions {
    fn alive(&self, target: Target, now: Instant) -> bool {
        self.0.lock().unwrap().iter().any(|l| l.target == target && now <= l.heard + l.max_interval + GRACE)
    }

    fn retain(&self, targets: &[Target]) {
        self.0.lock().unwrap().retain(|l| targets.contains(&l.target));
    }

    fn insert(&self, live: Live) {
        let mut all = self.0.lock().unwrap();
        all.retain(|l| l.target != live.target);
        all.push(live);
    }

    /// Notes a report on a subscription: its sensor, and its reading, the
    /// new one if the report has it, else the last. `None` for a
    /// subscription not the unit's.
    fn heard(
        &self,
        fabric: NonZeroU8,
        node: u64,
        id: u32,
        reading: impl FnOnce(u16) -> Option<f64>,
    ) -> Option<(Target, Option<f64>)> {
        let mut all = self.0.lock().unwrap();
        let live = all.iter_mut().find(|l| l.target.fabric == fabric && l.target.node == node && l.id == id)?;
        live.heard = Instant::now();
        if let Some(v) = reading(live.target.endpoint) {
            live.reading = Some(v);
        }
        Some((live.target, live.reading))
    }
}

/// The sensor's reading in a report, °C: `Ok(None)` without one (an empty
/// report, or a value unknown), an error for a status the sensor answered
/// with (no access, say).
fn reading(report: &ReportDataResp<'_>, endpoint: u16) -> Result<Option<f64>, Error> {
    let mut last = None;
    for (from, value) in report.attrs::<Nullable<i16>>(TEMPERATURE_MEASUREMENT, MEASURED_VALUE) {
        if from == endpoint {
            last = value?.into_option().map(|centi| f64::from(centi) / 100.0);
        }
    }
    Ok(last)
}

/// Gives a bound sensor's reading to the external temperature.
fn take(nest: &Nest, target: Target, celsius: f64) {
    if let Err(e) = nest.apply("external_temperature", &format!("{celsius:.2}")) {
        logf!("matter: bound sensor {:016X}/{}: {e}", target.node, target.endpoint);
    }
}

/// Takes the reports of the unit's subscriptions; refuses the others.
pub struct Reports<'a> {
    pub subscriptions: &'a Subscriptions,
    pub nest: Arc<Nest>,
}

impl ReportDataHandler for Reports<'_> {
    async fn handle_report(&self, ctx: impl ReportContext, report: &ReportDataResp<'_>) -> Result<(), IMStatusCode> {
        let from = ctx.subscription();
        let id = from.subscription_id.ok_or(IMStatusCode::InvalidSubscription)?;
        let (target, given) = self
            .subscriptions
            .heard(from.fabric_idx, from.peer_node_id, id, |endpoint| reading(report, endpoint).ok().flatten())
            .ok_or(IMStatusCode::InvalidSubscription)?;
        if let Some(celsius) = given {
            take(&self.nest, target, celsius);
        }
        Ok(())
    }
}

/// Subscribes to every bound sensor, again whenever one falls silent, and
/// follows the bindings.
pub async fn run<C: Crypto + Copy>(
    matter: &Matter<'_>,
    crypto: C,
    bindings: &Registry,
    subscriptions: &Subscriptions,
    nest: &Nest,
) -> Result<(), Error> {
    // When each target may be tried again, and the wait after that.
    let mut retries: Vec<(Target, Instant, Duration)> = Vec::new();
    loop {
        let targets = targets(bindings);
        subscriptions.retain(&targets);
        retries.retain(|(t, ..)| targets.contains(t));
        for target in targets {
            let now = Instant::now();
            if subscriptions.alive(target, now) || retries.iter().any(|(t, at, _)| *t == target && now < *at) {
                continue;
            }
            match subscribe(matter, crypto, target).await {
                Ok(live) => {
                    logf!(
                        "matter: subscribed to bound sensor {:016X}/{} (every {}s at most)",
                        target.node,
                        target.endpoint,
                        live.max_interval.as_secs()
                    );
                    retries.retain(|(t, ..)| *t != target);
                    let reading = live.reading;
                    subscriptions.insert(live);
                    if let Some(celsius) = reading {
                        take(nest, target, celsius);
                    }
                }
                Err(e) => {
                    let wait = retries.iter().find(|(t, ..)| *t == target).map_or(RETRY_FIRST, |(.., w)| *w);
                    logf!(
                        "matter: bound sensor {:016X}/{}: {e:?}; again in {}s",
                        target.node,
                        target.endpoint,
                        wait.as_secs()
                    );
                    retries.retain(|(t, ..)| *t != target);
                    retries.push((target, Instant::now() + wait, (wait * 2).min(RETRY_LONGEST)));
                }
            }
        }
        Timer::after(CHECK).await;
    }
}

/// Subscribes to the target's MeasuredValue, with the reading its priming
/// report carries.
async fn subscribe<C: Crypto + Copy>(matter: &Matter<'_>, crypto: C, target: Target) -> Result<Live, Error> {
    let exchange = Exchange::initiate(matter, crypto, target.fabric, target.node).await?;
    let mut sender = exchange.subscribe_sender().await?;
    let paths = [AttrPath::from_gp(&GenericPath::new(
        Some(target.endpoint),
        Some(TEMPERATURE_MEASUREMENT),
        Some(MEASURED_VALUE),
    ))];
    let mut chunk = loop {
        match sender.tx().await? {
            TxOutcome::BuildRequest(builder) => {
                sender = builder
                    .keep_subs(true)?
                    .min_int_floor(MIN_INTERVAL)?
                    .max_int_ceil(MAX_INTERVAL)?
                    .attr_requests_from(&paths)?
                    .fabric_filtered(true)?
                    .end()?;
            }
            TxOutcome::GotResponse(chunk) => break chunk,
        }
    };
    let mut last = None;
    loop {
        if let Some(v) = reading(&chunk.response()?, target.endpoint)? {
            last = Some(v);
        }
        match chunk.complete().await? {
            SubscribeOutcome::NextChunk(next) => chunk = next,
            SubscribeOutcome::Established(done) => {
                return Ok(Live {
                    target,
                    id: done.subscription_id,
                    max_interval: Duration::from_secs(done.max_int.into()),
                    heard: Instant::now(),
                    reading: last,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fabric(i: u8) -> NonZeroU8 {
        NonZeroU8::new(i).unwrap()
    }

    fn live(target: Target, id: u32) -> Live {
        Live { target, id, max_interval: Duration::from_secs(60), heard: Instant::now(), reading: Some(19.5) }
    }

    #[test]
    fn a_report_counts_only_on_the_units_own_subscription() {
        let subs = Subscriptions::default();
        let target = Target { fabric: fabric(1), node: 0x42, endpoint: 1 };
        subs.insert(live(target, 7));
        let given = |id, fab, v: Option<f64>| subs.heard(fabric(fab), 0x42, id, |e| v.filter(|_| e == 1)).map(|h| h.1);
        assert_eq!(given(8, 1, None), None, "another subscription");
        assert_eq!(given(7, 2, None), None, "another fabric");
        assert_eq!(given(7, 1, None), Some(Some(19.5)), "a keep-alive gives the last");
        assert_eq!(given(7, 1, Some(21.25)), Some(Some(21.25)));
        assert_eq!(given(7, 1, None), Some(Some(21.25)));
        assert_eq!(subs.heard(fabric(1), 0x42, 7, |_| None).map(|h| h.0), Some(target));
    }

    #[test]
    fn an_unbound_sensor_is_forgotten() {
        let subs = Subscriptions::default();
        let kept = Target { fabric: fabric(1), node: 0x42, endpoint: 1 };
        let gone = Target { fabric: fabric(1), node: 0x43, endpoint: 1 };
        subs.insert(live(kept, 1));
        subs.insert(live(gone, 2));
        subs.retain(&[kept]);
        assert!(subs.alive(kept, Instant::now()));
        assert!(!subs.alive(gone, Instant::now()));
        assert!(subs.heard(fabric(1), 0x43, 2, |_| None).is_none());
    }

    #[test]
    fn a_silent_subscription_is_made_again() {
        let subs = Subscriptions::default();
        let target = Target { fabric: fabric(1), node: 0x42, endpoint: 1 };
        subs.insert(live(target, 1));
        let now = Instant::now();
        assert!(subs.alive(target, now + Duration::from_secs(60)));
        assert!(!subs.alive(target, now + Duration::from_secs(60) + GRACE + Duration::from_secs(1)));
    }
}
