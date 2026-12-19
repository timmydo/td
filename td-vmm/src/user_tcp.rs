//! The user network's TCP peer: it terminates the guest's connections and
//! relays them over host `TcpStream`s, and opens connections to the guest
//! for the inbound forward (td-vmm/DESIGN.md, "User network", "Inbound
//! forward").
use crate::network::{checksum, put, word};
use crate::user_net::{delivered, pseudo, seal, GATEWAY, GUEST, TCP};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, SocketAddrV4, TcpStream},
    os::unix::net::{UnixDatagram, UnixListener, UnixStream},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub(super) const CONNECTIONS: usize = 256;
/// Each connection's host-to-guest send buffer.
const BUFFER: usize = 32 * 1024;
const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;
const MSS: u16 = 1460;
/// The guest's MSS when it names none (RFC 9293).
const DEFAULT_MSS: u16 = 536;
const WINDOW: u16 = 65535;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RTO: Duration = Duration::from_millis(200);
const MAX_RTO: Duration = Duration::from_millis(3200);
const MAX_RETRIES: u8 = 12;
const CONNECT_STACK: usize = 64 * 1024;
/// How long a connection may go unheard before a keepalive asks the
/// guest whether its socket still exists; a vanished one answers RST.
const KEEPALIVE: Duration = Duration::from_secs(120);
/// Concurrent connections of the inbound forward, within `CONNECTIONS`.
const FORWARDS: usize = 16;
/// The router's source ports toward the guest for the forward.
const FORWARD_PORTS: std::ops::RangeInclusive<u16> = 49152..=65535;

/// One checked TCP segment the guest sent.
pub(super) struct Segment<'a> {
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    data: &'a [u8],
}

impl Segment<'_> {
    pub(super) fn dport(&self) -> u16 {
        self.dport
    }
}

pub(super) fn segment<'a>(src: [u8; 4], dst: [u8; 4], bytes: &'a [u8]) -> Option<Segment<'a>> {
    let offset = usize::from(*bytes.get(12)? >> 4) * 4;
    if offset < 20 || checksum(bytes, pseudo(src, dst, TCP, bytes.len())?) != 0 {
        return None;
    }
    let mut options = bytes.get(20..offset)?;
    let mut mss = None;
    while let Some((&kind, rest)) = options.split_first() {
        match kind {
            0 => break,
            1 => options = rest,
            _ => {
                let len = usize::from(*rest.first()?);
                let value = options.get(2..len)?;
                if kind == 2 {
                    // MSS is exactly four bytes; another length is malformed.
                    let [hi, lo] = value else { return None };
                    mss = Some(u16::from_be_bytes([*hi, *lo]));
                }
                options = options.get(len.max(2)..)?;
            }
        }
    }
    let number = |at: usize| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    Some(Segment {
        sport: word(bytes, 0)?,
        dport: word(bytes, 2)?,
        seq: number(4)?,
        ack: number(8)?,
        flags: *bytes.get(13)?,
        window: word(bytes, 14)?,
        mss,
        data: bytes.get(offset..)?,
    })
}

enum Link {
    Connecting(JoinHandle<io::Result<TcpStream>>),
    /// The guest reset while connecting: the slot waits for the thread.
    Abandoned(JoinHandle<io::Result<TcpStream>>),
    Open(Host),
}

/// The host end of a connection: an outbound socket, or a client of the
/// inbound forward.
enum Host {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Host {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }
    fn shutdown_write(&self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(Shutdown::Write),
            Self::Unix(s) => s.shutdown(Shutdown::Write),
        }
    }
}

struct Conn {
    /// The router opened this connection toward the guest for the inbound
    /// forward: `syn_acked` then means the guest's SYN-ACK arrived.
    active: bool,
    guest_port: u16,
    ip: [u8; 4],
    port: u16,
    link: Link,
    iss: u32,
    rcv_nxt: u32,
    /// The guest's window and maximum segment.
    window: u16,
    mss: u16,
    /// Sequence number of the first unacknowledged data byte.
    una: u32,
    /// The send ring: the first unacknowledged byte, bytes held, and the
    /// send cursor, which a retransmission rewinds.
    head: usize,
    held: usize,
    sent: usize,
    /// The most bytes past `una` ever sent, and whether a FIN ever was:
    /// what the guest may acknowledge, whatever the cursor says.
    high: usize,
    fin_high: bool,
    syn_acked: bool,
    /// The FIN went out since the last rewind.
    fin_sent: bool,
    fin_acked: bool,
    host_eof: bool,
    /// Host error or retry exhaustion awaiting a writable wire.
    reset_pending: bool,
    guest_fin: bool,
    rto: Duration,
    deadline: Option<Instant>,
    retries: u8,
    /// The window advertised to the guest: zero while the host socket
    /// refuses its bytes, until `reopen` offers it again.
    rcv_window: u16,
    reopen: Option<Instant>,
    /// The last segment from the guest, for the keepalive.
    heard: Instant,
}

impl Conn {
    /// A segment to the guest on this connection: it acknowledges
    /// everything taken and advertises the connection's window.
    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        congested: &mut bool,
        out: &mut [u8],
        wire: &UnixDatagram,
        seq: u32,
        flags: u8,
        mss: bool,
        len: usize,
    ) -> io::Result<bool> {
        emitted(
            congested,
            out,
            wire,
            self.ip,
            self.port,
            self.guest_port,
            seq,
            self.rcv_nxt,
            flags,
            mss,
            len,
            self.rcv_window,
        )
    }
    fn outstanding(&self) -> bool {
        !self.syn_acked || self.high > 0 || (self.fin_high && !self.fin_acked)
    }
    /// The sequence number for an ACK or reset: past what was sent, but
    /// never beyond the guest's window, which a zero-window guest enforces
    /// strictly (RFC 9293 acceptability) after refusing a probe byte.
    fn ack_seq(&self) -> u32 {
        let data = self.high.min(usize::from(self.window));
        let fin = self.fin_high
            && (self.fin_acked || (data == self.high && usize::from(self.window) > data));
        self.una
            .wrapping_add(data as u32)
            .wrapping_add(u32::from(fin))
    }
    /// Back to the oldest unacknowledged byte; an unacknowledged FIN goes
    /// again after the data before it.
    fn rewind(&mut self) {
        self.sent = 0;
        if !self.fin_acked {
            self.fin_sent = false;
        }
    }
    /// The handshake segment the router sends: a SYN toward the guest for
    /// the forward, a SYN-ACK answering the guest's SYN otherwise.
    fn opening(&self) -> u8 {
        if self.active {
            SYN
        } else {
            SYN | ACK
        }
    }
    fn send_opening(
        &mut self,
        congested: &mut bool,
        out: &mut [u8],
        wire: &UnixDatagram,
        now: Instant,
    ) -> io::Result<()> {
        // The router's own SYN counts even when the wire lost it: the guest
        // may never drain, and the attempt must still end.
        if self.send(congested, out, wire, self.iss, self.opening(), true, 0)? || self.active {
            self.arm(now);
        }
        Ok(())
    }

    fn arm(&mut self, now: Instant) {
        if self.deadline.is_none() {
            self.deadline = now.checked_add(self.rto);
        }
    }
}

pub(super) struct Tcp {
    conns: [Option<Conn>; CONNECTIONS],
    ring: td_alloc::Buffer<u8>,
    /// A frame was lost to a full wire this pass: the rest of the pass
    /// sends nothing more, rather than wait out each frame's timeout.
    pub(super) congested: bool,
    /// Where the next pass starts, so a slot that fills the wire first
    /// cannot starve the ones after it.
    next: usize,
    iss: u32,
    started: Instant,
    /// The inbound forward: its listener and the guest port it reaches.
    forward: Option<(UnixListener, u16)>,
    /// The next source port the forward tries.
    forward_port: u16,
}

/// Writes a TCP header from `remote` to the guest for `len` data bytes
/// already at offset 54 (or 58 with an MSS option) and seals the frame.
#[allow(clippy::too_many_arguments)]
fn emit(
    congested: &mut bool,
    out: &mut [u8],
    wire: &UnixDatagram,
    ip: [u8; 4],
    port: u16,
    guest_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    mss: bool,
    len: usize,
) -> io::Result<()> {
    emitted(
        congested, out, wire, ip, port, guest_port, seq, ack, flags, mss, len, WINDOW,
    )
    .map(|_| ())
}

/// `emit` advertising `window`, saying whether the frame reached the wire.
/// Once a frame is lost this pass (`congested`) nothing more is sent: the
/// router waits out at most one write timeout per pass.
#[allow(clippy::too_many_arguments)]
fn emitted(
    congested: &mut bool,
    out: &mut [u8],
    wire: &UnixDatagram,
    ip: [u8; 4],
    port: u16,
    guest_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    mss: bool,
    len: usize,
    window: u16,
) -> io::Result<bool> {
    if *congested {
        return Ok(false);
    }
    let header = if mss { 24 } else { 20 };
    let frame = (|| {
        let tcp = out.get_mut(34..34 + header)?;
        tcp.fill(0);
        put(tcp, 0, &port.to_be_bytes())?;
        put(tcp, 2, &guest_port.to_be_bytes())?;
        put(tcp, 4, &seq.to_be_bytes())?;
        put(tcp, 8, &ack.to_be_bytes())?;
        put(tcp, 12, &[(header as u8 / 4) << 4, flags])?;
        put(tcp, 14, &window.to_be_bytes())?;
        if mss {
            put(tcp, 20, &[2, 4])?;
            put(tcp, 22, &MSS.to_be_bytes())?;
        }
        seal(out, crate::network::MAC, ip, GUEST, TCP, header + len)
    })();
    let Some(frame) = frame else {
        return Ok(false);
    };
    let sent = delivered(wire, out.get(..frame))?;
    *congested |= !sent;
    Ok(sent)
}

/// A reset answering `seg` for a connection that does not exist.
fn refuse(
    congested: &mut bool,
    out: &mut [u8],
    wire: &UnixDatagram,
    dst: [u8; 4],
    seg: &Segment<'_>,
) -> io::Result<()> {
    if seg.flags & RST != 0 {
        return Ok(());
    }
    let consumed = (seg.data.len() as u32)
        .wrapping_add(u32::from(seg.flags & SYN != 0))
        .wrapping_add(u32::from(seg.flags & FIN != 0));
    let (seq, ack, flags) = if seg.flags & ACK != 0 {
        (seg.ack, 0, RST)
    } else {
        (0, seg.seq.wrapping_add(consumed), RST | ACK)
    };
    emit(
        congested, out, wire, dst, seg.dport, seg.sport, seq, ack, flags, false, 0,
    )
}

impl Tcp {
    pub(super) fn new() -> io::Result<Self> {
        let refused = |_| io::Error::from(io::ErrorKind::OutOfMemory);
        let budget = td_alloc::Budget::with_reservation_limit(
            CONNECTIONS * BUFFER + td_alloc::Budget::metadata_bytes(),
            1,
        )
        .map_err(refused)?;
        let ring = td_alloc::Buffer::filled(&budget, CONNECTIONS * BUFFER, 0).map_err(refused)?;
        Ok(Self {
            conns: std::array::from_fn(|_| None),
            ring,
            congested: false,
            next: 0,
            iss: 0,
            started: Instant::now(),
            forward: None,
            forward_port: *FORWARD_PORTS.start(),
        })
    }

    /// Serve the inbound forward: each client of `listener` becomes a
    /// connection the router opens to the guest's `guest_port`.
    pub(super) fn forward(&mut self, listener: UnixListener, guest_port: u16) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        self.forward = Some((listener, guest_port));
        Ok(())
    }

    /// New clients of the inbound forward, each opening a connection from
    /// the gateway to the guest; true when any arrived. A client beyond
    /// the forward's share of the table, or with no free source port, is
    /// closed at once.
    fn accept(&mut self, now: Instant) -> bool {
        let Some((listener, guest_port)) = &self.forward else {
            return false;
        };
        let guest_port = *guest_port;
        let mut busy = false;
        for _ in 0..FORWARDS {
            // A failed accept, such as a full descriptor table, waits for
            // the next pass rather than stopping the router.
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            busy = true;
            let forwarded = self.conns.iter().flatten().filter(|c| c.active).count();
            let Some(slot) = self.conns.iter().position(Option::is_none) else {
                continue;
            };
            if forwarded >= FORWARDS || stream.set_nonblocking(true).is_err() {
                continue;
            }
            // The next source port no forwarded connection holds.
            let span = usize::from(FORWARD_PORTS.end() - FORWARD_PORTS.start()) + 1;
            let mut port = None;
            for _ in 0..span {
                let candidate = self.forward_port;
                self.forward_port = if candidate == *FORWARD_PORTS.end() {
                    *FORWARD_PORTS.start()
                } else {
                    candidate + 1
                };
                let taken =
                    self.conns.iter().flatten().any(|c| {
                        c.ip == GATEWAY && c.port == candidate && c.guest_port == guest_port
                    });
                if !taken {
                    port = Some(candidate);
                    break;
                }
            }
            let Some(port) = port else {
                continue;
            };
            let elapsed = now.saturating_duration_since(self.started).as_nanos() as u32;
            self.iss = self.iss.wrapping_add(64_000).wrapping_add(elapsed);
            let iss = self.iss;
            if let Some(entry) = self.conns.get_mut(slot) {
                *entry = Some(Conn {
                    active: true,
                    guest_port,
                    ip: GATEWAY,
                    port,
                    link: Link::Open(Host::Unix(stream)),
                    iss,
                    rcv_nxt: 0,
                    window: 0,
                    mss: DEFAULT_MSS,
                    una: iss.wrapping_add(1),
                    head: 0,
                    held: 0,
                    sent: 0,
                    high: 0,
                    fin_high: false,
                    syn_acked: false,
                    fin_sent: false,
                    fin_acked: false,
                    host_eof: false,
                    reset_pending: false,
                    guest_fin: false,
                    rto: RTO,
                    deadline: None,
                    retries: 0,
                    rcv_window: WINDOW,
                    reopen: None,
                    heard: now,
                });
            }
        }
        busy
    }

    fn find(&self, guest_port: u16, ip: [u8; 4], port: u16) -> Option<usize> {
        self.conns.iter().position(|conn| {
            conn.as_ref()
                .is_some_and(|c| c.guest_port == guest_port && c.ip == ip && c.port == port)
        })
    }

    /// One segment the guest sent to `dst`.
    pub(super) fn guest(
        &mut self,
        out: &mut [u8],
        wire: &UnixDatagram,
        dst: [u8; 4],
        host: Option<SocketAddrV4>,
        seg: &Segment<'_>,
        now: Instant,
    ) -> io::Result<()> {
        let Some(slot) = self.find(seg.sport, dst, seg.dport) else {
            if seg.flags & (SYN | ACK | RST | FIN) == SYN {
                return self.open(out, wire, dst, host, seg, now);
            }
            return refuse(&mut self.congested, out, wire, dst, seg);
        };
        let Some(entry) = self.conns.get_mut(slot) else {
            return Ok(());
        };
        let Some(conn) = entry.as_mut() else {
            return Ok(());
        };
        // The router's SYN toward the guest is outstanding (SYN-SENT,
        // RFC 9293): only a segment acknowledging it counts. A SYN-ACK
        // synchronizes, a reset refuses the forward, a wrong ACK gets a
        // reset at that acknowledgement and anything else is dropped.
        if conn.active && !conn.syn_acked && !conn.reset_pending {
            if seg.flags & ACK == 0 || seg.ack != conn.iss.wrapping_add(1) {
                if seg.flags & (ACK | RST) != ACK {
                    return Ok(());
                }
                let (ip, port, guest_port) = (conn.ip, conn.port, conn.guest_port);
                return emit(
                    &mut self.congested,
                    out,
                    wire,
                    ip,
                    port,
                    guest_port,
                    seg.ack,
                    0,
                    RST,
                    false,
                    0,
                );
            }
            if seg.flags & RST != 0 {
                *entry = None;
                return Ok(());
            }
            if seg.flags & SYN == 0 {
                return Ok(());
            }
            conn.heard = now;
            conn.rcv_nxt = seg.seq.wrapping_add(1);
            conn.window = seg.window;
            conn.mss = seg.mss.unwrap_or(DEFAULT_MSS).clamp(64, MSS);
            conn.syn_acked = true;
            conn.retries = 0;
            conn.rto = RTO;
            conn.deadline = None;
            return conn
                .send(
                    &mut self.congested,
                    out,
                    wire,
                    conn.ack_seq(),
                    ACK,
                    false,
                    0,
                )
                .map(|_| ());
        }
        if seg.flags & RST != 0 {
            let open = matches!(conn.link, Link::Open(_));
            if open {
                *entry = None;
                return Ok(());
            }
            // A reset while connecting keeps the slot for the thread.
            return self.abandon(slot);
        }
        // Only a guest reset may retire the slot before poll sends its reset.
        if conn.reset_pending {
            return Ok(());
        }
        conn.heard = now;
        if seg.flags & SYN != 0 {
            // A SYN on a tuple whose slot drains after a reset is refused.
            if matches!(conn.link, Link::Abandoned(_)) {
                return refuse(&mut self.congested, out, wire, dst, seg);
            }
            // A repeated SYN: ignored while connecting; a lost SYN-ACK is
            // sent again.
            if matches!(conn.link, Link::Open(_)) && !conn.syn_acked {
                return conn.send_opening(&mut self.congested, out, wire, now);
            }
            // A SYN on a synchronized connection, closing or not, gets a
            // challenge ACK, so a guest that lost its reset sends one again
            // (RFC 5961).
            if matches!(conn.link, Link::Open(_)) {
                return conn
                    .send(
                        &mut self.congested,
                        out,
                        wire,
                        conn.ack_seq(),
                        ACK,
                        false,
                        0,
                    )
                    .map(|_| ());
            }
            return Ok(());
        }
        if !matches!(conn.link, Link::Open(_)) {
            return Ok(());
        }
        // Until the SYN-ACK is acknowledged only that ACK counts: a segment
        // without one is dropped, a wrong one answered with a reset that
        // keeps the slot (RFC 9293, SYN-RECEIVED).
        if !conn.syn_acked {
            if conn.deadline.is_none() || seg.flags & ACK == 0 {
                return Ok(());
            }
            if seg.ack != conn.iss.wrapping_add(1) {
                let (ip, port, guest_port) = (conn.ip, conn.port, conn.guest_port);
                return emit(
                    &mut self.congested,
                    out,
                    wire,
                    ip,
                    port,
                    guest_port,
                    seg.ack,
                    0,
                    RST,
                    false,
                    0,
                );
            }
            conn.syn_acked = true;
            conn.retries = 0;
            conn.rto = RTO;
            conn.deadline = None;
        }
        // Synchronized, every segment carries an ACK; one past everything
        // ever sent is answered with the current one and otherwise ignored
        // (RFC 9293).
        if seg.flags & ACK == 0 {
            return Ok(());
        }
        // Signed: the span ever sent is at most a ring and a FIN, far from
        // the sequence space's halfway point.
        let delta = seg.ack.wrapping_sub(conn.una) as i32;
        let acked = delta.max(0) as usize;
        if delta > 0 && acked > conn.high + usize::from(conn.fin_high) {
            return conn
                .send(
                    &mut self.congested,
                    out,
                    wire,
                    conn.ack_seq(),
                    ACK,
                    false,
                    0,
                )
                .map(|_| ());
        }
        // An old ACK, behind everything acknowledged, moves nothing; its
        // segment's data and FIN still count.
        if delta >= 0 {
            let reopened = conn.window == 0 && seg.window > 0;
            conn.window = seg.window;
            let mut progress = false;
            let data = acked.min(conn.high);
            if data > 0 {
                conn.head = (conn.head + data) % BUFFER;
                conn.held -= data;
                conn.high -= data;
                conn.sent = conn.sent.saturating_sub(data);
                conn.una = conn.una.wrapping_add(data as u32);
                progress = true;
            }
            if conn.fin_high && !conn.fin_acked && acked == data + 1 && conn.high == 0 {
                conn.fin_acked = true;
                conn.fin_sent = true;
                progress = true;
            }
            // A reopened window ends the probe timer and its backoff, and
            // sending starts again from the oldest unacknowledged byte.
            if reopened {
                conn.rewind();
            }
            if progress || reopened {
                conn.retries = 0;
                conn.rto = RTO;
                conn.deadline = None;
                if conn.outstanding() {
                    conn.arm(now);
                }
            }
        }
        // Guest data, in order: new bytes past what was already taken.
        let ahead = seg.seq.wrapping_sub(conn.rcv_nxt) as i32;
        let fin = seg.flags & FIN != 0;
        // Data, a FIN, or any segment not at the next expected byte (a
        // keepalive probe sits one before it) gets the acknowledgement.
        let answer = !seg.data.is_empty() || fin || ahead != 0;
        if ahead <= 0 {
            let taken = ahead.unsigned_abs() as usize;
            let fresh = seg.data.get(taken..);
            if let (Some(fresh), Link::Open(stream)) = (fresh, &mut conn.link) {
                let mut written = 0;
                if !fresh.is_empty() && !conn.guest_fin {
                    written = match stream.write(fresh) {
                        Ok(n) => n,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            0
                        }
                        Err(_) => return self.reset(out, wire, slot),
                    };
                    conn.rcv_nxt = conn.rcv_nxt.wrapping_add(written as u32);
                    // A full host socket closes the window, so the guest
                    // waits rather than counting the bytes lost; it opens
                    // again once the host takes everything sent, or on a
                    // timer that offers it back.
                    if written < fresh.len() {
                        if conn.rcv_window != 0 {
                            conn.rcv_window = 0;
                            conn.reopen = now.checked_add(RTO);
                        }
                    } else {
                        conn.rcv_window = WINDOW;
                        conn.reopen = None;
                    }
                }
                if fin && written == fresh.len() && !conn.guest_fin {
                    conn.guest_fin = true;
                    conn.rcv_nxt = conn.rcv_nxt.wrapping_add(1);
                    let _ = stream.shutdown_write();
                }
            }
        }
        if answer {
            conn.send(
                &mut self.congested,
                out,
                wire,
                conn.ack_seq(),
                ACK,
                false,
                0,
            )?;
        }
        self.close_if_done(slot);
        Ok(())
    }

    fn open(
        &mut self,
        out: &mut [u8],
        wire: &UnixDatagram,
        dst: [u8; 4],
        host: Option<SocketAddrV4>,
        seg: &Segment<'_>,
        now: Instant,
    ) -> io::Result<()> {
        let free = self.conns.iter().position(Option::is_none);
        // Port 0 is refused as a source too.
        let host = host.filter(|_| seg.sport != 0);
        let (Some(host), Some(slot)) = (host, free) else {
            return refuse(&mut self.congested, out, wire, dst, seg);
        };
        let connect = std::thread::Builder::new()
            .stack_size(CONNECT_STACK)
            .spawn(move || TcpStream::connect_timeout(&SocketAddr::V4(host), CONNECT_TIMEOUT));
        let Ok(handle) = connect else {
            return refuse(&mut self.congested, out, wire, dst, seg);
        };
        let elapsed = now.saturating_duration_since(self.started).as_nanos() as u32;
        self.iss = self.iss.wrapping_add(64_000).wrapping_add(elapsed);
        let iss = self.iss;
        if let Some(entry) = self.conns.get_mut(slot) {
            *entry = Some(Conn {
                active: false,
                guest_port: seg.sport,
                ip: dst,
                port: seg.dport,
                link: Link::Connecting(handle),
                iss,
                rcv_nxt: seg.seq.wrapping_add(1),
                window: seg.window,
                mss: seg.mss.unwrap_or(DEFAULT_MSS).clamp(64, MSS),
                una: iss.wrapping_add(1),
                head: 0,
                held: 0,
                sent: 0,
                high: 0,
                fin_high: false,
                syn_acked: false,
                fin_sent: false,
                fin_acked: false,
                host_eof: false,
                reset_pending: false,
                guest_fin: false,
                rto: RTO,
                deadline: None,
                retries: 0,
                rcv_window: WINDOW,
                reopen: None,
                heard: now,
            });
        }
        Ok(())
    }

    /// The guest gave up a connection still connecting: its slot waits for
    /// the thread, so connect threads never outnumber the slots.
    fn abandon(&mut self, slot: usize) -> io::Result<()> {
        if let Some(entry) = self.conns.get_mut(slot) {
            if let Some(conn) = entry.take() {
                if let Link::Connecting(handle) | Link::Abandoned(handle) = conn.link {
                    *entry = Some(Conn {
                        link: Link::Abandoned(handle),
                        ..conn
                    });
                }
            }
        }
        Ok(())
    }

    /// Keep the slot until the reset crosses the wire.
    fn reset(&mut self, out: &mut [u8], wire: &UnixDatagram, slot: usize) -> io::Result<()> {
        let Some(entry) = self.conns.get_mut(slot) else {
            return Ok(());
        };
        let Some(conn) = entry.as_mut() else {
            return Ok(());
        };
        // In the guest's window whether it saw the SYN-ACK or not.
        if conn.send(
            &mut self.congested,
            out,
            wire,
            conn.ack_seq(),
            RST | ACK,
            false,
            0,
        )? {
            *entry = None;
        } else {
            conn.reset_pending = true;
        }
        Ok(())
    }

    fn close_if_done(&mut self, slot: usize) {
        if let Some(entry) = self.conns.get_mut(slot) {
            if entry
                .as_ref()
                .is_some_and(|c| c.guest_fin && c.host_eof && c.fin_acked)
            {
                *entry = None;
            }
        }
    }

    /// Connect results, host reads, sends within the guest's window and
    /// timers; true when anything moved.
    pub(super) fn poll(
        &mut self,
        out: &mut [u8],
        wire: &UnixDatagram,
        now: Instant,
    ) -> io::Result<bool> {
        // New forward clients take their slots before the visit, so their
        // SYNs go out in this pass.
        let mut busy = self.accept(now);
        // Every slot is visited, congested or not: what sends nothing (host
        // reads, reaping abandoned connects) goes on. The next pass starts
        // after the slot that filled the wire, so every occupied slot gets
        // its turn first however sparse the table, else one further on.
        let start = self.next;
        self.next = (start + 1) % CONNECTIONS;
        for i in 0..CONNECTIONS {
            let slot = (start + i) % CONNECTIONS;
            let congested = self.congested;
            busy |= self.poll_one(out, wire, slot, now)?;
            if self.congested && !congested {
                self.next = (slot + 1) % CONNECTIONS;
            }
        }
        Ok(busy)
    }

    fn poll_one(
        &mut self,
        out: &mut [u8],
        wire: &UnixDatagram,
        slot: usize,
        now: Instant,
    ) -> io::Result<bool> {
        let Some(Some(conn)) = self.conns.get_mut(slot) else {
            return Ok(false);
        };
        // A finished connect answers the guest, so a congested pass leaves
        // it for the next; an abandoned one only needs reaping.
        let finished = match &conn.link {
            Link::Connecting(handle) => handle.is_finished() && !self.congested,
            Link::Abandoned(handle) => handle.is_finished(),
            Link::Open(_) => false,
        };
        if finished {
            return self.connected(out, wire, slot, now).map(|()| true);
        }
        let Link::Open(stream) = &mut conn.link else {
            return Ok(false);
        };
        let mut busy = false;
        let start = slot * BUFFER;
        let Some(ring) = self.ring.get_mut(start..start + BUFFER) else {
            return Ok(false);
        };
        // Host bytes into the free part of the ring.
        if conn.syn_acked && !conn.host_eof && !conn.reset_pending && conn.held < BUFFER {
            let tail = (conn.head + conn.held) % BUFFER;
            let room = (BUFFER - conn.held).min(BUFFER - tail);
            match ring
                .get_mut(tail..tail + room)
                .map(|free| stream.read(free))
            {
                Some(Ok(0)) => conn.host_eof = true,
                Some(Ok(n)) => {
                    conn.held += n;
                    busy = true;
                }
                Some(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                // The reset waits for a pass that can send it.
                Some(Err(_)) => conn.reset_pending = true,
                None => {}
            }
        }
        // Everything below sends; a congested pass keeps it for the next.
        if self.congested {
            return Ok(busy);
        }
        if conn.reset_pending {
            return self.reset(out, wire, slot).map(|()| true);
        }
        // No timer until the first SYN-ACK has actually crossed the wire.
        if !conn.syn_acked && conn.deadline.is_none() {
            conn.send_opening(&mut self.congested, out, wire, now)?;
            return Ok(true);
        }
        // The window closed on a full host socket is offered again.
        if conn.reopen.is_some_and(|at| now >= at) {
            conn.rcv_window = WINDOW;
            conn.reopen = None;
            if !conn.send(
                &mut self.congested,
                out,
                wire,
                conn.ack_seq(),
                ACK,
                false,
                0,
            )? {
                conn.rcv_window = 0;
                conn.reopen = now.checked_add(RTO);
                return Ok(true);
            }
            busy = true;
        }
        // A connection unheard for long, with nothing in flight, gets a
        // keepalive one byte behind: a live socket acknowledges it and a
        // vanished one (a guest's orphaned half-close timed out) resets,
        // which frees the slot.
        if conn.syn_acked
            && conn.deadline.is_none()
            && now.saturating_duration_since(conn.heard) >= KEEPALIVE
        {
            let seq = conn.ack_seq().wrapping_sub(1);
            if !conn.send(&mut self.congested, out, wire, seq, ACK, false, 0)? {
                return Ok(true);
            }
            conn.heard = now;
            busy = true;
        }
        // Retransmission and the zero-window probe.
        if conn.deadline.is_some_and(|at| now >= at) {
            conn.deadline = None;
            // Only data waiting behind a zero window is probed; an
            // unacknowledged FIN alone counts toward the reset.
            let probing = conn.syn_acked && conn.window == 0 && conn.held > 0;
            // A SYN-ACK or probe lost to a full wire was never sent: it goes
            // again next pass, with no retry spent and no backoff. The
            // router's own SYN is the exception (`Conn::send_opening`).
            let (retries, rto) = (conn.retries, conn.rto);
            if !probing {
                conn.retries += 1;
                if conn.retries >= MAX_RETRIES {
                    // An unanswered forward never synchronized: it ends
                    // without a send, so a full wire cannot keep it.
                    if conn.active && !conn.syn_acked {
                        if let Some(entry) = self.conns.get_mut(slot) {
                            *entry = None;
                        }
                        return Ok(true);
                    }
                    return self.reset(out, wire, slot).map(|()| true);
                }
            }
            conn.rto = (conn.rto * 2).min(MAX_RTO);
            if !conn.syn_acked {
                let flags = conn.opening();
                if conn.send(&mut self.congested, out, wire, conn.iss, flags, true, 0)?
                    || conn.active
                {
                    conn.arm(now);
                } else {
                    (conn.retries, conn.rto, conn.deadline) = (retries, rto, Some(now));
                }
                return Ok(true);
            }
            conn.rewind();
            if probing {
                let byte = ring.get(conn.head).copied().unwrap_or(0);
                if let Some(payload) = out.get_mut(54..55) {
                    payload.fill(byte);
                }
                // A probe byte that went out is in flight: a guest that
                // takes it can acknowledge it.
                if conn.send(&mut self.congested, out, wire, conn.una, ACK, false, 1)? {
                    conn.sent = 1;
                    conn.high = conn.high.max(1);
                    conn.arm(now);
                } else {
                    (conn.retries, conn.rto, conn.deadline) = (retries, rto, Some(now));
                }
                return Ok(true);
            }
            busy = true;
        }
        if !conn.syn_acked {
            return Ok(busy);
        }
        // New data within the guest's window, then the FIN.
        while conn.sent < conn.held {
            let window = usize::from(conn.window).saturating_sub(conn.sent);
            let n = (conn.held - conn.sent)
                .min(usize::from(conn.mss))
                .min(window);
            if n == 0 {
                if conn.window == 0 {
                    conn.arm(now);
                }
                break;
            }
            let from = (conn.head + conn.sent) % BUFFER;
            let first = n.min(BUFFER - from);
            let copied = (|| {
                let payload = out.get_mut(54..54 + n)?;
                payload
                    .get_mut(..first)?
                    .copy_from_slice(ring.get(from..from + first)?);
                payload
                    .get_mut(first..)?
                    .copy_from_slice(ring.get(..n - first)?);
                Some(())
            })();
            if copied.is_none() {
                break;
            }
            let seq = conn.una.wrapping_add(conn.sent as u32);
            // A lost frame ends the burst: the wire is full, and the rest
            // waits for the next pass rather than each frame's timeout.
            let sent = conn.send(&mut self.congested, out, wire, seq, ACK | PSH, false, n)?;
            busy = true;
            if !sent {
                if conn.outstanding() {
                    conn.arm(now);
                }
                return Ok(busy);
            }
            conn.sent += n;
            conn.high = conn.high.max(conn.sent);
            conn.arm(now);
        }
        // The FIN follows the last byte only once the guest's window has
        // room for it past the data: not behind a probe of that byte into a
        // zero window, nor past a window the data fills. With nothing held
        // a lone FIN goes even into a zero window.
        let open = usize::from(conn.window) > conn.sent || conn.held == 0;
        if conn.host_eof && !conn.fin_sent && conn.sent == conn.held && open {
            let seq = conn.una.wrapping_add(conn.sent as u32);
            let sent = conn.send(&mut self.congested, out, wire, seq, FIN | ACK, false, 0)?;
            if !sent {
                if conn.outstanding() {
                    conn.arm(now);
                }
                return Ok(true);
            }
            conn.fin_sent = true;
            conn.fin_high = true;
            conn.arm(now);
            busy = true;
        }
        self.close_if_done(slot);
        Ok(busy)
    }

    /// A connect thread returned: SYN-ACK on success, a reset otherwise.
    fn connected(
        &mut self,
        out: &mut [u8],
        wire: &UnixDatagram,
        slot: usize,
        now: Instant,
    ) -> io::Result<()> {
        let Some(mut conn) = self.conns.get_mut(slot).and_then(Option::take) else {
            return Ok(());
        };
        let (handle, wanted) = match conn.link {
            Link::Connecting(handle) => (handle, true),
            Link::Abandoned(handle) => (handle, false),
            Link::Open(_) => return Ok(()),
        };
        let stream = JoinHandle::join(handle)
            .ok()
            .and_then(Result::ok)
            .filter(|_| wanted);
        let ready = stream.and_then(|stream| {
            stream.set_nonblocking(true).ok()?;
            let _ = stream.set_nodelay(true);
            Some(stream)
        });
        let Some(stream) = ready else {
            if wanted {
                let (ip, port, guest_port, ack) =
                    (conn.ip, conn.port, conn.guest_port, conn.rcv_nxt);
                emitted(
                    &mut self.congested,
                    out,
                    wire,
                    ip,
                    port,
                    guest_port,
                    0,
                    ack,
                    RST | ACK,
                    false,
                    0,
                    WINDOW,
                )?;
            }
            return Ok(());
        };
        conn.link = Link::Open(Host::Tcp(stream));
        conn.send_opening(&mut self.congested, out, wire, now)?;
        if let Some(entry) = self.conns.get_mut(slot) {
            *entry = Some(conn);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const REMOTE: [u8; 4] = crate::user_net::GATEWAY;

    /// A segment's data as the tests compare it.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Data {
        bytes: [u8; MSS as usize],
        len: usize,
    }

    impl Data {
        const EMPTY: Self = Self {
            bytes: [0; MSS as usize],
            len: 0,
        };
        fn of(data: &[u8]) -> Self {
            let mut out = Self::EMPTY;
            out.len = data.len().min(MSS as usize);
            out.bytes[..out.len].copy_from_slice(&data[..out.len]);
            out
        }
        fn get(&self) -> &[u8] {
            &self.bytes[..self.len]
        }
    }

    struct Bench {
        tcp: Tcp,
        out: [u8; 1515],
        wire: UnixDatagram,
        nic: UnixDatagram,
        host: SocketAddrV4,
        port: u16,
        now: Instant,
    }

    /// A guest segment to the gateway with a correct checksum.
    fn guest_segment(
        port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        data: &[u8],
    ) -> Vec<u8> {
        let mut bytes = vec![0; 20];
        bytes[..2].copy_from_slice(&40000u16.to_be_bytes());
        bytes[2..4].copy_from_slice(&port.to_be_bytes());
        bytes[4..8].copy_from_slice(&seq.to_be_bytes());
        bytes[8..12].copy_from_slice(&ack.to_be_bytes());
        bytes[12] = 0x50;
        bytes[13] = flags;
        bytes[14..16].copy_from_slice(&window.to_be_bytes());
        bytes.extend_from_slice(data);
        let sum = checksum(&bytes, pseudo(GUEST, REMOTE, TCP, bytes.len()).unwrap());
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
        bytes
    }

    impl Bench {
        fn new(listener: &TcpListener) -> io::Result<Self> {
            let (wire, nic) = UnixDatagram::pair()?;
            let port = listener.local_addr()?.port();
            Ok(Self {
                tcp: Tcp::new()?,
                out: [0; 1515],
                wire,
                nic,
                host: SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port),
                port,
                now: Instant::now(),
            })
        }
        fn send(
            &mut self,
            seq: u32,
            ack: u32,
            flags: u8,
            window: u16,
            data: &[u8],
        ) -> io::Result<()> {
            let bytes = guest_segment(self.port, seq, ack, flags, window, data);
            let seg = segment(GUEST, REMOTE, &bytes).unwrap();
            let host = Some(self.host);
            self.tcp
                .guest(&mut self.out, &self.wire, REMOTE, host, &seg, self.now)
        }
        /// The next frame toward the guest: its flags, seq, ack and data.
        fn recv(&mut self) -> io::Result<(u8, u32, u32, Data)> {
            let mut frame = [0; 1515];
            let deadline = Instant::now() + Duration::from_secs(5);
            self.nic.set_nonblocking(true)?;
            loop {
                match self.nic.recv(&mut frame) {
                    Ok(n) => {
                        let seg = segment(REMOTE, GUEST, &frame[34..n]).unwrap();
                        assert_eq!((seg.sport, seg.dport), (self.port, 40000));
                        return Ok((seg.flags, seg.seq, seg.ack, Data::of(seg.data)));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "no frame");
                        self.tcp.poll(&mut self.out, &self.wire, self.now)?;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        fn quiet(&self) -> bool {
            let mut frame = [0; 1515];
            self.nic.set_nonblocking(true).is_ok() && self.nic.recv(&mut frame).is_err()
        }
        /// Opens a connection; the router's ISS and the host stream.
        fn open(&mut self, listener: &TcpListener) -> io::Result<(u32, TcpStream)> {
            self.send(1000, 0, SYN, 65535, &[])?;
            let (flags, iss, ack, _) = self.recv()?;
            assert_eq!((flags, ack), (SYN | ACK, 1001));
            self.send(1001, iss.wrapping_add(1), ACK, 65535, &[])?;
            let (stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            Ok((iss, stream))
        }
    }

    #[test]
    fn a_connection_carries_bytes_both_ways_and_closes() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        // Guest to host, acknowledged once the host socket took it.
        bench.send(1001, iss + 1, ACK | PSH, 65535, b"hello")?;
        assert_eq!(bench.recv()?, (ACK, iss + 1, 1006, Data::EMPTY));
        let mut got = [0; 5];
        host.read_exact(&mut got)?;
        assert_eq!(&got, b"hello");
        // Host to guest.
        host.write_all(b"world")?;
        let (flags, seq, ack, data) = bench.recv()?;
        assert_eq!((flags, seq, ack), (ACK | PSH, iss + 1, 1006));
        assert_eq!(data.get(), b"world");
        bench.send(1006, iss + 6, ACK, 65535, &[])?;
        // The host closes: a FIN once the buffer drains; the guest's FIN
        // is acknowledged and the slot frees.
        drop(host);
        let (flags, seq, ..) = bench.recv()?;
        assert_eq!((flags, seq), (FIN | ACK, iss + 6));
        bench.send(1006, iss + 7, FIN | ACK, 65535, &[])?;
        assert_eq!(bench.recv()?, (ACK, iss + 7, 1007, Data::EMPTY));
        assert!(bench.tcp.conns.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn a_refused_connect_and_a_stray_segment_are_reset() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        drop(listener);
        bench.send(1000, 0, SYN, 65535, &[])?;
        let (flags, _, ack, _) = bench.recv()?;
        assert_eq!((flags, ack), (RST | ACK, 1001));
        assert!(bench.tcp.conns.iter().all(Option::is_none));
        // A segment for no connection: a reset at its acknowledgement.
        bench.send(5000, 777, ACK, 65535, b"x")?;
        let (flags, seq, ..) = bench.recv()?;
        assert_eq!((flags, seq), (RST, 777));
        Ok(())
    }

    #[test]
    fn a_retransmission_overlapping_taken_bytes_writes_only_the_new_ones() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.send(1001, iss + 1, ACK, 65535, b"abc")?;
        assert_eq!(bench.recv()?.2, 1004);
        bench.send(1001, iss + 1, ACK, 65535, b"abcdef")?;
        assert_eq!(bench.recv()?.2, 1007);
        // Wholly old and out-of-order segments are re-acknowledged.
        bench.send(1001, iss + 1, ACK, 65535, b"ab")?;
        assert_eq!(bench.recv()?.2, 1007);
        bench.send(2000, iss + 1, ACK, 65535, b"zz")?;
        assert_eq!(bench.recv()?.2, 1007);
        let mut got = [0; 6];
        host.read_exact(&mut got)?;
        assert_eq!(&got, b"abcdef");
        Ok(())
    }

    #[test]
    fn a_lost_initial_syn_ack_has_no_timer_until_it_goes_out() -> io::Result<()> {
        for repeat in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let mut bench = Bench::new(&listener)?;
            bench.send(1000, 0, SYN, 65535, &[])?;
            bench.wire.set_nonblocking(true)?;
            while bench.wire.send(&[0; 1500]).is_ok() {}
            bench
                .tcp
                .connected(&mut bench.out, &bench.wire, 0, bench.now)?;
            assert!(bench.tcp.congested);
            bench.nic.set_nonblocking(true)?;
            while bench.nic.recv(&mut [0; 1515]).is_ok() {}
            bench.tcp.congested = false;
            bench.now += RTO;
            if repeat {
                bench.send(1000, 0, SYN, 65535, &[])?;
            }
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            assert_eq!(bench.recv()?.0, SYN | ACK);
            assert!(bench.quiet());
            let conn = bench.tcp.conns[0].as_ref().unwrap();
            assert_eq!(
                (conn.retries, conn.rto, conn.deadline),
                (0, RTO, Some(bench.now + RTO))
            );
        }
        Ok(())
    }

    #[test]
    fn reset_survives_repeated_full_wire_passes() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (_, _host) = bench.open(&listener)?;
        bench.wire.set_nonblocking(true)?;
        while bench.wire.send(&[0; 60]).is_ok() {}
        bench.tcp.reset(&mut bench.out, &bench.wire, 0)?;
        for _ in 0..2 {
            assert!(bench.tcp.congested);
            assert!(bench.tcp.conns[0].is_some());
            bench.tcp.congested = false;
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        }
        bench.nic.set_nonblocking(true)?;
        while bench.nic.recv(&mut [0; 1515]).is_ok() {}
        bench.tcp.congested = false;
        bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        assert!(bench.tcp.conns[0].is_none());
        assert_eq!(bench.recv()?.0, RST | ACK);
        assert!(bench.quiet());
        Ok(())
    }

    #[test]
    fn guest_data_cannot_overtake_a_deferred_host_error() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.tcp.conns[0].as_mut().unwrap().reset_pending = true;
        for congested in [true, false] {
            bench.tcp.congested = congested;
            bench.send(1001, iss.wrapping_add(1), ACK | PSH, 65535, b"late")?;
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            if congested {
                assert!(bench.quiet());
            }
        }
        let (flags, _, ack, _) = bench.recv()?;
        assert_eq!((flags, ack), (RST | ACK, 1001));
        assert_eq!(host.read(&mut [0; 4])?, 0);
        Ok(())
    }

    #[test]
    fn unacknowledged_data_and_syn_ack_are_sent_again() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        bench.send(1000, 0, SYN, 65535, &[])?;
        let (_, iss, ..) = bench.recv()?;
        // A repeated SYN while the SYN-ACK is unacknowledged gets it again,
        // and so does the timer.
        bench.send(1000, 0, SYN, 65535, &[])?;
        assert_eq!(bench.recv()?.0, SYN | ACK);
        bench.now += Duration::from_secs(1);
        assert_eq!(bench.recv()?.0, SYN | ACK);
        bench.send(1001, iss + 1, ACK, 65535, &[])?;
        let (mut host, _) = listener.accept()?;
        host.write_all(b"data")?;
        let first = bench.recv()?;
        assert_eq!(first.3.get(), b"data");
        assert!(bench.quiet());
        bench.now += Duration::from_secs(1);
        assert_eq!(bench.recv()?, first);
        Ok(())
    }

    #[test]
    fn a_zero_window_is_probed_without_resetting() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.send(1001, iss + 1, ACK, 0, &[])?;
        host.write_all(b"queued")?;
        for _ in 0..100 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(bench.quiet());
        for _ in 0..(MAX_RETRIES + 3) {
            bench.now += MAX_RTO;
            let (flags, seq, _, data) = bench.recv()?;
            assert_eq!((flags, seq), (ACK, iss + 1));
            assert_eq!(data.get(), b"q");
        }
        bench.send(1001, iss + 1, ACK, 65535, &[])?;
        assert_eq!(bench.recv()?.3.get(), b"queued");
        Ok(())
    }

    #[test]
    fn a_reset_while_connecting_keeps_the_slot_until_the_thread_returns() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        bench.send(1000, 0, SYN, 65535, &[])?;
        bench.send(1000, 0, SYN, 65535, &[])?;
        bench.send(1001, 0, RST, 65535, &[])?;
        assert_eq!(bench.tcp.conns.iter().flatten().count(), 1);
        // A new SYN on the draining tuple is refused.
        bench.send(3000, 0, SYN, 65535, &[])?;
        assert_eq!(bench.recv()?.0, RST | ACK);
        let deadline = Instant::now() + Duration::from_secs(5);
        while bench.tcp.conns.iter().any(Option::is_some) {
            assert!(Instant::now() < deadline);
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        }
        assert!(bench.quiet());
        Ok(())
    }

    #[test]
    fn a_keepalive_probe_and_a_syn_on_an_open_connection_get_the_ack() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, _host) = bench.open(&listener)?;
        // A keepalive probe: no data, one before the next expected byte.
        bench.send(1000, iss + 1, ACK, 65535, &[])?;
        assert_eq!(bench.recv()?, (ACK, iss + 1, 1001, Data::EMPTY));
        // A SYN reusing the open tuple: a challenge ACK, not silence.
        bench.send(9000, 0, SYN, 65535, &[])?;
        assert_eq!(bench.recv()?, (ACK, iss + 1, 1001, Data::EMPTY));
        Ok(())
    }

    #[test]
    fn before_the_handshake_ack_only_that_ack_counts() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        bench.send(1000, 0, SYN, 65535, &[])?;
        let (_, iss, ..) = bench.recv()?;
        // Data without an ACK is dropped; a wrong ACK gets <SEQ=SEG.ACK><RST>.
        bench.send(1001, 0, PSH, 65535, b"early")?;
        assert!(bench.quiet());
        bench.send(1001, iss + 9, ACK, 65535, &[])?;
        assert_eq!(bench.recv()?, (RST, iss + 9, 0, Data::EMPTY));
        assert_eq!(bench.tcp.conns.iter().flatten().count(), 1);
        bench.send(1001, iss + 1, ACK, 65535, b"late")?;
        assert_eq!(bench.recv()?.2, 1005);
        let (mut host, _) = listener.accept()?;
        host.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut got = [0; 4];
        host.read_exact(&mut got)?;
        assert_eq!(&got, b"late");
        Ok(())
    }

    #[test]
    fn a_syn_from_port_zero_is_refused() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let mut bytes = guest_segment(bench.port, 1000, 0, SYN, 65535, &[]);
        bytes[..2].fill(0);
        bytes[16..18].fill(0);
        let sum = checksum(&bytes, pseudo(GUEST, REMOTE, TCP, bytes.len()).unwrap());
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
        let seg = segment(GUEST, REMOTE, &bytes).unwrap();
        let host = Some(bench.host);
        bench
            .tcp
            .guest(&mut bench.out, &bench.wire, REMOTE, host, &seg, bench.now)?;
        assert!(bench.tcp.conns.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn an_accepted_probe_byte_is_acknowledged_and_a_lone_fin_runs_out() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.send(1001, iss + 1, ACK, 0, &[])?;
        host.write_all(b"ab")?;
        drop(host);
        for _ in 0..100 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        bench.now += MAX_RTO;
        assert_eq!(bench.recv()?.3.get(), b"a");
        // The guest takes the probe byte but keeps a zero window.
        bench.send(1001, iss + 2, ACK, 0, &[])?;
        // The next poll arms the probe timer for the byte still waiting.
        bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        bench.now += MAX_RTO;
        assert_eq!(bench.recv()?.3.get(), b"b");
        bench.send(1001, iss + 3, ACK, 0, &[])?;
        // Only the FIN is left: it counts toward the reset.
        let mut reset = false;
        for _ in 0..(MAX_RETRIES + 3) {
            bench.now += MAX_RTO;
            let (flags, ..) = bench.recv()?;
            if flags & RST != 0 {
                reset = true;
                break;
            }
            assert_eq!(flags, FIN | ACK);
        }
        assert!(reset && bench.tcp.conns.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn an_mss_option_of_another_length_is_malformed() {
        let mut bytes = guest_segment(80, 1, 0, SYN, 65535, &[]);
        bytes[12] = 0x60;
        bytes.splice(20..20, [2, 3, 5, 0]);
        bytes[16..18].fill(0);
        let sum = checksum(&bytes, pseudo(GUEST, REMOTE, TCP, bytes.len()).unwrap());
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
        assert!(segment(GUEST, REMOTE, &bytes).is_none());
        bytes[21] = 4;
        bytes[16..18].fill(0);
        let sum = checksum(&bytes, pseudo(GUEST, REMOTE, TCP, bytes.len()).unwrap());
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(segment(GUEST, REMOTE, &bytes).unwrap().mss, Some(0x0500));
    }

    #[test]
    fn a_cumulative_ack_after_a_rewind_covers_everything_sent() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        host.write_all(&[7; 3000])?;
        let mut sent = 0;
        while sent < 3000 {
            sent += bench.recv()?.3.len;
        }
        // The timer rewinds; the guest, which had it all, shrinks its window
        // and acknowledges everything at once.
        bench.now += Duration::from_secs(1);
        let (_, seq, ..) = bench.recv()?;
        assert_eq!(seq, iss + 1);
        bench.send(1001, iss + 3001, ACK, 536, &[])?;
        let conn = bench.tcp.conns.iter().flatten().next().unwrap();
        assert_eq!((conn.held, conn.high, conn.sent), (0, 0, 0));
        assert!(conn.deadline.is_none());
        // The rest of the rewound burst is still queued toward the guest.
        while !bench.quiet() {}
        // Past everything ever sent: answered, not taken.
        bench.send(1001, iss + 9000, ACK, 536, &[])?;
        assert_eq!(bench.recv()?, (ACK, iss + 3001, 1001, Data::EMPTY));
        Ok(())
    }

    #[test]
    fn host_data_crosses_the_send_rings_end_intact() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        let total = BUFFER + BUFFER / 4;
        let pattern = |at: usize| (at % 251) as u8;
        let writer = std::thread::spawn(move || {
            let bytes: Vec<u8> = (0..total).map(pattern).collect();
            host.write_all(&bytes)
        });
        let mut got = 0;
        while got < total {
            let (flags, seq, _, data) = bench.recv()?;
            assert_eq!(flags & ACK, ACK);
            let at = seq.wrapping_sub(iss + 1) as usize;
            assert_eq!(at, got, "in order");
            for (i, byte) in data.get().iter().enumerate() {
                assert_eq!(*byte, pattern(at + i));
            }
            got += data.len;
            bench.send(1001, iss + 1 + got as u32, ACK, 65535, &[])?;
        }
        writer.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn an_established_segment_without_an_ack_is_ignored() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (_, host) = bench.open(&listener)?;
        bench.send(1001, 0, PSH, 65535, b"stray")?;
        assert!(bench.quiet());
        host.set_nonblocking(true)?;
        assert!((&host).read(&mut [0; 8]).is_err());
        Ok(())
    }

    #[test]
    fn a_stale_ack_still_delivers_its_data() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        host.write_all(b"xy")?;
        assert_eq!(bench.recv()?.3.get(), b"xy");
        bench.send(1001, iss + 3, ACK, 65535, &[])?;
        // A reordered segment acknowledging less than already acknowledged.
        bench.send(1001, iss + 1, ACK | PSH, 65535, b"late")?;
        assert_eq!(bench.recv()?, (ACK, iss + 3, 1005, Data::EMPTY));
        let mut got = [0; 4];
        host.read_exact(&mut got)?;
        assert_eq!(&got, b"late");
        Ok(())
    }

    #[test]
    fn no_fin_follows_a_probe_of_the_last_byte() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.send(1001, iss + 1, ACK, 0, &[])?;
        host.write_all(b"z")?;
        drop(host);
        for _ in 0..100 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        bench.now += MAX_RTO;
        assert_eq!(bench.recv()?.3.get(), b"z");
        for _ in 0..10 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        }
        assert!(bench.quiet(), "a FIN went into the zero window");
        // Once the byte is taken and the window opens, the FIN follows.
        bench.send(1001, iss + 2, ACK, 65535, &[])?;
        let (flags, seq, ..) = bench.recv()?;
        assert_eq!((flags, seq), (FIN | ACK, iss + 2));
        Ok(())
    }

    #[test]
    fn acks_into_a_zero_window_stay_at_its_edge_after_a_refused_probe() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.send(1001, iss + 1, ACK, 0, &[])?;
        host.write_all(b"held")?;
        for _ in 0..100 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        bench.now += MAX_RTO;
        assert_eq!(bench.recv()?.3.get(), b"h");
        // The guest refuses the probe byte and sends data of its own; the
        // acknowledgement must sit at its zero window's edge, iss + 1.
        bench.send(1001, iss + 1, ACK | PSH, 0, b"up")?;
        assert_eq!(bench.recv()?, (ACK, iss + 1, 1003, Data::EMPTY));
        Ok(())
    }

    /// The next frame's flags, seq, acknowledgement and advertised window.
    fn window_of(bench: &mut Bench) -> io::Result<(u8, u32, u32, u16)> {
        let mut frame = [0; 1515];
        let deadline = Instant::now() + Duration::from_secs(5);
        bench.nic.set_nonblocking(true)?;
        loop {
            match bench.nic.recv(&mut frame) {
                Ok(n) => {
                    let seg = segment(REMOTE, GUEST, &frame[34..n]).unwrap();
                    return Ok((seg.flags, seg.seq, seg.ack, seg.window));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no frame");
                    bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Bytes the host socket refuses close the window instead of reading
    /// as lost; the timer offers it again once the host has drained.
    #[test]
    fn a_full_host_socket_closes_the_window_until_it_drains() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        let chunk = [7u8; MSS as usize];
        let mut seq = 1001u32;
        let closed = loop {
            bench.send(seq, iss + 1, ACK | PSH, 65535, &chunk)?;
            let (flags, _, ack, window) = window_of(&mut bench)?;
            assert_eq!(flags, ACK);
            if window == 0 {
                break ack;
            }
            assert_eq!((ack, window), (seq + MSS as u32, WINDOW));
            seq = ack;
            assert!(seq - 1001 < 64 << 20, "the host never filled");
        };
        // Closed, a probe is answered with the same closed window.
        bench.send(closed - 1, iss + 1, ACK, 65535, &[])?;
        assert_eq!(window_of(&mut bench)?, (ACK, iss + 1, closed, 0));
        // The host drains; the timer offers the window again.
        host.set_nonblocking(true)?;
        let mut sink = [0u8; 65536];
        let mut taken = 0u64;
        while taken < u64::from(closed - 1001) {
            match host.read(&mut sink) {
                Ok(n) => taken += n as u64,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(e) => return Err(e),
            }
        }
        bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        assert!(bench.quiet());
        bench.now += RTO;
        assert_eq!(window_of(&mut bench)?, (ACK, iss + 1, closed, WINDOW));
        // The guest resends what was refused, and it is taken.
        bench.send(closed, iss + 1, ACK | PSH, 65535, &chunk)?;
        assert_eq!(
            window_of(&mut bench)?,
            (ACK, iss + 1, closed + MSS as u32, WINDOW)
        );
        Ok(())
    }

    /// A connection unheard for the keepalive interval is asked once; the
    /// guest's reset, a vanished socket's answer, frees the slot.
    #[test]
    fn an_unheard_connection_gets_a_keepalive_a_reset_frees() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, _host) = bench.open(&listener)?;
        bench.now += KEEPALIVE - Duration::from_secs(1);
        bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        assert!(bench.quiet());
        bench.now += Duration::from_secs(1);
        assert_eq!(bench.recv()?, (ACK, iss, 1001, Data::EMPTY));
        bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
        assert!(bench.quiet(), "once per interval");
        bench.send(1001, 0, RST, 0, &[])?;
        assert!(bench.tcp.conns.iter().all(Option::is_none));
        Ok(())
    }

    /// Data that fills the guest's window holds the FIN back, and the
    /// acknowledgements meanwhile do not count it.
    #[test]
    fn the_fin_waits_for_room_past_a_full_window() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.send(1001, iss + 1, ACK, 100, &[])?;
        host.write_all(&[3u8; 100])?;
        drop(host);
        let (flags, seq, _, data) = bench.recv()?;
        assert_eq!((flags, seq, data.len), (ACK | PSH, iss + 1, 100));
        for _ in 0..20 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(bench.quiet(), "no FIN past the window");
        bench.send(1001, iss + 1, ACK | PSH, 100, b"x")?;
        assert_eq!(bench.recv()?, (ACK, iss + 101, 1002, Data::EMPTY));
        bench.send(1002, iss + 101, ACK, 100, &[])?;
        let (flags, seq, ..) = bench.recv()?;
        assert_eq!((flags, seq), (FIN | ACK, iss + 101));
        Ok(())
    }

    /// A frame lost to a full wire ends the pass's sending, guest data
    /// still reaches the host meanwhile, and the next pass resumes.
    #[test]
    fn a_full_wire_ends_the_pass_and_the_next_resumes() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut bench = Bench::new(&listener)?;
        let (iss, mut host) = bench.open(&listener)?;
        bench.wire.set_nonblocking(true)?;
        let junk = [0u8; 1500];
        while bench.wire.send(&junk).is_ok() {}
        host.write_all(b"data")?;
        for _ in 0..2000 {
            bench.tcp.poll(&mut bench.out, &bench.wire, bench.now)?;
            if bench.tcp.congested {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(bench.tcp.congested);
        // Taken and written to the host, but not answered this pass.
        bench.send(1001, iss + 1, ACK | PSH, 65535, b"up")?;
        let mut got = [0; 2];
        host.read_exact(&mut got)?;
        assert_eq!(&got, b"up");
        bench.nic.set_nonblocking(true)?;
        let mut frame = [0; 1515];
        let mut queued = 0;
        while bench.nic.recv(&mut frame).is_ok() {
            assert_eq!(frame[..4], junk[..4]);
            queued += 1;
        }
        assert!(queued > 0, "only the junk was queued");
        // The next pass sends what waited, with the current ACK.
        bench.tcp.congested = false;
        bench.wire.set_nonblocking(false)?;
        let (flags, seq, ack, data) = bench.recv()?;
        assert_eq!((flags, seq, ack), (ACK | PSH, iss + 1, 1003));
        assert_eq!(data.get(), b"data");
        Ok(())
    }

    /// The router's side of the inbound forward: a listener in a private
    /// directory, the wire, and the guest's segments back.
    struct Forward {
        tcp: Tcp,
        out: [u8; 1515],
        wire: UnixDatagram,
        nic: UnixDatagram,
        path: std::path::PathBuf,
        now: Instant,
        _root: td_fs::TempDir,
    }

    impl Forward {
        fn new() -> io::Result<Self> {
            let root = td_fs::TempDir::new("td-vmm-forward")?;
            let path = root.join("ssh");
            let (wire, nic) = UnixDatagram::pair()?;
            let mut tcp = Tcp::new()?;
            tcp.forward(UnixListener::bind(&path)?, 22)?;
            Ok(Self {
                tcp,
                out: [0; 1515],
                wire,
                nic,
                path,
                now: Instant::now(),
                _root: root,
            })
        }
        fn client(&self) -> io::Result<UnixStream> {
            let client = UnixStream::connect(&self.path)?;
            client.set_read_timeout(Some(Duration::from_secs(2)))?;
            Ok(client)
        }
        /// A segment from the guest's `sport` to the gateway's `dport`.
        fn send(
            &mut self,
            sport: u16,
            dport: u16,
            seq: u32,
            ack: u32,
            flags: u8,
            data: &[u8],
        ) -> io::Result<()> {
            let mut bytes = vec![0; 20];
            bytes[..2].copy_from_slice(&sport.to_be_bytes());
            bytes[2..4].copy_from_slice(&dport.to_be_bytes());
            bytes[4..8].copy_from_slice(&seq.to_be_bytes());
            bytes[8..12].copy_from_slice(&ack.to_be_bytes());
            bytes[12] = 0x50;
            bytes[13] = flags;
            bytes[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
            bytes.extend_from_slice(data);
            let sum = checksum(&bytes, pseudo(GUEST, GATEWAY, TCP, bytes.len()).unwrap());
            bytes[16..18].copy_from_slice(&sum.to_be_bytes());
            let seg = segment(GUEST, GATEWAY, &bytes).unwrap();
            self.tcp
                .guest(&mut self.out, &self.wire, GATEWAY, None, &seg, self.now)
        }
        /// The next frame toward the guest: source port, destination port,
        /// flags, seq, ack, data and whether it carried an MSS option.
        fn recv(&mut self) -> io::Result<(u16, u16, u8, u32, u32, Data, bool)> {
            let mut frame = [0; 1515];
            let deadline = Instant::now() + Duration::from_secs(5);
            self.nic.set_nonblocking(true)?;
            loop {
                match self.nic.recv(&mut frame) {
                    Ok(n) => {
                        let seg = segment(GATEWAY, GUEST, &frame[34..n]).unwrap();
                        return Ok((
                            seg.sport,
                            seg.dport,
                            seg.flags,
                            seg.seq,
                            seg.ack,
                            Data::of(seg.data),
                            seg.mss.is_some(),
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "no frame");
                        self.tcp.poll(&mut self.out, &self.wire, self.now)?;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        /// A client whose connection the guest accepted: the router's port,
        /// its ISS and the client.
        fn open(&mut self) -> io::Result<(u16, u32, UnixStream)> {
            let client = self.client()?;
            let (port, guest, flags, iss, _, _, mss) = self.recv()?;
            assert_eq!((guest, flags, mss), (22, SYN, true));
            self.send(22, port, 5000, iss.wrapping_add(1), SYN | ACK, &[])?;
            let (_, _, flags, seq, ack, data, _) = self.recv()?;
            assert_eq!((flags, seq, ack), (ACK, iss.wrapping_add(1), 5001));
            assert_eq!(data, Data::EMPTY);
            Ok((port, iss, client))
        }
    }

    #[test]
    fn a_forward_client_reaches_the_guest_both_ways_and_closes() -> io::Result<()> {
        let mut fwd = Forward::new()?;
        let (port, iss, mut client) = fwd.open()?;
        assert!(FORWARD_PORTS.contains(&port));
        // Client to guest.
        client.write_all(b"ping")?;
        let (_, _, flags, seq, ack, data, _) = fwd.recv()?;
        assert_eq!((flags, seq, ack), (ACK | PSH, iss + 1, 5001));
        assert_eq!(data.get(), b"ping");
        fwd.send(22, port, 5001, iss + 5, ACK, &[])?;
        // Guest to client, acknowledged once the client socket took it.
        fwd.send(22, port, 5001, iss + 5, ACK | PSH, b"pong")?;
        let (_, _, flags, _, ack, ..) = fwd.recv()?;
        assert_eq!((flags, ack), (ACK, 5005));
        let mut got = [0; 4];
        client.read_exact(&mut got)?;
        assert_eq!(&got, b"pong");
        // The guest closes: the client reads the end; the client closes:
        // the router's FIN follows, and the slot frees once acknowledged.
        fwd.send(22, port, 5005, iss + 5, FIN | ACK, &[])?;
        assert_eq!(fwd.recv()?.4, 5006);
        assert_eq!(client.read(&mut got)?, 0);
        drop(client);
        let (_, _, flags, seq, ..) = fwd.recv()?;
        assert_eq!((flags, seq), (FIN | ACK, iss + 5));
        fwd.send(22, port, 5006, iss + 6, ACK, &[])?;
        assert!(fwd.tcp.conns.iter().all(Option::is_none));
        Ok(())
    }

    #[test]
    fn a_guest_refusal_closes_the_client_and_stray_acks_are_reset() -> io::Result<()> {
        let mut fwd = Forward::new()?;
        let mut client = fwd.client()?;
        let (port, _, flags, iss, ..) = fwd.recv()?;
        assert_eq!(flags, SYN);
        // A wrong acknowledgement gets a reset at it and keeps the slot;
        // a bare reset that acknowledges nothing is ignored.
        fwd.send(22, port, 7000, iss.wrapping_add(9), SYN | ACK, &[])?;
        let (_, _, flags, seq, ..) = fwd.recv()?;
        assert_eq!((flags, seq), (RST, iss.wrapping_add(9)));
        fwd.send(22, port, 7000, 0, RST, &[])?;
        assert!(fwd.tcp.conns.iter().any(Option::is_some));
        // The guest's port is closed: its reset acknowledging the SYN ends
        // the attempt and the client sees the end.
        fwd.send(22, port, 0, iss.wrapping_add(1), RST | ACK, &[])?;
        assert!(fwd.tcp.conns.iter().all(Option::is_none));
        assert_eq!(client.read(&mut [0; 1])?, 0);
        Ok(())
    }

    #[test]
    fn an_unanswered_syn_is_sent_again_after_the_timeout() -> io::Result<()> {
        let mut fwd = Forward::new()?;
        let _client = fwd.client()?;
        let (port, _, flags, iss, ..) = fwd.recv()?;
        assert_eq!(flags, SYN);
        fwd.tcp.poll(&mut fwd.out, &fwd.wire, fwd.now)?;
        assert!(fwd.nic.recv(&mut [0; 1515]).is_err());
        fwd.now += RTO;
        assert_eq!(fwd.recv()?, (port, 22, SYN, iss, 0, Data::EMPTY, true));
        Ok(())
    }

    #[test]
    fn forward_clients_beyond_their_share_are_closed_on_distinct_ports() -> io::Result<()> {
        let mut fwd = Forward::new()?;
        let clients = (0..=FORWARDS)
            .map(|_| fwd.client())
            .collect::<io::Result<Vec<_>>>()?;
        fwd.tcp.poll(&mut fwd.out, &fwd.wire, fwd.now)?;
        let mut ports = std::collections::BTreeSet::new();
        for _ in 0..FORWARDS {
            let (port, guest, flags, ..) = fwd.recv()?;
            assert_eq!((guest, flags), (22, SYN));
            assert!(ports.insert(port), "{port}");
        }
        let open = fwd.tcp.conns.iter().flatten().filter(|c| c.active).count();
        assert_eq!(open, FORWARDS);
        // A pass accepts at most the share, so the next takes the last
        // client; first come, first served, it is the one closed.
        fwd.tcp.poll(&mut fwd.out, &fwd.wire, fwd.now)?;
        let mut last = clients.last().unwrap();
        assert_eq!(last.read(&mut [0; 1])?, 0);
        Ok(())
    }

    #[test]
    fn an_unanswered_forward_ends_after_its_retries_even_on_a_full_wire() -> io::Result<()> {
        for full in [false, true] {
            let mut fwd = Forward::new()?;
            let mut client = fwd.client()?;
            if full {
                fwd.wire.set_nonblocking(true)?;
                while fwd.wire.send(&[0; 1500]).is_ok() {}
            }
            fwd.nic.set_nonblocking(true)?;
            let mut syns = 0;
            for pass in 0.. {
                assert!(pass <= MAX_RETRIES + 1, "full={full}: no end");
                fwd.tcp.congested = false;
                fwd.tcp.poll(&mut fwd.out, &fwd.wire, fwd.now)?;
                if !full {
                    while fwd.nic.recv(&mut [0; 1515]).is_ok() {
                        syns += 1;
                    }
                }
                if fwd.tcp.conns.iter().all(Option::is_none) {
                    break;
                }
                fwd.now += MAX_RTO;
            }
            if !full {
                assert_eq!(syns, MAX_RETRIES, "first SYN and retries");
            }
            assert_eq!(client.read(&mut [0; 1])?, 0, "full={full}");
        }
        Ok(())
    }

    #[test]
    fn a_synchronized_forward_answers_a_repeated_syn_ack_and_ignores_a_wrong_reset(
    ) -> io::Result<()> {
        let mut fwd = Forward::new()?;
        let mut client = fwd.client()?;
        let (port, _, _, iss, ..) = fwd.recv()?;
        // Before synchronizing, a reset acknowledging something else is
        // dropped without an answer.
        fwd.send(22, port, 7000, iss.wrapping_add(5), RST | ACK, &[])?;
        assert!(fwd.tcp.conns.iter().any(Option::is_some));
        // The guest's SYN-ACK is answered; when that ACK is lost the guest
        // sends it again and is acknowledged again.
        for _ in 0..2 {
            fwd.send(22, port, 5000, iss.wrapping_add(1), SYN | ACK, &[])?;
            let (_, _, flags, seq, ack, ..) = fwd.recv()?;
            assert_eq!((flags, seq, ack), (ACK, iss.wrapping_add(1), 5001));
        }
        fwd.send(22, port, 5001, iss.wrapping_add(1), ACK | PSH, b"up")?;
        assert_eq!(fwd.recv()?.4, 5003);
        let mut got = [0; 2];
        client.read_exact(&mut got)?;
        assert_eq!(&got, b"up");
        Ok(())
    }
}
