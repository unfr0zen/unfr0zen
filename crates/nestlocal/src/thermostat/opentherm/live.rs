//! nestlocal's side of live supply limit changes: the screen's worker in
//! nlclient (platform/common/nlclient/src/opentherm_worker.h) calls the
//! setter on nlclient's UI thread. Both read and write records in the
//! settings UI directory, described there; temperatures are 16.16 fixed
//! point, as nlclient keeps them.
//!
//! One request at a time: supply-busy holds a copy of the request in flight
//! until its answer comes, and stays when the outcome is unknown, so no write
//! follows one that may or may not have happened until someone looks.

use std::cell::Cell;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::MAX_SUPPLY_DEGREES;

const ONE: u32 = 1 << 16;
const TAG_ALIVE: u32 = u32::from_le_bytes(*b"SUPH");
const TAG_VALUE: u32 = u32::from_le_bytes(*b"SUPV");
const TAG_REQUEST: u32 = u32::from_le_bytes(*b"SUPQ");
const TAG_ANSWER: u32 = u32::from_le_bytes(*b"SUPA");
const REFUSED: u32 = 1;
const WRITTEN: u32 = 2;
/// How long after its writing the worker may act on a request.
const VALID_FOR: u32 = 30;
/// How long an answer may take; past it, nobody knows what happened.
const ANSWER_WITHIN: Duration = Duration::from_secs(35);
/// How old the worker's last word may be for it to count as running, in
/// time awake: a heartbeat from before a suspend stays good until the
/// worker, resumed, writes the next.
const ALIVE_WITHIN: u32 = 6;
const LIMITS: &str = "/etc/nestlocal/supply-limits";

/// The outcome of the last request, as the state reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    /// The setpoint already was the target: nothing sent.
    Unchanged,
    Sent,
    Confirmed,
    /// The worker left the setpoint alone.
    Refused,
    /// The answer never came, or made no sense: writes stop (supply-busy).
    Unknown,
    /// A request from before is unresolved: writes stop until it is cleared.
    Blocked,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::Unchanged => "unchanged",
            Status::Sent => "sent",
            Status::Confirmed => "confirmed",
            Status::Refused => "refused",
            Status::Unknown => "unknown",
            Status::Blocked => "blocked",
        }
    }
}

/// One run of nlclient: its pid, and when it started (clock ticks after
/// boot, and the time) so a later process with the same pid isn't taken for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub ticks: u64,
    pub since: u32,
}

impl Process {
    /// The one nlclient running, if it is /nestlabs/sbin/nlclient.
    fn current() -> Option<Process> {
        let [pid] = crate::pids("nlclient")[..] else { return None };
        let pid = u32::try_from(pid).ok().filter(|&p| p > 1)?;
        let dir = Path::new("/proc").join(pid.to_string());
        if fs::read_link(dir.join("exe")).ok()? != Path::new("/nestlabs/sbin/nlclient") {
            return None;
        }
        // The command, in parentheses, may hold spaces; the start time is
        // the 20th field after it.
        let stat = fs::read_to_string(dir.join("stat")).ok()?;
        let after = &stat[stat.rfind(')')? + 1..];
        let ticks: u64 = after.split_ascii_whitespace().nth(19)?.parse().ok()?;
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let boot: u64 = stat.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())?;
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|&h| h > 0)?;
        let since = u32::try_from(boot + ticks / hz).ok()?;
        (ticks > 0).then_some(Process { pid, ticks, since })
    }
}

fn encode(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn decode<const N: usize>(bytes: &[u8]) -> Option<[u32; N]> {
    let words: Vec<u32> =
        bytes.chunks(4).map(|c| Some(u32::from_le_bytes(c.try_into().ok()?))).collect::<Option<_>>()?;
    words.try_into().ok()
}

/// Root's alone: a directory, or a short file.
fn private(path: &Path, dir: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false };
    let kind = if dir { meta.is_dir() } else { meta.is_file() && meta.len() <= 64 };
    kind && meta.uid() == 0 && meta.mode() & 0o077 == 0
}

/// A request sent, and what its answer must say.
struct Request {
    to: Process,
    token: u32,
    expected: u32,
    target: u32,
    expiry: u32,
    sent: Instant,
}

impl Request {
    /// The outcome `answer` gives, or None while it is still to come;
    /// `running` is the nlclient running now.
    fn outcome(&self, running: Option<Process>, now: u32, answer: Option<[u32; 6]>) -> Option<Status> {
        let late = self.sent.elapsed() > ANSWER_WITHIN || now > self.expiry.saturating_add(5);
        if running != Some(self.to) || late {
            return Some(Status::Unknown);
        }
        let [tag, pid, token, result, before, after] = answer?;
        if (tag, pid, token) != (TAG_ANSWER, self.to.pid, self.token) {
            return None;
        }
        let wrote = result == WRITTEN && (before, after) == (self.expected * ONE, self.target * ONE);
        Some(if wrote {
            Status::Confirmed
        } else if result == REFUSED && before == after {
            Status::Refused
        } else {
            Status::Unknown
        })
    }
}

pub struct Live {
    dir: PathBuf,
    limits: PathBuf,
    request: Option<Request>,
    /// The process that confirmed a write, when, and the value written.
    confirmed: Option<(Process, u32, u32)>,
    /// The worker's last heartbeat seen (pid, time) and until when it counts,
    /// on a clock that stops while the unit sleeps.
    heard: Cell<Option<((u32, u32), Instant)>>,
    pub status: Status,
}

impl Live {
    pub fn new() -> Live {
        Live::at(crate::nlclient::settings_ui::DIR.into(), LIMITS.into())
    }

    fn at(dir: PathBuf, limits: PathBuf) -> Live {
        Live { dir, limits, request: None, confirmed: None, heard: Cell::new(None), status: Status::Idle }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn exists(&self, name: &str) -> bool {
        self.file(name).try_exists().unwrap_or(true)
    }

    /// Whether a request waits for its answer.
    pub fn waiting(&self) -> bool {
        self.request.is_some()
    }

    /// Whether a request is in flight or its outcome unknown.
    pub fn busy(&self) -> bool {
        self.waiting() || ["supply-busy", "supply-request"].iter().any(|n| self.exists(n))
    }

    /// The range a write may set, Pro Setup's `low`-`high` narrowed by the
    /// installer's limits file when there is one.
    fn range(&self, low: u32, high: u32) -> Option<(u32, u32)> {
        if !private(&self.dir, true) {
            return None;
        }
        let (min, max) = match fs::symlink_metadata(&self.limits) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (low, high),
            _ if !private(&self.limits, false) => return None,
            _ => {
                let text = fs::read_to_string(&self.limits).ok()?;
                let numbers: Vec<u32> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
                let &[min, max] = numbers.as_slice() else { return None };
                (min < max && max <= MAX_SUPPLY_DEGREES).then_some((min, max))?
            }
        };
        let (low, high) = (low.max(min), high.min(max));
        (low <= high).then_some((low, high))
    }

    /// The worker, when it has spoken in the last few seconds and no screen
    /// setup is under way.
    fn worker(&self, now: u32) -> Option<Process> {
        if !private(&self.dir, true) || Path::new("/var/run/unfr0zen-screen.attempt").try_exists().unwrap_or(true) {
            return None;
        }
        let [tag, pid, at] = decode(&fs::read(self.file("supply-alive")).ok()?)?;
        let process = Process::current()?;
        let recent = at >= process.since && self.recent((pid, at), now, Instant::now());
        (tag == TAG_ALIVE && pid == process.pid && recent).then_some(process)
    }

    /// Whether the heartbeat `beat` (pid, time) is at most ALIVE_WITHIN old
    /// in time awake. One not fresh by the time follows, unseen, one from the
    /// same worker before a suspend: the time between the two was awake.
    fn recent(&self, beat: (u32, u32), now: u32, awake: Instant) -> bool {
        let Some(age) = now.checked_sub(beat.1) else { return false };
        let until = if age <= ALIVE_WITHIN {
            awake + Duration::from_secs((ALIVE_WITHIN - age).into())
        } else {
            match self.heard.get() {
                Some(((pid, at), until)) if pid == beat.0 && at <= beat.1 => {
                    until + Duration::from_secs((beat.1 - at).into())
                }
                _ => return false,
            }
        };
        self.heard.set(Some((beat, until)));
        awake <= until
    }

    /// The setpoint now, with the range a write may set: the newest of the
    /// setting's last event (`event`, time and degrees), the worker's reading
    /// and a confirmed write, from this nlclient. None without a worker, or
    /// when the setpoint lies outside the range.
    pub fn setting(&self, event: Option<(u32, u32)>, low: u32, high: u32, now: u32) -> Option<(u32, u32, u32)> {
        self.setting_from(self.worker(now)?, event, low, high, now)
    }

    fn setting_from(
        &self,
        worker: Process,
        event: Option<(u32, u32)>,
        low: u32,
        high: u32,
        now: u32,
    ) -> Option<(u32, u32, u32)> {
        let (low, high) = self.range(low, high)?;
        let read = fs::read(self.file("supply-value")).ok().and_then(|b| decode::<4>(&b)).and_then(|r| {
            let [tag, pid, at, value] = r;
            (tag == TAG_VALUE && pid == worker.pid && value % ONE == 0).then_some((at, value / ONE))
        });
        let written = self.confirmed.filter(|c| c.0 == worker).map(|(_, at, value)| (at, value));
        let mut known: Vec<(u32, u32)> =
            [event, read, written].into_iter().flatten().filter(|&(at, _)| worker.since <= at && at <= now).collect();
        known.sort();
        let &(_, current) = known.last()?;
        (low..=high).contains(&current).then_some((current, low, high))
    }

    /// The last value this nlclient confirmed, unless its setting changed since.
    pub fn last_confirmed(&self, event: Option<(u32, u32)>) -> Option<u32> {
        let (process, at, value) = self.confirmed?;
        if Process::current() != Some(process) {
            return None;
        }
        Some(match event {
            Some((changed, newer)) if changed > at => newer,
            _ => value,
        })
    }

    /// Sends a request for `target`, the setting's last event being `event`
    /// and Pro Setup's range `low`-`high`.
    pub fn submit(
        &mut self,
        event: Option<(u32, u32)>,
        low: u32,
        high: u32,
        target: u32,
        now: u32,
    ) -> Result<(), String> {
        let worker = self.worker(now).ok_or("the thermostat's worker isn't running")?;
        let setting = self.setting_from(worker, event, low, high, now).ok_or("the setpoint or its range is unknown")?;
        self.send(worker, setting, target, now)
    }

    fn send(
        &mut self,
        to: Process,
        (current, low, high): (u32, u32, u32),
        target: u32,
        now: u32,
    ) -> Result<(), String> {
        if target < low || target > high {
            return Err(format!("{target} °C is outside {low}-{high} °C"));
        }
        if self.busy() {
            return Err("an earlier change is unresolved".into());
        }
        if current == target {
            self.status = Status::Unchanged;
            return Ok(());
        }
        let mut token = [0; 4];
        fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut token)).map_err(|e| e.to_string())?;
        let token = u32::from_ne_bytes(token);
        let last = fs::read(self.file("supply-answer")).ok().and_then(|b| decode::<6>(&b));
        if token == 0 || last.is_some_and(|a| a[2] == token) {
            return Err("no usable token, try again".into());
        }
        let expiry = now.checked_add(VALID_FOR).ok_or("clock overflow")?;
        let record = encode(&[TAG_REQUEST, to.pid, token, expiry, low * ONE, high * ONE, current * ONE, target * ONE]);
        // supply-busy first, made only if absent: it is the claim on the
        // one request in flight.
        let mut busy = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.file("supply-busy"))
            .map_err(|e| e.to_string())?;
        if let Err(e) = busy.write_all(&record) {
            drop(busy);
            let _ = fs::remove_file(self.file("supply-busy"));
            return Err(e.to_string());
        }
        let next = self.file("supply-request.new");
        let sent = fs::write(&next, &record).and_then(|()| fs::rename(&next, self.file("supply-request")));
        if let Err(e) = sent {
            let _ = fs::remove_file(next);
            self.status = Status::Blocked;
            return Err(e.to_string());
        }
        self.request = Some(Request { to, token, expected: current, target, expiry, sent: Instant::now() });
        self.status = Status::Sent;
        Ok(())
    }

    /// Takes the answer to the request in flight, if it came.
    pub fn poll(&mut self, now: u32) {
        let running = self.request.as_ref().and_then(|_| Process::current());
        self.answer(running, now);
    }

    fn answer(&mut self, running: Option<Process>, now: u32) {
        let Some(request) = &self.request else {
            if self.status != Status::Unknown && self.exists("supply-busy") {
                self.status = Status::Blocked;
            }
            return;
        };
        let answer = fs::read(self.file("supply-answer")).ok().and_then(|b| decode::<6>(&b));
        let Some(status) = request.outcome(running, now, answer) else { return };
        if status == Status::Confirmed {
            self.confirmed = Some((request.to, now, request.target));
        }
        self.status = status;
        // A known outcome frees the way, once the worker has the request.
        if status != Status::Unknown
            && (self.exists("supply-request") || fs::remove_file(self.file("supply-busy")).is_err())
        {
            self.status = Status::Blocked;
        }
        self.request = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(pid: u32, token: u32, result: u32, before: u32, after: u32) -> [u32; 6] {
        [TAG_ANSWER, pid, token, result, before * ONE, after * ONE]
    }

    #[test]
    fn only_the_matching_answer_from_the_same_process_counts() {
        let to = Process { pid: 30, ticks: 900, since: 2000 };
        let request = Request { to, token: 7, expected: 70, target: 62, expiry: 2100, sent: Instant::now() };
        let at = |a: [u32; 6]| request.outcome(Some(to), 2080, Some(a));
        assert_eq!(at(answer(30, 7, WRITTEN, 70, 62)), Some(Status::Confirmed));
        assert_eq!(at(answer(30, 7, REFUSED, 0, 0)), Some(Status::Refused));
        assert_eq!(at(answer(30, 7, REFUSED, 66, 66)), Some(Status::Refused));
        for wrong in [answer(31, 7, WRITTEN, 70, 62), answer(30, 8, WRITTEN, 70, 62)] {
            assert_eq!(at(wrong), None, "another request's answer");
        }
        for odd in [answer(30, 7, WRITTEN, 69, 62), answer(30, 7, WRITTEN, 70, 61), answer(30, 7, 3, 70, 70)] {
            assert_eq!(at(odd), Some(Status::Unknown));
        }
        assert_eq!(request.outcome(Some(to), 2080, None), None);
        assert_eq!(request.outcome(Some(to), 2106, None), Some(Status::Unknown), "expired");
        assert_eq!(request.outcome(None, 2080, Some(answer(30, 7, WRITTEN, 70, 62))), Some(Status::Unknown));
        let restarted = Process { ticks: 901, ..to };
        assert_eq!(request.outcome(Some(restarted), 2080, Some(answer(30, 7, WRITTEN, 70, 62))), Some(Status::Unknown));
    }

    #[test]
    fn a_heartbeat_seen_fresh_ages_only_while_awake() {
        let live = Live::at("/nonexistent".into(), "/nonexistent".into());
        let start = Instant::now();
        let awake = |s: u64| start + Duration::from_secs(s);
        assert!(!live.recent((30, 1000), 1007, awake(0)), "never seen fresh");
        assert!(live.recent((30, 1000), 1002, awake(0)));
        // Ten minutes asleep, a second awake: the worker has yet to write.
        assert!(live.recent((30, 1000), 1601, awake(1)));
        assert!(live.recent((30, 1000), 1604, awake(4)));
        assert!(!live.recent((30, 1000), 1605, awake(5)), "the worker stopped");
        assert!(live.recent((30, 1606), 1607, awake(6)));
        // Its next, written after the last look and before a sleep.
        assert!(live.recent((30, 1608), 2208, awake(8)));
        assert!(live.recent((30, 1608), 2213, awake(13)));
        assert!(!live.recent((30, 1608), 2214, awake(14)));
        assert!(!live.recent((31, 1610), 2215, awake(15)), "another process's");
        assert!(!live.recent((30, 1610), 1609, awake(15)), "from the future");
    }

    #[test]
    fn one_request_at_a_time_and_none_after_an_unknown_outcome() {
        let dir = std::env::temp_dir().join(format!("nestlocal-supply-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut live = Live::at(dir.clone(), dir.join("limits"));
        let to = Process { pid: 30, ticks: 900, since: 2000 };
        let read = |name: &str| decode::<8>(&fs::read(dir.join(name)).unwrap()).unwrap();

        assert!(live.send(to, (70, 45, 80), 81, 2010).is_err(), "out of range");
        live.send(to, (70, 45, 80), 70, 2010).unwrap();
        assert_eq!(live.status, Status::Unchanged);
        assert!(!live.busy());

        live.send(to, (70, 45, 80), 62, 2010).unwrap();
        let request = read("supply-request");
        let token = request[2];
        assert_eq!(request, [TAG_REQUEST, 30, token, 2040, 45 * ONE, 80 * ONE, 70 * ONE, 62 * ONE]);
        assert_eq!(read("supply-busy"), request);
        assert!(live.busy() && live.send(to, (70, 45, 80), 60, 2011).is_err());

        // The worker takes it and answers.
        fs::rename(dir.join("supply-request"), dir.join("supply-taken")).unwrap();
        live.answer(Some(to), 2012);
        assert_eq!(live.status, Status::Sent);
        fs::write(dir.join("supply-answer"), encode(&answer(30, token, WRITTEN, 70, 62))).unwrap();
        live.answer(Some(to), 2013);
        assert_eq!(live.status, Status::Confirmed);
        assert_eq!(live.confirmed, Some((to, 2013, 62)));
        assert!(!live.busy());

        // No answer: unknown, and the next waits for someone to look.
        live.send(to, (62, 45, 80), 58, 2020).unwrap();
        fs::rename(dir.join("supply-request"), dir.join("supply-taken")).unwrap();
        live.answer(Some(to), 2056);
        assert_eq!(live.status, Status::Unknown);
        assert!(live.busy() && live.send(to, (62, 45, 80), 58, 2060).is_err());
        live.answer(Some(to), 2061);
        assert_eq!(live.status, Status::Unknown);
        fs::remove_dir_all(dir).unwrap();
    }
}
