//! Private Ethernet segments with a local DHCP/DNS peer and an optional paired NIC.
use crate::{invalid, virtio::Descriptor};
use std::{
    fs::File,
    io,
    os::unix::{fs::FileExt, net::UnixDatagram},
    time::{Duration, SystemTime},
};

pub(super) const MAC: [u8; 6] = [0x02, 0x54, 0x44, 0, 0, 2];
const PEER_MAC: [u8; 6] = [0x02, 0x54, 0x44, 0, 0, 1];
#[cfg(test)]
const PEER: [u8; 4] = [192, 0, 2, 1];
const LEASE: [u8; 4] = [192, 0, 2, 2];
const BROADCAST: [u8; 6] = [255; 6];
const FIXTURE: &[u8] = b"\x07fixture\x04test\x00";
/// The time servers that td-time asks, and the hosts that answer for them.
const CLOCKS: &[(&[u8], u8)] = &[
    (b"\x04time\x0acloudflare\x03com\x00", 4),
    (b"\x04time\x04nist\x03gov\x00", 5),
];
pub(super) const HEADER: usize = 10; // Legacy virtio_net_hdr without mergeable RX buffers.
pub(super) const MAX_PACKET: usize = HEADER + 14 + 1500;

#[derive(Clone, Copy)]
struct Address {
    mac: [u8; 6],
    ip: [u8; 4],
    router: Option<[u8; 4]>,
}

impl Address {
    fn host(self, last: u8) -> [u8; 4] {
        let [a, b, c, _] = self.ip;
        [a, b, c, last]
    }
}

const SERVER: Address = Address {
    mac: MAC,
    ip: LEASE,
    router: None,
};
const CLIENT: Address = Address {
    mac: [2, 0x54, 0x44, 0, 0, 3],
    ip: [192, 0, 2, 3],
    router: None,
};

pub(super) struct Nic {
    local: Address,
    other: Address,
    wire: Option<UnixDatagram>,
    /// A user network's: the router's end of the wire until the router
    /// takes it, and what the guest may reach.
    user: Option<(Option<UnixDatagram>, crate::user_net::Egress)>,
    /// Whether the segment has time servers, which say this machine's time.
    time: bool,
}

impl Nic {
    pub(super) fn isolated() -> Self {
        Self {
            local: SERVER,
            other: CLIENT,
            wire: None,
            user: None,
            time: false,
        }
    }
    /// The user network's NIC: every guest frame crosses the wire to the
    /// router thread, which owns the segment (td-vmm/DESIGN.md, "User
    /// network"); `router` hands out the router's end.
    pub(super) fn user(egress: crate::user_net::Egress) -> io::Result<Self> {
        let (wire, router) = UnixDatagram::pair()?;
        wire.set_read_timeout(Some(Duration::from_millis(100)))?;
        wire.set_write_timeout(Some(Duration::from_millis(1)))?;
        Ok(Self {
            local: Address {
                mac: MAC,
                ip: crate::user_net::GUEST,
                router: Some(crate::user_net::GATEWAY),
            },
            other: Address {
                mac: PEER_MAC,
                ip: crate::user_net::GATEWAY,
                router: None,
            },
            wire: Some(wire),
            user: Some((Some(router), egress)),
            time: false,
        })
    }
    /// Hands the router its end of the wire, once.
    pub(super) fn router(&mut self) -> Option<(UnixDatagram, crate::user_net::Egress)> {
        let (router, egress) = self.user.as_mut()?;
        Some((router.take()?, *egress))
    }
    pub(super) fn paired(socket: UnixDatagram, client: bool) -> io::Result<Self> {
        crate::kvm::require_datagram(&socket)?;
        if !socket.local_addr()?.is_unnamed() || !socket.peer_addr()?.is_unnamed() {
            return Err(invalid(
                "paired Ethernet requires a private Unix socketpair on stdin",
            ));
        }
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        socket.set_write_timeout(Some(Duration::from_millis(1)))?;
        let (local, other) = if client {
            (CLIENT, SERVER)
        } else {
            (SERVER, CLIENT)
        };
        Ok(Self {
            local,
            other,
            wire: Some(socket),
            user: None,
            time: false,
        })
    }
    pub(super) fn with_time(mut self) -> Self {
        self.time = true;
        self
    }
    pub(super) fn feed_pair(socket: UnixDatagram, serving: bool) -> io::Result<Self> {
        let mut nic = Self::paired(socket, serving)?;
        // The stock td-app accepts only the canonical VM feed endpoint.
        let guest = [10, 0, 2, 15];
        let feed = [10, 0, 2, 2];
        (nic.local.ip, nic.other.ip) = if serving {
            (feed, guest)
        } else {
            (guest, feed)
        };
        Ok(nic)
    }
    pub(super) fn cloud_route(&mut self) -> io::Result<()> {
        if self.wire.is_none() || self.local.ip != SERVER.ip {
            return Err(invalid("--cloud requires --net pair-server"));
        }
        self.local.router = Some(self.other.ip);
        Ok(())
    }
    pub(super) fn mac(&self) -> &[u8; 6] {
        &self.local.mac
    }
    pub(super) fn receiver(&self) -> io::Result<Option<UnixDatagram>> {
        self.wire.as_ref().map(UnixDatagram::try_clone).transpose()
    }
    pub(super) fn accepts(&self, frame: &[u8]) -> bool {
        if self.user.is_some() {
            // The router owns the segment: its unicast and its broadcasts.
            return frame.len() >= 14
                && frame.get(6..12) == Some(&self.other.mac)
                && (frame.get(..6) == Some(&self.local.mac) || frame.get(..6) == Some(&BROADCAST));
        }
        self.wire.is_some() && for_peer(frame, self.other, self.local)
    }
}

/// Unicast to the other NIC, or an ARP request for its lease. DHCP and DNS
/// terminate locally even when a second machine is attached.
fn for_peer(frame: &[u8], from: Address, to: Address) -> bool {
    frame.len() >= 14
        && frame.get(6..12) == Some(&from.mac)
        && (frame.get(..6) == Some(&to.mac)
            || (frame.get(..6) == Some(&BROADCAST)
                && frame.get(12..14) == Some(&[8, 6])
                && frame.get(38..42) == Some(&to.ip)))
}

pub(super) fn transmit<'a>(
    nic: &Nic,
    mem: &File,
    chain: &[Descriptor],
    frame: &mut [u8; MAX_PACKET],
    reply: &'a mut [u8; MAX_PACKET],
) -> io::Result<Option<&'a [u8]>> {
    if chain.iter().any(|d| d.flags & 2 != 0) {
        return Err(invalid("writable Ethernet transmit buffer"));
    }
    let mut used = 0;
    for d in chain {
        let Some(dst) = frame
            .get_mut(used..)
            .and_then(|b| b.get_mut(..d.len as usize))
        else {
            return Ok(None);
        };
        mem.read_exact_at(dst, d.addr)?;
        used += dst.len();
    }
    let Some((hdr, ethernet)) = frame
        .get(..used)
        .and_then(|b| b.split_first_chunk::<HEADER>())
    else {
        return Ok(None);
    };
    // No negotiated checksum or GSO offload.
    if hdr.get(..2) != Some(&[0, 0]) {
        return Ok(None);
    }
    if let Some(wire) = &nic.wire {
        // On the user network every frame is the router's to answer.
        if nic.user.is_some() || for_peer(ethernet, nic.local, nic.other) {
            match wire.send(ethernet) {
                Ok(_) => (),
                // Link congestion and a peer that has powered off lose the frame.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::NotConnected
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
            return Ok(None);
        }
    }
    let (rx_header, payload) = reply.split_at_mut(HEADER);
    rx_header.fill(0);
    let time = nic.time.then(SystemTime::now);
    let time = time.and_then(|now| now.duration_since(SystemTime::UNIX_EPOCH).ok());
    Ok(answer(nic.local, time, ethernet, payload).and_then(|n| reply.get(..HEADER + n)))
}

pub(super) fn receive(mem: &File, chain: &[Descriptor], mut packet: &[u8]) -> io::Result<u32> {
    if chain.iter().any(|d| d.flags & 2 == 0) {
        return Err(invalid("read-only Ethernet receive buffer"));
    }
    if chain.iter().map(|d| u64::from(d.len)).sum::<u64>() < packet.len() as u64 {
        return Ok(0);
    }
    let len = packet.len() as u32;
    for d in chain {
        let (bytes, tail) = packet.split_at(packet.len().min(d.len as usize));
        mem.write_all_at(bytes, d.addr)?;
        packet = tail;
        if packet.is_empty() {
            break;
        }
    }
    Ok(len)
}

pub(super) fn put(buf: &mut [u8], at: usize, data: &[u8]) -> Option<()> {
    buf.get_mut(at..)?
        .get_mut(..data.len())?
        .copy_from_slice(data);
    Some(())
}

pub(super) fn word(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*buf.get(at..)?.first_chunk()?))
}

/// Internet checksum with an optional IPv4 pseudo-header sum.
pub(super) fn checksum(buf: &[u8], mut sum: u32) -> u16 {
    let (pairs, remainder) = buf.as_chunks::<2>();
    for pair in pairs {
        sum += u32::from(u16::from_be_bytes(*pair));
    }
    if let [hi] = remainder {
        sum += u32::from(*hi) << 8;
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn udp_sum(ip: &[u8; 20], udp: &[u8]) -> Option<u16> {
    let addresses = u32::from(!checksum(ip.get(12..)?, 0));
    Some(checksum(
        udp,
        addresses + 17 + u32::try_from(udp.len()).ok()?,
    ))
}

/// The hosts of the segment that this process plays: the first, and with a
/// `time` its time servers.
fn played(local: Address, time: Option<Duration>, at: &[u8]) -> bool {
    let mut clocks = CLOCKS.iter().filter(|_| time.is_some());
    at == local.host(1) || clocks.any(|(_, host)| at == local.host(*host))
}

fn answer(local: Address, time: Option<Duration>, frame: &[u8], out: &mut [u8]) -> Option<usize> {
    let (eth, payload) = frame.split_first_chunk::<14>()?;
    if eth.get(6..12)? != local.mac || !(eth.get(..6)? == PEER_MAC || eth.get(..6)? == BROADCAST) {
        return None;
    }
    let (header, reply) = out.split_first_chunk_mut::<14>()?;
    put(header, 0, &local.mac)?;
    put(header, 6, &PEER_MAC)?;
    put(header, 12, eth.get(12..)?)?;
    match word(eth, 12)? {
        0x0806 => {
            if payload.get(..8)? != [0, 1, 8, 0, 6, 4, 0, 1]
                || payload.get(8..14)? != local.mac
                || !played(local, time, payload.get(24..28)?)
            {
                return None;
            }
            put(reply, 0, &[0, 1, 8, 0, 6, 4, 0, 2])?;
            put(reply, 8, &PEER_MAC)?;
            put(reply, 14, payload.get(24..28)?)?;
            put(reply, 18, &local.mac)?;
            put(reply, 24, payload.get(14..18)?)?;
            Some(42)
        }
        0x0800 => {
            let packet = payload.get(..usize::from(word(payload, 2)?))?;
            let (ip, udp) = packet.split_first_chunk::<20>()?;
            if ip.first() != Some(&0x45)
                || ip.get(9) != Some(&17)
                || word(ip, 6)? & 0xbfff != 0
                || checksum(ip, 0) != 0
            {
                return None;
            }
            if usize::from(word(udp, 4)?) != udp.len()
                || (word(udp, 6)? != 0 && udp_sum(ip, udp)? != 0)
            {
                return None;
            }
            let (ports, data) = udp.split_first_chunk::<8>()?;
            let (ipout, rest) = reply.split_first_chunk_mut::<20>()?;
            let (udpout, response) = rest.split_first_chunk_mut::<8>()?;
            let asked: [u8; 4] = ip.get(16..20)?.try_into().ok()?;
            let first = local.host(1);
            let (size, from, dest) = match (word(ports, 0)?, word(ports, 2)?) {
                (68, 67) if asked == [255; 4] || asked == first => {
                    let size = dhcp(local.lease(), data, response)?;
                    put(header, 0, &BROADCAST)?;
                    (size, first, [255; 4])
                }
                (_, 53) if ip.get(12..16)? == local.ip && asked == first => {
                    let size = dns(local, time.is_some(), data, response)?;
                    (size, first, local.ip)
                }
                (_, 123)
                    if ip.get(12..16)? == local.ip
                        && asked != first
                        && played(local, time, &asked) =>
                {
                    (ntp(time?, data, response)?, asked, local.ip)
                }
                _ => return None,
            };
            let total = u16::try_from(size + 28).ok()?;
            ipout.fill(0);
            put(ipout, 0, &[0x45, 0])?;
            put(ipout, 2, &total.to_be_bytes())?;
            put(ipout, 8, &[64, 17])?;
            put(ipout, 12, &from)?;
            put(ipout, 16, &dest)?;
            let check = checksum(ipout, 0);
            put(ipout, 10, &check.to_be_bytes())?;
            put(udpout, 0, ports.get(2..4)?)?;
            put(udpout, 2, ports.get(..2)?)?;
            put(udpout, 4, &(total - 20).to_be_bytes())?;
            put(udpout, 6, &[0, 0])?;
            let datagram = rest.get_mut(..usize::from(total) - 20)?;
            let check = udp_sum(ipout, datagram)?;
            put(
                datagram,
                6,
                &(if check == 0 { 0xffff } else { check }).to_be_bytes(),
            )?;
            Some(14 + usize::from(total))
        }
        _ => None,
    }
}

/// What a DHCP server offers its one client.
#[derive(Clone, Copy)]
pub(super) struct Lease {
    pub(super) mac: [u8; 6],
    pub(super) ip: [u8; 4],
    pub(super) server: [u8; 4],
    pub(super) dns: [u8; 4],
    pub(super) router: Option<[u8; 4]>,
}

impl Address {
    // The private segment's responder is the server, DNS and only router.
    fn lease(self) -> Lease {
        Lease {
            mac: self.mac,
            ip: self.ip,
            server: self.host(1),
            dns: self.host(1),
            router: self.router,
        }
    }
}

pub(super) fn dhcp(local: Lease, request: &[u8], reply: &mut [u8]) -> Option<usize> {
    let (boot, mut opts) = request.split_first_chunk::<240>()?;
    let cookie = [99, 130, 83, 99];
    if boot.get(..3)? != [1, 1, 6] || boot.get(28..34)? != local.mac || boot.get(236..)? != cookie {
        return None;
    }
    let mut kind = None;
    let mut requested = None;
    let mut server = None;
    loop {
        let (&code, tail) = opts.split_first()?;
        opts = tail;
        match code {
            0 => continue,
            255 => break,
            _ => {}
        }
        let (&len, tail) = opts.split_first()?;
        let (v, rest) = tail.split_at_checked(usize::from(len))?;
        opts = rest;
        match code {
            53 if kind.is_none() => {
                let [ty] = v else { return None };
                kind = Some(*ty);
            }
            50 if requested.is_none() => requested = Some(v),
            54 if server.is_none() => server = Some(v),
            50 | 53 | 54 => return None,
            _ => {}
        }
    }
    let ty = match kind? {
        1 => 2,
        3 if server.is_none_or(|s| s == local.server)
            && (requested == Some(local.ip.as_slice())
                || (requested.is_none() && boot.get(12..16)? == local.ip)) =>
        {
            5
        }
        _ => return None,
    };
    let (head, tail) = reply.split_first_chunk_mut::<240>()?;
    head.fill(0);
    put(head, 0, &[2, 1, 6, 0])?;
    put(head, 4, boot.get(4..8)?)?;
    put(head, 10, boot.get(10..12)?)?;
    put(head, 16, &local.ip)?;
    put(head, 28, &local.mac)?;
    put(head, 236, &cookie)?;
    // Only a cloud server or the user network routes off-subnet traffic.
    let [a, b, c, server] = local.server;
    let [d, e, f, dns] = local.dns;
    let options = [
        53, 1, ty, 54, 4, a, b, c, server, 1, 4, 255, 255, 255, 0, 6, 4, d, e, f, dns, 51, 4, 0, 0,
        14, 16,
    ];
    let pad = tail.get_mut(..60)?;
    pad.fill(0);
    put(pad, 0, &options)?;
    let mut end = options.len();
    if let Some(router) = local.router {
        put(pad, end, &[3, 4])?;
        put(pad, end + 2, &router)?;
        end += 6;
    }
    put(pad, end, &[255])?;
    Some(300)
}

/// One SNTP reply that says `now`. The segment is this process, so the time
/// is the same when the request came and when the reply goes.
fn ntp(now: Duration, request: &[u8], reply: &mut [u8]) -> Option<usize> {
    let sent = request.get(40..48).filter(|_| request.len() == 48)?;
    if request.first()? & 7 != 3 {
        return None;
    }
    // Seconds since 1900, which begin anew in 2036, and their fraction.
    let seconds = now.as_secs().checked_add(2_208_988_800)? & u64::from(u32::MAX);
    let fraction = (u64::from(now.subsec_nanos()) << 32) / 1_000_000_000;
    let now = ((seconds << 32) | fraction).to_be_bytes();
    reply.get_mut(..48)?.fill(0);
    // Version 4, a server, with a reference clock of its own.
    put(reply, 0, &[0x24, 1])?;
    put(reply, 16, &now)?;
    put(reply, 24, sent)?;
    put(reply, 32, &now)?;
    put(reply, 40, &now)?;
    Some(48)
}

fn dns(local: Address, time: bool, query: &[u8], reply: &mut [u8]) -> Option<usize> {
    let (head, q) = query.split_first_chunk::<12>()?;
    let (name, kind) = q.split_last_chunk::<4>()?;
    if word(head, 2)? & !0x0100 != 0 || head.get(4..)? != [0, 1, 0, 0, 0, 0, 0, 0] {
        return None;
    }
    let mut clocks = CLOCKS.iter().filter(|_| time);
    let host = match clocks.find(|(clock, _)| *clock == name) {
        Some((_, host)) => *host,
        None if name == FIXTURE => 42,
        None => return None,
    };
    let known = match kind {
        [0, 1, 0, 1] => true,
        // There is no IPv6 address, for which a resolver would wait.
        [0, 28, 0, 1] if host != 42 => false,
        _ => return None,
    };
    put(reply, 0, head)?;
    put(reply, 2, &(0x8400 | word(head, 2)?).to_be_bytes())?;
    put(reply, 12, q)?;
    if !known {
        return Some(12 + q.len());
    }
    put(reply, 6, &[0, 1])?;
    let [a, b, c, host] = local.host(host);
    let rr = [0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, a, b, c, host];
    put(reply, 12 + q.len(), &rr)?;
    Some(12 + q.len() + rr.len())
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn paired_link_accepts_only_a_datagram_pair_and_frames_for_its_peer() -> io::Result<()> {
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        let (a, _b) = UnixStream::pair()?;
        assert!(Nic::paired(UnixDatagram::from(OwnedFd::from(a)), true).is_err());
        let (a, b) = UnixDatagram::pair()?;
        // O_NONBLOCK on the inherited description must not defeat the receive timeout.
        a.set_nonblocking(true)?;
        let left = Nic::paired(a, false)?;
        let recv = left
            .receiver()?
            .ok_or_else(|| invalid("missing receiver"))?;
        let started = std::time::Instant::now();
        let idle = recv.recv(&mut [0]);
        assert!(idle.is_err_and(|e| matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )));
        assert!(started.elapsed() >= Duration::from_millis(50));
        let right = Nic::paired(b, true)?;
        let mut frame = [0; 42];
        frame[..6].copy_from_slice(left.mac());
        frame[6..12].copy_from_slice(right.mac());
        assert!(left.accepts(&frame));
        assert!(!left.accepts(&frame[..12]));
        assert!(!right.accepts(&frame));
        frame[..6].copy_from_slice(&BROADCAST);
        frame[12..14].copy_from_slice(&[8, 6]);
        frame[38..42].copy_from_slice(&SERVER.ip);
        assert!(left.accepts(&frame));
        frame[38..42].copy_from_slice(&PEER);
        assert!(!left.accepts(&frame));
        Ok(())
    }

    #[test]
    fn feed_pair_owns_the_canonical_endpoint_on_a_private_link() -> io::Result<()> {
        let (a, b) = UnixDatagram::pair()?;
        let mut guest = Nic::feed_pair(a, false)?;
        let feed = Nic::feed_pair(b, true)?;
        assert_eq!(guest.local.ip, [10, 0, 2, 15]);
        assert_eq!(feed.local.ip, [10, 0, 2, 2]);
        assert_eq!(guest.other.ip, feed.local.ip);
        assert_eq!(guest.local.host(1), [10, 0, 2, 1]);
        assert!(guest.cloud_route().is_err());
        Ok(())
    }

    #[test]
    fn dns_answers_only_the_private_question_and_address() {
        let question=b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07fixture\x04test\x00\x00\x01\x00\x01";
        let mut packet = vec![0; 42 + question.len()];
        packet[..6].copy_from_slice(&PEER_MAC);
        packet[6..12].copy_from_slice(&MAC);
        packet[12..14].copy_from_slice(&[8, 0]);
        let (header, udp) = packet[14..].split_at_mut(20);
        header[0] = 0x45;
        header[2..4].copy_from_slice(&((20 + udp.len()) as u16).to_be_bytes());
        header[8..10].copy_from_slice(&[64, 17]);
        header[12..16].copy_from_slice(&LEASE);
        header[16..20].copy_from_slice(&PEER);
        let sum = checksum(header, 0);
        header[10..12].copy_from_slice(&sum.to_be_bytes());
        udp[..4].copy_from_slice(&[0x05, 0x39, 0, 53]);
        let len = (udp.len() as u16).to_be_bytes();
        udp[4..6].copy_from_slice(&len);
        udp[8..].copy_from_slice(question);
        let mut reply = [0u8; 1514];
        let end = answer(SERVER, None, &packet, &mut reply).unwrap();
        assert_eq!(&reply[end - 4..end], &[192, 0, 2, 42]);
        assert_eq!(&reply[34..38], &[0, 53, 0x05, 0x39]);
        assert_eq!(&reply[42..44], &[0x12, 0x34]);
        assert_eq!(
            udp_sum(reply[14..34].try_into().unwrap(), &reply[34..end]),
            Some(0)
        );
        // A nonzero but incorrect UDP checksum and a different DNS name are both dropped.
        packet[40..42].copy_from_slice(&1u16.to_be_bytes());
        assert!(answer(SERVER, None, &packet, &mut reply).is_none());
        packet[40..42].fill(0);
        packet[55] = b'x';
        assert!(answer(SERVER, None, &packet, &mut reply).is_none());
        for len in 0..packet.len() {
            assert!(answer(SERVER, None, &packet[..len], &mut reply).is_none());
        }
    }

    #[test]
    fn the_time_servers_answer_only_where_the_segment_has_them() {
        let datagram = |to: [u8; 4], port: u16, data: &[u8]| {
            let mut packet = vec![0; 42 + data.len()];
            packet[..6].copy_from_slice(&PEER_MAC);
            packet[6..12].copy_from_slice(&MAC);
            packet[12..14].copy_from_slice(&[8, 0]);
            let (header, udp) = packet[14..].split_at_mut(20);
            header[0] = 0x45;
            header[2..4].copy_from_slice(&((28 + data.len()) as u16).to_be_bytes());
            header[8..10].copy_from_slice(&[64, 17]);
            header[12..16].copy_from_slice(&LEASE);
            header[16..20].copy_from_slice(&to);
            let sum = checksum(header, 0);
            header[10..12].copy_from_slice(&sum.to_be_bytes());
            udp[..2].copy_from_slice(&[0x05, 0x39]);
            udp[2..4].copy_from_slice(&port.to_be_bytes());
            udp[4..6].copy_from_slice(&((8 + data.len()) as u16).to_be_bytes());
            udp[8..].copy_from_slice(data);
            packet
        };
        let now = Some(Duration::from_millis(1_600_000_000_500));
        let mut reply = [0u8; 1514];
        for (name, host) in CLOCKS {
            let at = [192, 0, 2, *host];
            let mut question = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00".to_vec();
            question.extend_from_slice(name);
            question.extend_from_slice(&[0, 1, 0, 1]);
            let packet = datagram(PEER, 53, &question);
            let end = answer(SERVER, now, &packet, &mut reply).unwrap();
            assert_eq!(&reply[48..50], &[0, 1]);
            assert_eq!(&reply[end - 4..end], &at);
            assert!(answer(SERVER, None, &packet, &mut reply).is_none());
            // An IPv6 address there is none, and that is an answer.
            let kind = question.len() - 3;
            question[kind] = 28;
            let packet = datagram(PEER, 53, &question);
            let end = answer(SERVER, now, &packet, &mut reply).unwrap();
            assert_eq!((end, &reply[48..50]), (42 + question.len(), &[0, 0][..]));

            let mut arp = vec![0; 42];
            arp[..6].copy_from_slice(&BROADCAST);
            arp[6..12].copy_from_slice(&MAC);
            arp[12..22].copy_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
            arp[22..28].copy_from_slice(&MAC);
            arp[28..32].copy_from_slice(&LEASE);
            arp[38..42].copy_from_slice(&at);
            assert_eq!(answer(SERVER, now, &arp, &mut reply), Some(42));
            assert_eq!(&reply[28..32], &at);
            assert!(answer(SERVER, None, &arp, &mut reply).is_none());

            let mut request = [0; 48];
            request[0] = (4 << 3) | 3;
            request[40..].copy_from_slice(b"a nonce.");
            let packet = datagram(at, 123, &request);
            assert_eq!(answer(SERVER, now, &packet, &mut reply), Some(90));
            assert_eq!(&reply[26..30], &at);
            assert_eq!(&reply[42..44], &[0x24, 1]);
            assert_eq!(&reply[66..74], b"a nonce.");
            let said = (1_600_000_000u64 + 2_208_988_800) << 32 | 1 << 31;
            for stamp in [58, 74, 82] {
                assert_eq!(reply[stamp..stamp + 8], said.to_be_bytes());
            }
            assert!(answer(SERVER, None, &packet, &mut reply).is_none());
            // Neither another host nor another kind of packet.
            let packet = datagram(PEER, 123, &request);
            assert!(answer(SERVER, now, &packet, &mut reply).is_none());
            request[0] = (4 << 3) | 4;
            let packet = datagram(at, 123, &request);
            assert!(answer(SERVER, now, &packet, &mut reply).is_none());
        }
    }

    #[test]
    fn dhcp_selects_only_the_private_lease_and_server() {
        let mut packet = vec![0u8; 240];
        packet[..3].copy_from_slice(&[1, 1, 6]);
        packet[4..8].copy_from_slice(&[1, 2, 3, 4]);
        packet[28..34].copy_from_slice(&MAC);
        packet[236..240].copy_from_slice(&[99, 130, 83, 99]);
        packet.extend_from_slice(&[53, 1, 3, 50, 4, 192, 0, 2, 2, 54, 4, 192, 0, 2, 1, 255]);
        let mut out = [0u8; 300];
        assert_eq!(dhcp(SERVER.lease(), &packet, &mut out), Some(300));
        assert_eq!(&out[4..8], &[1, 2, 3, 4]);
        assert_eq!(&out[16..20], &LEASE);
        assert_eq!(out[242], 5);
        assert_eq!(out[267], 255);
        let (server, client) = UnixDatagram::pair().unwrap();
        let mut routed = Nic::paired(server, false).unwrap();
        routed.cloud_route().unwrap();
        assert!(Nic::paired(client, true).unwrap().cloud_route().is_err());
        assert!(Nic::isolated().cloud_route().is_err());
        assert_eq!(dhcp(routed.local.lease(), &packet, &mut out), Some(300));
        assert_eq!(&out[267..274], &[3, 4, 192, 0, 2, 3, 255]);
        packet[254] = 42;
        assert_eq!(dhcp(SERVER.lease(), &packet, &mut out), None);
        packet[254] = 1;
        packet[248] = 7;
        assert_eq!(dhcp(SERVER.lease(), &packet, &mut out), None);
    }
}
