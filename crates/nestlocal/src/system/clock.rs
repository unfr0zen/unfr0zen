//! The unit's clock. nlclient sets it from the cloud's X-nl-service-timestamp
//! (cloud/), which nestlocal takes from that same clock: on a unit with no
//! ntpd, nothing else would ever set it (it boots in 2000). So nestlocal sets
//! the clock when it is off, from an NTP server (SNTP, RFC 4330) or, on a
//! network with no way out to one, from Home Assistant over MQTT
//! (Bridge::ask_time). On a unit whose ntpd keeps the time, the clock is never
//! off by enough to touch.
//!
//! The time zone is nlclient's: it copies /usr/share/zoneinfo/<zone> to
//! /nestlabs/etc/user/localtime (nlSetTimeZoneFile) and keeps the name as
//! its time_zone_file setting, taking the zone from the weather answer's
//! location.timezone_long (weather::Outdoor::set_zone). It asks for the
//! weather at start and then every 65 minutes: apply_zones restarts it to
//! take a new zone at once.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;

use crate::logf;
use crate::matter::timer::since_boot;

/// Set the clock when it is off by more.
pub const SKEW: Duration = Duration::from_secs(2);
/// Until the first answer.
pub const RETRY: Duration = Duration::from_secs(60);
/// After it, the time asleep counted.
pub const RECHECK: Duration = Duration::from_secs(6 * 3600);
/// How often a wait that counts the time asleep looks, in time awake.
const STEP: Duration = Duration::from_secs(60);
/// Home Assistant's answer is late after this.
pub const ANSWER: Duration = Duration::from_secs(5);
/// 1900-01-01 to 1970-01-01, in seconds.
const NTP_EPOCH: u64 = 2_208_988_800;

/// host or host:port, as net.JoinHostPort would complete it.
fn with_port(server: &str) -> String {
    let has_port = match server.strip_prefix('[') {
        Some(rest) => rest.contains("]:"),
        None => server.matches(':').count() == 1,
    };
    match (has_port, server.contains(':')) {
        (true, _) => server.into(),
        (false, true) => format!("[{server}]:123"),
        (false, false) => format!("{server}:123"),
    }
}

/// How long an NTP server has to answer.
const SERVER_ANSWER: Duration = Duration::from_secs(5);

/// Asks server (host or host:port) for the time.
pub async fn sntp(server: &str) -> std::io::Result<SystemTime> {
    sntp_within(server, SERVER_ANSWER).await
}

async fn sntp_within(server: &str, answer: Duration) -> std::io::Result<SystemTime> {
    let server = with_port(server);
    let addr = tokio::net::lookup_host(&server)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::other(format!("{server}: no address")))?;
    let socket = UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).await?;
    socket.connect(addr).await?;
    let mut request = [0u8; 48];
    request[0] = 0x23; // version 4, client

    // The round trip on the monotonic clock: the wall clock may be slewed
    // or stepped while the answer is on its way.
    let sent = Instant::now();
    socket.send(&request).await?;
    let mut response = [0u8; 48];
    let n = tokio::time::timeout(answer, socket.recv(&mut response))
        .await
        .map_err(|_| std::io::Error::other(format!("{server}: no answer")))??;
    let rtt = sent.elapsed();
    if n < 48 || response[0] & 7 != 4 || response[1] == 0 {
        return Err(std::io::Error::other(format!("{server}: not a server answer")));
    }
    let seconds = u64::from(u32::from_be_bytes(response[40..44].try_into().unwrap()));
    let fraction = u64::from(u32::from_be_bytes(response[44..48].try_into().unwrap()));
    // RFC 4330's eras: with the top bit set, 1968-2036; clear, 2036-2104.
    // Zero is no time at all.
    let seconds = match seconds {
        0 => None,
        s if s & 0x8000_0000 != 0 => s.checked_sub(NTP_EPOCH),
        s => Some(s + (1 << 32) - NTP_EPOCH),
    }
    .ok_or_else(|| std::io::Error::other(format!("{server}: not a server answer")))?;
    let nanos = ((fraction * 1_000_000_000) >> 32) as u32;
    Ok(UNIX_EPOCH + Duration::new(seconds, nanos) + rtt / 2)
}

/// Sets the clock from server now and then, for good.
pub async fn keep_clock(server: String) {
    let mut failed = false;
    loop {
        crate::system::network::up().await;
        match sntp(&server).await {
            Ok(t) => {
                failed = false;
                set_clock(t, &server);
                let due = since_boot() + RECHECK;
                while since_boot() < due {
                    tokio::time::sleep(STEP).await;
                }
            }
            Err(e) => {
                if !failed {
                    logf!("clock: {e} (retrying every {})", crate::system::logger::duration(RETRY));
                }
                failed = true;
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// How far t is ahead of now, negative when behind, in seconds.
fn offset(t: SystemTime) -> f64 {
    match t.duration_since(SystemTime::now()) {
        Ok(ahead) => ahead.as_secs_f64(),
        Err(behind) => -behind.duration().as_secs_f64(),
    }
}

/// Takes the answer to a request for the time made at `asked` (wall clock):
/// `t` as of the answer's sending, from `from`. False when it took too long
/// to trust.
pub fn answer(asked: SystemTime, t: SystemTime, from: &str) -> bool {
    let Ok(rtt) = SystemTime::now().duration_since(asked) else {
        return false;
    };
    if rtt > ANSWER {
        return false;
    }
    set_clock(t + rtt / 2, from);
    true
}

/// The unit's zone files.
pub const ZONEINFO: &str = "/usr/share/zoneinfo";

/// How long the zone stays unchanged before nlclient is restarted to take
/// it, so that zones set one after another restart it once.
const ZONE_SETTLE: Duration = Duration::from_secs(5);

/// How often a zone change waiting for an update to install looks again.
const INSTALL_CHECK: Duration = Duration::from_secs(10);
/// How many times monit is asked, a second apart: it refuses an action while
/// it is still processing the previous one.
const MONIT_TRIES: usize = 30;

/// Has nlclient take each new zone at once: restarts it (monit starts it
/// again, and it asks for the weather at start) when its time_zone_file
/// setting is not the zone. Never during its setup screens, which a
/// restart would start over, nor while `installing` an update, which keeps
/// nlclient stopped (a gen 1 or gen 2 has no memory for both), and once per
/// zone, so a zone it does not take does not restart it again and again.
/// The unit stays awake for a change until it is done (Outdoor::zone_pending).
pub async fn apply_zones(
    outdoor: Arc<crate::cloud::weather::Outdoor>,
    settings: PathBuf,
    installing: impl Fn() -> bool,
) {
    let mut restarted_for: Option<String> = None;
    loop {
        outdoor.zone_changed().await;
        tokio::time::sleep(ZONE_SETTLE).await;
        while installing() {
            tokio::time::sleep(INSTALL_CHECK).await;
        }
        // A change from here on wakes the loop again, and keeps the unit up.
        outdoor.zone_applied();
        let Some(zone) = outdoor.zone() else {
            continue;
        };
        let Ok(b) = std::fs::read(&settings) else {
            continue;
        };
        if restarted_for.as_deref() == Some(zone.as_str()) || !takes_restart(&b, &zone) {
            continue;
        }
        logf!("time zone {zone}: restarting nlclient to take it");
        if restart_nlclient().await {
            restarted_for = Some(zone);
        } else {
            logf!("time zone {zone}: monit did not restart nlclient; it takes the zone at its next weather fetch");
        }
    }
}

async fn restart_nlclient() -> bool {
    monit_nlclient("restart").await
}

/// Asks monit to start, stop or restart nlclient until it takes the action.
pub async fn monit_nlclient(action: &str) -> bool {
    for _ in 0..MONIT_TRIES {
        match std::process::Command::new("monit").args([action, "nlclient"]).status() {
            Ok(status) if status.success() => return true,
            Ok(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            Err(e) => {
                logf!("monit: {e}");
                return false;
            }
        }
    }
    false
}

/// Whether nlclient, with settings, takes zone by a restart: set up, and
/// in another zone.
fn takes_restart(settings: &[u8], zone: &str) -> bool {
    use crate::nlclient::nlsettings::value;
    value(settings, "startup_sequence_completed") == Some(b"1")
        && value(settings, "time_zone_file") != Some(zone.as_bytes())
}

/// Whether zone ("Europe/London") names a zone file in dir: a relative
/// path of plain names, nothing nlclient's copy could take from elsewhere.
pub fn zone_known(dir: &Path, zone: &str) -> bool {
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '.'))
    };
    zone.split('/').all(plain) && dir.join(zone).is_file()
}

/// The zone in dir that keeps offset (local minus UTC, seconds) all year,
/// as Zigbee's Time cluster gives an offset and no zone: one under Etc if
/// there is one, else the first by name.
pub fn offset_zone(dir: &Path, offset: i64) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(path),
                Ok(t) if t.is_file() && std::fs::read(&path).ok().and_then(|b| fixed_offset(&b)) == Some(offset) => {
                    found.extend(path.strip_prefix(dir).ok().and_then(Path::to_str).map(String::from));
                }
                _ => {}
            }
        }
    }
    found.into_iter().min_by_key(|zone| (!zone.starts_with("Etc/"), zone.clone()))
}

/// The offset from UTC, in seconds, of a zone file whose rule for times
/// past its table (the POSIX TZ string ending a TZif file, RFC 8536) has
/// no daylight saving time.
fn fixed_offset(file: &[u8]) -> Option<i64> {
    rule_offset(file).filter(|&(_, dst)| !dst).map(|(offset, _)| offset)
}

/// The standard time's offset from UTC, in seconds, of the zone file at
/// path, from the rule for times past its table.
pub fn standard_offset(path: &Path) -> Option<i64> {
    rule_offset(&std::fs::read(path).ok()?).map(|(offset, _)| offset)
}

/// The standard time's offset from UTC in a zone file's rule for times past
/// its table, and whether the rule has daylight saving time too.
fn rule_offset(file: &[u8]) -> Option<(i64, bool)> {
    if !file.starts_with(b"TZif") {
        return None;
    }
    let footer = file.strip_suffix(b"\n")?;
    let rule = std::str::from_utf8(&footer[footer.iter().rposition(|&c| c == b'\n')? + 1..]).ok()?;
    // The standard time's name: <+0530> or letters.
    let rest = match rule.strip_prefix('<') {
        Some(quoted) => &quoted[quoted.find('>')? + 1..],
        None => rule.trim_start_matches(|c: char| c.is_ascii_alphabetic()),
    };
    if rest.len() == rule.len() {
        return None;
    }
    // Hours west of UTC, [+-]hh[:mm[:ss]]; the DST rule, if any, follows.
    let (west, rest) = match rest.as_bytes().first()? {
        b'-' => (false, &rest[1..]),
        b'+' => (true, &rest[1..]),
        _ => (true, rest),
    };
    let end = rest.find(|c: char| !c.is_ascii_digit() && c != ':').unwrap_or(rest.len());
    let mut seconds = 0;
    for (i, part) in rest[..end].split(':').enumerate() {
        if i > 2 || part.is_empty() {
            return None;
        }
        seconds += part.parse::<i64>().ok()? * [3600, 60, 1][i];
    }
    Some((if west { -seconds } else { seconds }, end < rest.len()))
}

/// When the time last came, in milliseconds since boot.
static TOLD: AtomicU64 = AtomicU64::new(0);

/// When the time last came, whoever gave it, since boot.
pub fn told() -> Duration {
    Duration::from_millis(TOLD.load(Ordering::Relaxed))
}

/// Sets the clock to t if it is off.
pub fn set_clock(t: SystemTime, from: &str) {
    let told = || TOLD.store(since_boot().as_millis() as u64, Ordering::Relaxed);
    let off = offset(t);
    if off.abs() <= SKEW.as_secs_f64() {
        return told();
    }
    let since = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let when = chrono::DateTime::from_timestamp(since.as_secs() as i64, since.subsec_nanos())
        .map_or_else(String::new, |d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string());
    let tv = libc::timeval { tv_sec: since.as_secs() as _, tv_usec: since.subsec_micros() as _ };
    // SAFETY: settimeofday reads tv only; no timezone is passed.
    if unsafe { libc::settimeofday(&tv, std::ptr::null()) } != 0 {
        return logf!("clock: setting it to {when} from {from}: {}", std::io::Error::last_os_error());
    }
    told();
    let sign = if off < 0.0 { "-" } else { "" };
    logf!(
        "clock: set to {when} from {from} (was off by {sign}{})",
        crate::system::logger::duration(Duration::from_secs(off.abs().round() as u64))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loopback server's answer, given time: a host firewall (LuLu on
    /// macOS) can hold a process's first datagram while it checks the test
    /// binary's signature, seconds for one this size.
    async fn sntp(server: &str) -> std::io::Result<SystemTime> {
        sntp_within(server, Duration::from_secs(60)).await
    }

    #[tokio::test]
    async fn sntp_answer() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let want = UNIX_EPOCH + Duration::new(1_790_978_400, 500_000_000); // 2026-10-02 22:00:00.5 UTC
        tokio::spawn(async move {
            let mut request = [0u8; 48];
            let (_, from) = server.recv_from(&mut request).await.unwrap();
            assert_eq!(request[0], 0x23);
            let mut response = [0u8; 48];
            response[0] = 0x24; // version 4, server
            response[1] = 2; // stratum 2
            response[40..44].copy_from_slice(&((1_790_978_400 + NTP_EPOCH) as u32).to_be_bytes());
            response[44..48].copy_from_slice(&(1u32 << 31).to_be_bytes()); // half a second
            server.send_to(&response, from).await.unwrap();
        });
        let started = std::time::Instant::now();
        let got = sntp(&addr.to_string()).await.unwrap();
        let elapsed = started.elapsed();
        let d = got.duration_since(want).expect("plus half the round trip, not less");
        assert!(d * 2 <= elapsed, "got {d:?} after the server's time, more than half the {elapsed:?} exchange");
    }

    /// Asks a loopback server that answers with response.
    async fn ask(response: Vec<u8>) -> std::io::Result<SystemTime> {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut request = [0u8; 48];
            let (_, from) = server.recv_from(&mut request).await.unwrap();
            server.send_to(&response, from).await.unwrap();
        });
        sntp(&addr.to_string()).await
    }

    #[tokio::test]
    async fn sntp_refuses_what_is_no_server_answer() {
        let answer = |mode: u8, stratum: u8, seconds: u32| {
            let mut r = vec![0u8; 48];
            r[0] = 0x20 | mode;
            r[1] = stratum;
            r[40..44].copy_from_slice(&seconds.to_be_bytes());
            r
        };
        let now = (1_790_978_400 + NTP_EPOCH) as u32;
        assert!(ask(answer(4, 2, now)).await.is_ok());
        for (why, response) in [
            ("a client's packet", answer(3, 2, now)),
            ("a kiss-o'-death (stratum 0)", answer(4, 0, now)),
            ("a time before 1970", answer(4, 2, 0x8000_0000)), // 1968
            ("no time at all", answer(4, 2, 0)),
            ("a short packet", answer(4, 2, now)[..47].to_vec()),
        ] {
            let e = ask(response).await.expect_err(why);
            assert!(e.to_string().ends_with("not a server answer"), "{why}: {e}");
        }
    }

    #[tokio::test]
    async fn sntp_after_the_2036_era_rollover() {
        let unix = 2_114_380_800u64; // 2037-01-01 00:00:00 UTC
        let mut r = vec![0u8; 48];
        r[0] = 0x24;
        r[1] = 2;
        r[40..44].copy_from_slice(&((unix + NTP_EPOCH) as u32).to_be_bytes()); // NTP era 1
        let started = std::time::Instant::now();
        let got = ask(r).await.unwrap().duration_since(UNIX_EPOCH).unwrap();
        let elapsed = started.elapsed();
        // Plus half the round trip, as sntp adds.
        let d = got.checked_sub(Duration::from_secs(unix)).unwrap_or_else(|| panic!("{got:?} is before {unix} s"));
        assert!(d * 2 <= elapsed, "got {got:?}, more than half the {elapsed:?} exchange after {unix} s");
    }

    #[test]
    fn offsets_ahead_and_behind() {
        let ahead = offset(SystemTime::now() + Duration::from_secs(100));
        let behind = offset(SystemTime::now() - Duration::from_secs(100));
        assert!((99.0..=100.0).contains(&ahead) && (-101.0..=-99.0).contains(&behind), "{ahead} {behind}");
    }

    #[test]
    fn nlclient_restarts_for_a_zone_only_once_set_up_and_in_another() {
        let settings = |done: &str, zone: Option<&str>| {
            let zone = zone.map_or(String::new(), |z| format!("  <s key=\"time_zone_file\" value=\"{z}\"/>\n"));
            format!("<settings>\n  <s key=\"startup_sequence_completed\" value=\"{done}\"/>\n{zone}</settings>\n")
        };
        let restarts = |b: String| takes_restart(b.as_bytes(), "America/New_York");
        assert!(restarts(settings("1", Some("America/Los_Angeles"))));
        assert!(restarts(settings("1", None)), "no zone yet");
        assert!(!restarts(settings("1", Some("America/New_York"))), "already in it");
        assert!(!restarts(settings("0", Some("America/Los_Angeles"))), "in its setup screens");
        assert!(!restarts("<settings/>".into()), "never set up");
    }

    #[test]
    fn zone_files_with_no_dst_give_their_offset() {
        let tzif = |rule: &str| format!("TZif2...\n{rule}\n").into_bytes();
        assert_eq!(fixed_offset(&tzif("IST-5:30")), Some(19_800));
        assert_eq!(fixed_offset(&tzif("<+0545>-5:45")), Some(20_700));
        assert_eq!(fixed_offset(&tzif("<-0930>9:30")), Some(-34_200));
        assert_eq!(fixed_offset(&tzif("<+01>-1")), Some(3600));
        assert_eq!(fixed_offset(&tzif("UTC0")), Some(0));
        assert_eq!(fixed_offset(&tzif("EST+5")), Some(-18_000));
        for rule in ["GMT0BST,M3.5.0/1,M10.5.0", "EST5EDT", "<+1245>-12:45<+1345>,M9.5.0/2:45,M4.1.0/3:45", "", "5"] {
            assert_eq!(fixed_offset(&tzif(rule)), None, "{rule:?}");
        }
        assert_eq!(fixed_offset(b"IST-5:30\n"), None, "not a zone file");
        // With DST, the standard time's offset.
        let standard = |rule: &str| rule_offset(&tzif(rule)).map(|(offset, _)| offset);
        assert_eq!(standard("GMT0BST,M3.5.0/1,M10.5.0"), Some(0));
        assert_eq!(standard("EST5EDT,M3.2.0,M11.1.0"), Some(-18_000));
        assert_eq!(standard("<+1245>-12:45<+1345>,M9.5.0/2:45,M4.1.0/3:45"), Some(45_900));
        assert_eq!(standard("IST-5:30"), Some(19_800));
        assert_eq!(standard("5"), None);
    }

    #[test]
    fn offsets_get_a_zone_that_keeps_them_all_year_etc_first() {
        let dir = std::env::temp_dir().join(format!("nestlocal-offset-zones-{}", std::process::id()));
        for (zone, rule) in [
            ("Africa/Lagos", "WAT-1"),
            ("Etc/GMT-1", "<+01>-1"),
            ("Europe/Paris", "CET-1CEST,M3.5.0,M10.5.0/3"),
            ("Asia/Kolkata", "IST-5:30"),
            ("Asia/Colombo", "<+0530>-5:30"),
        ] {
            let path = dir.join(zone);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("TZif2\n{rule}\n")).unwrap();
        }
        assert_eq!(offset_zone(&dir, 3600).as_deref(), Some("Etc/GMT-1"));
        assert_eq!(offset_zone(&dir, 19_800).as_deref(), Some("Asia/Colombo"));
        assert_eq!(offset_zone(&dir, 7200), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn servers_get_ntps_port() {
        assert_eq!(with_port("pool.ntp.org"), "pool.ntp.org:123");
        assert_eq!(with_port("10.0.0.2:1123"), "10.0.0.2:1123");
        assert_eq!(with_port("fd00::2"), "[fd00::2]:123");
        assert_eq!(with_port("[fd00::2]:124"), "[fd00::2]:124");
    }
}
