//! A sleepy end device and its parent: how often it polls for what the
//! parent holds for it, and finding a parent again when polls go
//! unanswered.
//!
//! The NCP polls by itself (pollForData with an interval), deep-sleeping
//! between polls, and tells the host only of what a poll brings and of a run
//! of failed polls. A parent holds a message for a sleeping child for 7.68 s
//! (EmberZNet's indirect transmission timeout): polling more often than that,
//! nothing for the unit is dropped. It polls fast only while something is
//! due through the parent: the delivery result of a unicast the unit sent
//! (its APS acknowledgement), or for FOLLOW_UP after a message came, the
//! coordinator's next one; and the unit stays awake meanwhile.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::ezsp::{id, status, Ezsp};
use super::role::Role;
use crate::logf;
use crate::matter::timer::since_boot;

/// How often the NCP polls when nothing is due through the parent. A
/// coordinator's EmberZNet sends a message three times, 1.6 s apart, then
/// gives it up: one sent just after a poll, as each request of an interview
/// is, needs the next poll before that.
const SLOW: Duration = Duration::from_secs(4);
/// How often while something is. The unit is awake meanwhile, at far more
/// than the polls take: the sooner each message comes, the sooner it sleeps.
const FAST: Duration = Duration::from_millis(250);
/// How long a unicast counts as awaiting its delivery result, which comes
/// through the parent: longer than the stack's APS retries take.
pub const DELIVERY: Duration = Duration::from_secs(30);
/// How long after a message came the unit polls fast for the next: a
/// coordinator's exchanges (an interview, a write and its read back) send
/// each request once the previous answer arrived.
pub const FOLLOW_UP: Duration = Duration::from_secs(2);
/// EmberEventUnits: the interval stops (inactive), or is in milliseconds.
const INACTIVE: u8 = 0;
const MILLISECONDS: u8 = 1;
/// How long polls fail in a row before the NCP says so, and the unit looks
/// for a parent again.
const FAILING: Duration = Duration::from_secs(15);

/// pollCompleteHandler statuses that are no failure: the poll went through,
/// with or without data.
const MAC_NO_DATA: u8 = 0x31;

/// Whether a pollCompleteHandler status is a failed poll. The NCP reports
/// polls that went through too: every one while its failure limit is 0, as
/// it is until pollForData sets one, the stack's own polls while joining
/// among them.
pub fn failed(status: u8) -> bool {
    !matches!(status, status::SUCCESS | MAC_NO_DATA)
}

/// Whether the NCP polls fast: the unit stays awake meanwhile.
static POLLING_FAST: AtomicBool = AtomicBool::new(false);

pub fn polling_fast() -> bool {
    POLLING_FAST.load(Ordering::SeqCst)
}

/// The polling the NCP was last told of.
#[derive(Default)]
pub struct Polling {
    interval: Option<Duration>,
    /// When it became that, since boot.
    paced: Duration,
}

impl Polling {
    /// Polls fast while `busy`, else slowly; the NCP hears only of a change.
    pub fn pace(&mut self, ezsp: &mut Ezsp, busy: bool) -> Result<(), String> {
        let interval = if busy { FAST } else { SLOW };
        if self.interval == Some(interval) {
            return Ok(());
        }
        let status = ezsp.command(id::POLL_FOR_DATA, &poll_parameters(Some(interval)))?;
        // The first poll is sent at once, and its status is the answer's; a
        // poll that cannot go out now counts as a failed one.
        if let Some(&s) = status.first().filter(|&&s| s != status::SUCCESS) {
            logf!("zigbee: polling every {} ms: first poll status {s:#04x}", interval.as_millis());
        }
        if self.interval.is_none() {
            logf!(
                "zigbee: polling the parent every {} s, every {} ms while an answer is due",
                SLOW.as_secs(),
                FAST.as_millis()
            );
        }
        self.interval = Some(interval);
        self.paced = since_boot();
        POLLING_FAST.store(busy, Ordering::SeqCst);
        Ok(())
    }

    /// Whether a poll's status says the parent is gone. A poll of the stack's
    /// own, before the first pace, does not; nor do a few fast ones that
    /// failed just before a slow one: the NCP goes on counting across a
    /// change of pace.
    pub fn parent_lost(&self, status: u8, now: Duration) -> bool {
        self.interval.is_some() && failed(status) && now >= self.paced + FAILING
    }

    /// Stops the NCP's polling, as on leaving the network.
    pub fn stop(&mut self, ezsp: &mut Ezsp) -> Result<(), String> {
        POLLING_FAST.store(false, Ordering::SeqCst);
        if self.interval.take().is_some() {
            // Its one poll fails off a network; only the timer matters.
            ezsp.command(id::POLL_FOR_DATA, &poll_parameters(None))?;
        }
        Ok(())
    }
}

/// A radio that failed polls no more: the unit may sleep.
impl Drop for Polling {
    fn drop(&mut self) {
        POLLING_FAST.store(false, Ordering::SeqCst);
    }
}

/// pollForData's parameters: the interval and its units, and how many
/// failed polls in a row the NCP reports (each one, at 0).
fn poll_parameters(interval: Option<Duration>) -> Vec<u8> {
    let (ms, units, limit) = match interval {
        Some(every) => {
            let ms = every.as_millis().min(0x7FFF) as u16;
            (ms, MILLISECONDS, (FAILING.as_millis() / u128::from(ms)).clamp(1, 255) as u8)
        }
        None => (0, INACTIVE, 1),
    };
    let mut params = ms.to_le_bytes().to_vec();
    params.extend([units, limit]);
    params
}

/// A unit whose parent stopped answering, looking for one: rejoins secured
/// with the network key, on its channel first, then on all of them,
/// alternating with trust centre rejoins (unencrypted, for a network key the
/// unit missed); further apart each time, up to MAX_BACKOFF, the time the
/// unit sleeps included.
pub struct Orphan {
    channel: u8,
    attempts: u32,
    /// When the next is due, since boot.
    next: Duration,
    /// A router until a parent takes it.
    router: bool,
}

const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
const ALL_CHANNELS: u32 = 0x07FF_F800;
/// Rejoins a router asks for as an end device before it routes again.
const DEMOTIONS: u32 = 3;

impl Orphan {
    pub fn new(channel: u8, now: Duration) -> Orphan {
        Orphan { channel, attempts: 0, next: now, router: false }
    }

    /// A router that rejoins its network as a sleepy end device, keeping its
    /// keys, its counters and its place on the coordinator; the first rejoin
    /// is asked for here.
    pub fn demoted(ezsp: &mut Ezsp, channel: u8, now: Duration) -> Result<Orphan, String> {
        const RETRY_DEVICE_TYPE: u8 = 0x25;
        ezsp.expect(id::SET_VALUE, &[RETRY_DEVICE_TYPE, 1, Role::SleepyEndDevice.node_type()])?;
        let mut orphan = Orphan { router: true, ..Orphan::new(channel, now) };
        orphan.tick(ezsp, now)?;
        Ok(orphan)
    }

    /// Whether the next rejoin is due.
    pub fn due(&self, now: Duration) -> bool {
        now >= self.next
    }

    /// Whether it goes back to routing, which its radio does once reset: a
    /// router no parent took, all in range being full for one.
    pub fn routes_again(&self) -> bool {
        self.router && self.attempts >= DEMOTIONS
    }

    /// Asks the stack for the next rejoin when it is due; the stack reports
    /// the network down, then up or still down.
    pub fn tick(&mut self, ezsp: &mut Ezsp, now: Duration) -> Result<(), String> {
        if now < self.next {
            return Ok(());
        }
        let (secured, channels) = attempt(self.attempts, self.channel);
        // A router has the network's key.
        let secured = secured || self.router;
        let mut params = vec![u8::from(secured)];
        params.extend(channels.to_le_bytes());
        logf!(
            "zigbee: rejoining ({}, {})",
            if secured { "secured" } else { "through the trust centre" },
            if channels == ALL_CHANNELS { "all channels".to_string() } else { format!("channel {}", self.channel) }
        );
        if let Some(&s) = ezsp.command(id::FIND_AND_REJOIN_NETWORK, &params)?.first().filter(|&&s| s != status::SUCCESS)
        {
            logf!("zigbee: findAndRejoinNetwork: status {s:#04x}");
        }
        self.next = now + backoff(self.attempts);
        self.attempts += 1;
        Ok(())
    }
}

/// The n-th rejoin: whether it is secured with the network key, and the
/// channels it scans.
fn attempt(n: u32, channel: u8) -> (bool, u32) {
    match n {
        0 => (true, 1u32 << channel),
        n if n % 2 == 1 => (true, ALL_CHANNELS),
        _ => (false, ALL_CHANNELS),
    }
}

fn backoff(n: u32) -> Duration {
    FIRST_BACKOFF.saturating_mul(1u32 << n.min(16)).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_poll_that_did_not_go_through_is_a_failure() {
        assert!(!failed(0x00));
        assert!(!failed(0x31), "no data");
        assert!(failed(0x40), "no acknowledgement");
        assert!(failed(0x66));
    }

    #[test]
    fn a_radio_that_fails_while_polling_fast_lets_the_unit_sleep() {
        let polling = Polling { interval: Some(FAST), ..Polling::default() };
        POLLING_FAST.store(true, Ordering::SeqCst);
        drop(polling);
        assert!(!polling_fast());
    }

    #[test]
    fn failures_carried_over_a_change_of_pace_do_not_lose_the_parent() {
        let polling = Polling { interval: Some(SLOW), paced: Duration::from_secs(100) };
        assert!(!polling.parent_lost(0x40, Duration::from_secs(105)));
        assert!(polling.parent_lost(0x40, Duration::from_secs(115)));
        assert!(!polling.parent_lost(0x00, Duration::from_secs(115)), "answered");
        assert!(!Polling::default().parent_lost(0x40, Duration::from_secs(115)), "the stack's own poll");
    }

    #[test]
    fn only_a_router_no_parent_took_goes_back_to_routing() {
        let after = |attempts, router| Orphan { channel: 25, attempts, next: Duration::ZERO, router }.routes_again();
        assert!(!after(DEMOTIONS - 1, true));
        assert!(after(DEMOTIONS, true));
        assert!(!after(DEMOTIONS, false), "an end device keeps looking");
    }

    #[test]
    fn polls_come_in_milliseconds_and_failures_are_told_within_15_seconds() {
        assert_eq!(poll_parameters(Some(SLOW)), [0xA0, 0x0F, MILLISECONDS, 3]);
        assert_eq!(poll_parameters(Some(FAST)), [0xFA, 0x00, MILLISECONDS, 60]);
        // The NCP takes intervals below 0x8000 only.
        assert_eq!(poll_parameters(Some(Duration::from_secs(60)))[..2], 0x7FFFu16.to_le_bytes());
        assert_eq!(poll_parameters(None), [0, 0, INACTIVE, 1]);
    }

    #[test]
    fn polling_slowly_never_lets_a_parent_drop_a_message_or_its_sender_give_it_up() {
        // A parent holds a message for a sleeping child 7.68 s, and EmberZNet
        // gives one up after three times 1.6 s.
        assert!(SLOW < Duration::from_millis(3 * 1600));
        assert!(FAST < SLOW);
    }

    #[test]
    fn rejoins_start_on_the_channel_then_alternate_with_trust_centre_rejoins() {
        assert_eq!(attempt(0, 25), (true, 1 << 25));
        assert_eq!(attempt(1, 25), (true, ALL_CHANNELS));
        assert_eq!(attempt(2, 25), (false, ALL_CHANNELS));
        assert_eq!(attempt(3, 25), (true, ALL_CHANNELS));
        assert_eq!(attempt(4, 25), (false, ALL_CHANNELS));
    }

    #[test]
    fn rejoins_back_off_to_a_quarter_hour() {
        assert_eq!(backoff(0), Duration::from_secs(30));
        assert_eq!(backoff(1), Duration::from_secs(60));
        assert_eq!(backoff(4), Duration::from_secs(480));
        assert_eq!(backoff(5), MAX_BACKOFF);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }
}
