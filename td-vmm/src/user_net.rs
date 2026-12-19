//! The user network's router: a monitor thread at the far end of the NIC's
//! wire that answers the guest's ARP and DHCP and carries its UDP and TCP
//! over the host's own sockets (td-vmm/DESIGN.md, "User network").
use crate::network::{checksum, dhcp, put, word, Lease, MAC};
use std::{
    fs::File,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    os::unix::net::{UnixDatagram, UnixListener},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub(super) const GUEST: [u8; 4] = [10, 0, 2, 15];
pub(super) const GATEWAY: [u8; 4] = [10, 0, 2, 2];
const DNS: [u8; 4] = [10, 0, 2, 3];
/// The guest port `--forward-ssh` reaches.
const SSH: u16 = 22;
const ROUTER_MAC: [u8; 6] = [0x02, 0x54, 0x44, 0, 0, 1];
const BROADCAST_MAC: [u8; 6] = [255; 6];
/// The largest Ethernet frame on the segment: header and a 1500-byte MTU.
const FRAME: usize = 14 + 1500;
const UDP: u8 = 17;
pub(super) const TCP: u8 = 6;
const UDP_BINDINGS: usize = 64;
const UDP_IDLE: Duration = Duration::from_secs(60);
/// How long an idle router waits on the wire before polling again.
const IDLE_WAIT: Duration = Duration::from_millis(10);
/// How many queued guest frames one pass reads before the host sockets.
const INBOUND_BATCH: usize = 32;

/// The first IPv4 `nameserver` in resolv.conf text.
pub(super) fn host_resolver(text: &str) -> Option<SocketAddrV4> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("nameserver")).then_some(())?;
        let ip: Ipv4Addr = words.next()?.parse().ok()?;
        Some(SocketAddrV4::new(ip, 53))
    })
}

/// The host's resolver, read once from `/etc/resolv.conf`; none when the
/// file is missing, unreadable or names no IPv4 nameserver.
pub(super) fn system_resolver() -> Option<SocketAddrV4> {
    let mut text = [0; 4096];
    let mut file = File::open("/etc/resolv.conf").ok()?;
    let mut used = 0;
    let mut whole = false;
    while let Some(free) = text.get_mut(used..).filter(|free| !free.is_empty()) {
        match file.read(free) {
            Ok(0) => {
                whole = true;
                break;
            }
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let bytes = text.get(..used)?;
    // A file longer than the buffer is read only to its last whole line, so
    // a cut address never parses as another.
    let bytes = if whole {
        bytes
    } else {
        let end = bytes.iter().rposition(|&b| b == b'\n')?;
        bytes.get(..end)?
    };
    std::str::from_utf8(bytes).ok().and_then(host_resolver)
}

/// `--dns IP[:PORT]`, port 53 by default.
pub(super) fn resolver_flag(text: &str) -> Option<SocketAddrV4> {
    text.parse()
        .ok()
        .or_else(|| text.parse().ok().map(|ip| SocketAddrV4::new(ip, 53)))
        .filter(|address: &SocketAddrV4| address.port() != 0)
}

/// The router's `--net` modes: `Some(public)`, or none for another NIC.
pub(super) fn mode(name: &str) -> Option<bool> {
    match name {
        "user" => Some(false),
        "public" => Some(true),
        _ => None,
    }
}

/// What the guest may reach through the router.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Egress {
    pub(super) resolver: Option<SocketAddrV4>,
    /// `--net public`: globally reachable destinations and resolver only,
    /// and no host loopback behind the gateway.
    pub(super) public: bool,
}

/// Whether a public-network guest may reach `ip`: an address outside every
/// IANA special-purpose IPv4 block that is not globally reachable.
pub(super) fn global(ip: [u8; 4]) -> bool {
    !matches!(
        ip,
        [0, ..]
            | [10, ..]
            | [100, 64..=127, ..]
            | [127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18..=19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
            | [224..=255, ..]
    )
}

/// Where a guest destination goes on the host, if anywhere.
fn host_destination(ip: [u8; 4], port: u16, egress: Egress) -> Option<SocketAddrV4> {
    if port == 0 {
        return None;
    }
    match ip {
        DNS if port == 53 => egress
            .resolver
            .filter(|r| !egress.public || global(r.ip().octets())),
        GATEWAY if !egress.public => Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
        [10, 0, 2, _] | [0, ..] | [127, ..] => None,
        [first, ..] if first >= 224 => None,
        _ if egress.public && !global(ip) => None,
        _ => Some(SocketAddrV4::new(Ipv4Addr::from(ip), port)),
    }
}

/// One checked IPv4 packet the guest sent.
struct Ipv4<'a> {
    src: [u8; 4],
    dst: [u8; 4],
    proto: u8,
    payload: &'a [u8],
}

fn ipv4(packet: &[u8]) -> Option<Ipv4<'_>> {
    let first = *packet.first()?;
    let header_len = usize::from(first & 15) * 4;
    if first >> 4 != 4 || header_len < 20 {
        return None;
    }
    let packet = packet.get(..usize::from(word(packet, 2)?))?;
    let header = packet.get(..header_len)?;
    // Fragments are not reassembled; the guest's path MTU is the segment's.
    if word(header, 6)? & 0x3fff != 0 || checksum(header, 0) != 0 {
        return None;
    }
    Some(Ipv4 {
        src: *header.get(12..16)?.first_chunk()?,
        dst: *header.get(16..20)?.first_chunk()?,
        proto: *header.get(9)?,
        payload: packet.get(header_len..)?,
    })
}

/// The IPv4 pseudo-header's sum for a transport checksum.
pub(super) fn pseudo(src: [u8; 4], dst: [u8; 4], proto: u8, len: usize) -> Option<u32> {
    let [a, b, c, d] = src;
    let [e, f, g, h] = dst;
    let words = [[a, b], [c, d], [e, f], [g, h]];
    let sum: u32 = words
        .iter()
        .map(|w| u32::from(u16::from_be_bytes(*w)))
        .sum();
    Some(sum + u32::from(proto) + u32::try_from(len).ok()?)
}

/// Completes the frame whose `len`-byte transport segment is already at
/// offset 34: Ethernet and IPv4 headers toward the guest and the transport
/// checksum. Returns the frame's length.
pub(super) fn seal(
    out: &mut [u8],
    dst_mac: [u8; 6],
    src: [u8; 4],
    dst: [u8; 4],
    proto: u8,
    len: usize,
) -> Option<usize> {
    put(out, 0, &dst_mac)?;
    put(out, 6, &ROUTER_MAC)?;
    put(out, 12, &[8, 0])?;
    let total = u16::try_from(20 + len).ok()?;
    let ip = out.get_mut(14..34)?;
    ip.fill(0);
    put(ip, 0, &[0x45, 0])?;
    put(ip, 2, &total.to_be_bytes())?;
    put(ip, 6, &[0x40, 0])?;
    put(ip, 8, &[64, proto])?;
    put(ip, 12, &src)?;
    put(ip, 16, &dst)?;
    let sum = checksum(ip, 0);
    put(ip, 10, &sum.to_be_bytes())?;
    let segment = out.get_mut(34..34 + len)?;
    let at = if proto == UDP { 6 } else { 16 };
    put(segment, at, &[0, 0])?;
    let sum = checksum(segment, pseudo(src, dst, proto, len)?);
    // UDP spells a computed zero as all ones; zero means "no checksum".
    let sum = if proto == UDP && sum == 0 {
        0xffff
    } else {
        sum
    };
    put(segment, at, &sum.to_be_bytes())?;
    Some(34 + len)
}

/// Writes a UDP header for `len` data bytes already at offset 42.
fn udp_header(out: &mut [u8], src_port: u16, dst_port: u16, len: usize) -> Option<usize> {
    let total = u16::try_from(8 + len).ok()?;
    put(out, 34, &src_port.to_be_bytes())?;
    put(out, 36, &dst_port.to_be_bytes())?;
    put(out, 38, &total.to_be_bytes())?;
    Some(usize::from(total))
}

struct Binding {
    guest_port: u16,
    ip: [u8; 4],
    port: u16,
    socket: UdpSocket,
    used: Instant,
}

/// Sends one frame to the guest; false when it was lost, as a network
/// would lose it to a guest not taking frames or a stopping VM, so a
/// sender can stop instead of waiting out the write timeout frame by frame.
pub(super) fn delivered(wire: &UnixDatagram, frame: Option<&[u8]>) -> io::Result<bool> {
    let Some(frame) = frame else {
        return Ok(false);
    };
    match wire.send(frame) {
        Ok(_) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub(super) struct Router {
    wire: UnixDatagram,
    egress: Egress,
    udp: [Option<Binding>; UDP_BINDINGS],
    udp_next: usize,
    tcp_first: bool,
    tcp: crate::user_tcp::Tcp,
    // One byte beyond a frame tells an oversized host datagram.
    out: [u8; FRAME + 1],
}

/// Runs the router on its end of the wire until the VM stops.
pub(super) fn run(
    wire: UnixDatagram,
    egress: Egress,
    forward: Option<UnixListener>,
    stopped: &AtomicBool,
) -> io::Result<()> {
    let mut router = Router::new(wire, egress)?;
    if let Some(listener) = forward {
        router.tcp.forward(listener, SSH)?;
    }
    let mut inbound = [0; FRAME + 1];
    let mut busy = false;
    while !stopped.load(Ordering::Acquire) {
        // A busy router only looks at the wire; an idle one waits on it.
        // Once a frame arrives, what else is queued is read in one batch
        // before the host sockets. Sends, the replies to these frames
        // among them, stay blocking, bounded by the write timeout: the
        // wire is non-blocking only for the read itself.
        let mut nonblocking = busy;
        busy = false;
        // A frame lost to a full wire ends this pass's sending, replies to
        // the guest's frames included, so a pass waits out one write
        // timeout, not one per frame or flow.
        router.tcp.congested = false;
        for _ in 0..INBOUND_BATCH {
            if nonblocking {
                router.wire.set_nonblocking(true)?;
            }
            let read = router.wire.recv(&mut inbound);
            if nonblocking {
                router.wire.set_nonblocking(false)?;
            }
            match read {
                // One extra byte tells an oversized datagram from a frame.
                Ok(n) => {
                    busy = true;
                    nonblocking = true;
                    if let Some(frame) = inbound.get(..n).filter(|_| n < FRAME + 1) {
                        router.guest(frame, Instant::now())?;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) =>
                {
                    break
                }
                Err(e) => return Err(e),
            }
        }
        busy |= router.poll(Instant::now())?;
    }
    Ok(())
}

impl Router {
    fn new(wire: UnixDatagram, egress: Egress) -> io::Result<Self> {
        wire.set_nonblocking(false)?;
        wire.set_write_timeout(Some(Duration::from_millis(100)))?;
        wire.set_read_timeout(Some(IDLE_WAIT))?;
        Ok(Self {
            wire,
            egress,
            udp: std::array::from_fn(|_| None),
            udp_next: 0,
            tcp_first: false,
            tcp: crate::user_tcp::Tcp::new()?,
            out: [0; FRAME + 1],
        })
    }

    /// Sends the first `len` bytes of the outbound frame to the guest.
    /// Nothing goes once this pass has lost a frame to a full wire.
    fn send(&mut self, len: Option<usize>) -> io::Result<()> {
        let Some(frame) = len.and_then(|n| self.out.get(..n)) else {
            return Ok(());
        };
        if !self.tcp.congested && !delivered(&self.wire, Some(frame))? {
            self.tcp.congested = true;
        }
        Ok(())
    }

    /// One frame the guest transmitted.
    fn guest(&mut self, frame: &[u8], now: Instant) -> io::Result<()> {
        let Some((eth, payload)) = frame.split_first_chunk::<14>() else {
            return Ok(());
        };
        let to = eth.get(..6);
        if eth.get(6..12) != Some(&MAC) || !(to == Some(&ROUTER_MAC) || to == Some(&BROADCAST_MAC))
        {
            return Ok(());
        }
        match word(eth, 12) {
            Some(0x0806) => self.arp(payload),
            Some(0x0800) => match ipv4(payload) {
                Some(ip) if ip.proto == UDP => self.udp(&ip, now),
                Some(ip) if ip.proto == TCP => self.tcp(&ip, now),
                // ICMP and every other protocol are dropped.
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }

    fn arp(&mut self, arp: &[u8]) -> io::Result<()> {
        let request =
            arp.get(..8) == Some(&[0, 1, 8, 0, 6, 4, 0, 1]) && arp.get(8..14) == Some(&MAC);
        let Some(target) = arp
            .get(24..28)
            .filter(|t| request && (*t == GATEWAY || *t == DNS))
        else {
            return Ok(());
        };
        let out = &mut self.out;
        let len = (|| {
            put(out, 0, &MAC)?;
            put(out, 6, &ROUTER_MAC)?;
            put(out, 12, &[8, 6])?;
            put(out, 14, &[0, 1, 8, 0, 6, 4, 0, 2])?;
            put(out, 22, &ROUTER_MAC)?;
            put(out, 28, target)?;
            put(out, 32, &MAC)?;
            put(out, 38, arp.get(14..18)?)?;
            Some(42)
        })();
        self.send(len)
    }

    fn udp(&mut self, ip: &Ipv4<'_>, now: Instant) -> io::Result<()> {
        let segment = ip.payload;
        let (Some(sport), Some(dport), Some(len)) =
            (word(segment, 0), word(segment, 2), word(segment, 4))
        else {
            return Ok(());
        };
        let Some(segment) = segment.get(..usize::from(len)).filter(|s| s.len() >= 8) else {
            return Ok(());
        };
        let summed = pseudo(ip.src, ip.dst, UDP, segment.len());
        if word(segment, 6) != Some(0) && summed.is_none_or(|sum| checksum(segment, sum) != 0) {
            return Ok(());
        }
        let data = segment.get(8..).unwrap_or_default();
        if sport == 68 && dport == 67 && (ip.dst == [255; 4] || ip.dst == GATEWAY) {
            return self.dhcp(data);
        }
        if ip.src != GUEST || sport == 0 {
            return Ok(());
        }
        let Some(host) = host_destination(ip.dst, dport, self.egress) else {
            return Ok(());
        };
        let found = self.udp.iter().position(|binding| {
            binding
                .as_ref()
                .is_some_and(|b| b.guest_port == sport && b.ip == ip.dst && b.port == dport)
        });
        let slot = match found {
            Some(slot) => slot,
            None => {
                // A full table gives up the binding idle longest, so a
                // resolver's fresh port per query never locks it.
                let free = self.udp.iter().position(Option::is_none);
                let oldest = || {
                    (0..UDP_BINDINGS).min_by_key(|&slot| {
                        self.udp
                            .get(slot)
                            .and_then(Option::as_ref)
                            .map(|binding| binding.used)
                    })
                };
                let Some(slot) = free.or_else(oldest) else {
                    return Ok(());
                };
                let Ok(socket) = open_udp(host) else {
                    return Ok(());
                };
                if let Some(free) = self.udp.get_mut(slot) {
                    *free = Some(Binding {
                        guest_port: sport,
                        ip: ip.dst,
                        port: dport,
                        socket,
                        used: now,
                    });
                }
                slot
            }
        };
        if let Some(Some(binding)) = self.udp.get_mut(slot) {
            binding.used = now;
            // A refused or congested host send loses the datagram, as a
            // network would.
            let _ = binding.socket.send(data);
        }
        Ok(())
    }

    fn dhcp(&mut self, request: &[u8]) -> io::Result<()> {
        let lease = Lease {
            mac: MAC,
            ip: GUEST,
            server: GATEWAY,
            dns: DNS,
            router: Some(GATEWAY),
        };
        // A client that names its address (ciaddr: RENEWING or REBINDING)
        // gets the reply unicast there; one without an address gets it
        // broadcast (RFC 2131, 4.1).
        let renewing = request.get(12..16) == Some(&GUEST);
        let (mac, to) = if renewing {
            (MAC, GUEST)
        } else {
            (BROADCAST_MAC, [255; 4])
        };
        let out = &mut self.out;
        let len = out
            .get_mut(42..)
            .and_then(|reply| dhcp(lease, request, reply))
            .and_then(|n| udp_header(out, 67, 68, n))
            .and_then(|n| seal(out, mac, GATEWAY, to, UDP, n));
        self.send(len)
    }

    fn tcp(&mut self, ip: &Ipv4<'_>, now: Instant) -> io::Result<()> {
        let Some(seg) = crate::user_tcp::segment(ip.src, ip.dst, ip.payload) else {
            return Ok(());
        };
        if ip.src != GUEST {
            return Ok(());
        }
        let host = host_destination(ip.dst, seg.dport(), self.egress);
        self.tcp
            .guest(&mut self.out, &self.wire, ip.dst, host, &seg, now)
    }

    /// Reads what the host sockets have for the guest and expires idle
    /// bindings; true when anything arrived.
    fn poll(&mut self, now: Instant) -> io::Result<bool> {
        // UDP and TCP take turns going first, so neither starves the other
        // of a wire the guest drains slowly.
        self.tcp_first = !self.tcp_first;
        if self.tcp_first {
            let busy = self.tcp.poll(&mut self.out, &self.wire, now)?;
            Ok(self.poll_udp(now)? | busy)
        } else {
            let busy = self.poll_udp(now)?;
            Ok(self.tcp.poll(&mut self.out, &self.wire, now)? | busy)
        }
    }

    /// The UDP bindings' datagrams for the guest, and their expiry.
    fn poll_udp(&mut self, now: Instant) -> io::Result<bool> {
        let mut busy = false;
        // Expiry goes on through a congested pass. The next pass starts
        // after the binding that filled the wire, else one further on.
        let start = self.udp_next;
        self.udp_next = (start + 1) % UDP_BINDINGS;
        for i in 0..UDP_BINDINGS {
            let slot = (start + i) % UDP_BINDINGS;
            let Some(entry) = self.udp.get_mut(slot) else {
                continue;
            };
            let Some(binding) = entry else {
                continue;
            };
            if now.saturating_duration_since(binding.used) >= UDP_IDLE {
                *entry = None;
                continue;
            }
            if self.tcp.congested {
                continue;
            }
            let Some(room) = self.out.get_mut(42..) else {
                continue;
            };
            let n = match binding.socket.recv(room) {
                Ok(n) => n,
                // Nothing yet, or the host reported the peer unreachable.
                Err(_) => continue,
            };
            binding.used = now;
            busy = true;
            // A datagram larger than a frame carries is dropped, never cut.
            if n > FRAME - 42 {
                continue;
            }
            let (guest_port, ip, port) = (binding.guest_port, binding.ip, binding.port);
            let out = &mut self.out;
            let len = udp_header(out, port, guest_port, n)
                .and_then(|n| seal(out, MAC, ip, GUEST, UDP, n));
            if !delivered(&self.wire, len.and_then(|n| self.out.get(..n)))? {
                self.tcp.congested = true;
                self.udp_next = (slot + 1) % UDP_BINDINGS;
            }
        }
        Ok(busy)
    }
}

fn open_udp(host: SocketAddrV4) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(host)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A frame the guest would send: Ethernet, IPv4 and a transport segment
    /// whose checksum field is filled in here.
    fn guest_frame(dst: [u8; 4], proto: u8, segment: &[u8]) -> Vec<u8> {
        let mut frame = vec![0; 34 + segment.len()];
        frame[34..].copy_from_slice(segment);
        let len = seal(&mut frame, ROUTER_MAC, GUEST, dst, proto, segment.len()).unwrap();
        // seal writes a frame toward the guest; turn the addresses around.
        frame[..6].copy_from_slice(&ROUTER_MAC);
        frame[6..12].copy_from_slice(&MAC);
        assert_eq!(len, frame.len());
        frame
    }

    fn udp_segment(sport: u16, dport: u16, data: &[u8]) -> Vec<u8> {
        let mut segment = vec![0; 8];
        segment[..2].copy_from_slice(&sport.to_be_bytes());
        segment[2..4].copy_from_slice(&dport.to_be_bytes());
        segment[4..6].copy_from_slice(&u16::try_from(8 + data.len()).unwrap().to_be_bytes());
        segment.extend_from_slice(data);
        segment
    }

    fn router() -> io::Result<(Router, UnixDatagram)> {
        let (nic, end) = UnixDatagram::pair()?;
        nic.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok((
            Router::new(
                end,
                Egress {
                    resolver: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53)),
                    public: false,
                },
            )?,
            nic,
        ))
    }

    #[test]
    fn the_resolver_is_resolv_confs_first_ipv4_nameserver() {
        let text = "# comment\nsearch example\nnameserver fe80::1\nnameserver 192.0.2.53\nnameserver 192.0.2.54\n";
        assert_eq!(
            host_resolver(text),
            Some(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 53), 53))
        );
        assert_eq!(host_resolver("search example\n"), None);
    }

    #[test]
    fn dns_takes_an_address_with_an_optional_port() {
        let ip = Ipv4Addr::new(192, 0, 2, 53);
        assert_eq!(resolver_flag("192.0.2.53"), Some(SocketAddrV4::new(ip, 53)));
        assert_eq!(
            resolver_flag("192.0.2.53:5353"),
            Some(SocketAddrV4::new(ip, 5353))
        );
        for refused in ["192.0.2.53:0", "::1", "resolver", "192.0.2.53:x"] {
            assert_eq!(resolver_flag(refused), None, "{refused}");
        }
    }

    #[test]
    fn destinations_map_to_the_host_or_nowhere() {
        let address = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 53), 53);
        let resolver = Some(address);
        let user = Egress {
            resolver,
            public: false,
        };
        assert_eq!(host_destination(DNS, 53, user), resolver);
        assert_eq!(
            host_destination(
                DNS,
                53,
                Egress {
                    resolver: None,
                    ..user
                }
            ),
            None
        );
        assert_eq!(host_destination(DNS, 80, user), None);
        assert_eq!(host_destination(GATEWAY, 0, user), None);
        assert_eq!(host_destination([198, 51, 100, 7], 0, user), None);
        assert_eq!(
            host_destination(GATEWAY, 8080, user),
            Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080))
        );
        for refused in [
            [10, 0, 2, 9],
            [127, 0, 0, 1],
            [0, 0, 0, 0],
            [224, 0, 0, 1],
            [255; 4],
        ] {
            assert_eq!(host_destination(refused, 80, user), None, "{refused:?}");
        }
        assert_eq!(
            host_destination([198, 51, 100, 7], 443, user),
            Some(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 443))
        );
    }

    #[test]
    fn a_public_network_reaches_global_addresses_and_the_resolver_only() {
        // The relay carries unparsed bytes, so a resolver on the host or its
        // LAN is refused like any other such address; a global one answers.
        let global_resolver = SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 53);
        let public = Egress {
            resolver: Some(global_resolver),
            public: true,
        };
        assert_eq!(host_destination(DNS, 53, public), Some(global_resolver));
        assert_eq!(host_destination(DNS, 80, public), None);
        for private in [[127, 0, 0, 53], [192, 168, 1, 1], [10, 0, 0, 2]] {
            let resolver = Some(SocketAddrV4::new(Ipv4Addr::from(private), 53));
            let lan = Egress { resolver, ..public };
            assert_eq!(host_destination(DNS, 53, lan), None, "{private:?}");
            let user = Egress {
                resolver,
                public: false,
            };
            assert_eq!(host_destination(DNS, 53, user), resolver);
        }
        for refused in [
            GATEWAY,
            [0, 255, 255, 255],
            [10, 1, 2, 3],
            [10, 255, 255, 255],
            [100, 64, 0, 1],
            [100, 127, 255, 254],
            [127, 0, 0, 1],
            [127, 255, 255, 254],
            [169, 254, 169, 254],
            [169, 254, 255, 255],
            [172, 16, 0, 1],
            [172, 31, 255, 254],
            [192, 0, 0, 9],
            [192, 0, 0, 255],
            [192, 0, 2, 1],
            [192, 0, 2, 255],
            [192, 88, 99, 1],
            [192, 88, 99, 255],
            [192, 168, 1, 1],
            [192, 168, 255, 255],
            [198, 18, 0, 1],
            [198, 19, 255, 254],
            [198, 51, 100, 7],
            [198, 51, 100, 255],
            [203, 0, 113, 1],
            [203, 0, 113, 255],
            [224, 0, 0, 1],
            [240, 0, 0, 1],
            [255; 4],
        ] {
            assert_eq!(host_destination(refused, 22, public), None, "{refused:?}");
        }
        for allowed in [
            [1, 1, 1, 1],
            [9, 255, 255, 254],
            [11, 0, 0, 1],
            [126, 255, 255, 254],
            [128, 0, 0, 1],
            [169, 253, 255, 254],
            [169, 255, 0, 1],
            [192, 0, 3, 1],
            [192, 88, 98, 1],
            [192, 88, 100, 1],
            [192, 167, 255, 254],
            [198, 17, 255, 254],
            [198, 51, 99, 1],
            [198, 51, 101, 1],
            [203, 0, 112, 1],
            [100, 63, 255, 254],
            [100, 128, 0, 1],
            [172, 15, 255, 254],
            [172, 32, 0, 1],
            [192, 0, 1, 1],
            [192, 169, 0, 1],
            [198, 20, 0, 1],
            [203, 0, 114, 1],
            [223, 255, 255, 254],
        ] {
            assert_eq!(
                host_destination(allowed, 443, public),
                Some(SocketAddrV4::new(Ipv4Addr::from(allowed), 443)),
                "{allowed:?}"
            );
        }
    }

    #[test]
    fn the_router_answers_arp_for_the_gateway_and_dns_only() -> io::Result<()> {
        let (mut router, nic) = router()?;
        let mut request = vec![0; 42];
        request[..6].copy_from_slice(&BROADCAST_MAC);
        request[6..12].copy_from_slice(&MAC);
        request[12..14].copy_from_slice(&[8, 6]);
        request[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        request[22..28].copy_from_slice(&MAC);
        request[28..32].copy_from_slice(&GUEST);
        request[38..42].copy_from_slice(&GATEWAY);
        router.guest(&request, Instant::now())?;
        let mut reply = [0; FRAME];
        let n = nic.recv(&mut reply)?;
        assert_eq!(n, 42);
        assert_eq!(&reply[20..22], &[0, 2]);
        assert_eq!(&reply[22..28], &ROUTER_MAC);
        assert_eq!(&reply[28..32], &GATEWAY);
        assert_eq!(&reply[38..42], &GUEST);
        request[38..42].copy_from_slice(&[10, 0, 2, 9]);
        router.guest(&request, Instant::now())?;
        nic.set_nonblocking(true)?;
        assert!(nic.recv(&mut reply).is_err());
        Ok(())
    }

    #[test]
    fn dhcp_leases_the_guest_address_with_the_gateway_and_dns() -> io::Result<()> {
        let (mut router, nic) = router()?;
        let mut discover = vec![0; 244];
        discover[..3].copy_from_slice(&[1, 1, 6]);
        discover[4..8].copy_from_slice(&[9, 8, 7, 6]);
        discover[28..34].copy_from_slice(&MAC);
        discover[236..240].copy_from_slice(&[99, 130, 83, 99]);
        discover[240..244].copy_from_slice(&[53, 1, 1, 255]);
        let mut frame = guest_frame([255; 4], UDP, &udp_segment(68, 67, &discover));
        frame[..6].copy_from_slice(&BROADCAST_MAC);
        frame[26..30].fill(0);
        // Re-seal the IPv4 header for the unconfigured source.
        frame[24..26].fill(0);
        let sum = checksum(&frame[14..34], 0);
        frame[24..26].copy_from_slice(&sum.to_be_bytes());
        frame[40..42].fill(0);
        router.guest(&frame, Instant::now())?;
        let mut reply = [0; FRAME];
        let n = nic.recv(&mut reply)?;
        let ip = ipv4(&reply[14..n]).unwrap();
        assert_eq!((ip.src, ip.dst, ip.proto), (GATEWAY, [255; 4], UDP));
        let offer = &reply[42..n];
        assert_eq!(&offer[16..20], &GUEST);
        let options = &offer[240..];
        assert_eq!(&options[..3], &[53, 1, 2]);
        assert!(options.windows(6).any(|o| o == [3, 4, 10, 0, 2, 2]));
        assert!(options.windows(6).any(|o| o == [6, 4, 10, 0, 2, 3]));
        assert_eq!(
            checksum(
                &reply[34..n],
                pseudo(GATEWAY, [255; 4], UDP, n - 34).unwrap()
            ),
            0
        );
        Ok(())
    }

    #[test]
    fn udp_to_the_gateway_reaches_host_loopback_and_back() -> io::Result<()> {
        let (mut router, nic) = router()?;
        let server = UdpSocket::bind("127.0.0.1:0")?;
        server.set_read_timeout(Some(Duration::from_secs(2)))?;
        let port = server.local_addr()?.port();
        router.guest(
            &guest_frame(GATEWAY, UDP, &udp_segment(40000, port, b"ping")),
            Instant::now(),
        )?;
        let mut got = [0; 16];
        let (n, from) = server.recv_from(&mut got)?;
        assert_eq!(&got[..n], b"ping");
        server.send_to(b"pong", from)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !router.poll(Instant::now())? {
            assert!(Instant::now() < deadline, "no reply");
        }
        let mut reply = [0; FRAME];
        let n = nic.recv(&mut reply)?;
        let ip = ipv4(&reply[14..n]).unwrap();
        assert_eq!((ip.src, ip.dst), (GATEWAY, GUEST));
        assert_eq!(word(&reply, 34), Some(port));
        assert_eq!(word(&reply, 36), Some(40000));
        assert_eq!(&reply[42..n], b"pong");
        assert_eq!(
            checksum(&reply[34..n], pseudo(GATEWAY, GUEST, UDP, n - 34).unwrap()),
            0
        );
        // An idle binding closes.
        assert!(!router.poll(Instant::now() + UDP_IDLE)?);
        assert!(router.udp.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn a_full_udp_table_gives_up_the_binding_idle_longest() -> io::Result<()> {
        let (mut router, _nic) = router()?;
        let start = Instant::now();
        for (n, port) in (40000..).take(UDP_BINDINGS).enumerate() {
            let at = start + Duration::from_millis(n as u64);
            router.guest(&guest_frame(GATEWAY, UDP, &udp_segment(port, 9, b"q")), at)?;
        }
        assert!(router.udp.iter().all(Option::is_some));
        let late = start + Duration::from_secs(1);
        router.guest(
            &guest_frame(GATEWAY, UDP, &udp_segment(50000, 9, b"q")),
            late,
        )?;
        let ports: Vec<u16> = router.udp.iter().flatten().map(|b| b.guest_port).collect();
        assert!(ports.contains(&50000) && !ports.contains(&40000) && ports.contains(&40001));
        Ok(())
    }

    #[test]
    fn udp_to_the_segment_or_loopback_is_dropped() -> io::Result<()> {
        let (mut router, _nic) = router()?;
        for dst in [[10, 0, 2, 9], [127, 0, 0, 1], DNS] {
            router.guest(
                &guest_frame(dst, UDP, &udp_segment(40000, 9, b"x")),
                Instant::now(),
            )?;
        }
        assert!(router.udp.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn a_public_router_opens_nothing_toward_the_host_or_a_lan() -> io::Result<()> {
        let (mut router, _nic) = router()?;
        router.egress.public = true;
        // The host loopback behind the gateway and a LAN address both
        // bind nothing; a user router would have bound the gateway.
        for dst in [GATEWAY, [192, 168, 1, 1]] {
            router.guest(
                &guest_frame(dst, UDP, &udp_segment(40000, 9, b"x")),
                Instant::now(),
            )?;
        }
        assert!(router.udp.iter().all(Option::is_none));
        router.egress.public = false;
        router.guest(
            &guest_frame(GATEWAY, UDP, &udp_segment(40000, 9, b"x")),
            Instant::now(),
        )?;
        assert!(router.udp.iter().any(Option::is_some));
        Ok(())
    }

    #[test]
    fn a_public_router_resets_a_tcp_syn_toward_the_host() -> io::Result<()> {
        let (mut router, nic) = router()?;
        router.egress.public = true;
        // A bare SYN from 40000 to port 22, sequence 1, full window.
        let mut syn = vec![0; 20];
        syn[..2].copy_from_slice(&40000u16.to_be_bytes());
        syn[2..4].copy_from_slice(&22u16.to_be_bytes());
        syn[4..8].copy_from_slice(&1u32.to_be_bytes());
        syn[12] = 5 << 4;
        syn[13] = 0x02;
        syn[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
        for dst in [GATEWAY, [192, 168, 1, 1]] {
            router.guest(&guest_frame(dst, TCP, &syn), Instant::now())?;
            let mut reply = [0; FRAME];
            let n = nic.recv(&mut reply)?;
            assert!(n >= 54, "{dst:?}");
            // From the refused destination, a reset acknowledging the SYN.
            assert_eq!(reply[26..30], dst);
            assert_eq!(reply[47] & 0x14, 0x14, "{dst:?}");
            assert_eq!(reply[42..46], 2u32.to_be_bytes());
        }
        Ok(())
    }

    #[test]
    fn dns_relays_to_the_resolver_and_answers_as_10_0_2_3() -> io::Result<()> {
        let resolver = UdpSocket::bind("127.0.0.1:0")?;
        resolver.set_read_timeout(Some(Duration::from_secs(2)))?;
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, resolver.local_addr()?.port());
        let (nic, end) = UnixDatagram::pair()?;
        nic.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut router = Router::new(
            end,
            Egress {
                resolver: Some(address),
                public: false,
            },
        )?;
        // The guest asks 10.0.2.3:53; the resolver's port is the host's.
        let query = guest_frame(DNS, UDP, &udp_segment(40053, 53, b"query"));
        router.guest(&query, Instant::now())?;
        let mut got = [0; 16];
        let (n, from) = resolver.recv_from(&mut got)?;
        assert_eq!(&got[..n], b"query");
        resolver.send_to(b"answer", from)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !router.poll(Instant::now())? {
            assert!(Instant::now() < deadline, "no answer");
        }
        let mut reply = [0; FRAME];
        let n = nic.recv(&mut reply)?;
        let ip = ipv4(&reply[14..n]).unwrap();
        assert_eq!((ip.src, ip.dst), (DNS, GUEST));
        assert_eq!(
            (word(&reply, 34), word(&reply, 36)),
            (Some(53), Some(40053))
        );
        assert_eq!(&reply[42..n], b"answer");
        // A host datagram larger than a frame carries is dropped.
        resolver.send_to(&[7; 1473], from)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !router.poll(Instant::now())? {
            assert!(Instant::now() < deadline, "datagram never read");
        }
        nic.set_nonblocking(true)?;
        assert!(nic.recv(&mut reply).is_err());
        Ok(())
    }

    /// td-netd's renewal (`renewal_packet` in td-netd): a REQUEST from the
    /// configured address with ciaddr set, the broadcast flag, and neither a
    /// server identifier nor a requested address; RFC 2131's RENEWING client
    /// may also unicast it to the server.
    #[test]
    fn a_renewing_request_from_the_leased_address_is_acked() -> io::Result<()> {
        let (mut router, nic) = router()?;
        let mut request = vec![0; 240];
        request[..4].copy_from_slice(&[1, 1, 6, 0]);
        request[4..8].copy_from_slice(&[5, 6, 7, 8]);
        request[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
        request[12..16].copy_from_slice(&GUEST);
        request[28..34].copy_from_slice(&MAC);
        request[236..240].copy_from_slice(&[99, 130, 83, 99]);
        request.extend_from_slice(&[53, 1, 3, 55, 3, 1, 3, 6, 255]);
        for dst in [[255; 4], GATEWAY] {
            let mut frame = guest_frame(dst, UDP, &udp_segment(68, 67, &request));
            if dst == [255; 4] {
                frame[..6].copy_from_slice(&BROADCAST_MAC);
            }
            router.guest(&frame, Instant::now())?;
            let mut reply = [0; FRAME];
            let n = nic.recv(&mut reply)?;
            // Unicast to ciaddr: the guest's MAC and address, from the
            // router's MAC and the server identifier, port 67 to 68.
            assert_eq!(&reply[..6], &MAC);
            assert_eq!(&reply[6..12], &ROUTER_MAC);
            assert_eq!(&reply[12..14], &[8, 0]);
            assert_eq!(reply[14], 0x45);
            assert_eq!(&reply[23..24], &[UDP]);
            assert_eq!(&reply[26..30], &GATEWAY);
            assert_eq!(&reply[30..34], &GUEST);
            assert_eq!(&reply[34..38], &[0, 67, 0, 68]);
            assert_eq!(usize::from(word(&reply, 16).unwrap()), n - 14);
            assert_eq!(usize::from(word(&reply, 38).unwrap()), n - 34);
            // Both checksums, computed here independently of `seal`: the
            // header's, and UDP's over RFC 768's pseudo-header.
            assert_eq!(ones_complement(&[&reply[14..34]]), 0);
            let mut pseudo = [0u8; 12];
            pseudo[..4].copy_from_slice(&GATEWAY);
            pseudo[4..8].copy_from_slice(&GUEST);
            pseudo[9] = UDP;
            pseudo[10..12].copy_from_slice(&u16::try_from(n - 34).unwrap().to_be_bytes());
            assert_ne!(word(&reply, 40), Some(0), "a UDP checksum is sent");
            assert_eq!(ones_complement(&[&pseudo, &reply[34..n]]), 0);
            let ack = &reply[42..n];
            assert_eq!(&ack[4..8], &[5, 6, 7, 8]);
            assert_eq!(&ack[16..20], &GUEST);
            assert_eq!(&ack[240..243], &[53, 1, 5]);
            assert!(ack[240..].windows(6).any(|o| o == [54, 4, 10, 0, 2, 2]));
            assert!(ack[240..].windows(6).any(|o| o == [51, 4, 0, 0, 14, 16]));
        }
        Ok(())
    }

    /// The Internet checksum of `parts` laid end to end, written out
    /// plainly: zero when a correct checksum is among them.
    fn ones_complement(parts: &[&[u8]]) -> u16 {
        let bytes: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        let mut sum: u32 = 0;
        for pair in bytes.chunks(2) {
            let high = u32::from(pair[0]) << 8;
            let low = pair.get(1).copied().map_or(0, u32::from);
            sum += high | low;
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    #[test]
    fn dhcp_to_another_address_and_udp_from_port_zero_are_dropped() -> io::Result<()> {
        let (mut router, nic) = router()?;
        let mut discover = vec![0; 244];
        discover[..3].copy_from_slice(&[1, 1, 6]);
        discover[28..34].copy_from_slice(&MAC);
        discover[236..240].copy_from_slice(&[99, 130, 83, 99]);
        discover[240..244].copy_from_slice(&[53, 1, 1, 255]);
        router.guest(
            &guest_frame(DNS, UDP, &udp_segment(68, 67, &discover)),
            Instant::now(),
        )?;
        router.guest(
            &guest_frame(GATEWAY, UDP, &udp_segment(0, 9, b"x")),
            Instant::now(),
        )?;
        nic.set_nonblocking(true)?;
        assert!(nic.recv(&mut [0; FRAME]).is_err());
        assert!(router.udp.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn the_router_answers_arp_for_dns_too() -> io::Result<()> {
        let (mut router, nic) = router()?;
        let mut request = vec![0; 42];
        request[..6].copy_from_slice(&BROADCAST_MAC);
        request[6..12].copy_from_slice(&MAC);
        request[12..14].copy_from_slice(&[8, 6]);
        request[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        request[22..28].copy_from_slice(&MAC);
        request[28..32].copy_from_slice(&GUEST);
        request[38..42].copy_from_slice(&DNS);
        router.guest(&request, Instant::now())?;
        let mut reply = [0; FRAME];
        assert_eq!(nic.recv(&mut reply)?, 42);
        assert_eq!(&reply[28..32], &DNS);
        Ok(())
    }

    #[test]
    fn the_user_nic_takes_the_routers_unicast_and_broadcast_only() -> io::Result<()> {
        let mut nic = crate::network::Nic::user(Egress {
            resolver: None,
            public: false,
        })?;
        let mut frame = [0; 60];
        frame[6..12].copy_from_slice(&ROUTER_MAC);
        frame[..6].copy_from_slice(&MAC);
        assert!(nic.accepts(&frame));
        frame[..6].copy_from_slice(&BROADCAST_MAC);
        frame[12..14].copy_from_slice(&[8, 0]);
        assert!(nic.accepts(&frame));
        frame[6..12].copy_from_slice(&[2, 0x54, 0x44, 0, 0, 9]);
        assert!(!nic.accepts(&frame));
        assert!(nic.cloud_route().is_err());
        // The router's end is handed out once.
        assert!(nic.router().is_some() && nic.router().is_none());
        Ok(())
    }
}
