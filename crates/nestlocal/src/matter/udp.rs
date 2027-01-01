//! Matter's UDP socket, which answers a message from Thread over Thread, and calls a controller there if asked to.
//!
//! The kernel sends by its best route, Wi-Fi's while that is on: the answer would leave from another address than the
//! message was sent to, for a router that may not know the way back or let it through. Nest's kernels can't route by
//! the sender's address, and take the better route even for a socket that names another interface. So the answer goes
//! to Thread's interface as a whole packet.

use std::cell::{Cell, RefCell};
use std::io::Error as IoError;
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use async_io::Async;
use rs_matter::error::{Error, ErrorCode};
use rs_matter::transport::network::{Address, NetworkMulticast, NetworkReceive, NetworkSend};
use socket2::{Domain, MaybeUninitSlice, MsgHdrMut, SockAddr, SockRef, Type};

pub struct Socket {
    udp: Async<UdpSocket>,
    /// Writes packets to an interface. None on a unit without Thread, where the kernel sends everything.
    packets: Option<socket2::Socket>,
    /// The unit's addresses that messages from Thread came to. rs-matter gets such a message's sender with the place
    /// in here, from 1, as its flow, and sends the session's next one there.
    asked: RefCell<Vec<Ipv6Addr>>,
    groups: RefCell<Vec<Ipv6Addr>>,
    /// The interfaces that are in all of them.
    joined: Cell<[u32; 2]>,
}

impl Socket {
    pub fn new(udp: Async<UdpSocket>, thread: bool) -> Result<Self, IoError> {
        let packets = if thread {
            super::set_ipv6(udp.get_ref(), libc::IPV6_RECVPKTINFO, 1)?;
            // Of no protocol: it receives nothing.
            Some(socket2::Socket::new(Domain::from(libc::AF_PACKET), Type::DGRAM.nonblocking(), None)?)
        } else {
            None
        };
        Ok(Self { udp, packets, asked: RefCell::default(), groups: RefCell::default(), joined: Cell::default() })
    }

    /// The address of a node to be called over Thread, if that leads there.
    pub fn over_thread(&self, to: SocketAddr) -> Option<SocketAddr> {
        let SocketAddr::V6(mut to) = to else { return None };
        if to.ip().is_unicast_link_local() {
            return None;
        }
        to.set_flowinfo(self.flow(routed(&std::fs::read_to_string("/proc/net/if_inet6").ok()?)?));
        Some(to.into())
    }

    fn flow(&self, address: Ipv6Addr) -> u32 {
        let mut asked = self.asked.borrow_mut();
        let place = asked.iter().position(|known| *known == address).unwrap_or_else(|| {
            asked.push(address);
            asked.len() - 1
        });
        place as u32 + 1
    }

    /// Joins the groups on Wi-Fi's interface, on or off, and on Thread's, which is another once its daemon has started
    /// again.
    fn join_all(&self) {
        let interfaces = [interface(c"wlan0"), thread()];
        if self.joined.replace(interfaces) == interfaces {
            return;
        }
        for group in self.groups.borrow().iter() {
            for interface in interfaces.into_iter().filter(|index| *index != 0) {
                // Fails where it is in the group already.
                let _ = self.udp.get_ref().join_multicast_v6(group, interface);
            }
        }
    }

    /// Sends an answer to a message from Thread; None if it is none, or the interface is gone.
    fn answer(&self, to: SocketAddrV6, data: &[u8]) -> Option<()> {
        let asked = *self.asked.borrow().get(to.flowinfo().checked_sub(1)? as usize)?;
        let from = SocketAddrV6::new(asked, rs_matter::MATTER_PORT, 0, 0);
        write(self.packets.as_ref()?, thread(), &packet(from, to, data)).ok()
    }
}

impl NetworkSend for &Socket {
    async fn send_to(&mut self, data: &[u8], to: Address) -> Result<(), Error> {
        let mut to = to.udp().ok_or(ErrorCode::NoNetworkInterface)?;
        if let SocketAddr::V6(peer) = &mut to {
            if self.answer(*peer, data).is_some() {
                return Ok(());
            }
            peer.set_flowinfo(0);
        }
        self.udp.send_to(data, to).await?;
        Ok(())
    }
}

impl NetworkReceive for &Socket {
    async fn wait_available(&mut self) -> Result<(), Error> {
        let join = async {
            loop {
                self.join_all();
                async_io::Timer::after(Duration::from_secs(1)).await;
            }
        };
        Ok(futures_lite::future::or(self.udp.readable(), join).await?)
    }

    async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), Error> {
        let (length, mut from, to) = self.udp.read_with(|udp| receive(udp, buffer)).await?;
        if let (SocketAddr::V6(from), Some((to, interface))) = (&mut from, to) {
            if !to.is_multicast() && interface == thread() {
                from.set_flowinfo(self.flow(to));
            }
        }
        Ok((length, Address::Udp(from)))
    }
}

impl NetworkMulticast for &Socket {
    async fn join(&mut self, address: IpAddr) -> Result<(), Error> {
        let joined = (&self.udp).join(address).await;
        if joined.is_err() {
            // No interface is up yet, and rs-matter tries again at once.
            async_io::Timer::after(Duration::from_secs(1)).await;
        } else if let IpAddr::V6(group) = address {
            // That is on the interface of the kernel's best route alone.
            self.groups.borrow_mut().push(group);
            self.joined.take();
        }
        joined
    }

    async fn leave(&mut self, address: IpAddr) -> Result<(), Error> {
        self.groups.borrow_mut().retain(|group| *group != address);
        let left = (&self.udp).leave(address).await;
        // On the other interfaces as well.
        while (&self.udp).leave(address).await.is_ok() {}
        left
    }
}

/// The index of Thread's interface, which changes as its daemon starts again; 0 without one.
fn thread() -> u32 {
    interface(c"thread0")
}

fn interface(name: &std::ffi::CStr) -> u32 {
    // SAFETY: the name is a C string.
    unsafe { libc::if_nametoindex(name.as_ptr()) }
}

/// The unit's address on Thread that other networks reach, in /proc/net/if_inet6's text: a lasting one outside the
/// mesh's own network, which the address of the unit's place in the mesh is in.
fn routed(table: &str) -> Option<Ipv6Addr> {
    const DEPRECATED: u32 = 0x20;
    let addresses = || {
        table.lines().filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let &[address, _, _, "00", flags, "thread0"] = &fields[..] else { return None };
            let address = Ipv6Addr::from(u128::from_str_radix(address, 16).ok()?);
            Some((address, u32::from_str_radix(flags, 16).ok()? & DEPRECATED == 0))
        })
    };
    let network = |address: Ipv6Addr| address.to_bits() >> 64;
    let place = |address: Ipv6Addr| address.segments()[4..7] == [0, 0xFF, 0xFE00];
    let mesh = addresses().find(|(address, _)| place(*address)).map(|(address, _)| network(address));
    addresses().find(|(address, lasting)| *lasting && Some(network(*address)) != mesh).map(|(address, _)| address)
}

/// The address and the interface a message came to.
type Way = (Ipv6Addr, u32);

/// A message: its length, its sender and, where the socket asks for it, its way.
fn receive(socket: &UdpSocket, buffer: &mut [u8]) -> Result<(usize, SocketAddr, Option<Way>), IoError> {
    const HEADER: usize = std::mem::size_of::<libc::cmsghdr>();
    let mut from = SockAddr::from(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)));
    let mut control = [0u8; 64];
    // SAFETY: recvmsg writes initialized bytes alone, to slices that stay so.
    let (data, info) = unsafe {
        (&mut *(&raw mut *buffer as *mut [MaybeUninit<u8>]), &mut *(&raw mut control[..] as *mut [MaybeUninit<u8>]))
    };
    let mut buffers = [MaybeUninitSlice::new(data)];
    let mut message = MsgHdrMut::new().with_addr(&mut from).with_buffers(&mut buffers).with_control(info);
    let length = SockRef::from(socket).recvmsg(&mut message, 0)?;
    // The one option asked for: an in6_pktinfo.
    let info = (message.control_len() >= HEADER + 20).then(|| {
        let (address, interface) = control[HEADER..HEADER + 20].split_at(16);
        (Ipv6Addr::from(<[u8; 16]>::try_from(address).unwrap()), u32::from_ne_bytes(interface.try_into().unwrap()))
    });
    Ok((length, from.as_socket().ok_or(std::io::ErrorKind::InvalidData)?, info))
}

/// Hands an interface a packet to send.
fn write(socket: &socket2::Socket, interface: u32, packet: &[u8]) -> Result<(), IoError> {
    // SAFETY: sockaddr_ll is plain data.
    let mut to = unsafe { std::mem::zeroed::<libc::sockaddr_ll>() };
    to.sll_family = libc::AF_PACKET as _;
    to.sll_protocol = (libc::ETH_P_IPV6 as u16).to_be();
    to.sll_ifindex = interface as _;
    // SAFETY: both pointers are valid for the sizes that follow them.
    let sent = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            packet.as_ptr().cast(),
            packet.len(),
            0,
            (&raw const to).cast(),
            std::mem::size_of_val(&to) as libc::socklen_t,
        )
    };
    if sent < 0 {
        return Err(IoError::last_os_error());
    }
    Ok(())
}

/// The IPv6 packet of a UDP message.
fn packet(from: SocketAddrV6, to: SocketAddrV6, data: &[u8]) -> Vec<u8> {
    const UDP: u8 = 17;
    let length = 8 + data.len() as u16;
    let mut packet = vec![0x60, 0, 0, 0];
    packet.extend(length.to_be_bytes());
    packet.extend([UDP, 64]);
    packet.extend(from.ip().octets());
    packet.extend(to.ip().octets());
    packet.extend(from.port().to_be_bytes());
    packet.extend(to.port().to_be_bytes());
    packet.extend(length.to_be_bytes());
    packet.extend([0, 0]);
    packet.extend(data);
    // The checksum is over the addresses, the protocol and the length as well.
    let words = packet[8..].chunks(2).map(|word| u32::from(word[0]) << 8 | u32::from(*word.get(1).unwrap_or(&0)));
    let mut sum = words.sum::<u32>() + u32::from(UDP) + u32::from(length);
    while sum > 0xFFFF {
        sum = (sum >> 16) + (sum & 0xFFFF);
    }
    let checksum = if sum == 0xFFFF { 0xFFFF } else { !(sum as u16) };
    packet[46..48].copy_from_slice(&checksum.to_be_bytes());
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_is_what_the_kernel_makes_of_a_message() {
        let (from, to) = ("[fd6a::1]:5540".parse().unwrap(), "[fd00:10::2]:5541".parse().unwrap());
        let expected =
            "60000000000b1140fd6a0000000000000000000000000001fd00001000000000000000000000000215a415a5000b15ae616263";
        let hex: String = packet(from, to, b"abc").iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, expected);
    }

    #[test]
    fn a_call_over_thread_comes_from_the_address_other_networks_reach() {
        let routed = |rows: &[&str]| routed(&rows.join("\n")).map(|address| address.to_string());
        let own = "fd0497c100000000a1b2c3d4e5f60718 04 40 00 82  thread0";
        let place = "fd0497c100000000000000fffe00b402 04 40 00 a2  thread0";
        let link = "fe80000000000000a8b2c3d4e5f60718 04 40 20 a2  thread0";
        let old = "fd11000000000000a1b2c3d4e5f60718 04 40 00 a2  thread0";
        let wifi = "fd000101000000000000000000000002 03 40 00 00    wlan0";
        let other = "fd6a18a500000000a1b2c3d4e5f60718 04 40 00 82  thread0";
        assert_eq!(routed(&[wifi, own, place, link, old, other]).unwrap(), "fd6a:18a5::a1b2:c3d4:e5f6:718");
        assert_eq!(routed(&[wifi, own, place, link, old]), None);
        assert_eq!(routed(&[wifi]), None);
    }

    #[test]
    fn a_message_tells_the_address_and_interface_it_came_to() {
        // Over IPv4, as containers may have no IPv6.
        let socket = UdpSocket::bind("[::]:0").unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let own = std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped();
        let from = SocketAddr::from((own, sender.local_addr().unwrap().port()));
        let to = ("127.0.0.1", socket.local_addr().unwrap().port());
        let mut buffer = [0; 8];
        sender.send_to(b"abc", to).unwrap();
        assert_eq!(receive(&socket, &mut buffer).unwrap(), (3, from, None));
        super::super::set_ipv6(&socket, libc::IPV6_RECVPKTINFO, 1).unwrap();
        sender.send_to(b"de", to).unwrap();
        assert_eq!(receive(&socket, &mut buffer).unwrap(), (2, from, Some((own, interface(c"lo")))));
        assert_eq!(&buffer[..2], b"de");
    }
}
