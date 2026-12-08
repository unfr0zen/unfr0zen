//! A pairing the user started from the settings menu, followed until it ends:
//! a new controller committed, a commissioner that gave up, the window's time
//! out, or the user cancelling.

use std::time::{Duration, Instant};

/// How long a window the menu opens stays open.
pub const TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Paired,
    Failed,
    TimedOut,
    Cancelled,
}

impl Outcome {
    /// The settings menu's status line once the attempt has ended.
    pub fn status(self) -> &'static str {
        match self {
            Outcome::Paired => "Paired. New controller added.",
            Outcome::Failed => "Pairing failed. Enable pairing to try again.",
            Outcome::TimedOut => "Pairing timed out. Enable pairing to try again.",
            Outcome::Cancelled => "Pairing cancelled.",
        }
    }
}

/// What Matter looks like at one tick of the loop.
pub struct Seen<'a> {
    /// A commissioning window is open.
    pub open: bool,
    /// A PASE session exists.
    pub pase: bool,
    /// A commissioner is connected over Bluetooth.
    pub bluetooth: bool,
    /// The fail-safe is armed or an exchange is under way.
    pub busy: bool,
    /// The fail-safe is armed: a commissioner is still pairing.
    pub armed: bool,
    /// Every fabric, its credentials committed or not yet.
    pub fabrics: &'a [u8],
    /// The fabrics whose credentials are committed.
    pub committed: &'a [u8],
}

pub struct Attempt {
    started: Instant,
    before: Vec<u8>,
    commissioner: bool,
    over_bluetooth: bool,
    added: bool,
}

impl Attempt {
    pub fn new(now: Instant, committed: &[u8]) -> Self {
        Attempt { started: now, before: committed.to_vec(), commissioner: false, over_bluetooth: false, added: false }
    }

    /// The outcome, once there is one. rs-matter commits a fabric only on
    /// CommissioningComplete and closes the window then, so a new committed
    /// fabric is the one success; a commissioner that leaves without one,
    /// once nothing is armed, has failed. It is there while connected over
    /// Bluetooth, while the fabric it added awaits commissioning's end, or
    /// over IP while its PASE session lasts until it adds one. rs-matter
    /// keeps a PASE session past the commissioner's leaving, and a
    /// commissioner can keep its Bluetooth link after giving up, so a fabric
    /// rolled back ends the attempt, the session or the link still there.
    pub fn step(&mut self, now: Instant, seen: &Seen, cancel: bool) -> Option<Outcome> {
        if seen.committed.iter().any(|index| !self.before.contains(index)) {
            return Some(Outcome::Paired);
        }
        if cancel {
            return Some(Outcome::Cancelled);
        }
        self.over_bluetooth |= seen.bluetooth;
        let added = seen.fabrics.iter().any(|index| !self.before.contains(index));
        let rolled_back = self.added && !added;
        self.added |= added;
        if !rolled_back && (seen.bluetooth || added || (seen.pase && !self.over_bluetooth && !self.added)) {
            self.commissioner = true;
        } else if self.commissioner && !seen.busy {
            return Some(Outcome::Failed);
        }
        let elapsed = now.saturating_duration_since(self.started);
        if !seen.open && !seen.busy {
            return Some(if elapsed + Duration::from_secs(2) >= TIMEOUT { Outcome::TimedOut } else { Outcome::Failed });
        }
        // Past the window only an armed fail-safe is a pairing still going
        // on: an exchange left open by a commissioner gone holds no other.
        (elapsed >= TIMEOUT + Duration::from_secs(5) && !seen.armed).then_some(Outcome::TimedOut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(open: bool, pase: bool, busy: bool, committed: &[u8]) -> Seen<'_> {
        Seen { open, pase, bluetooth: false, busy, armed: false, fabrics: committed, committed }
    }

    #[test]
    fn a_new_committed_fabric_pairs_and_an_old_one_does_not() {
        let start = Instant::now();
        let mut attempt = Attempt::new(start, &[1]);
        assert_eq!(attempt.step(start, &seen(true, false, false, &[1]), false), None);
        assert_eq!(attempt.step(start, &seen(true, true, true, &[1]), false), None);
        assert_eq!(attempt.step(start, &seen(false, false, false, &[1, 2]), false), Some(Outcome::Paired));
    }

    #[test]
    fn a_commissioner_leaving_without_a_controller_fails_once_disarmed() {
        let start = Instant::now();
        let mut attempt = Attempt::new(start, &[]);
        assert_eq!(attempt.step(start, &seen(true, true, true, &[]), false), None);
        // CASE after AddNOC: PASE gone, fail-safe still armed.
        assert_eq!(attempt.step(start, &seen(true, false, true, &[]), false), None);
        assert_eq!(attempt.step(start, &seen(true, false, false, &[]), false), Some(Outcome::Failed));
    }

    #[test]
    fn a_bluetooth_commissioner_leaving_fails_though_its_pase_session_stays() {
        let start = Instant::now();
        let mut attempt = Attempt::new(start, &[1]);
        let connected =
            Seen { open: true, pase: true, bluetooth: true, busy: true, armed: false, fabrics: &[1], committed: &[1] };
        assert_eq!(attempt.step(start, &connected, false), None);
        // After AddNOC, the link closes and CASE goes on over IP.
        let added = Seen {
            open: true,
            pase: true,
            bluetooth: false,
            busy: false,
            armed: false,
            fabrics: &[1, 2],
            committed: &[1],
        };
        assert_eq!(attempt.step(start, &added, false), None);
        // The fail-safe expires and takes the fabric with it.
        let gone = Seen {
            open: true,
            pase: true,
            bluetooth: false,
            busy: false,
            armed: false,
            fabrics: &[1],
            committed: &[1],
        };
        assert_eq!(attempt.step(start, &gone, false), Some(Outcome::Failed));
        // A commissioner that keeps its link after giving up fails alike.
        let mut attempt = Attempt::new(start, &[1]);
        assert_eq!(attempt.step(start, &connected, false), None);
        let added = Seen { bluetooth: true, ..added };
        assert_eq!(attempt.step(start, &added, false), None);
        let gone = Seen { bluetooth: true, ..gone };
        assert_eq!(attempt.step(start, &gone, false), Some(Outcome::Failed));
    }

    #[test]
    fn an_ip_commissioner_whose_fabric_is_rolled_back_fails_though_its_pase_session_stays() {
        let start = Instant::now();
        let mut attempt = Attempt::new(start, &[]);
        let pase =
            Seen { open: true, pase: true, bluetooth: false, busy: false, armed: false, fabrics: &[], committed: &[] };
        assert_eq!(attempt.step(start, &pase, false), None, "PASE alone, before AddNOC: still pairing");
        let added =
            Seen { open: true, pase: true, bluetooth: false, busy: true, armed: false, fabrics: &[1], committed: &[] };
        assert_eq!(attempt.step(start, &added, false), None);
        assert_eq!(attempt.step(start, &pase, false), Some(Outcome::Failed));
    }

    #[test]
    fn the_window_running_out_times_out_and_cancelling_cancels() {
        let start = Instant::now();
        let mut attempt = Attempt::new(start, &[]);
        assert_eq!(attempt.step(start + TIMEOUT / 2, &seen(true, false, false, &[]), false), None);
        assert_eq!(attempt.step(start + TIMEOUT, &seen(false, false, false, &[]), false), Some(Outcome::TimedOut));
        let mut attempt = Attempt::new(start, &[]);
        assert_eq!(attempt.step(start, &seen(true, false, false, &[]), true), Some(Outcome::Cancelled));
        let mut attempt = Attempt::new(start, &[]);
        assert_eq!(
            attempt.step(start + Duration::from_secs(5), &seen(false, false, false, &[]), false),
            Some(Outcome::Failed)
        );
    }

    #[test]
    fn an_exchange_left_open_ends_the_attempt_after_the_window_but_an_armed_fail_safe_does_not() {
        let start = Instant::now();
        let late = start + TIMEOUT + Duration::from_secs(5);
        let mut attempt = Attempt::new(start, &[]);
        assert_eq!(attempt.step(start + TIMEOUT / 2, &seen(true, false, true, &[]), false), None);
        assert_eq!(attempt.step(late, &seen(false, false, true, &[]), false), Some(Outcome::TimedOut));
        let mut attempt = Attempt::new(start, &[]);
        let armed = Seen { armed: true, ..seen(false, false, true, &[]) };
        assert_eq!(attempt.step(late, &armed, false), None);
        assert_eq!(attempt.step(late, &seen(false, false, false, &[]), false), Some(Outcome::TimedOut));
    }
}
