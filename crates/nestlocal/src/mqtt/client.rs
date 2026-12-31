//! A small MQTT 5 client that falls back to 3.1.1: what the bridge needs
//! and nothing more. One connection with a retained will, QoS 0 and 1
//! publishes, QoS 1 subscriptions, a keepalive ping, and a reconnect every
//! 10 s while the broker cannot be reached. A broker that refuses MQTT 5,
//! or hangs up before its CONNACK, is dialled again at once with 3.1.1,
//! kept for as long as nestlocal runs. The unit sleeps, and the ping timer and TCP's
//! retransmissions stop with it, so a broker that dropped the connection
//! while the unit slept is found out on a wake (woke): by the wall clock, or
//! by a ping the unit stays awake for. A wake while disconnected dials at
//! once. Publishes made while disconnected are dropped: on each connection
//! the bridge publishes its whole state again.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};

use crate::logf;

/// The broker drops the connection after 1.5 times this without a packet.
/// The unit sleeps (system/wake.rs) and the ping timer stops with it, so the broker
/// must wait out a sleep. Left alone, a sleeping unit wakes about every 30
/// minutes; the 90-minute cutoff leaves room for a wake that comes late or
/// sends nothing.
pub const KEEPALIVE: Duration = Duration::from_secs(60 * 60);
/// A wake pings when nothing went to the broker for this long, so each
/// wake of a unit left alone tells the broker it is there.
const WAKE_PING: Duration = Duration::from_secs(10 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// SUBACK's control packet type, the high nibble of its fixed header.
const SUBACK: u8 = 9;
/// DISCONNECT's control packet type: an MQTT 5 broker ending the session.
const DISCONNECT: u8 = 14;
/// The lowest SUBACK return code for a filter the broker refused (MQTT
/// 3.1.1, 3.9.3; MQTT 5, 3.9.3).
const SUBSCRIPTION_REFUSED: u8 = 0x80;
/// The largest packet taken from the broker, far above any command or
/// weather reading. An MQTT 5 broker is told and drops a bigger message;
/// from a 3.1.1 broker one ends the session before it is buffered.
const MAX_PACKET: usize = 256 << 10;
/// How long an MQTT 5 broker keeps the session (the subscriptions and the
/// QoS 1 commands queued meanwhile) once the connection is gone. A unit
/// left alone wakes about every 30 minutes and dials again; commands older
/// than this are dropped rather than applied late.
const SESSION_EXPIRY: Duration = KEEPALIVE;
/// How long an MQTT 5 broker waits after the connection is gone before it
/// publishes the will: a reconnect within it leaves the unit online.
const WILL_DELAY: Duration = Duration::from_secs(60);
// The MQTT 5 properties this client sends or reads (MQTT 5, 2.2.2.2).
const SESSION_EXPIRY_INTERVAL: u8 = 0x11;
const SERVER_KEEP_ALIVE: u8 = 0x13;
const WILL_DELAY_INTERVAL: u8 = 0x18;
const REASON_STRING: u8 = 0x1F;
const MAXIMUM_PACKET_SIZE: u8 = 0x27;
const RETRY: Duration = Duration::from_secs(10);
/// A ping sent on a wake and still unanswered after this long awake means
/// the connection is gone: the unit stays awake for the answer, which takes
/// milliseconds, or longer behind a retransmission.
const PING_ANSWER: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// What a connection calls back into.
pub trait Handler: Send + Sync + 'static {
    /// Connected (again): subscribe and publish the state.
    fn connected(&self);
    /// A message on a subscribed topic; `retained` when it is the broker's
    /// stored copy, sent on subscribing rather than published now.
    fn message(&self, topic: &str, payload: &[u8], retained: bool);
}

/// A broker URL: tcp:// or mqtt:// in the clear, ssl://, tls:// or
/// mqtts:// over TLS.
#[derive(Clone, Debug, PartialEq)]
pub struct Broker {
    pub url: String,
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

impl Broker {
    pub fn parse(url: &str) -> Result<Broker, String> {
        let (scheme, rest) = url.split_once("://").ok_or_else(|| format!("{url}: expected scheme://host:port"))?;
        let tls = match scheme {
            "tcp" | "mqtt" => false,
            "ssl" | "tls" | "mqtts" => true,
            _ => return Err(format!("{url}: unsupported scheme {scheme}")),
        };
        let rest = rest.trim_end_matches('/');
        let (host, port) = match rest.strip_prefix('[') {
            Some(v6) => {
                let (host, port) = v6.split_once("]:").ok_or_else(|| format!("{url}: missing port"))?;
                (host, port)
            }
            None => rest.rsplit_once(':').ok_or_else(|| format!("{url}: missing port"))?,
        };
        let port = port.parse().map_err(|_| format!("{url}: bad port {port}"))?;
        Ok(Broker { url: url.into(), tls, host: host.into(), port })
    }
}

pub struct Options {
    pub client_id: String,
    pub user: Option<String>,
    pub password: String,
    /// Topic and payload, sent retained at QoS 1.
    pub will: (String, Vec<u8>),
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

enum Request {
    Publish {
        topic: String,
        payload: Vec<u8>,
        qos: u8,
        retain: bool,
    },
    Subscribe {
        filter: String,
    },
    Ping,
    /// End the session and dial again at once.
    Redial(&'static str),
}

/// Publishes and subscribes through the connection's task.
#[derive(Clone)]
pub struct Client {
    tx: mpsc::Sender<Request>,
    connected: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
    heard: Arc<AtomicU64>,
    pinged: Arc<AtomicU64>,
    awake: Arc<AtomicBool>,
    dial_now: Arc<Notify>,
    stats: Arc<Stats>,
}

/// What the connection has been through since nestlocal started, for the
/// diagnostic entities.
#[derive(Default)]
struct Stats {
    connects: AtomicU64,
    /// Why the last session ended, or the last dial failed.
    last_end: std::sync::Mutex<Option<String>>,
}

pub struct Connection {
    broker: Broker,
    options: Options,
    rx: mpsc::Receiver<Request>,
    connected: Arc<AtomicBool>,
    /// When the last packet went to the broker, in Unix seconds: the wall
    /// clock, which keeps counting while the unit sleeps.
    sent: Arc<AtomicU64>,
    /// When the last packet came from the broker, in Unix seconds.
    heard: Arc<AtomicU64>,
    /// When a ping from woke went out, in Unix seconds, until a packet comes
    /// back; 0 when none is outstanding.
    pinged: Arc<AtomicU64>,
    /// The connection needs the unit awake: a ping from woke awaits its
    /// answer, a dial is under way, or a session just ended and is dialled
    /// again after RETRY. Each is bounded, so a broker that stays away only
    /// costs a dial on each wake.
    awake: Arc<AtomicBool>,
    /// A wake while disconnected: dial without waiting out RETRY.
    dial_now: Arc<Notify>,
    stats: Arc<Stats>,
    /// The session ended on a Redial: no RETRY wait.
    redial: bool,
    /// Dials with MQTT 5; false once the broker refused it.
    v5: bool,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Client {
    pub fn new(broker: Broker, options: Options) -> (Client, Connection) {
        // Room for a whole announcement, some forty discovery configs.
        let (tx, rx) = mpsc::channel(512);
        let connected = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU64::new(0));
        let heard = Arc::new(AtomicU64::new(0));
        let pinged = Arc::new(AtomicU64::new(0));
        let awake = Arc::new(AtomicBool::new(false));
        let dial_now = Arc::new(Notify::new());
        let stats = Arc::new(Stats::default());
        (
            Client {
                tx,
                connected: connected.clone(),
                sent: sent.clone(),
                heard: heard.clone(),
                pinged: pinged.clone(),
                awake: awake.clone(),
                dial_now: dial_now.clone(),
                stats: stats.clone(),
            },
            Connection {
                broker,
                options,
                rx,
                connected,
                sent,
                heard,
                pinged,
                awake,
                dial_now,
                stats,
                redial: false,
                v5: true,
            },
        )
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// A client whose publishes queue as a connected one's do, never sent.
    #[cfg(test)]
    pub fn connected_for_tests() -> (Client, Connection) {
        let options = Options {
            client_id: "nestlocal-S".into(),
            user: None,
            password: String::new(),
            will: ("nestlocal/S/availability".into(), b"offline".to_vec()),
            tls: None,
        };
        let (client, connection) = Client::new(Broker::parse("tcp://127.0.0.1:1").unwrap(), options);
        client.connected.store(true, Ordering::Relaxed);
        (client, connection)
    }

    /// The topics of the publishes queued so far, taken off the queue.
    #[cfg(test)]
    pub fn queued_publishes(connection: &mut Connection) -> Vec<(String, Vec<u8>)> {
        std::iter::from_fn(|| connection.rx.try_recv().ok())
            .filter_map(|r| match r {
                Request::Publish { topic, payload, .. } => Some((topic, payload)),
                _ => None,
            })
            .collect()
    }

    /// Whether the connection needs the unit awake for now (system/wake.rs).
    pub fn holds_awake(&self) -> bool {
        self.awake.load(Ordering::Relaxed)
    }

    /// Connections made again since nestlocal started, and why the last
    /// session ended or dial failed.
    pub fn diagnostics(&self) -> (u64, Option<String>) {
        let connects = self.stats.connects.load(Ordering::Relaxed);
        (connects.saturating_sub(1), self.stats.last_end.lock().unwrap().clone())
    }

    /// Queues a publish; false if it was not, while disconnected or with the
    /// queue full.
    pub fn publish(&self, topic: &str, payload: &[u8], qos: u8, retain: bool) -> bool {
        self.is_connected()
            && self
                .tx
                .try_send(Request::Publish { topic: topic.into(), payload: payload.to_vec(), qos, retain })
                .is_ok()
    }

    /// How long since the last packet to the broker, by the wall clock.
    pub fn idle(&self) -> Duration {
        Duration::from_secs(unix_now().saturating_sub(self.sent.load(Ordering::Relaxed)))
    }

    pub fn subscribe(&self, filter: &str) {
        let _ = self.tx.try_send(Request::Subscribe { filter: filter.into() });
    }

    /// The unit woke. Dials at once while disconnected, and again when the
    /// broker has surely dropped the connection (nothing sent for 1.5
    /// keepalives). Pings when nothing went to the broker for WAKE_PING,
    /// which is what its keepalive counts, or nothing came from it for half
    /// a keepalive: the session then holds the unit awake for the answer,
    /// and dials again if none comes within PING_ANSWER.
    pub fn woke(&self) {
        if !self.is_connected() {
            self.dial_now.notify_one();
            return;
        }
        let unheard = unix_now().saturating_sub(self.heard.load(Ordering::Relaxed));
        if self.idle() > KEEPALIVE * 3 / 2 {
            let _ = self.tx.try_send(Request::Redial("nothing sent for 1.5 keepalives"));
        } else if self.pinged.load(Ordering::Relaxed) == 0
            && (self.idle() > WAKE_PING || unheard > KEEPALIVE.as_secs() / 2)
        {
            let _ = self.tx.try_send(Request::Ping);
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Connection {
    #[cfg(test)]
    pub fn queued_publish(&mut self, name: &str) -> Option<(Vec<u8>, u8, bool)> {
        while let Ok(request) = self.rx.try_recv() {
            if let Request::Publish { topic, payload, qos, retain } = request {
                if topic == name {
                    return Some((payload, qos, retain));
                }
            }
        }
        None
    }

    /// Keeps a connection to the broker, for good.
    pub async fn run(self, handler: Arc<impl Handler>) {
        self.run_over(crate::system::network::up, handler).await
    }

    /// `network` returns once there is one to dial over.
    async fn run_over<F: Future<Output = ()>>(mut self, network: impl Fn() -> F, handler: Arc<impl Handler>) {
        let mut last_error = String::new();
        let mut logged = Instant::now();
        loop {
            // Without a network the unit sleeps: it may be gone for good.
            self.awake.store(false, Ordering::Relaxed);
            network().await;
            self.awake.store(true, Ordering::Relaxed);
            let result = self.session(&*handler).await;
            // A session that was up holds the unit awake through the retry
            // that follows; a dial that failed lets it sleep until a wake.
            let was_up = self.connected.load(Ordering::Relaxed);
            self.awake.store(was_up, Ordering::Relaxed);
            if let Err(e) = result {
                // Once per streak of the same failure, and every 10 minutes.
                let e = e.to_string();
                *self.stats.last_end.lock().unwrap() = Some(e.clone());
                if e != last_error || logged.elapsed() >= Duration::from_secs(600) {
                    logf!("mqtt: {}: {e}", self.broker.url);
                    last_error = e;
                    logged = Instant::now();
                }
            }
            self.connected.store(false, Ordering::Relaxed);
            self.pinged.store(0, Ordering::Relaxed);
            while self.rx.try_recv().is_ok() {}
            if !std::mem::take(&mut self.redial) {
                tokio::select! {
                    _ = tokio::time::sleep(RETRY) => {}
                    _ = self.dial_now.notified() => {}
                }
            }
        }
    }

    async fn connect(&self) -> std::io::Result<Box<dyn Stream>> {
        if self.broker.tls && self.options.tls.is_none() {
            return Err(std::io::Error::other("TLS broker, but no TLS configuration"));
        }
        let tcp =
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((self.broker.host.as_str(), self.broker.port)))
                .await
                .map_err(|_| std::io::Error::other("connect timed out"))??;
        tcp.set_nodelay(true)?;
        let Some(tls) = &self.options.tls else {
            return Ok(Box::new(tcp));
        };
        let name = rustls::pki_types::ServerName::try_from(self.broker.host.clone()).map_err(std::io::Error::other)?;
        let handshake = tokio_rustls::TlsConnector::from(tls.clone()).connect(name, tcp);
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
            .await
            .map_err(|_| std::io::Error::other("TLS handshake timed out"))??;
        Ok(Box::new(tls))
    }

    async fn session(&mut self, handler: &impl Handler) -> std::io::Result<()> {
        let stream = self.connect().await?;
        let (mut rd, mut wr) = tokio::io::split(stream);
        let v5 = self.v5;
        wr.write_all(&connect_packet(&self.options, v5)).await?;
        self.sent.store(unix_now(), Ordering::Relaxed);
        let mut buf = BytesMut::with_capacity(4096);
        let connack = tokio::time::timeout(CONNECT_TIMEOUT, next_packet(&mut rd, &mut buf))
            .await
            .map_err(|_| std::io::Error::other("no CONNACK"))?;
        let connack = match connack {
            Err(_) if v5 => return Err(self.fall_back()),
            connack => connack?,
        };
        let keepalive = match connack {
            // A 3.1.1 broker answers MQTT 5 with its return code 1.
            (0x20, body) if v5 && body.len() >= 2 && matches!(body[1], 1 | 0x84) => return Err(self.fall_back()),
            (0x20, body) if v5 && body.len() >= 2 => {
                let props = properties(&body[2..]).ok_or_else(|| std::io::Error::other("malformed CONNACK"))?.0;
                if body[1] != 0 {
                    return Err(std::io::Error::other(format!("refused: {}", explain(body[1], &props))));
                }
                server_keepalive(&props)
            }
            (0x20, body) if body.len() >= 2 && body[1] == 0 => KEEPALIVE,
            (0x20, body) if body.len() >= 2 => {
                return Err(std::io::Error::other(format!("refused: {}", reason(body[1]))))
            }
            _ => return Err(std::io::Error::other("expected CONNACK")),
        };
        if keepalive < KEEPALIVE {
            logf!("mqtt: {}: the broker wants a ping every {} s", self.broker.url, keepalive.as_secs());
        }
        self.heard.store(unix_now(), Ordering::Relaxed);
        self.connected.store(true, Ordering::Relaxed);
        self.awake.store(false, Ordering::Relaxed);
        self.stats.connects.fetch_add(1, Ordering::Relaxed);
        handler.connected();

        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + keepalive, keepalive);
        let mut awaiting_pong = false;
        // The filter each outstanding SUBSCRIBE asked for, by packet id, so a refusal names it.
        // Emptied as the SUBACKs arrive; the bridge subscribes a handful of times per session.
        let mut subscribing: Vec<(u16, String)> = Vec::new();
        // A ping from woke's answer is due by then, the unit held awake for it.
        let mut answer_due: Option<tokio::time::Instant> = None;
        let mut next_id: u16 = 0;
        // Packets read with the CONNACK, handled before the next read.
        let mut read_ahead = !buf.is_empty();
        loop {
            tokio::select! {
                Some(request) = self.rx.recv() => {
                    match request {
                        Request::Redial(why) => {
                            self.redial = true;
                            return Err(std::io::Error::other(why));
                        }
                        Request::Ping => {
                            self.awake.store(true, Ordering::Relaxed);
                            wr.write_all(&[0xC0, 0]).await?;
                            self.pinged.store(unix_now(), Ordering::Relaxed);
                            answer_due = Some(tokio::time::Instant::now() + PING_ANSWER);
                        }
                        request => {
                            next_id = next_id.wrapping_add(1).max(1);
                            if let Request::Subscribe { filter } = &request {
                                subscribing.push((next_id, filter.clone()));
                            }
                            wr.write_all(&encode(request, next_id, v5)).await?;
                        }
                    }
                    self.sent.store(unix_now(), Ordering::Relaxed);
                }
                read = async {
                    if std::mem::take(&mut read_ahead) { Ok(buf.len()) } else { rd.read_buf(&mut buf).await }
                } => {
                    if read? == 0 {
                        return Err(std::io::Error::other("connection closed by the broker"));
                    }
                    while let Some((header, body)) = split_packet(&mut buf)? {
                        awaiting_pong = false;
                        self.heard.store(unix_now(), Ordering::Relaxed);
                        self.pinged.store(0, Ordering::Relaxed);
                        answer_due = None;
                        self.awake.store(false, Ordering::Relaxed);
                        if header >> 4 == 3 {
                            let (topic, payload, id) = parse_publish(header, &body, v5)?;
                            if let Some(id) = id {
                                wr.write_all(&[0x40, 2, (id >> 8) as u8, id as u8]).await?;
                                self.sent.store(unix_now(), Ordering::Relaxed);
                            }
                            handler.message(&topic, &payload, header & 1 != 0);
                        } else if header >> 4 == SUBACK {
                            // A refused filter is logged and the session kept. The unit sleeps to
                            // save its battery, and ending the session here would hold it awake in
                            // a RETRY loop for as long as the broker keeps refusing. The filters of
                            // other SUBSCRIBEs are unaffected.
                            match suback(&body, v5) {
                                Some((id, code)) => {
                                    let filter = subscribing
                                        .iter()
                                        .position(|(sent, _)| *sent == id)
                                        .map_or_else(
                                            || format!("packet {id}"),
                                            |at| subscribing.swap_remove(at).1,
                                        );
                                    if code >= SUBSCRIPTION_REFUSED {
                                        logf!(
                                            "mqtt: {}: the broker refused the subscription to {filter}: {}",
                                            self.broker.url,
                                            reason(code)
                                        );
                                    }
                                }
                                None => logf!(
                                    "mqtt: {}: SUBACK of {} bytes for a one-filter SUBSCRIBE",
                                    self.broker.url,
                                    body.len()
                                ),
                            }
                        } else if header >> 4 == DISCONNECT {
                            let props = body.get(1..).filter(|p| !p.is_empty()).and_then(properties);
                            let why = explain(body.first().copied().unwrap_or(0), &props.unwrap_or_default().0);
                            return Err(std::io::Error::other(format!("disconnected by the broker: {why}")));
                        }
                    }
                }
                _ = tokio::time::sleep_until(answer_due.unwrap_or_else(tokio::time::Instant::now)), if answer_due.is_some() => {
                    self.redial = true;
                    return Err(std::io::Error::other("no answer to the ping sent on a wake"));
                }
                _ = ping.tick() => {
                    if awaiting_pong {
                        return Err(std::io::Error::other("no answer to ping"));
                    }
                    wr.write_all(&[0xC0, 0]).await?;
                    self.sent.store(unix_now(), Ordering::Relaxed);
                    awaiting_pong = true;
                }
            }
        }
    }
}

impl Connection {
    /// The broker refused MQTT 5: dial again at once with 3.1.1.
    fn fall_back(&mut self) -> std::io::Error {
        self.v5 = false;
        self.redial = true;
        std::io::Error::other("no MQTT 5 from the broker, dialling again with 3.1.1")
    }
}

/// What a code says: MQTT 3.1.1's CONNACK return codes 1 to 5 and MQTT 5's
/// reason codes, 0 and from 0x80, which do not overlap.
fn reason(code: u8) -> String {
    match code {
        0 => "normal disconnection",
        1 => "unacceptable protocol version",
        2 | 0x85 => "identifier rejected",
        3 | 0x88 => "server unavailable",
        4 | 0x86 => "bad user name or password",
        5 | 0x87 => "not authorized",
        0x80 => "unspecified error",
        0x81 => "malformed packet",
        0x82 => "protocol error",
        0x83 => "implementation specific error",
        0x84 => "unsupported protocol version",
        0x89 => "server busy",
        0x8A => "banned",
        0x8B => "server shutting down",
        0x8D => "keep alive timeout",
        0x8E => "session taken over",
        0x8F => "topic filter invalid",
        0x93 => "receive maximum exceeded",
        0x95 => "packet too large",
        0x97 => "quota exceeded",
        0x9A => "retain not supported",
        0x9B => "QoS not supported",
        0x9C => "use another server",
        0x9D => "server moved",
        0x9F => "connection rate exceeded",
        c => return format!("code {c}"),
    }
    .into()
}

/// A reason code, with the broker's reason string among `props` if it sent one.
fn explain(code: u8, props: &[(u8, &[u8])]) -> String {
    match props.iter().find(|(id, _)| *id == REASON_STRING) {
        Some((_, value)) => format!("{} ({})", reason(code), String::from_utf8_lossy(&value[2..])),
        None => reason(code),
    }
}

/// The keepalive an MQTT 5 broker's CONNACK asks for, when lower than KEEPALIVE.
fn server_keepalive(props: &[(u8, &[u8])]) -> Duration {
    props
        .iter()
        .find(|(id, _)| *id == SERVER_KEEP_ALIVE)
        .map(|(_, v)| u64::from(u16::from_be_bytes([v[0], v[1]])))
        .filter(|&secs| secs > 0)
        .map_or(KEEPALIVE, |secs| KEEPALIVE.min(Duration::from_secs(secs)))
}

/// A SUBACK's packet id and its one return code. Every SUBSCRIBE this client sends carries a
/// single filter, so the body is the id, MQTT 5's properties, and one code (3.9.2).
fn suback(body: &[u8], v5: bool) -> Option<(u16, u8)> {
    let id = u16::from_be_bytes([*body.first()?, *body.get(1)?]);
    let rest = if v5 { properties(&body[2..])?.1 } else { &body[2..] };
    match *rest {
        [code] => Some((id, code)),
        _ => None,
    }
}

/// A variable byte integer at the start of `bytes` (MQTT 5, 1.5.5): its
/// value and its length.
fn varint(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0;
    for (at, &byte) in bytes.iter().take(4).enumerate() {
        value |= usize::from(byte & 0x7F) << (7 * at);
        if byte & 0x80 == 0 {
            return Some((value, at + 1));
        }
    }
    None
}

/// A two-byte length prefix's value.
fn prefixed(bytes: &[u8]) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?])))
}

/// MQTT 5 properties: each one's identifier and value, as sent.
type Properties<'a> = Vec<(u8, &'a [u8])>;

/// The MQTT 5 properties at the start of `body` (2.2.2), and the bytes
/// after them.
fn properties(body: &[u8]) -> Option<(Properties<'_>, &[u8])> {
    let (len, at) = varint(body)?;
    let mut list = body.get(at..at + len)?;
    let mut props = Vec::new();
    while let [id, tail @ ..] = list {
        // Each identifier's value type (2.2.2.2).
        let size = match id {
            0x01 | 0x17 | 0x19 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2A => 1,
            0x13 | 0x21 | 0x22 | 0x23 => 2,
            0x02 | 0x11 | 0x18 | 0x27 => 4,
            0x0B => varint(tail)?.1,
            0x03 | 0x08 | 0x09 | 0x12 | 0x15 | 0x16 | 0x1A | 0x1C | 0x1F => 2 + prefixed(tail)?,
            0x26 => {
                let key = 2 + prefixed(tail)?;
                key + 2 + prefixed(tail.get(key..)?)?
            }
            _ => return None,
        };
        props.push((*id, tail.get(..size)?));
        list = &tail[size..];
    }
    Some((props, &body[at + len..]))
}

fn put_varint(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value % 128) as u8;
        value /= 128;
        if value > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// An MQTT 5 property list: `props` behind its length.
fn put_properties(out: &mut Vec<u8>, props: &[u8]) {
    put_varint(out, props.len());
    out.extend_from_slice(props);
}

/// A four-byte integer property.
fn int_property(id: u8, value: u64) -> [u8; 5] {
    let [a, b, c, d] = (value as u32).to_be_bytes();
    [id, a, b, c, d]
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s);
}

fn packet(header: u8, body: Vec<u8>) -> Vec<u8> {
    let mut out = vec![header];
    put_varint(&mut out, body.len());
    out.extend(body);
    out
}

fn connect_packet(o: &Options, v5: bool) -> Vec<u8> {
    // A session the broker keeps (no clean session): it holds the
    // subscriptions and queues the QoS 1 commands sent while the unit is
    // away, delivered when it connects again, for SESSION_EXPIRY under
    // MQTT 5. A will retained at QoS 1, published WILL_DELAY after the
    // connection is gone under MQTT 5, and a user and password when there
    // is a user. MQTT 5 brokers send nothing over MAX_PACKET.
    let mut flags = 0x04 | 0x08 | 0x20;
    if o.user.is_some() {
        flags |= 0x80 | 0x40;
    }
    let mut body = Vec::new();
    put_str(&mut body, b"MQTT");
    body.push(if v5 { 5 } else { 4 });
    body.push(flags);
    body.extend_from_slice(&(KEEPALIVE.as_secs() as u16).to_be_bytes());
    if v5 {
        let mut props = int_property(SESSION_EXPIRY_INTERVAL, SESSION_EXPIRY.as_secs()).to_vec();
        props.extend(int_property(MAXIMUM_PACKET_SIZE, MAX_PACKET as u64));
        put_properties(&mut body, &props);
    }
    put_str(&mut body, o.client_id.as_bytes());
    if v5 {
        put_properties(&mut body, &int_property(WILL_DELAY_INTERVAL, WILL_DELAY.as_secs()));
    }
    put_str(&mut body, o.will.0.as_bytes());
    put_str(&mut body, &o.will.1);
    if let Some(user) = &o.user {
        put_str(&mut body, user.as_bytes());
        put_str(&mut body, o.password.as_bytes());
    }
    packet(0x10, body)
}

/// A PUBLISH or SUBSCRIBE; MQTT 5's carry no properties.
fn encode(request: Request, id: u16, v5: bool) -> Vec<u8> {
    match request {
        Request::Publish { topic, payload, qos, retain } => {
            let mut body = Vec::new();
            put_str(&mut body, topic.as_bytes());
            if qos > 0 {
                body.extend_from_slice(&id.to_be_bytes());
            }
            if v5 {
                put_properties(&mut body, &[]);
            }
            body.extend(payload);
            packet(0x30 | (qos.min(1) << 1) | u8::from(retain), body)
        }
        Request::Subscribe { filter } => {
            let mut body = id.to_be_bytes().to_vec();
            if v5 {
                put_properties(&mut body, &[]);
            }
            put_str(&mut body, filter.as_bytes());
            body.push(1);
            packet(0x82, body)
        }
        Request::Ping | Request::Redial(_) => unreachable!("handled by the session"),
    }
}

/// The next whole packet in buf, if it has arrived: its first byte and body.
fn split_packet(buf: &mut BytesMut) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let (mut len, mut shift, mut at) = (0usize, 0, 1);
    loop {
        let Some(&byte) = buf.get(at) else { return Ok(None) };
        len |= usize::from(byte & 0x7F) << shift;
        at += 1;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 21 {
            return Err(std::io::Error::other("malformed packet length"));
        }
    }
    if len > MAX_PACKET {
        return Err(std::io::Error::other(format!("a packet of {len} bytes, over {MAX_PACKET}")));
    }
    if buf.len() < at + len {
        return Ok(None);
    }
    let header = buf[0];
    buf.advance(at);
    Ok(Some((header, buf.split_to(len).to_vec())))
}

async fn next_packet(rd: &mut (impl AsyncRead + Unpin), buf: &mut BytesMut) -> std::io::Result<(u8, Vec<u8>)> {
    loop {
        if let Some(p) = split_packet(buf)? {
            return Ok(p);
        }
        if rd.read_buf(buf).await? == 0 {
            return Err(std::io::Error::other("connection closed by the broker"));
        }
    }
}

/// A PUBLISH's topic, payload, and packet id when it wants a PUBACK. Its
/// MQTT 5 properties are skipped: the broker sends no topic alias, as this
/// client allows none.
fn parse_publish(header: u8, body: &[u8], v5: bool) -> std::io::Result<(String, Vec<u8>, Option<u16>)> {
    let bad = || std::io::Error::other("malformed PUBLISH");
    let len = usize::from(u16::from_be_bytes([*body.first().ok_or_else(bad)?, *body.get(1).ok_or_else(bad)?]));
    let topic = body.get(2..2 + len).ok_or_else(bad)?;
    let mut at = 2 + len;
    let id = if (header >> 1) & 3 > 0 {
        let id = u16::from_be_bytes([*body.get(at).ok_or_else(bad)?, *body.get(at + 1).ok_or_else(bad)?]);
        at += 2;
        Some(id)
    } else {
        None
    };
    let payload = if v5 { properties(&body[at..]).ok_or_else(bad)?.1 } else { &body[at..] };
    Ok((String::from_utf8_lossy(topic).into_owned(), payload.to_vec(), id))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A loopback broker's MQTT 5 CONNACK: accepted, no properties.
    pub const CONNACK: &[u8] = &[0x20, 3, 0, 0, 0];

    /// The next packet a loopback broker reads.
    pub async fn read_packet(rd: &mut (impl AsyncRead + Unpin), buf: &mut BytesMut) -> (u8, Vec<u8>) {
        next_packet(rd, buf).await.unwrap()
    }

    /// An MQTT 5 PUBLISH's topic and payload.
    pub fn publish_of(header: u8, body: &[u8]) -> (String, Vec<u8>) {
        let (topic, payload, _) = parse_publish(header, body, true).unwrap();
        (topic, payload)
    }

    /// A QoS 0 PUBLISH, as an MQTT 5 broker sends it.
    pub fn publish_packet(topic: &str, payload: &[u8]) -> Vec<u8> {
        encode(Request::Publish { topic: topic.into(), payload: payload.to_vec(), qos: 0, retain: false }, 0, true)
    }

    #[test]
    fn broker_urls() {
        let b = Broker::parse("tcp://mqtt.lan:1883").unwrap();
        assert_eq!((b.tls, b.host.as_str(), b.port), (false, "mqtt.lan", 1883));
        assert!(Broker::parse("ssl://10.0.0.2:8883").unwrap().tls);
        assert_eq!(Broker::parse("tcp://[fd00::2]:1883").unwrap().host, "fd00::2");
        assert!(Broker::parse("mqtt.lan:1883").is_err());
        assert!(Broker::parse("wss://mqtt.lan/mqtt").is_err());
        assert!(Broker::parse("tcp://mqtt.lan").is_err());
    }

    #[test]
    fn packets_round_trip() {
        let o = Options {
            client_id: "nestlocal-S".into(),
            user: Some("u".into()),
            password: "p".into(),
            will: ("nestlocal/S/availability".into(), b"offline".to_vec()),
            tls: None,
        };
        let connect = connect_packet(&o, false);
        assert_eq!(&connect[..2], &[0x10, connect.len() as u8 - 2]);
        assert_eq!(connect[8], 4, "MQTT 3.1.1");
        assert_eq!(connect[9], 0x04 | 0x08 | 0x20 | 0x40 | 0x80, "no clean session");

        let publish =
            encode(Request::Publish { topic: "t/x".into(), payload: vec![b'x'; 300], qos: 1, retain: true }, 7, false);
        let mut buf = BytesMut::from(&publish[..]);
        let (header, body) = split_packet(&mut buf).unwrap().unwrap();
        assert_eq!(header, 0x33);
        assert!(buf.is_empty());
        let (topic, payload, id) = parse_publish(header, &body, false).unwrap();
        assert_eq!((topic.as_str(), payload.len(), id), ("t/x", 300, Some(7)));

        // A packet split across reads waits for the rest.
        let mut partial = BytesMut::from(&publish[..10]);
        assert!(split_packet(&mut partial).unwrap().is_none());
    }

    #[test]
    fn remaining_lengths_at_every_width() {
        for (len, width) in [(0, 1), (127, 1), (128, 2), (16_383, 2), (16_384, 3), (MAX_PACKET, 3)] {
            let p = packet(0x30, vec![7; len]);
            assert_eq!(p.len(), 1 + width + len, "{len}");
            // Every byte but the last: the length's bytes still arriving.
            assert!(split_packet(&mut BytesMut::from(&p[..1 + width])).unwrap().is_none() || len == 0, "{len}");
            assert!(split_packet(&mut BytesMut::from(&p[..p.len() - 1])).unwrap().is_none() || len == 0, "{len}");
            let mut buf = BytesMut::from(&p[..]);
            let (header, body) = split_packet(&mut buf).unwrap().unwrap();
            assert_eq!((header, body.len(), buf.len()), (0x30, len, 0), "{len}");
        }
        // Too big: refused from its length alone, before its body arrives.
        let big = packet(0x30, vec![7; MAX_PACKET + 1]);
        assert!(split_packet(&mut BytesMut::from(&big[..4])).is_err());
        let big = packet(0x30, vec![7; 2_097_152]);
        assert_eq!(big.len(), 1 + 4 + 2_097_152);
        assert!(split_packet(&mut BytesMut::from(&big[..5])).is_err());
        // Five length bytes is no MQTT packet.
        assert!(split_packet(&mut BytesMut::from(&[0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0x01][..])).is_err());
        // Packets back to back come out one at a time; a PINGRESP has no body.
        let mut buf = BytesMut::from(&[0xD0, 0x00, 0x90, 0x03, 0x00, 0x01, 0x01, 0x30][..]);
        assert_eq!(split_packet(&mut buf).unwrap(), Some((0xD0, vec![])));
        assert_eq!(split_packet(&mut buf).unwrap(), Some((0x90, vec![0, 1, 1])));
        assert_eq!(split_packet(&mut buf).unwrap(), None);
        assert_eq!(&buf[..], &[0x30], "a started packet is kept for the next read");
    }

    #[test]
    fn a_suback_is_a_packet_id_and_one_return_code() {
        assert_eq!(suback(&[0x0A, 0x0B, 0x01], false), Some((0x0A0B, 0x01)));
        assert_eq!(suback(&[0x00, 0x01, 0x80], false), Some((1, 0x80)));
        // Anything but the three bytes of a one-filter SUBACK.
        for body in [&[][..], &[0][..], &[0, 1][..], &[0, 1, 0, 1][..]] {
            assert_eq!(suback(body, false), None, "{body:?}");
        }
        // MQTT 5: the properties come between the id and the code.
        assert_eq!(suback(&[0x0A, 0x0B, 0, 0x01], true), Some((0x0A0B, 0x01)));
        assert_eq!(suback(&[0, 1, 5, 0x1F, 0, 2, b'n', b'o', 0x87], true), Some((1, 0x87)));
        for body in [&[0, 1, 0x01][..], &[0, 1, 0][..], &[0, 1, 0, 1, 0][..], &[0, 1, 2, 0x1F][..]] {
            assert_eq!(suback(body, true), None, "{body:?}");
        }
    }

    #[tokio::test]
    async fn a_refused_subscription_keeps_the_session_working() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, mut conn) = connection(listener.local_addr().unwrap().port());
        let handler = Arc::new(Recorder::default());
        let session = tokio::spawn({
            let handler = handler.clone();
            async move { conn.session(&*handler).await }
        });

        let (mut broker, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();
        next_packet(&mut broker, &mut buf).await.unwrap();
        broker.write_all(CONNACK).await.unwrap();
        until_connected(&client).await;
        client.subscribe("nestlocal/S/set/#");
        let (header, body) = next_packet(&mut broker, &mut buf).await.unwrap();
        assert_eq!(header, 0x82, "expected a SUBSCRIBE");
        // Refused, then a publish the session must still deliver.
        broker.write_all(&[0x90, 4, body[0], body[1], 0, 0x87]).await.unwrap();
        broker.write_all(&publish_packet("nestlocal/S/state", b"{}")).await.unwrap();
        broker.flush().await.unwrap();

        for _ in 0..100 {
            if !handler.messages.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            handler.messages.lock().unwrap().first().map(|(topic, ..)| topic.clone()),
            Some("nestlocal/S/state".into()),
            "a refused subscription stopped the session delivering"
        );
        assert!(client.is_connected(), "a refused subscription ended the session");
        assert!(!session.is_finished(), "a refused subscription ended the session");
    }

    #[test]
    fn publishes_as_they_arrive() {
        // QoS 0: no packet id, an empty payload allowed.
        assert_eq!(parse_publish(0x31, &[0, 1, b't'], false).unwrap(), ("t".into(), vec![], None));
        assert_eq!(
            parse_publish(0x32, &[0, 1, b't', 0x12, 0x34, b'p'], false).unwrap(),
            ("t".into(), b"p".to_vec(), Some(0x1234))
        );
        for (header, body) in
            [(0x30, &[][..]), (0x30, &[0][..]), (0x30, &[0, 5, b't'][..]), (0x32, &[0, 1, b't', 0x12][..])]
        {
            assert!(parse_publish(header, body, false).is_err(), "{header:#x} {body:?}");
        }
        // MQTT 5: properties before the payload, skipped; a payload format
        // indicator and a user property here.
        let props = [11, 0x01, 1, 0x26, 0, 1, b'k', 0, 3, b'v', b'a', b'l'];
        let body = [&[0, 1, b't', 0x12, 0x34][..], &props, b"p"].concat();
        assert_eq!(parse_publish(0x32, &body, true).unwrap(), ("t".into(), b"p".to_vec(), Some(0x1234)));
        assert_eq!(parse_publish(0x30, &[0, 1, b't', 0], true).unwrap(), ("t".into(), vec![], None));
        assert!(parse_publish(0x30, &[0, 1, b't'], true).is_err(), "no property length");
        assert!(parse_publish(0x30, &[0, 1, b't', 2, 0x01], true).is_err(), "properties cut short");
        // Outgoing: QoS 0 carries no id, and a subscription asks for QoS 1.
        assert_eq!(
            encode(Request::Publish { topic: "a".into(), payload: b"x".to_vec(), qos: 0, retain: false }, 9, false),
            vec![0x30, 4, 0, 1, b'a', b'x']
        );
        assert_eq!(
            encode(Request::Subscribe { filter: "a/#".into() }, 0x0102, false),
            vec![0x82, 8, 1, 2, 0, 3, b'a', b'/', b'#', 1]
        );
        // MQTT 5: an empty property list after the id.
        assert_eq!(
            encode(Request::Publish { topic: "a".into(), payload: b"x".to_vec(), qos: 0, retain: false }, 9, true),
            vec![0x30, 5, 0, 1, b'a', 0, b'x']
        );
        assert_eq!(
            encode(Request::Subscribe { filter: "a/#".into() }, 0x0102, true),
            vec![0x82, 9, 1, 2, 0, 0, 3, b'a', b'/', b'#', 1]
        );
        // Without a user, neither the user nor the password flag, nor either field.
        let o = Options {
            client_id: "c".into(),
            user: None,
            password: "ignored".into(),
            will: ("w".into(), b"offline".to_vec()),
            tls: None,
        };
        let connect = connect_packet(&o, false);
        assert_eq!(connect[9], 0x04 | 0x08 | 0x20);
        assert!(connect.ends_with(b"\x00\x07offline"));
    }

    #[test]
    fn an_mqtt_5_connect_bounds_the_session_delays_the_will_and_caps_packets() {
        let o = Options {
            client_id: "c".into(),
            user: Some("u".into()),
            password: "p".into(),
            will: ("w".into(), b"offline".to_vec()),
            tls: None,
        };
        let connect = connect_packet(&o, true);
        let mut buf = BytesMut::from(&connect[..]);
        let (header, body) = split_packet(&mut buf).unwrap().unwrap();
        assert_eq!(
            (header, &body[..8]),
            (0x10, &[0, 4, b'M', b'Q', b'T', b'T', 5, 0x04 | 0x08 | 0x20 | 0x40 | 0x80][..])
        );
        let (props, rest) = properties(&body[10..]).unwrap();
        assert_eq!(
            props,
            vec![(SESSION_EXPIRY_INTERVAL, &[0, 0, 0x0E, 0x10][..]), (MAXIMUM_PACKET_SIZE, &[0, 4, 0, 0][..])]
        );
        assert_eq!(&rest[..3], &[0, 1, b'c'], "the client id");
        let (will, rest) = properties(&rest[3..]).unwrap();
        assert_eq!(will, vec![(WILL_DELAY_INTERVAL, &[0, 0, 0, 60][..])]);
        assert_eq!(rest, b"\x00\x01w\x00\x07offline\x00\x01u\x00\x01p");
    }

    #[test]
    fn properties_of_every_type_and_malformed_ones() {
        let list = [
            &[0x01, 1][..],
            &[0x13, 0, 30],
            &[0x11, 0, 0, 0, 9],
            &[0x0B, 0x80, 0x01],
            &[0x1F, 0, 2, b'h', b'i'],
            &[0x16, 0, 1, 7],
            &[0x26, 0, 1, b'k', 0, 1, b'v'],
        ]
        .concat();
        let body = [&[list.len() as u8][..], &list, b"after"].concat();
        let (props, rest) = properties(&body).unwrap();
        assert_eq!(props.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [0x01, 0x13, 0x11, 0x0B, 0x1F, 0x16, 0x26]);
        assert_eq!(props[3].1, &[0x80, 0x01]);
        assert_eq!(props[6].1, &[0, 1, b'k', 0, 1, b'v']);
        assert_eq!(rest, b"after");
        assert_eq!(explain(0x87, &props), "not authorized (hi)");
        assert_eq!(server_keepalive(&props), Duration::from_secs(30));
        assert_eq!(server_keepalive(&[(SERVER_KEEP_ALIVE, &[0xFF, 0xFF])]), KEEPALIVE, "never above KEEPALIVE");
        assert_eq!(server_keepalive(&[(SERVER_KEEP_ALIVE, &[0, 0])]), KEEPALIVE);
        assert_eq!(server_keepalive(&[]), KEEPALIVE);
        for body in [
            &[][..],
            &[2, 0x01],                      // shorter than its length
            &[1, 0x00],                      // no such identifier
            &[2, 0x13, 0],                   // a two-byte integer cut short
            &[3, 0x1F, 0, 5],                // a string cut short
            &[4, 0x26, 0, 1, b'k'],          // a pair without its value
            &[0x80, 0x80, 0x80, 0x80, 0x01], // five-byte length
        ] {
            assert!(properties(body).is_none(), "{body:?}");
        }
    }

    #[derive(Default)]
    struct Recorder {
        connected: AtomicBool,
        messages: std::sync::Mutex<Vec<(String, Vec<u8>, bool)>>,
    }

    impl Handler for Recorder {
        fn connected(&self) {
            self.connected.store(true, Ordering::Relaxed);
        }
        fn message(&self, topic: &str, payload: &[u8], retained: bool) {
            self.messages.lock().unwrap().push((topic.into(), payload.to_vec(), retained));
        }
    }

    fn connection(port: u16) -> (Client, Connection) {
        let broker = Broker::parse(&format!("tcp://127.0.0.1:{port}")).unwrap();
        Client::new(
            broker,
            Options {
                client_id: "nestlocal-S".into(),
                user: Some("u".into()),
                password: "p".into(),
                will: ("nestlocal/S/availability".into(), b"offline".to_vec()),
                tls: None,
            },
        )
    }

    #[tokio::test]
    async fn a_session_with_a_loopback_broker() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, mut conn) = connection(listener.local_addr().unwrap().port());
        let handler = Arc::new(Recorder::default());
        let session = tokio::spawn({
            let handler = handler.clone();
            async move { conn.session(&*handler).await }
        });

        let (mut broker, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();
        let (header, body) = next_packet(&mut broker, &mut buf).await.unwrap();
        assert_eq!((header, &body[..7]), (0x10, &b"\x00\x04MQTT\x05"[..]));
        // CONNACK, then a QoS 1 PUBLISH cut in two writes, then two QoS 0
        // ones in one.
        let qos1 = encode(
            Request::Publish { topic: "nestlocal/S/set/mode".into(), payload: b"heat".to_vec(), qos: 1, retain: false },
            0x0A0B,
            true,
        );
        broker.write_all(CONNACK).await.unwrap();
        broker.write_all(&qos1[..3]).await.unwrap();
        broker.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        broker.write_all(&qos1[3..]).await.unwrap();
        let mut two = publish_packet("a", b"1");
        two.extend(encode(Request::Publish { topic: "b".into(), payload: vec![], qos: 0, retain: true }, 0, true));
        broker.write_all(&two).await.unwrap();

        // Only the QoS 1 one is acknowledged, with its own id.
        let (header, body) = next_packet(&mut broker, &mut buf).await.unwrap();
        assert_eq!((header, body), (0x40, vec![0x0A, 0x0B]));
        assert!(handler.connected.load(Ordering::Relaxed) && client.is_connected());
        client.publish("nestlocal/S/availability", b"online", 1, true);
        let (header, body) = next_packet(&mut broker, &mut buf).await.unwrap();
        assert_eq!(
            parse_publish(header, &body, true).unwrap(),
            ("nestlocal/S/availability".into(), b"online".to_vec(), Some(1))
        );
        assert_eq!(header, 0x33);
        assert_eq!(
            *handler.messages.lock().unwrap(),
            vec![
                ("nestlocal/S/set/mode".to_string(), b"heat".to_vec(), false),
                ("a".to_string(), b"1".to_vec(), false),
                ("b".to_string(), vec![], true),
            ]
        );

        drop(broker);
        let e = session.await.unwrap().unwrap_err();
        assert_eq!(e.to_string(), "connection closed by the broker");
    }

    /// Accepts the next dial and answers its CONNECT.
    async fn accept(listener: &tokio::net::TcpListener, buf: &mut BytesMut) -> TcpStream {
        let (mut broker, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
        assert_eq!(next_packet(&mut broker, buf).await.unwrap().0, 0x10);
        broker.write_all(CONNACK).await.unwrap();
        broker
    }

    async fn until_connected(client: &Client) {
        while !client.is_connected() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Shifts the client's wall-clock marks back, as a sleep of `by` would.
    fn slept(client: &Client, by: Duration) {
        client.sent.fetch_sub(by.as_secs(), Ordering::Relaxed);
        client.heard.fetch_sub(by.as_secs(), Ordering::Relaxed);
        if client.pinged.load(Ordering::Relaxed) != 0 {
            client.pinged.fetch_sub(by.as_secs(), Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn a_wake_pings_and_an_answered_ping_keeps_the_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let mut broker = accept(&listener, &mut buf).await;
        until_connected(&client).await;

        // Recently sent: a wake sends nothing.
        client.woke();
        assert!(tokio::time::timeout(Duration::from_millis(100), next_packet(&mut broker, &mut buf)).await.is_err());

        slept(&client, KEEPALIVE / 2 + Duration::from_secs(1));
        client.woke();
        assert_eq!(next_packet(&mut broker, &mut buf).await.unwrap(), (0xC0, vec![]));
        assert!(client.holds_awake(), "awake for the answer");
        broker.write_all(&[0xD0, 0]).await.unwrap();
        while client.pinged.load(Ordering::Relaxed) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!client.holds_awake(), "answered: free to sleep");
        tokio::time::sleep(PING_ANSWER).await;
        client.woke();
        assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err(), "no redial");
        assert!(client.is_connected());
    }

    #[tokio::test]
    async fn an_unanswered_wake_ping_holds_the_unit_awake_then_dials_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        // The broker went away unheard: the socket stays open and silent.
        let mut gone = accept(&listener, &mut buf).await;
        until_connected(&client).await;

        slept(&client, KEEPALIVE / 2 + Duration::from_secs(1));
        client.woke();
        let pinged = Instant::now();
        assert_eq!(next_packet(&mut gone, &mut buf).await.unwrap(), (0xC0, vec![]));
        assert!(client.holds_awake(), "awake for the answer");
        // A wake soon after waits for the answer.
        client.woke();
        assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err());

        // No answer within PING_ANSWER awake: dialled again by itself, at once.
        let mut buf = BytesMut::new();
        let _broker = accept(&listener, &mut buf).await;
        let waited = pinged.elapsed();
        assert!(waited >= PING_ANSWER && waited < PING_ANSWER + RETRY / 2, "{waited:?}");
        until_connected(&client).await;
        assert!(!client.holds_awake());
    }

    #[tokio::test]
    async fn a_dropped_session_holds_the_unit_awake_and_a_wake_dials_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let broker = accept(&listener, &mut buf).await;
        until_connected(&client).await;
        assert!(!client.holds_awake());

        drop(broker);
        while client.is_connected() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(client.holds_awake(), "awake through the retry after a drop");
        let started = Instant::now();
        client.woke();
        let mut buf = BytesMut::new();
        let _broker = accept(&listener, &mut buf).await;
        assert!(started.elapsed() < RETRY / 2, "dialled on the wake, not after RETRY");
        until_connected(&client).await;
    }

    #[tokio::test]
    async fn the_diagnostics_count_reconnections_and_say_why_the_last_ended() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let broker = accept(&listener, &mut buf).await;
        until_connected(&client).await;
        assert_eq!(client.diagnostics(), (0, None));

        drop(broker);
        while client.is_connected() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        client.woke();
        let mut buf = BytesMut::new();
        let _broker = accept(&listener, &mut buf).await;
        until_connected(&client).await;
        assert_eq!(client.diagnostics(), (1, Some("connection closed by the broker".into())));
    }

    #[tokio::test]
    async fn the_unit_sleeps_while_it_has_no_network() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        let (up, network) = tokio::sync::watch::channel(false);
        let network = move || {
            let mut network = network.clone();
            async move {
                let _ = network.wait_for(|up| *up).await;
            }
        };
        tokio::spawn(conn.run_over(network, Arc::new(Recorder::default())));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!client.holds_awake(), "none since the start");

        up.send_replace(true);
        let mut buf = BytesMut::new();
        let broker = accept(&listener, &mut buf).await;
        until_connected(&client).await;
        up.send_replace(false);
        drop(broker);
        while client.is_connected() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        client.woke();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!client.holds_awake(), "gone, and the session with it");
    }

    #[tokio::test]
    async fn a_dial_that_fails_lets_the_unit_sleep_until_a_wake() {
        // A port nothing listens on: the dial is refused at once.
        let port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let (client, conn) = connection(port);
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!client.is_connected() && !client.holds_awake());
    }

    #[tokio::test]
    async fn a_wake_pings_a_silent_broker_however_much_the_unit_publishes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let mut gone = accept(&listener, &mut buf).await;
        until_connected(&client).await;

        slept(&client, KEEPALIVE / 2 + Duration::from_secs(1));
        client.publish("nestlocal/S/state", b"{}", 0, true);
        assert_eq!(next_packet(&mut gone, &mut buf).await.unwrap().0, 0x31);
        client.woke();
        assert_eq!(next_packet(&mut gone, &mut buf).await.unwrap(), (0xC0, vec![]));
    }

    #[tokio::test]
    async fn a_wake_pings_a_talking_broker_when_the_unit_sent_it_nothing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let mut broker = accept(&listener, &mut buf).await;
        until_connected(&client).await;

        // Heard from the broker just now, but sent nothing for a while: the
        // broker's keepalive counts only what the unit sends.
        client.sent.fetch_sub(WAKE_PING.as_secs() + 1, Ordering::Relaxed);
        client.woke();
        let ping = tokio::time::timeout(Duration::from_secs(1), next_packet(&mut broker, &mut buf)).await;
        assert_eq!(ping.expect("a ping").unwrap(), (0xC0, vec![]));
    }

    #[tokio::test]
    async fn a_wake_after_the_broker_surely_dropped_the_session_redials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let _gone = accept(&listener, &mut buf).await;
        until_connected(&client).await;

        slept(&client, KEEPALIVE * 3 / 2 + Duration::from_secs(1));
        client.woke();
        let mut buf = BytesMut::new();
        accept(&listener, &mut buf).await;
    }

    #[tokio::test]
    async fn a_tls_broker_without_a_tls_configuration_is_never_dialled() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker = Broker::parse(&format!("ssl://127.0.0.1:{}", listener.local_addr().unwrap().port())).unwrap();
        let (client, mut conn) = Client::new(
            broker,
            Options {
                client_id: "nestlocal-S".into(),
                user: Some("u".into()),
                password: "p".into(),
                will: ("nestlocal/S/availability".into(), b"offline".to_vec()),
                tls: None,
            },
        );
        let e = conn.session(&Recorder::default()).await.unwrap_err();
        assert_eq!(e.to_string(), "TLS broker, but no TLS configuration");
        assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn a_refused_connection_says_why() {
        for (connack, want) in [
            (&[0x20, 3, 0, 0x86, 0][..], "refused: bad user name or password"),
            (&[0x20, 3, 0, 0xA0, 0][..], "refused: code 160"),
            (&[0x20, 9, 0, 0x87, 6, 0x1F, 0, 3, b'a', b'c', b'l'][..], "refused: not authorized (acl)"),
            (&[0x20, 2, 0, 0][..], "malformed CONNACK"),
            (&[0x90, 3, 0, 1, 0][..], "expected CONNACK"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (client, mut conn) = connection(listener.local_addr().unwrap().port());
            let handler = Recorder::default();
            let broker = async {
                let (mut broker, _) = listener.accept().await.unwrap();
                next_packet(&mut broker, &mut BytesMut::new()).await.unwrap();
                broker.write_all(connack).await.unwrap();
                broker
            };
            let (result, _broker) = tokio::join!(conn.session(&handler), broker);
            assert_eq!(result.unwrap_err().to_string(), want);
            assert!(!handler.connected.load(Ordering::Relaxed) && !client.is_connected());
        }
    }

    /// Runs a connection, refuses its first CONNECT with `refuse` (nothing:
    /// hangs up), and checks it dials again at once with 3.1.1 and keeps
    /// to it.
    async fn falls_back(refuse: &[u8]) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, conn) = connection(listener.local_addr().unwrap().port());
        tokio::spawn(conn.run(Arc::new(Recorder::default())));
        let mut buf = BytesMut::new();
        let (mut first, _) = listener.accept().await.unwrap();
        let (_, connect) = next_packet(&mut first, &mut buf).await.unwrap();
        assert_eq!(connect[6], 5, "MQTT 5 first");
        first.write_all(refuse).await.unwrap();
        drop(first);

        let started = Instant::now();
        for _ in 0..2 {
            let mut buf = BytesMut::new();
            let (mut broker, _) =
                tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
            let (_, connect) = next_packet(&mut broker, &mut buf).await.unwrap();
            assert_eq!(connect[6], 4, "3.1.1 once refused");
            broker.write_all(&[0x20, 2, 0, 0]).await.unwrap();
            until_connected(&client).await;
            client.publish("t", b"x", 0, false);
            assert_eq!(next_packet(&mut broker, &mut buf).await.unwrap(), (0x30, vec![0, 1, b't', b'x']));
            assert!(started.elapsed() < RETRY / 2, "dialled again at once");
            // Dropped: the next dial stays on 3.1.1.
            drop(broker);
            while client.is_connected() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            client.woke();
        }
        assert_eq!(
            client.diagnostics().1.as_deref(),
            Some("connection closed by the broker"),
            "the fallback is not the last end once connected"
        );
    }

    #[tokio::test]
    async fn a_broker_refusing_mqtt_5_is_dialled_again_with_3_1_1() {
        falls_back(&[0x20, 2, 0, 1]).await;
    }

    #[tokio::test]
    async fn a_broker_hanging_up_on_mqtt_5_is_dialled_again_with_3_1_1() {
        falls_back(&[]).await;
    }

    #[tokio::test]
    async fn a_broker_ending_the_session_says_why() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_client, mut conn) = connection(listener.local_addr().unwrap().port());
        let handler = Recorder::default();
        // In the CONNACK's own write: handled without waiting for another.
        let broker = async {
            let (mut broker, _) = listener.accept().await.unwrap();
            next_packet(&mut broker, &mut BytesMut::new()).await.unwrap();
            let disconnect = [0xE0, 8, 0x8E, 6, 0x1F, 0, 3, b'd', b'u', b'p'];
            broker.write_all(&[CONNACK, &disconnect].concat()).await.unwrap();
            broker
        };
        let (result, _broker) = tokio::join!(conn.session(&handler), broker);
        assert_eq!(result.unwrap_err().to_string(), "disconnected by the broker: session taken over (dup)");
    }
}
