//! Matter BTP over the unit's DA14580 peripheral stack and UART GTL transport.
#[cfg(target_os = "linux")]
mod bluez;
#[cfg(any(target_os = "linux", test))]
mod gtl;
#[cfg(target_os = "linux")]
mod uart;

use rs_matter::transport::network::btp::Btp;
#[cfg(target_os = "linux")]
use rs_matter::transport::network::{btp::AdvData, BtAddr};
use rs_matter::{BasicCommData, Matter};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

static CONNECTED: AtomicBool = AtomicBool::new(false);
/// Bluetooth serves the pairing under way, or is there for the next one.
static USABLE: AtomicBool = AtomicBool::new(true);
/// A pairing the settings menu started is under way: Bluetooth advertises
/// for it, and only for it.
static WANTED: AtomicBool = AtomicBool::new(false);

/// The commissioner still connected is the last pairing's, and has to go.
static LEAVE: AtomicBool = AtomicBool::new(false);

/// Lets go of the last pairing's commissioner before the next one.
pub async fn let_go() {
    LEAVE.store(true, Ordering::SeqCst);
    super::resume::until(|| !sleep_blocked()).await;
    LEAVE.store(false, Ordering::SeqCst);
}

/// Ends the advertising of a pairing the service stopped in.
pub async fn stop() {
    #[cfg(target_os = "linux")]
    embassy_futures::select::select(bluez::stop(), async_io::Timer::after(Duration::from_secs(5))).await;
}

pub fn want(wanted: bool) {
    WANTED.store(wanted, Ordering::SeqCst);
}
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn wanted() -> bool {
    WANTED.load(Ordering::SeqCst)
}

pub fn sleep_blocked() -> bool {
    CONNECTED.load(Ordering::SeqCst)
}
pub fn usable() -> bool {
    USABLE.load(Ordering::SeqCst)
}

/// What a pairing holds, given back when the service stops in its midst.
#[cfg(target_os = "linux")]
struct Held;
#[cfg(target_os = "linux")]
impl Drop for Held {
    fn drop(&mut self) {
        WANTED.store(false, Ordering::SeqCst);
        CONNECTED.store(false, Ordering::SeqCst);
        USABLE.store(true, Ordering::SeqCst);
        crate::sensor::port::lease::request(false);
    }
}

pub async fn run(matter: &Matter<'_>, comm: &BasicCommData, btp: &Btp, serial: &str) {
    #[cfg(target_os = "linux")]
    let _held = Held;
    #[cfg(target_os = "linux")]
    loop {
        if let Err(e) = serve(matter, comm, btp, serial).await {
            crate::logf!("matter BLE: unavailable: {e}; IP commissioning remains available");
        }
        CONNECTED.store(false, Ordering::SeqCst);
        USABLE.store(false, Ordering::SeqCst);
        btp.reset();
        while wanted() {
            idle().await;
        }
        // BlueZ may be back for the next pairing.
        USABLE.store(crate::device::current().bluez(), Ordering::SeqCst);
        while !wanted() {
            idle().await;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (matter, comm, btp, serial);
        USABLE.store(false, Ordering::SeqCst);
        std::future::pending::<()>().await;
    }
}

#[cfg(target_os = "linux")]
fn idle() -> async_io::Timer {
    async_io::Timer::after(Duration::from_millis(250))
}

#[cfg(target_os = "linux")]
async fn serve(matter: &Matter<'_>, comm: &BasicCommData, btp: &Btp, serial: &str) -> std::io::Result<()> {
    use crate::sensor::port::{lease, owns_chip};
    use std::io::{Error, ErrorKind};
    if crate::device::current().bluez() {
        return bluez::serve(matter, comm, btp, serial).await.map_err(std::io::Error::other);
    }
    let ble = crate::device::current()
        .da14580()
        .ok_or_else(|| Error::new(ErrorKind::Unsupported, "this unit has no DA14580"))?;
    gtl::firmware(&std::fs::read(ble.firmware)?)?;
    if !owns_chip() {
        return Err(Error::new(ErrorKind::WouldBlock, "nestlocal does not hold the BLE chip"));
    }
    // The chip is nlclient's, through the relay or the stand-in, but for a
    // pairing the settings menu starts: Matter borrows it for that alone.
    loop {
        while !wanted() {
            idle().await;
        }
        lease::request(true);
        let asked = Instant::now();
        while !lease::lent() && wanted() && asked.elapsed() < Duration::from_secs(15) {
            idle().await;
        }
        let result = if lease::lent() {
            pair(matter, comm, btp, serial).await
        } else {
            Err(Error::new(ErrorKind::TimedOut, "the BLE chip was not handed over"))
        };
        CONNECTED.store(false, Ordering::SeqCst);
        btp.reset();
        lease::request(false);
        // lent() reads true until the holder has taken the chip back: a
        // pairing asking again before then would use the chip while the
        // holder starts the sleep firmware on it.
        while lease::lent() {
            idle().await;
        }
        if let Err(e) = result {
            crate::logf!("matter BLE: {e}; this pairing goes on over IP");
            USABLE.store(false, Ordering::SeqCst);
            while wanted() {
                idle().await;
            }
            USABLE.store(true, Ordering::SeqCst);
        }
    }
}

/// Matter's own firmware on the borrowed chip, advertising for the pairing
/// until it ends and the commissioner has left.
#[cfg(target_os = "linux")]
async fn pair(matter: &Matter<'_>, comm: &BasicCommData, btp: &Btp, serial: &str) -> std::io::Result<()> {
    use embassy_futures::select::{select, Either};
    use std::io::{Error, ErrorKind};
    let mut uart = uart::Uart::open()?;
    let info = rs_matter::dm::clusters::basic_info::BasicInfoConfig {
        vid: matter.dev_det().vid,
        pid: matter.dev_det().pid,
        ..rs_matter::dm::clusters::basic_info::BasicInfoConfig::new()
    };
    let service: Vec<u8> = AdvData::new(&info, comm.discriminator).service_iter().collect();
    uart.command(2, &gtl::configuration(&service, serial)?, 4, &[1, 1]).await?;
    crate::logf!("matter BLE: DA14580 peripheral ready");
    let mut advertising = false;
    let mut peer = None;
    let mut mtu = 23;
    let mut pending = None;
    // The indication awaiting confirmation, and when it last failed.
    let mut indication = Vec::new();
    let mut failed: Option<Instant> = None;
    let mut closed_since = None;
    let mut packet = [0; gtl::MAX_VALUE];
    loop {
        let open = wanted();
        if open {
            closed_since = None;
        } else if peer.is_some() {
            closed_since.get_or_insert_with(Instant::now);
        }
        if peer.is_some()
            && (LEAVE.load(Ordering::SeqCst)
                || btp.timeout()
                || closed_since.is_some_and(|at| at.elapsed() >= Duration::from_secs(30)))
        {
            uart.command(10, &[], 12, &[1]).await?;
            advertising = false;
            peer = None;
            pending = None;
            failed = None;
            CONNECTED.store(false, Ordering::SeqCst);
            btp.reset();
        }
        if !open && peer.is_none() {
            return Ok(());
        }
        if peer.is_none() && open != advertising {
            uart.command(if open { 9 } else { 10 }, &[], if open { 11 } else { 12 }, &[1]).await?;
            advertising = open;
        }
        if pending.is_some_and(|at: Instant| at.elapsed() > Duration::from_secs(5)) {
            return Err(Error::new(ErrorKind::TimedOut, "BLE indication confirmation timed out"));
        }
        if pending.is_some() && failed.is_some_and(|at| at.elapsed() >= Duration::from_millis(50)) {
            uart.send(0x20, &indication).await?;
            failed = None;
        }
        if peer.is_some() && pending.is_none() {
            let len = btp
                .process_outgoing(Some(mtu), &mut packet)
                .map_err(|e| Error::new(ErrorKind::InvalidData, format!("BTP output: {e:?}")))?;
            if len != 0 {
                let mut body = vec![2, 1];
                body.extend_from_slice(&(len as u16).to_le_bytes());
                body.extend_from_slice(&packet[..len]);
                uart.send(0x20, &body).await?;
                pending = Some(Instant::now());
                indication = body;
            }
        }
        // The tick checks commissioning changes and BTP acknowledgement deadlines.
        let message = match select(uart.receive(), async_io::Timer::after(Duration::from_millis(50))).await {
            Either::First(result) => Some(result?),
            Either::Second(_) => None,
        };
        let Some((op, body)) = message else {
            continue;
        };
        match (op, body.as_slice()) {
            (0x15, [addr @ .., lo, hi, 1, _]) if addr.len() == 6 => {
                btp.reset();
                peer = Some(BtAddr(addr.try_into().unwrap()));
                mtu = u16::from_le_bytes([*lo, *hi]).clamp(23, 131);
                CONNECTED.store(true, Ordering::SeqCst);
                crate::logf!("matter BLE: connected, MTU {mtu}");
            }
            (0x16, _) => {
                peer = None;
                pending = None;
                failed = None;
                // The peripheral firmware resumes advertising after disconnect.
                advertising = true;
                CONNECTED.store(false, Ordering::SeqCst);
                btp.reset();
            }
            // The profile always sends its 128-byte buffer, with a separate value length.
            (0x22, [2, 0, lo, hi, data @ ..]) => {
                if let Some(peer) = peer {
                    let len = u16::from_le_bytes([*lo, *hi]) as usize;
                    if data.len() != gtl::MAX_VALUE || len == 0 || len > data.len() {
                        return Err(Error::new(ErrorKind::InvalidData, "invalid C1 write length"));
                    }
                    if let Err(e) = btp.process_incoming(Some(mtu), peer, &data[..len]) {
                        crate::logf!("matter BLE: rejected BTP write: {e:?}");
                    }
                }
            }
            // 0x21 reports request errors; 0x24 confirms delivery to the central.
            // Commissioners subscribe to C2 once their handshake write is
            // confirmed, so the response is refused until then: it is sent
            // again within the confirmation deadline.
            (0x21, [2, 1, _, _, status]) => {
                if *status != 0 {
                    if pending.is_none() {
                        return Err(Error::other(format!("BLE indication failed: {status}")));
                    }
                    failed = Some(Instant::now());
                }
            }
            (0x24, [2, 1, _, _, 1]) => pending = None,
            _ => {}
        }
    }
}
