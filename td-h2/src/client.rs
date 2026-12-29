//! An HTTP/2 client connection (RFC 9113) without I/O: the caller feeds
//! it the bytes it received and writes out the bytes it is handed. It
//! sends the preface and its SETTINGS, opens request streams, keeps both
//! directions' flow-control windows, answers SETTINGS and PING, honours
//! GOAWAY and RST_STREAM, refuses server push, checks each response head
//! and hands responses to the caller's `Handler`. `DESIGN.md`, "Client
//! connection", states the contract and its bounds.

use crate::frame::{self, Frame, Header};
use crate::hpack::{self, DecodeError, Decoder, Encoder, Field, Limits};
use crate::{Error, ErrorCode, TooSmall};

/// The dynamic table size each side advertises and keeps: the default,
/// so neither side's table changes size when SETTINGS are exchanged.
pub const HEADER_TABLE: usize = hpack::DEFAULT_TABLE_SIZE;
/// The largest response field, name and value decoded, an inline client
/// takes; a larger one refuses its response.
pub const MAX_FIELD: usize = 16 * 1024;
/// Control frames waiting to be written. Receiving stops while less than
/// `CONTROL_ROOM` is free, so a peer that sends faster than its answers
/// are taken waits rather than growing this.
const OUTBOX: usize = 2048;
/// The most control output one received frame queues: a SETTINGS
/// acknowledgement, a PING acknowledgement, an RST_STREAM or a GOAWAY.
const CONTROL_ROOM: usize = 64;
/// HEADERS and CONTINUATION frames one header block may take. A block
/// within `BLOCK` octets needs a handful; empty CONTINUATION frames past
/// this are a flood.
const MAX_BLOCK_FRAMES: u32 = 32;
/// Request fields sent never indexed: credentials, which a shared
/// connection's compression must not make guessable.
const NEVER_INDEXED: &[&[u8]] = &[b"authorization", b"proxy-authorization", b"cookie"];
/// Fields that belong to an HTTP/1.1 connection, not an HTTP/2 message
/// (RFC 9113, "Connection-Specific Header Fields"); `host` is carried as
/// `:authority` instead.
const CONNECTION_SPECIFIC: &[&[u8]] = &[
    b"connection",
    b"keep-alive",
    b"proxy-connection",
    b"transfer-encoding",
    b"upgrade",
    b"te",
    b"host",
];
const MAX_STREAM_ID: u32 = 0x7fff_ffff;

/// What a connection advertises and enforces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// `SETTINGS_INITIAL_WINDOW_SIZE`: how much of one response the peer
    /// may send before the caller releases what it took. At least the
    /// default 65,535, so a peer that has not seen the settings yet sends
    /// within it too, and at most 2^31-1 over `STREAMS`, so the
    /// connection's window holds every stream's whenever `STREAMS` ×
    /// 65,535 fits 2^31-1.
    pub stream_window: u32,
    /// The connection's receive window: raised to at least `STREAMS`
    /// stream windows, so that, whenever `STREAMS` × 65,535 fits 2^31-1,
    /// responses held unreleased cannot stall the others, and cut to
    /// 2^31-1.
    pub connection_window: u32,
    /// `SETTINGS_MAX_HEADER_LIST_SIZE`, enforced on every response head
    /// and cut to the connection's `BLOCK`. It is advice to the server:
    /// what bounds a received block is `BLOCK`, past which the connection
    /// ends with ENHANCE_YOUR_CALM.
    pub max_header_list: u32,
    /// Fields in one response head, pseudo-header fields included.
    pub max_fields: usize,
}

impl Config {
    fn clamped(self, streams: usize, block: usize) -> Config {
        let window = |w: u32| w.clamp(frame::DEFAULT_WINDOW, frame::MAX_WINDOW);
        // At most an even share of the largest connection window, so
        // STREAMS stream windows fit it whenever STREAMS × 65,535 does.
        let share = u32::try_from(streams)
            .ok()
            .and_then(|streams| frame::MAX_WINDOW.checked_div(streams))
            .unwrap_or(frame::MAX_WINDOW);
        let stream_window = window(self.stream_window.min(share));
        let streams = u64::try_from(streams).unwrap_or(u64::MAX);
        let all = u64::from(stream_window).saturating_mul(streams);
        let least = u32::try_from(all).unwrap_or(u32::MAX);
        Config {
            stream_window,
            connection_window: window(self.connection_window.max(least)),
            max_header_list: self
                .max_header_list
                .min(u32::try_from(block).unwrap_or(u32::MAX)),
            ..self
        }
    }
}

/// One request's head. Names are lower case; the pseudo-header fields
/// are given apart and sent first.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub method: &'a [u8],
    pub scheme: &'a [u8],
    pub authority: &'a [u8],
    pub path: &'a [u8],
    pub fields: &'a [(&'a [u8], &'a [u8])],
    /// No body follows: the HEADERS frame ends the stream.
    pub end_stream: bool,
}

/// Why a stream ended before, or instead of, its response's end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ended {
    /// The server reset the stream with this code, before or after the
    /// response's final head.
    Reset { code: ErrorCode, head_seen: bool },
    /// The server's GOAWAY named a last stream below this one: the server
    /// did not process it.
    Unprocessed,
    /// This side reset the stream: the response broke the protocol or a
    /// bound, or the handler refused it.
    Refused(Error),
    /// The connection ended.
    Connection(Error),
}

impl Ended {
    /// Whether the request may be sent again on another connection: the
    /// server says it did not process it (RFC 9113, "Reliability"). A
    /// REFUSED_STREAM after a response head contradicts the head, so it
    /// does not count.
    #[must_use]
    pub fn unprocessed(self) -> bool {
        matches!(
            self,
            Ended::Unprocessed
                | Ended::Reset {
                    code: ErrorCode::REFUSED_STREAM,
                    head_seen: false,
                }
        )
    }
}

/// Where a connection's responses go, as it reads them.
pub trait Handler {
    /// One field of `stream`'s final response head, in order, before its
    /// `head`. Informational heads and trailers are not passed. An error
    /// refuses the response: the stream is reset and `ended` follows.
    fn field(&mut self, stream: u32, name: &[u8], value: &[u8]) -> Result<(), &'static str>;
    /// Decoded length of a final Location that exceeded field scratch.
    /// The stream is still refused and ended normally.
    fn oversized_location(&mut self, _stream: u32, _bytes: usize) {}
    /// `stream`'s final head is complete, with this status.
    fn head(&mut self, stream: u32, status: u16);
    /// Body octets of `stream`, which count against its window until the
    /// caller hands them to `Client::release`.
    fn data(&mut self, stream: u32, data: &[u8]);
    /// `stream`'s response is complete.
    fn end(&mut self, stream: u32);
    /// `stream` ended without its response completing; nothing more
    /// comes for it. After `end`, a reset of the stream (a server that
    /// wants no more of the request's body) is passed here too.
    fn ended(&mut self, stream: u32, why: Ended);
}

/// Why a stream was not opened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenError {
    /// The connection has failed.
    Failed(Error),
    /// A GOAWAY was received or sent: no new stream may start here.
    GoingAway,
    /// As many streams are open as this side or the peer allows.
    Busy,
    /// Stream identifiers are used up: a new connection is needed.
    Exhausted,
    /// A request field this connection will not send.
    Field(&'static str),
    /// The caller's buffer is shorter than `open_bound`.
    TooSmall,
}

/// What `send_data` did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sent {
    /// Octets of the body taken.
    pub taken: usize,
    /// Octets of the caller's buffer written, waiting output included.
    pub written: usize,
    /// The DATA frame ended the stream: no more body may follow.
    pub ended: bool,
}

/// Why body octets were not sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendError {
    /// The stream is not open for sending: reset, finished, or its body
    /// already ended.
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    /// Waiting for the final head; informational heads may come first.
    Head,
    /// The final head came: body, then perhaps trailers.
    Body,
}

#[derive(Clone, Copy, Debug)]
struct Stream {
    id: u32,
    phase: Phase,
    local_end: bool,
    remote_end: bool,
    /// A HEAD request: its response's `content-length` describes no body.
    head_request: bool,
    send_window: i64,
    /// What the peer may still send on this stream.
    recv_window: i64,
    /// Delivered to the handler and not yet released.
    unreleased: u64,
    /// Released and not yet granted back to the peer.
    credit: u64,
    status: u16,
    content_length: Option<u64>,
    received: u64,
}

#[derive(Clone, Copy, Debug)]
struct Peer {
    max_concurrent: u32,
    initial_window: u32,
    max_frame_size: u32,
    max_header_list: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct Block {
    stream: u32,
    end_stream: bool,
    frames: u32,
}

/// One client connection's protocol state, `STREAMS` streams at once at
/// most, a received header block at most `BLOCK` octets. Everything is
/// held inline: the two HPACK tables, the block, a field scratch of
/// `MAX_FIELD` and the control output, about `BLOCK` + 26 KiB.
pub type Client<const STREAMS: usize, const BLOCK: usize> =
    Connection<STREAMS, [u8; BLOCK], [u8; MAX_FIELD]>;

/// Protocol state with caller-sized storage for a received header block
/// and the HPACK decoder's field scratch. No storage grows in use.
pub struct Connection<const STREAMS: usize, B, S> {
    config: Config,
    encoder: Encoder<HEADER_TABLE>,
    decoder: Decoder<HEADER_TABLE>,
    streams: [Option<Stream>; STREAMS],
    next_id: u32,
    peer: Peer,
    seen_settings: bool,
    send_window: i64,
    recv_window: i64,
    /// Connection credit released and not yet granted back.
    credit: u64,
    /// The last stream the peer's GOAWAY said it may process.
    goaway: Option<u32>,
    /// This side sent GOAWAY.
    closing: bool,
    failed: Option<Error>,
    block: B,
    block_len: usize,
    open_block: Option<Block>,
    scratch: S,
    outbox: [u8; OUTBOX],
    outbox_len: usize,
    /// RST_STREAM frames owed for streams `cancel` forgot: never more than
    /// `STREAMS`, since every `open` writes them all out before a stream
    /// can take a place (`poll_output` writes those its buffer holds).
    resets: [Option<u32>; STREAMS],
    /// The GOAWAY owed, written after everything queued before it.
    goaway_out: Option<ErrorCode>,
}

impl<const STREAMS: usize, const BLOCK: usize> Client<STREAMS, BLOCK> {
    /// A connection whose preface, SETTINGS and connection window update
    /// are already waiting in its output.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self::start(config, [0; BLOCK], [0; MAX_FIELD])
    }
}

impl<'a, const STREAMS: usize> Connection<STREAMS, &'a mut [u8], &'a mut [u8]> {
    /// Borrow the caller's buffers for the life of the connection.
    /// HPACK needs room for at least its dynamic table in scratch.
    pub fn with_buffers(
        config: Config,
        block: &'a mut [u8],
        scratch: &'a mut [u8],
    ) -> Option<Self> {
        if scratch.len() < HEADER_TABLE || block.is_empty() {
            return None;
        }
        Some(Self::start(config, block, scratch))
    }
}

impl<const STREAMS: usize, B: AsRef<[u8]> + AsMut<[u8]>, S: AsMut<[u8]>> Connection<STREAMS, B, S> {
    fn start(config: Config, block: B, scratch: S) -> Self {
        let config = config.clamped(STREAMS, block.as_ref().len());
        let mut client = Self {
            config,
            encoder: Encoder::new(true),
            decoder: Decoder::new(HEADER_TABLE),
            streams: [const { None }; STREAMS],
            next_id: 1,
            peer: Peer {
                max_concurrent: u32::MAX,
                initial_window: frame::DEFAULT_WINDOW,
                max_frame_size: frame::DEFAULT_MAX_FRAME_SIZE,
                max_header_list: None,
            },
            seen_settings: false,
            send_window: i64::from(frame::DEFAULT_WINDOW),
            recv_window: i64::from(config.connection_window),
            credit: 0,
            goaway: None,
            closing: false,
            failed: None,
            block,
            block_len: 0,
            open_block: None,
            scratch,
            outbox: [0; OUTBOX],
            outbox_len: 0,
            resets: [None; STREAMS],
            goaway_out: None,
        };
        let header_table = u32::try_from(HEADER_TABLE).unwrap_or(u32::MAX);
        let settings = [
            (frame::SETTINGS_ENABLE_PUSH, 0),
            (frame::SETTINGS_HEADER_TABLE_SIZE, header_table),
            (frame::SETTINGS_INITIAL_WINDOW_SIZE, config.stream_window),
            (frame::SETTINGS_MAX_HEADER_LIST_SIZE, config.max_header_list),
        ];
        // The outbox is empty and holds all three.
        let _ = client.queue(|out| {
            let preface = out.get_mut(..frame::PREFACE.len()).ok_or(TooSmall)?;
            preface.copy_from_slice(frame::PREFACE);
            Ok(frame::PREFACE.len())
        });
        let _ = client.queue(|out| frame::write_settings(out, &settings));
        let raise = config.connection_window - frame::DEFAULT_WINDOW;
        if raise > 0 {
            let _ = client.queue(|out| frame::write_window_update(out, 0, raise));
        }
        client
    }

    /// The connection's failure, once it has failed.
    #[must_use]
    pub fn failure(&self) -> Option<Error> {
        self.failed
    }

    /// Streams open, in either direction.
    #[must_use]
    pub fn active(&self) -> usize {
        self.streams.iter().flatten().count()
    }

    /// Whether `open` may succeed now, buffer aside.
    #[must_use]
    pub fn can_open(&self) -> bool {
        self.failed.is_none()
            && self.goaway.is_none()
            && !self.closing
            && self.next_id <= MAX_STREAM_ID
            && self.active() < self.limit()
    }

    /// The peer's GOAWAY, if one came: the last stream it may process.
    #[must_use]
    pub fn goaway(&self) -> Option<u32> {
        self.goaway
    }

    fn limit(&self) -> usize {
        STREAMS.min(usize::try_from(self.peer.max_concurrent).unwrap_or(usize::MAX))
    }

    /// Queue control output; `TooSmall` when the outbox lacks the room.
    fn queue(
        &mut self,
        write: impl FnOnce(&mut [u8]) -> Result<usize, TooSmall>,
    ) -> Result<(), TooSmall> {
        let free = self.outbox.get_mut(self.outbox_len..).ok_or(TooSmall)?;
        let written = write(free)?;
        self.outbox_len += written;
        Ok(())
    }

    /// Whether output is waiting: control frames, resets, GOAWAY, or
    /// window credit due.
    #[must_use]
    pub fn wants_write(&self) -> bool {
        self.outbox_len > 0
            || self.resets.iter().any(Option::is_some)
            || self.goaway_out.is_some()
            || self.credit_due().is_some()
    }

    /// The most octets `poll_output` can write now: the outbox, every
    /// owed reset and GOAWAY, and a grant for the connection and each
    /// stream.
    fn pending_bound(&self) -> usize {
        let frame = frame::HEADER_LEN + 4;
        let resets = self.resets.iter().flatten().count();
        self.outbox_len
            .saturating_add(resets.saturating_add(STREAMS + 1).saturating_mul(frame))
            .saturating_add(frame::HEADER_LEN + 8)
    }

    /// The first credit grant due: the connection's, or a stream's. The
    /// connection's is due at half a stream window, so a response the
    /// caller drained is never held back by others it has not.
    fn credit_due(&self) -> Option<(u32, u32)> {
        if self.failed.is_some() {
            return None;
        }
        let half = |window: u32| u64::from(window / 2);
        if self.credit > 0 && self.credit >= half(self.config.stream_window) {
            return Some((
                0,
                u32::try_from(self.credit)
                    .unwrap_or(u32::MAX)
                    .min(frame::MAX_WINDOW),
            ));
        }
        self.streams.iter().flatten().find_map(|s| {
            (s.credit > 0 && !s.remote_end && s.credit >= half(self.config.stream_window)).then(
                || {
                    (
                        s.id,
                        u32::try_from(s.credit)
                            .unwrap_or(u32::MAX)
                            .min(frame::MAX_WINDOW),
                    )
                },
            )
        })
    }

    /// Move waiting output into `out`, returning the octets written:
    /// control frames in the order made (a frame cut by a short `out`
    /// finishes before anything else), then owed resets, the window
    /// credit due, and a GOAWAY last.
    pub fn poll_output(&mut self, out: &mut [u8]) -> usize {
        let take = self.outbox_len.min(out.len());
        if let (Some(dest), Some(src)) = (out.get_mut(..take), self.outbox.get(..take)) {
            dest.copy_from_slice(src);
        }
        self.outbox.copy_within(take..self.outbox_len, 0);
        self.outbox_len -= take;
        let mut written = take;
        if self.outbox_len > 0 {
            return written;
        }
        for place in &mut self.resets {
            let Some(stream) = *place else {
                continue;
            };
            let Some(free) = out.get_mut(written..) else {
                return written;
            };
            let Ok(n) = frame::write_rst_stream(free, stream, ErrorCode::CANCEL) else {
                return written;
            };
            written += n;
            *place = None;
        }
        written += self.poll_credit(out.get_mut(written..).unwrap_or_default());
        if let Some(code) = self.goaway_out {
            let free = out.get_mut(written..).unwrap_or_default();
            if let Ok(n) = frame::write_goaway(free, 0, code, &[]) {
                written += n;
                self.goaway_out = None;
            }
        }
        written
    }

    fn poll_credit(&mut self, out: &mut [u8]) -> usize {
        let mut written = 0usize;
        while let Some((stream, increment)) = self.credit_due() {
            let Some(free) = out.get_mut(written..) else {
                break;
            };
            let Ok(n) = frame::write_window_update(free, stream, increment) else {
                break;
            };
            written += n;
            let granted = u64::from(increment);
            if stream == 0 {
                self.credit -= granted;
                self.recv_window += i64::from(increment);
            } else if let Some(s) = self.stream_mut(stream) {
                s.credit -= granted;
                s.recv_window += i64::from(increment);
            }
        }
        written
    }

    fn slot(&self, id: u32) -> Option<usize> {
        self.streams
            .iter()
            .position(|s| s.is_some_and(|s| s.id == id))
    }

    fn stream_mut(&mut self, id: u32) -> Option<&mut Stream> {
        self.streams.iter_mut().flatten().find(|s| s.id == id)
    }

    /// A stream id the server has no business naming yet: even (push is
    /// refused, so the server opens none) or not yet opened here.
    fn idle(&self, id: u32) -> bool {
        id.is_multiple_of(2) || id >= self.next_id
    }

    /// The octets `open` may write for `request` now: the output already
    /// waiting, and the request's head.
    #[must_use]
    pub fn open_bound(&self, request: &Request<'_>) -> usize {
        self.pending_bound()
            .saturating_add(Self::head_bound(request))
    }

    fn head_bound(request: &Request<'_>) -> usize {
        let block = request.fields.iter().fold(
            hpack::UPDATES_BOUND.saturating_add(4 * 12 + 32),
            |sum, (name, value)| sum.saturating_add(12 + name.len() + value.len()),
        );
        let block = block
            .saturating_add(request.method.len())
            .saturating_add(request.scheme.len())
            .saturating_add(request.authority.len())
            .saturating_add(request.path.len());
        let frames = block / frame::DEFAULT_MAX_FRAME_SIZE as usize + 1;
        block.saturating_add(frames.saturating_mul(frame::HEADER_LEN))
    }

    /// Open a stream for `request`, writing into `out` the output already
    /// waiting, as `poll_output` would, and then its HEADERS and
    /// CONTINUATION frames. Returns the stream id and the octets written,
    /// which the driver writes whole before taking more output. After
    /// `OpenError::Failed` the connection is over.
    pub fn open(
        &mut self,
        request: &Request<'_>,
        out: &mut [u8],
    ) -> Result<(u32, usize), OpenError> {
        if let Some(error) = self.failed {
            return Err(OpenError::Failed(error));
        }
        if self.goaway.is_some() || self.closing {
            return Err(OpenError::GoingAway);
        }
        if self.next_id > MAX_STREAM_ID {
            return Err(OpenError::Exhausted);
        }
        if self.active() >= self.limit() {
            return Err(OpenError::Busy);
        }
        check_request(request)?;
        let list_size = request
            .fields
            .iter()
            .map(|(name, value)| (name.len(), value.len()))
            .chain([
                (7, request.method.len()),
                (7, request.scheme.len()),
                (10, request.authority.len()),
                (5, request.path.len()),
            ])
            .fold(0usize, |sum, (n, v)| sum.saturating_add(n + v + 32));
        if let Some(limit) = self.peer.max_header_list {
            if list_size > usize::try_from(limit).unwrap_or(usize::MAX) {
                return Err(OpenError::Field("request head over the server's limit"));
            }
        }
        if out.len() < self.open_bound(request) {
            return Err(OpenError::TooSmall);
        }
        let slot = self
            .streams
            .iter()
            .position(Option::is_none)
            .ok_or(OpenError::Busy)?;
        let id = self.next_id;
        // Everything queued before this stream goes out first, so frames
        // reach the wire in the order they were made.
        let pending = self.poll_output(out);
        let framed = match out.get_mut(pending..) {
            Some(rest) => self
                .encode_head(request, rest)
                .and_then(|length| self.frame_head(id, length, request.end_stream, rest)),
            None => Err(TooSmall),
        };
        let Ok(written) = framed else {
            // The bound covers every field's worst case, so this is
            // unreachable; were it reached, the encoder's table would be
            // ahead of the server's, and the connection is over.
            let error = Error::connection(ErrorCode::INTERNAL_ERROR, "request head past its bound");
            self.failed = Some(error);
            self.goaway_out = Some(error.code());
            return Err(OpenError::Failed(error));
        };
        let written = pending + written;
        if let Some(place) = self.streams.get_mut(slot) {
            *place = Some(Stream {
                id,
                phase: Phase::Head,
                local_end: request.end_stream,
                remote_end: false,
                head_request: request.method == b"HEAD",
                send_window: i64::from(self.peer.initial_window),
                recv_window: i64::from(self.config.stream_window),
                unreleased: 0,
                credit: 0,
                status: 0,
                content_length: None,
                received: 0,
            });
        }
        self.next_id = self.next_id.saturating_add(2);
        Ok((id, written))
    }

    /// Encode `request`'s header block into `out` after one frame
    /// header's room, returning its length.
    fn encode_head(&mut self, request: &Request<'_>, out: &mut [u8]) -> Result<usize, TooSmall> {
        let field = |name: &'static [u8], value| Field {
            name,
            value,
            sensitive: false,
        };
        let pseudo = [
            field(b":method", request.method),
            field(b":scheme", request.scheme),
            field(b":authority", request.authority),
            field(b":path", request.path),
        ];
        let mut written = frame::HEADER_LEN;
        let target = out.get_mut(written..).ok_or(TooSmall)?;
        written += self.encoder.encode(&[&pseudo], target)?;
        for &(name, value) in request.fields {
            let one = [Field {
                name,
                value,
                sensitive: NEVER_INDEXED.contains(&name),
            }];
            let target = out.get_mut(written..).ok_or(TooSmall)?;
            written += self.encoder.encode(&[&one], target)?;
        }
        Ok(written - frame::HEADER_LEN)
    }

    /// Cut the block at `out[HEADER_LEN..]` into a HEADERS frame and as
    /// many CONTINUATION frames as the peer's frame size needs, in place:
    /// each later piece moves right by the frame headers before it.
    fn frame_head(
        &self,
        id: u32,
        length: usize,
        end_stream: bool,
        out: &mut [u8],
    ) -> Result<usize, TooSmall> {
        let size = usize::try_from(self.peer.max_frame_size).map_err(|_| TooSmall)?;
        let frames = length.div_ceil(size).max(1);
        let total = length
            .checked_add(frames.checked_mul(frame::HEADER_LEN).ok_or(TooSmall)?)
            .ok_or(TooSmall)?;
        if out.len() < total {
            return Err(TooSmall);
        }
        for piece in (0..frames).rev() {
            let start = piece * size;
            let end = (start + size).min(length);
            let to = piece * (size + frame::HEADER_LEN) + frame::HEADER_LEN;
            if to + (end - start) > out.len() {
                return Err(TooSmall);
            }
            if piece > 0 {
                out.copy_within(frame::HEADER_LEN + start..frame::HEADER_LEN + end, to);
            }
            let mut flags = 0;
            if piece + 1 == frames {
                flags |= frame::FLAG_END_HEADERS;
            }
            if piece == 0 && end_stream {
                flags |= frame::FLAG_END_STREAM;
            }
            let header = Header {
                length: u32::try_from(end - start).map_err(|_| TooSmall)?,
                kind: if piece == 0 {
                    frame::HEADERS
                } else {
                    frame::CONTINUATION
                },
                flags,
                stream: id,
            };
            let at = to - frame::HEADER_LEN;
            out.get_mut(at..to)
                .ok_or(TooSmall)?
                .copy_from_slice(&header.bytes());
        }
        Ok(total)
    }

    /// Send as much of `data` on `stream` as both windows, the peer's
    /// frame size and `out` allow, as one DATA frame, ending the stream
    /// when `end_stream` and all of `data` went. Output queued before it is
    /// written into `out` first, as `poll_output` writes it, so frames keep
    /// their order. Says what went: none of `data` and no end means wait
    /// for a WINDOW_UPDATE or a larger `out`.
    pub fn send_data(
        &mut self,
        stream: u32,
        data: &[u8],
        end_stream: bool,
        out: &mut [u8],
    ) -> Result<Sent, SendError> {
        if self.failed.is_some() {
            return Err(SendError::Closed);
        }
        if self
            .streams
            .iter()
            .flatten()
            .all(|s| s.id != stream || s.local_end)
        {
            return Err(SendError::Closed);
        }
        let pending = self.poll_output(out);
        let waiting = Sent {
            taken: 0,
            written: pending,
            ended: false,
        };
        if self.outbox_len > 0 || self.resets.iter().any(Option::is_some) {
            return Ok(waiting);
        }
        let out = out.get_mut(pending..).unwrap_or_default();
        let max_frame = usize::try_from(self.peer.max_frame_size).unwrap_or(usize::MAX);
        let connection = usize::try_from(self.send_window.max(0)).unwrap_or(0);
        let room = out.len().saturating_sub(frame::HEADER_LEN);
        let Some(s) = self.stream_mut(stream) else {
            return Ok(waiting);
        };
        let window = usize::try_from(s.send_window.max(0)).unwrap_or(0);
        let take = data
            .len()
            .min(window)
            .min(connection)
            .min(max_frame)
            .min(room);
        let end = end_stream && take == data.len();
        if take == 0 && !end {
            return Ok(waiting);
        }
        let chunk = data.get(..take).unwrap_or_default();
        let Ok(written) = frame::write_data(out, stream, chunk, end) else {
            return Ok(waiting);
        };
        let sent = i64::try_from(take).unwrap_or(i64::MAX);
        s.send_window -= sent;
        if end {
            s.local_end = true;
        }
        let finished = s.local_end && s.remote_end;
        self.send_window -= sent;
        if finished {
            self.remove(stream);
        }
        Ok(Sent {
            taken: take,
            written: pending + written,
            ended: end,
        })
    }

    /// The caller took `octets` of `stream`'s body: the window grants
    /// them back once enough are due. A stream already gone gave its
    /// octets back when it went.
    pub fn release(&mut self, stream: u32, octets: usize) {
        let octets = u64::try_from(octets).unwrap_or(u64::MAX);
        let Some(s) = self.stream_mut(stream) else {
            return;
        };
        let octets = octets.min(s.unreleased);
        s.unreleased -= octets;
        s.credit = s.credit.saturating_add(octets);
        self.credit = self.credit.saturating_add(octets);
    }

    /// Abandon `stream`: forget it and owe its RST_STREAM, which
    /// `poll_output` writes after everything queued before it, so it
    /// never precedes the stream's HEADERS. Its octets still in flight
    /// are counted and given back as they arrive.
    pub fn cancel(&mut self, stream: u32) {
        if self.slot(stream).is_none() || self.failed.is_some() {
            return;
        }
        self.remove(stream);
        // At most `STREAMS` streams are forgotten between two writes of
        // the owed resets, so a place is always free.
        if let Some(place) = self.resets.iter_mut().find(|place| place.is_none()) {
            *place = Some(stream);
        }
    }

    /// Send GOAWAY: no stream opens after this; open ones may finish.
    pub fn shutdown(&mut self) {
        if self.closing || self.failed.is_some() {
            return;
        }
        self.closing = true;
        self.goaway_out = Some(ErrorCode::NO_ERROR);
    }

    /// The transport ended: every open stream ends with it. Streams a
    /// GOAWAY placed past the server's last were already reported
    /// unprocessed; the rest may have been processed.
    pub fn closed(&mut self, handler: &mut impl Handler) {
        let error = *self.failed.get_or_insert(Error::connection(
            ErrorCode::NO_ERROR,
            "the connection closed",
        ));
        // Nothing more can be written.
        self.outbox_len = 0;
        self.goaway_out = None;
        self.resets = [None; STREAMS];
        for place in &mut self.streams {
            if let Some(s) = place.take() {
                handler.ended(s.id, Ended::Connection(error));
            }
        }
    }

    /// Forget a stream, giving the connection back what it held.
    fn remove(&mut self, stream: u32) {
        let Some(place) = self
            .streams
            .iter_mut()
            .find(|s| s.is_some_and(|s| s.id == stream))
        else {
            return;
        };
        if let Some(s) = place.take() {
            self.credit = self.credit.saturating_add(s.unreleased);
        }
    }

    /// Read every whole frame at the front of `input`, returning the
    /// octets taken; the caller keeps the rest for the next call. It
    /// stops early while control output waits to be written, so call it
    /// again after `poll_output` until it takes nothing. A connection
    /// error fails every stream and is returned; GOAWAY is then owed.
    pub fn receive(&mut self, input: &[u8], handler: &mut impl Handler) -> Result<usize, Error> {
        let mut used = 0usize;
        loop {
            if let Some(error) = self.failed {
                return Err(error);
            }
            if OUTBOX - self.outbox_len < CONTROL_ROOM {
                break;
            }
            let rest = input.get(used..).unwrap_or_default();
            let (header, payload, taken) = match frame::split(rest, frame::DEFAULT_MAX_FRAME_SIZE) {
                Ok(Some(found)) => found,
                Ok(None) => break,
                Err(error) => return Err(self.fail(error, handler)),
            };
            used += taken;
            match self.on_frame(header, payload, handler) {
                Ok(()) => {}
                Err(error @ Error::Stream { .. }) => self.stream_error(error, handler),
                Err(error) => return Err(self.fail(error, handler)),
            }
        }
        Ok(used)
    }

    fn fail(&mut self, error: Error, handler: &mut impl Handler) -> Error {
        if self.failed.is_none() {
            self.failed = Some(error);
            // The server opens no stream here, so the last it may count
            // as processed by this side is 0. Owed resets are moot.
            self.goaway_out = Some(error.code());
            self.resets = [None; STREAMS];
            for place in &mut self.streams {
                if let Some(s) = place.take() {
                    handler.ended(s.id, Ended::Connection(error));
                }
            }
        }
        error
    }

    fn stream_error(&mut self, error: Error, handler: &mut impl Handler) {
        let Error::Stream { stream, code, .. } = error else {
            return;
        };
        if self.slot(stream).is_some() {
            self.remove(stream);
            handler.ended(stream, Ended::Refused(error));
        }
        // An idle stream is not reset: naming one is itself an error.
        if !self.idle(stream) {
            let _ = self.queue(|out| frame::write_rst_stream(out, stream, code));
        }
    }

    fn protocol(reason: &'static str) -> Error {
        Error::connection(ErrorCode::PROTOCOL_ERROR, reason)
    }

    fn on_frame(
        &mut self,
        header: Header,
        payload: &[u8],
        handler: &mut impl Handler,
    ) -> Result<(), Error> {
        if !self.seen_settings
            && (header.kind != frame::SETTINGS || header.flags & frame::FLAG_ACK != 0)
        {
            return Err(Self::protocol("server preface is not SETTINGS"));
        }
        if let Some(block) = self.open_block {
            if header.kind != frame::CONTINUATION || header.stream != block.stream {
                return Err(Self::protocol("header block interrupted"));
            }
        }
        let decoded = match frame::decode(header, payload) {
            // A HEADERS frame refused before its block is read leaves the
            // HPACK table unknown: that ends the connection.
            Err(Error::Stream { code, reason, .. }) if header.kind == frame::HEADERS => {
                return Err(Error::connection(code, reason));
            }
            decoded => decoded?,
        };
        match decoded {
            Frame::Data {
                stream,
                data,
                end_stream,
                flow_len,
            } => self.on_data(stream, data, end_stream, flow_len, handler),
            Frame::Headers {
                stream,
                fragment,
                end_stream,
                end_headers,
                ..
            } => {
                if self.idle(stream) {
                    return Err(Self::protocol("HEADERS on a stream not opened"));
                }
                self.block_len = 0;
                self.open_block = Some(Block {
                    stream,
                    end_stream,
                    frames: 0,
                });
                self.on_fragment(fragment, end_headers, handler)
            }
            Frame::Continuation {
                fragment,
                end_headers,
                ..
            } => {
                if self.open_block.is_none() {
                    return Err(Self::protocol("CONTINUATION without HEADERS"));
                }
                self.on_fragment(fragment, end_headers, handler)
            }
            Frame::RstStream { stream, code } => {
                if self.idle(stream) {
                    return Err(Self::protocol("RST_STREAM on a stream not opened"));
                }
                if let Some(s) = self.streams.iter().flatten().find(|s| s.id == stream) {
                    let head_seen = s.phase == Phase::Body;
                    self.remove(stream);
                    handler.ended(stream, Ended::Reset { code, head_seen });
                }
                Ok(())
            }
            Frame::Settings { ack, params } => {
                if ack {
                    return Ok(());
                }
                for (id, value) in params.iter() {
                    self.on_setting(id, value)?;
                }
                self.seen_settings = true;
                self.queue(frame::write_settings_ack).map_err(|TooSmall| {
                    Error::connection(ErrorCode::ENHANCE_YOUR_CALM, "output full")
                })
            }
            Frame::Ping { ack, payload } => {
                if ack {
                    return Ok(());
                }
                self.queue(|out| frame::write_ping(out, true, &payload))
                    .map_err(|TooSmall| {
                        Error::connection(ErrorCode::ENHANCE_YOUR_CALM, "output full")
                    })
            }
            Frame::GoAway { last_stream, .. } => {
                let last = self.goaway.map_or(last_stream, |was| was.min(last_stream));
                self.goaway = Some(last);
                for place in &mut self.streams {
                    if place.is_some_and(|s| s.id > last) {
                        if let Some(s) = place.take() {
                            self.credit = self.credit.saturating_add(s.unreleased);
                            handler.ended(s.id, Ended::Unprocessed);
                        }
                    }
                }
                Ok(())
            }
            Frame::WindowUpdate { stream, increment } => {
                let max = i64::from(frame::MAX_WINDOW);
                if stream == 0 {
                    self.send_window += i64::from(increment);
                    if self.send_window > max {
                        return Err(Error::connection(
                            ErrorCode::FLOW_CONTROL_ERROR,
                            "connection window past 2^31-1",
                        ));
                    }
                    return Ok(());
                }
                if self.idle(stream) {
                    return Err(Self::protocol("WINDOW_UPDATE on a stream not opened"));
                }
                if let Some(s) = self.stream_mut(stream) {
                    s.send_window += i64::from(increment);
                    if s.send_window > max {
                        return Err(Error::stream(
                            stream,
                            ErrorCode::FLOW_CONTROL_ERROR,
                            "stream window past 2^31-1",
                        ));
                    }
                }
                Ok(())
            }
            Frame::PushPromise { .. } => Err(Self::protocol("push is disabled")),
            Frame::Priority { .. } | Frame::Unknown { .. } => Ok(()),
        }
    }

    fn on_setting(&mut self, id: u16, value: u32) -> Result<(), Error> {
        match id {
            frame::SETTINGS_HEADER_TABLE_SIZE => self.encoder.set_peer_table_size(value),
            frame::SETTINGS_ENABLE_PUSH => {
                if value != 0 {
                    return Err(Self::protocol("server set SETTINGS_ENABLE_PUSH"));
                }
            }
            frame::SETTINGS_MAX_CONCURRENT_STREAMS => self.peer.max_concurrent = value,
            frame::SETTINGS_INITIAL_WINDOW_SIZE => {
                if value > frame::MAX_WINDOW {
                    return Err(Error::connection(
                        ErrorCode::FLOW_CONTROL_ERROR,
                        "SETTINGS_INITIAL_WINDOW_SIZE past 2^31-1",
                    ));
                }
                let delta = i64::from(value) - i64::from(self.peer.initial_window);
                self.peer.initial_window = value;
                for s in self.streams.iter_mut().flatten() {
                    s.send_window += delta;
                    if s.send_window > i64::from(frame::MAX_WINDOW) {
                        return Err(Error::connection(
                            ErrorCode::FLOW_CONTROL_ERROR,
                            "a stream window past 2^31-1",
                        ));
                    }
                }
            }
            frame::SETTINGS_MAX_FRAME_SIZE => {
                if !(frame::DEFAULT_MAX_FRAME_SIZE..=frame::MAX_MAX_FRAME_SIZE).contains(&value) {
                    return Err(Self::protocol("SETTINGS_MAX_FRAME_SIZE out of range"));
                }
                self.peer.max_frame_size = value;
            }
            frame::SETTINGS_MAX_HEADER_LIST_SIZE => self.peer.max_header_list = Some(value),
            _ => {}
        }
        Ok(())
    }

    fn on_data(
        &mut self,
        stream: u32,
        data: &[u8],
        end_stream: bool,
        flow_len: u32,
        handler: &mut impl Handler,
    ) -> Result<(), Error> {
        let flow = i64::from(flow_len);
        self.recv_window -= flow;
        if self.recv_window < 0 {
            return Err(Error::connection(
                ErrorCode::FLOW_CONTROL_ERROR,
                "DATA past the connection window",
            ));
        }
        if self.idle(stream) {
            return Err(Self::protocol("DATA on a stream not opened"));
        }
        let padding = u64::from(flow_len).saturating_sub(data.len() as u64);
        let Some(s) = self.stream_mut(stream) else {
            // A stream this side reset or finished: counted, given back.
            self.credit = self.credit.saturating_add(u64::from(flow_len));
            return Ok(());
        };
        let refuse = |code, reason| Error::stream(stream, code, reason);
        let error = if s.remote_end {
            Some(refuse(
                ErrorCode::STREAM_CLOSED,
                "DATA after the end of the stream",
            ))
        } else if s.phase == Phase::Head {
            Some(refuse(
                ErrorCode::PROTOCOL_ERROR,
                "DATA before the response head",
            ))
        } else {
            s.recv_window -= flow;
            if s.recv_window < 0 {
                Some(refuse(
                    ErrorCode::FLOW_CONTROL_ERROR,
                    "DATA past the stream window",
                ))
            } else {
                s.received = s.received.saturating_add(data.len() as u64);
                let bodyless = s.head_request || s.status == 204 || s.status == 304;
                if bodyless && !data.is_empty() {
                    Some(refuse(
                        ErrorCode::PROTOCOL_ERROR,
                        "DATA on a response without a body",
                    ))
                } else if s.content_length.is_some_and(|length| s.received > length) {
                    Some(refuse(
                        ErrorCode::PROTOCOL_ERROR,
                        "DATA past content-length",
                    ))
                } else {
                    None
                }
            }
        };
        if let Some(error) = error {
            self.credit = self.credit.saturating_add(u64::from(flow_len));
            return Err(error);
        }
        // Padding is never the caller's to release.
        s.credit = s.credit.saturating_add(padding);
        s.unreleased = s.unreleased.saturating_add(data.len() as u64);
        self.credit = self.credit.saturating_add(padding);
        if !data.is_empty() {
            handler.data(stream, data);
        }
        if end_stream {
            self.finish_remote(stream, handler)?;
        }
        Ok(())
    }

    /// The response on `stream` ended: check its length, tell the
    /// handler, and forget the stream if the request is complete too.
    fn finish_remote(&mut self, stream: u32, handler: &mut impl Handler) -> Result<(), Error> {
        let Some(s) = self.stream_mut(stream) else {
            return Ok(());
        };
        let bodyless = s.head_request || s.status == 204 || s.status == 304;
        if !bodyless && s.content_length.is_some_and(|length| length != s.received) {
            return Err(Error::stream(
                stream,
                ErrorCode::PROTOCOL_ERROR,
                "body shorter than content-length",
            ));
        }
        s.remote_end = true;
        let finished = s.local_end;
        handler.end(stream);
        if finished {
            self.remove(stream);
        }
        Ok(())
    }

    fn on_fragment(
        &mut self,
        fragment: &[u8],
        end_headers: bool,
        handler: &mut impl Handler,
    ) -> Result<(), Error> {
        let calm = |reason| Error::connection(ErrorCode::ENHANCE_YOUR_CALM, reason);
        let Some(block) = self.open_block.as_mut() else {
            return Err(Self::protocol("CONTINUATION without HEADERS"));
        };
        block.frames += 1;
        if block.frames > MAX_BLOCK_FRAMES {
            return Err(calm("header block in too many frames"));
        }
        let end = self
            .block_len
            .checked_add(fragment.len())
            .ok_or_else(|| calm("header block over its bound"))?;
        self.block
            .as_mut()
            .get_mut(self.block_len..end)
            .ok_or_else(|| calm("header block over its bound"))?
            .copy_from_slice(fragment);
        self.block_len = end;
        if end_headers {
            self.complete_block(handler)?;
        }
        Ok(())
    }

    fn complete_block(&mut self, handler: &mut impl Handler) -> Result<(), Error> {
        let Some(block) = self.open_block.take() else {
            return Ok(());
        };
        let stream = block.stream;
        let limits = Limits {
            max_list_size: usize::try_from(self.config.max_header_list).unwrap_or(usize::MAX),
            max_fields: self.config.max_fields,
        };
        let (phase, remote_end) = match self.stream_mut(stream) {
            Some(s) => (Some(s.phase), s.remote_end),
            None => (None, false),
        };
        let input = self
            .block
            .as_ref()
            .get(..self.block_len)
            .unwrap_or_default();
        let mut check = HeadCheck {
            trailer: phase == Some(Phase::Body),
            ..HeadCheck::default()
        };
        let mut oversized_location = None;
        let decoded = match phase {
            // A stream already gone, or past its end: decoded for the
            // table's sake and dropped.
            None => self
                .decoder
                .decode(input, self.scratch.as_mut(), limits, |_, _| Ok(())),
            Some(_) if remote_end => {
                self.decoder
                    .decode(input, self.scratch.as_mut(), limits, |_, _| Ok(()))
            }
            Some(_) => self.decoder.decode_with_overflow(
                input,
                self.scratch.as_mut(),
                limits,
                |name, bytes| {
                    if name == b"location" {
                        oversized_location = Some(bytes);
                    }
                },
                |name, value| {
                    check.field(name, value, &mut |name, value| {
                        handler.field(stream, name, value)
                    })
                },
            ),
        };
        if let Err(error) = decoded {
            if error.is_compression_error() {
                return Err(Error::connection(
                    ErrorCode::COMPRESSION_ERROR,
                    "header block malformed",
                ));
            }
        }
        let Some(phase) = phase else {
            return Ok(());
        };
        if remote_end {
            return Err(Error::stream(
                stream,
                ErrorCode::STREAM_CLOSED,
                "HEADERS after the end of the stream",
            ));
        }
        let refuse = |code, reason| Err(Error::stream(stream, code, reason));
        if let Some(reason) = check.malformed {
            return refuse(ErrorCode::PROTOCOL_ERROR, reason);
        }
        match decoded {
            Err(DecodeError::Refused(reason)) => return refuse(ErrorCode::CANCEL, reason),
            Err(DecodeError::ListTooLarge) => {
                return refuse(ErrorCode::CANCEL, "response head over its size")
            }
            Err(DecodeError::TooManyFields) => {
                return refuse(ErrorCode::CANCEL, "response head over its fields")
            }
            Err(_) => {
                if let Some(bytes) = oversized_location
                    .filter(|_| !check.trailer && check.status.is_some_and(|s| s >= 200))
                {
                    handler.oversized_location(stream, bytes);
                }
                return refuse(ErrorCode::CANCEL, "response field over its size");
            }
            Ok(()) => {}
        }
        if phase == Phase::Body {
            if !block.end_stream {
                return refuse(ErrorCode::PROTOCOL_ERROR, "trailers without END_STREAM");
            }
            return self.finish_remote(stream, handler);
        }
        let Some(status) = check.status else {
            return refuse(ErrorCode::PROTOCOL_ERROR, "response head without :status");
        };
        if (100..200).contains(&status) {
            if status == 101 {
                return refuse(ErrorCode::PROTOCOL_ERROR, "101 is not an HTTP/2 status");
            }
            if block.end_stream {
                return refuse(
                    ErrorCode::PROTOCOL_ERROR,
                    "informational head ends the stream",
                );
            }
            return Ok(());
        }
        if let Some(s) = self.stream_mut(stream) {
            s.phase = Phase::Body;
            s.status = status;
            s.content_length = check.content_length;
        }
        handler.head(stream, status);
        if block.end_stream {
            self.finish_remote(stream, handler)?;
        }
        Ok(())
    }
}

/// A response head's fields as they are decoded (RFC 9113, "HTTP
/// Message Framing" and "Response Pseudo-Header Fields").
#[derive(Default)]
struct HeadCheck {
    trailer: bool,
    status: Option<u16>,
    content_length: Option<u64>,
    malformed: Option<&'static str>,
}

impl HeadCheck {
    fn field(
        &mut self,
        name: &[u8],
        value: &[u8],
        forward: &mut impl FnMut(&[u8], &[u8]) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let result = self.check(name, value);
        if let Err(reason) = result {
            self.malformed = Some(reason);
            return Err(reason);
        }
        let informational = self.status.is_some_and(|status| status < 200);
        if name.first() == Some(&b':') || self.trailer || informational {
            return Ok(());
        }
        forward(name, value)
    }

    fn check(&mut self, name: &[u8], value: &[u8]) -> Result<(), &'static str> {
        check_value(value)?;
        if name.first() == Some(&b':') {
            // A head's regular fields need `:status` before them, so a
            // pseudo-header field after one is caught as a second.
            if self.trailer || name != b":status" || self.status.is_some() {
                return Err("pseudo-header field out of place");
            }
            self.status = Some(parse_status(value).ok_or("malformed :status")?);
            return Ok(());
        }
        check_name(name)?;
        if !self.trailer && self.status.is_none() {
            return Err("response head without :status");
        }
        if CONNECTION_SPECIFIC.contains(&name) && name != b"host" {
            return Err("connection-specific field");
        }
        if name == b"content-length" && !self.trailer {
            let length = parse_length(value).ok_or("malformed content-length")?;
            if self.content_length.is_some_and(|was| was != length) {
                return Err("conflicting content-length");
            }
            self.content_length = Some(length);
        }
        Ok(())
    }
}

fn parse_status(value: &[u8]) -> Option<u16> {
    let [a, b, c] = *value.first_chunk::<3>().filter(|_| value.len() == 3)?;
    if !(a.is_ascii_digit() && b.is_ascii_digit() && c.is_ascii_digit()) || a == b'0' {
        return None;
    }
    Some(u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0'))
}

/// A content-length value: digits, or the same digits repeated in a
/// comma-separated list.
fn parse_length(value: &[u8]) -> Option<u64> {
    let mut found: Option<u64> = None;
    for part in value.split(|&b| b == b',') {
        let digits = part.trim_ascii();
        if digits.is_empty() || digits.len() > 19 || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let length = digits.iter().try_fold(0u64, |sum, &d| {
            sum.checked_mul(10)?.checked_add(u64::from(d - b'0'))
        })?;
        if found.is_some_and(|was| was != length) {
            return None;
        }
        found = Some(length);
    }
    found
}

/// A field name: a token, lower case (RFC 9113, "Field Validity").
fn check_name(name: &[u8]) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("empty field name");
    }
    let token = |b: u8| {
        b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    };
    if name.iter().all(|&b| token(b)) {
        Ok(())
    } else {
        Err("field name not a lower-case token")
    }
}

/// A field value: no NUL, CR or LF, and no whitespace at either end.
fn check_value(value: &[u8]) -> Result<(), &'static str> {
    if value.iter().any(|&b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err("NUL, CR or LF in a field value");
    }
    let space = |b: Option<&u8>| matches!(b, Some(b' ' | b'\t'));
    if space(value.first()) || space(value.last()) {
        return Err("whitespace around a field value");
    }
    Ok(())
}

fn check_request(request: &Request<'_>) -> Result<(), OpenError> {
    for part in [
        request.method,
        request.scheme,
        request.authority,
        request.path,
    ] {
        if part.is_empty() {
            return Err(OpenError::Field("empty pseudo-header field"));
        }
        check_value(part).map_err(OpenError::Field)?;
        if part
            .iter()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(OpenError::Field("whitespace in a pseudo-header field"));
        }
    }
    for &(name, value) in request.fields {
        check_name(name).map_err(OpenError::Field)?;
        check_value(value).map_err(OpenError::Field)?;
        // `te: trailers` is the one connection-specific field a request
        // may carry (RFC 9113, "Connection-Specific Header Fields").
        if CONNECTION_SPECIFIC.contains(&name) && !(name == b"te" && value == b"trailers") {
            return Err(OpenError::Field("connection-specific request field"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::frame::{
        CONTINUATION, DATA, FLAG_END_HEADERS, FLAG_END_STREAM, FLAG_PADDED, GOAWAY, HEADERS, PING,
        PUSH_PROMISE, RST_STREAM, SETTINGS, WINDOW_UPDATE,
    };

    const CONFIG: Config = Config {
        stream_window: 65_535,
        connection_window: 4 * 65_535,
        max_header_list: 16_384,
        max_fields: 64,
    };

    type Conn = Client<4, 65_536>;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Field(u32, String, String),
        Head(u32, u16),
        Data(u32, Vec<u8>),
        End(u32),
        Ended(u32, Ended),
    }

    #[derive(Default)]
    struct Events {
        log: Vec<Event>,
        refuse: Option<&'static str>,
    }

    impl Handler for Events {
        fn field(&mut self, stream: u32, name: &[u8], value: &[u8]) -> Result<(), &'static str> {
            if self.refuse == Some(std::str::from_utf8(name).unwrap()) {
                return Err("refused by the handler");
            }
            self.log.push(Event::Field(
                stream,
                String::from_utf8(name.to_vec()).unwrap(),
                String::from_utf8(value.to_vec()).unwrap(),
            ));
            Ok(())
        }
        fn head(&mut self, stream: u32, status: u16) {
            self.log.push(Event::Head(stream, status));
        }
        fn data(&mut self, stream: u32, data: &[u8]) {
            self.log.push(Event::Data(stream, data.to_vec()));
        }
        fn end(&mut self, stream: u32) {
            self.log.push(Event::End(stream));
        }
        fn ended(&mut self, stream: u32, why: Ended) {
            self.log.push(Event::Ended(stream, why));
        }
    }

    /// The far end: an HPACK encoder for responses and a decoder for
    /// requests.
    struct Server {
        encoder: Encoder<4096>,
        decoder: Decoder<4096>,
    }

    impl Server {
        fn new() -> Server {
            Server {
                encoder: Encoder::new(true),
                decoder: Decoder::new(4096),
            }
        }

        fn block(&mut self, fields: &[(&str, &str)]) -> Vec<u8> {
            let fields: Vec<Field<'_>> = fields
                .iter()
                .map(|(n, v)| Field {
                    name: n.as_bytes(),
                    value: v.as_bytes(),
                    sensitive: false,
                })
                .collect();
            let mut out = vec![0u8; Encoder::<4096>::block_bound(&[&fields])];
            let n = self.encoder.encode(&[&fields], &mut out).unwrap();
            out.truncate(n);
            out
        }

        fn headers(&mut self, stream: u32, fields: &[(&str, &str)], end_stream: bool) -> Vec<u8> {
            let block = self.block(fields);
            let flags = FLAG_END_HEADERS | if end_stream { FLAG_END_STREAM } else { 0 };
            raw(HEADERS, flags, stream, &block)
        }

        fn request(&mut self, block: &[u8]) -> Vec<(String, String)> {
            let mut scratch = vec![0u8; 65_536];
            let mut list = Vec::new();
            let limits = Limits {
                max_list_size: usize::MAX,
                max_fields: usize::MAX,
            };
            self.decoder
                .decode(block, &mut scratch, limits, |n, v| {
                    list.push((
                        String::from_utf8(n.to_vec()).unwrap(),
                        String::from_utf8(v.to_vec()).unwrap(),
                    ));
                    Ok(())
                })
                .unwrap();
            list
        }
    }

    fn raw(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Header {
            length: payload.len() as u32,
            kind,
            flags,
            stream,
        }
        .bytes()
        .to_vec();
        out.extend_from_slice(payload);
        out
    }

    fn settings(params: &[(u16, u32)]) -> Vec<u8> {
        let mut out = vec![0u8; 9 + 6 * params.len()];
        let n = frame::write_settings(&mut out, params).unwrap();
        out.truncate(n);
        out
    }

    fn drain(client: &mut Conn) -> Vec<u8> {
        let mut out = vec![0u8; 1 << 20];
        let n = client.poll_output(&mut out);
        out.truncate(n);
        out
    }

    /// Every frame in `bytes`: kind, flags, stream and payload.
    fn frames(bytes: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let mut rest = bytes;
        let mut out = Vec::new();
        while let Some((h, payload, used)) = frame::split(rest, frame::MAX_MAX_FRAME_SIZE).unwrap()
        {
            out.push((h.kind, h.flags, h.stream, payload.to_vec()));
            rest = &rest[used..];
        }
        assert!(rest.is_empty(), "a partial frame in the output");
        out
    }

    /// Feed `bytes`, draining output whenever receiving waits for it;
    /// returns the output and the result.
    fn feed(client: &mut Conn, events: &mut Events, bytes: &[u8]) -> (Vec<u8>, Result<(), Error>) {
        let mut used = 0;
        let mut output = Vec::new();
        loop {
            match client.receive(&bytes[used..], events) {
                Ok(n) => used += n,
                Err(error) => {
                    output.extend(drain(client));
                    return (output, Err(error));
                }
            }
            let drained = drain(client);
            if used == bytes.len() {
                output.extend(drained);
                return (output, Ok(()));
            }
            assert!(
                !drained.is_empty(),
                "receiving stalled with nothing to write"
            );
            output.extend(drained);
        }
    }

    fn connected() -> (Box<Conn>, Server, Events) {
        let mut client = Box::new(Conn::new(CONFIG));
        let _ = drain(&mut client);
        let mut events = Events::default();
        let (out, result) = feed(&mut client, &mut events, &settings(&[]));
        result.unwrap();
        assert_eq!(frames(&out), vec![(SETTINGS, frame::FLAG_ACK, 0, vec![])]);
        (client, Server::new(), events)
    }

    fn get<'a>(path: &'a str, fields: &'a [(&'a [u8], &'a [u8])]) -> Request<'a> {
        Request {
            method: b"GET",
            scheme: b"https",
            authority: b"example.org",
            path: path.as_bytes(),
            fields,
            end_stream: true,
        }
    }

    fn open(client: &mut Conn, request: &Request<'_>) -> (u32, Vec<u8>) {
        let mut out = vec![0u8; client.open_bound(request)];
        let (id, n) = client.open(request, &mut out).unwrap();
        out.truncate(n);
        (id, out)
    }

    fn refused(stream: u32, code: ErrorCode) -> impl Fn(&Event) -> bool {
        move |event| matches!(event, Event::Ended(s, Ended::Refused(Error::Stream { code: c, .. })) if *s == stream && *c == code)
    }

    #[test]
    fn browser_address_spans_continuations_in_caller_storage() {
        let config = Config {
            max_header_list: 131072,
            ..CONFIG
        };
        let mut storage = vec![0; 131072];
        let mut scratch = vec![0; 65536 + "location".len()];
        assert!(Connection::<4, _, _>::with_buffers(
            config,
            &mut storage,
            &mut scratch[..HEADER_TABLE - 1]
        )
        .is_none());
        let mut client =
            Connection::<4, _, _>::with_buffers(config, &mut storage, &mut scratch).unwrap();
        let mut events = Events::default();
        let mut out = vec![0; 1024];
        let _ = client.poll_output(&mut out);
        let initial = settings(&[]);
        assert_eq!(client.receive(&initial, &mut events), Ok(initial.len()));
        let target = format!("/{}", "X".repeat(65535));
        let request = get(&target, &[]);
        out.resize(client.open_bound(&request), 0);
        let (id, written) = client.open(&request, &mut out).unwrap();
        assert!(written > 16384);
        let mut server = Server::new();
        let block = server.block(&[(":status", "302"), ("location", &target)]);
        let mut fragments = block.chunks(16384).peekable();
        let mut kind = HEADERS;
        while let Some(fragment) = fragments.next() {
            let flags = if fragments.peek().is_none() {
                FLAG_END_HEADERS
            } else {
                0
            };
            let bytes = raw(kind, flags, id, fragment);
            assert_eq!(client.receive(&bytes, &mut events), Ok(bytes.len()));
            kind = CONTINUATION;
        }
        assert!(events
            .log
            .contains(&Event::Field(id, "location".to_string(), target)));
        assert!(events.log.contains(&Event::Head(id, 302)));
    }

    #[test]
    fn the_preface_settings_and_window_lead_the_output() {
        let mut client = Box::new(Conn::new(CONFIG));
        let out = drain(&mut client);
        assert_eq!(&out[..24], &frame::PREFACE[..]);
        let sent = frames(&out[24..]);
        assert_eq!(sent.len(), 2);
        let (kind, flags, stream, payload) = &sent[0];
        assert_eq!((*kind, *flags, *stream), (SETTINGS, 0, 0));
        let params: Vec<(u16, u32)> = payload
            .chunks(6)
            .map(|p| {
                (
                    u16::from_be_bytes([p[0], p[1]]),
                    u32::from_be_bytes([p[2], p[3], p[4], p[5]]),
                )
            })
            .collect();
        assert_eq!(
            params,
            vec![(2, 0), (1, 4096), (4, 65_535), (6, 16_384)],
            "push disabled, the default table, the stream window, the head bound"
        );
        assert_eq!(
            sent[1],
            (WINDOW_UPDATE, 0, 0, (3 * 65_535u32).to_be_bytes().to_vec())
        );
        // A connection window below four stream windows is raised to
        // them, and a header list bound past the block is cut to it.
        let mut small = Box::new(Client::<4, 4096>::new(Config {
            connection_window: 65_535,
            stream_window: 100_000,
            ..CONFIG
        }));
        let mut out = vec![0u8; 4096];
        let n = small.poll_output(&mut out);
        let sent = frames(&out[24..n]);
        assert_eq!(&sent[0].3[18..24], &[0, 6, 0, 0, 0x10, 0]);
        assert_eq!(
            sent[1],
            (
                WINDOW_UPDATE,
                0,
                0,
                (400_000u32 - 65_535).to_be_bytes().to_vec()
            )
        );
        assert!(!small.wants_write());
    }

    #[test]
    fn the_server_preface_must_be_settings() {
        let mut client = Box::new(Conn::new(CONFIG));
        let _ = drain(&mut client);
        let mut events = Events::default();
        let (out, result) = feed(&mut client, &mut events, &raw(PING, 0, 0, &[0; 8]));
        assert_eq!(result.unwrap_err().code(), ErrorCode::PROTOCOL_ERROR);
        assert_eq!(frames(&out)[0].0, GOAWAY);
        assert!(!client.can_open());
        let mut out = vec![0u8; 4096];
        assert!(matches!(
            client.open(&get("/", &[]), &mut out),
            Err(OpenError::Failed(_))
        ));
    }

    #[test]
    fn rfc_simple_request_is_one_headers_frame() {
        // RFC 9113, "Simple Request"; `host` travels as `:authority`.
        let (mut client, mut server, _) = connected();
        let fields: &[(&[u8], &[u8])] = &[(b"accept", b"image/jpeg")];
        let (id, out) = open(&mut client, &get("/resource", fields));
        assert_eq!(id, 1);
        let sent = frames(&out);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (sent[0].0, sent[0].1, sent[0].2),
            (HEADERS, FLAG_END_STREAM | FLAG_END_HEADERS, 1)
        );
        assert_eq!(
            server.request(&sent[0].3),
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.org".into()),
                (":path".into(), "/resource".into()),
                ("accept".into(), "image/jpeg".into()),
            ]
        );
        // The next request is stream 3.
        assert_eq!(open(&mut client, &get("/", &[])).0, 3);
    }

    #[test]
    fn rfc_complex_request_ends_with_its_data() {
        // RFC 9113, "Complex Request".
        let (mut client, mut server, _) = connected();
        let fields: &[(&[u8], &[u8])] = &[
            (b"content-type", b"image/jpeg"),
            (b"content-length", b"123"),
        ];
        let request = Request {
            method: b"POST",
            end_stream: false,
            ..get("/resource", fields)
        };
        let (id, out) = open(&mut client, &request);
        let sent = frames(&out);
        assert_eq!((sent[0].0, sent[0].1), (HEADERS, FLAG_END_HEADERS));
        assert_eq!(
            server.request(&sent[0].3)[0],
            (":method".into(), "POST".into())
        );
        let body = [7u8; 123];
        let mut out = vec![0u8; 1024];
        let Sent {
            taken, written: n, ..
        } = client.send_data(id, &body, true, &mut out).unwrap();
        assert_eq!(taken, 123);
        assert_eq!(
            frames(&out[..n]),
            vec![(DATA, FLAG_END_STREAM, 1, body.to_vec())]
        );
        assert_eq!(
            client.send_data(id, &body, true, &mut out),
            Err(SendError::Closed)
        );
    }

    #[test]
    fn a_long_head_is_cut_into_continuation_frames() {
        let (mut client, mut server, mut events) = connected();
        let value = "x0".repeat(20_000);
        let fields: &[(&[u8], &[u8])] = &[(b"x-long", value.as_bytes())];
        let (_, out) = open(&mut client, &get("/", fields));
        let sent = frames(&out);
        assert!(sent.len() >= 2);
        assert_eq!(sent[0].0, HEADERS);
        assert_eq!(sent[0].1, FLAG_END_STREAM);
        for (i, (kind, flags, stream, payload)) in sent.iter().enumerate().skip(1) {
            assert_eq!((*kind, *stream), (CONTINUATION, 1));
            let last = i + 1 == sent.len();
            assert_eq!(*flags, if last { FLAG_END_HEADERS } else { 0 });
            assert!(payload.len() <= 16_384);
        }
        let block: Vec<u8> = sent.iter().flat_map(|f| f.3.clone()).collect();
        assert_eq!(server.request(&block)[4].1, value);
        // A larger frame size from the server takes fewer frames.
        let (_, result) = feed(
            &mut client,
            &mut events,
            &settings(&[(frame::SETTINGS_MAX_FRAME_SIZE, 1 << 20)]),
        );
        result.unwrap();
        let (_, out) = open(&mut client, &get("/", fields));
        assert_eq!(frames(&out).len(), 1);
    }

    #[test]
    fn rfc_simple_response_ends_with_its_head() {
        // RFC 9113, "Simple Response".
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let head = server.headers(
            1,
            &[
                (":status", "304"),
                ("etag", "\"xyzzy\""),
                ("expires", "Thu, 23 Jan 2025 00:00:00 GMT"),
            ],
            true,
        );
        feed(&mut client, &mut events, &head).1.unwrap();
        assert_eq!(
            events.log,
            vec![
                Event::Field(1, "etag".into(), "\"xyzzy\"".into()),
                Event::Field(1, "expires".into(), "Thu, 23 Jan 2025 00:00:00 GMT".into()),
                Event::Head(1, 304),
                Event::End(1),
            ]
        );
        assert_eq!(client.active(), 0);
    }

    #[test]
    fn rfc_response_with_body() {
        // RFC 9113, "Response with Body".
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(
            1,
            &[
                (":status", "200"),
                ("content-type", "image/jpeg"),
                ("content-length", "123"),
            ],
            false,
        );
        bytes.extend(raw(DATA, FLAG_END_STREAM, 1, &[9; 123]));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert_eq!(
            events.log,
            vec![
                Event::Field(1, "content-type".into(), "image/jpeg".into()),
                Event::Field(1, "content-length".into(), "123".into()),
                Event::Head(1, 200),
                Event::Data(1, vec![9; 123]),
                Event::End(1),
            ]
        );
    }

    #[test]
    fn rfc_informational_head_and_trailers_are_not_passed() {
        // RFC 9113, "Informational Responses".
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "100"), ("extension-field", "bar")], false);
        bytes.extend(server.headers(
            1,
            &[
                (":status", "200"),
                ("content-type", "image/jpeg"),
                ("trailer", "Foo"),
            ],
            false,
        ));
        bytes.extend(raw(DATA, 0, 1, b"binary"));
        bytes.extend(server.headers(1, &[("foo", "bar")], true));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert_eq!(
            events.log,
            vec![
                Event::Field(1, "content-type".into(), "image/jpeg".into()),
                Event::Field(1, "trailer".into(), "Foo".into()),
                Event::Head(1, 200),
                Event::Data(1, b"binary".to_vec()),
                Event::End(1),
            ]
        );
    }

    #[test]
    fn a_malformed_response_resets_its_stream_and_keeps_the_connection() {
        type Case = (
            &'static [(&'static str, &'static str)],
            bool,
            &'static [u8],
            &'static str,
        );
        let cases: &[Case] = &[
            (
                &[(":status", "200"), ("Upper", "x")],
                true,
                b"",
                "field name not a lower-case token",
            ),
            (
                &[("server", "x")],
                true,
                b"",
                "response head without :status",
            ),
            (
                &[(":status", "200"), ("server", "x"), (":status", "200")],
                true,
                b"",
                "pseudo-header field out of place",
            ),
            (
                &[(":status", "200"), (":status", "200")],
                true,
                b"",
                "pseudo-header field out of place",
            ),
            (
                &[(":status", "200"), (":path", "/")],
                true,
                b"",
                "pseudo-header field out of place",
            ),
            (&[(":status", "20x")], true, b"", "malformed :status"),
            (&[(":status", "099")], true, b"", "malformed :status"),
            (
                &[(":status", "200"), ("connection", "close")],
                true,
                b"",
                "connection-specific field",
            ),
            (
                &[(":status", "200"), ("te", "trailers")],
                true,
                b"",
                "connection-specific field",
            ),
            (
                &[(":status", "200"), ("server", " padded")],
                true,
                b"",
                "whitespace around a field value",
            ),
            (
                &[(":status", "101")],
                false,
                b"",
                "101 is not an HTTP/2 status",
            ),
            (
                &[(":status", "103")],
                true,
                b"",
                "informational head ends the stream",
            ),
            (
                &[(":status", "200"), ("content-length", "5")],
                false,
                b"four",
                "body shorter than content-length",
            ),
            (
                &[(":status", "200"), ("content-length", "3")],
                false,
                b"four",
                "DATA past content-length",
            ),
            (
                &[(":status", "200"), ("content-length", "x")],
                false,
                b"",
                "malformed content-length",
            ),
            (
                &[
                    (":status", "200"),
                    ("content-length", "1"),
                    ("content-length", "2"),
                ],
                false,
                b"",
                "conflicting content-length",
            ),
        ];
        for (fields, end_stream, body, reason) in cases {
            let (mut client, mut server, mut events) = connected();
            open(&mut client, &get("/", &[]));
            let mut bytes = server.headers(1, fields, *end_stream);
            if !*end_stream {
                bytes.extend(raw(DATA, FLAG_END_STREAM, 1, body));
            }
            let (out, result) = feed(&mut client, &mut events, &bytes);
            result.unwrap();
            let expected = Event::Ended(
                1,
                Ended::Refused(Error::stream(1, ErrorCode::PROTOCOL_ERROR, reason)),
            );
            assert!(
                events.log.contains(&expected),
                "{fields:?}: {:?}",
                events.log
            );
            assert!(
                !events.log.iter().any(|e| matches!(e, Event::End(_))),
                "{fields:?}"
            );
            assert!(frames(&out)
                .iter()
                .any(|f| f.0 == RST_STREAM && f.2 == 1 && f.3 == [0, 0, 0, 1]));
            // The table is in step: the next response's indexed fields decode.
            open(&mut client, &get("/", &[]));
            events.log.clear();
            let again = server.headers(3, &[(":status", "200"), ("server", "x")], true);
            feed(&mut client, &mut events, &again).1.unwrap();
            assert_eq!(events.log.last(), Some(&Event::End(3)), "{fields:?}");
        }
    }

    #[test]
    fn a_pseudo_header_field_in_trailers_is_refused() {
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "200")], false);
        bytes.extend(server.headers(1, &[(":status", "200")], true));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        let expected = Error::stream(
            1,
            ErrorCode::PROTOCOL_ERROR,
            "pseudo-header field out of place",
        );
        assert_eq!(
            events.log,
            vec![
                Event::Head(1, 200),
                Event::Ended(1, Ended::Refused(expected))
            ]
        );
    }

    #[test]
    fn data_before_the_head_and_trailers_without_end_are_refused() {
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        feed(&mut client, &mut events, &raw(DATA, 0, 1, b"early"))
            .1
            .unwrap();
        assert!(events.log.iter().any(refused(1, ErrorCode::PROTOCOL_ERROR)));
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(3, &[(":status", "200")], false);
        bytes.extend(server.headers(3, &[("foo", "bar")], false));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert!(events.log.iter().any(refused(3, ErrorCode::PROTOCOL_ERROR)));
        // DATA after the end of a stream still open this way.
        let request = Request {
            end_stream: false,
            ..get("/", &[])
        };
        open(&mut client, &request);
        let mut bytes = server.headers(5, &[(":status", "200")], true);
        bytes.extend(raw(DATA, 0, 5, b"late"));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert!(events.log.iter().any(refused(5, ErrorCode::STREAM_CLOSED)));
    }

    #[test]
    fn a_handler_or_a_limit_refuses_a_response_with_cancel() {
        let (mut client, mut server, mut events) = connected();
        events.refuse = Some("set-cookie");
        open(&mut client, &get("/", &[]));
        let bytes = server.headers(1, &[(":status", "200"), ("set-cookie", "a=b")], true);
        let (out, result) = feed(&mut client, &mut events, &bytes);
        result.unwrap();
        assert!(events.log.iter().any(refused(1, ErrorCode::CANCEL)));
        assert!(frames(&out)
            .iter()
            .any(|f| f.0 == RST_STREAM && f.3 == [0, 0, 0, 8]));
        events.refuse = None;
        open(&mut client, &get("/", &[]));
        let big = "0".repeat(20_000);
        let bytes = server.headers(3, &[(":status", "200"), ("x-big", &big)], true);
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert!(events.log.iter().any(refused(3, ErrorCode::CANCEL)));
        open(&mut client, &get("/", &[]));
        let many: Vec<(String, String)> = (0..70).map(|i| (format!("x-{i}"), "v".into())).collect();
        let mut fields: Vec<(&str, &str)> = vec![(":status", "200")];
        fields.extend(many.iter().map(|(n, v)| (n.as_str(), v.as_str())));
        let bytes = server.headers(5, &fields, true);
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert!(events.log.iter().any(refused(5, ErrorCode::CANCEL)));
        // And the table stayed in step through all three.
        open(&mut client, &get("/", &[]));
        let bytes = server.headers(7, &[(":status", "200"), ("set-cookie", "a=b")], true);
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert_eq!(events.log.last(), Some(&Event::End(7)));
    }

    #[test]
    fn receive_windows_bound_what_the_server_may_send() {
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "200")], false);
        // Exactly the stream window, padding included.
        for _ in 0..3 {
            bytes.extend(raw(DATA, 0, 1, &[1; 16_384]));
        }
        let mut padded = vec![99u8];
        padded.extend_from_slice(&[2; 16_283]);
        padded.extend_from_slice(&[0; 99]);
        bytes.extend(raw(DATA, FLAG_PADDED, 1, &padded));
        assert_eq!(3 * 16_384 + padded.len(), 65_535);
        feed(&mut client, &mut events, &bytes).1.unwrap();
        // The padding is granted back with the released octets.
        client.release(1, 3 * 16_384 + 16_283);
        let out = frames(&drain(&mut client));
        assert!(out.contains(&(WINDOW_UPDATE, 0, 1, 65_535u32.to_be_bytes().to_vec())));
        // The connection's is due at half a stream window: granted too.
        assert!(out.contains(&(WINDOW_UPDATE, 0, 0, 65_535u32.to_be_bytes().to_vec())));
        // One octet past the stream window is that stream's error.
        let mut over = Vec::new();
        for _ in 0..4 {
            over.extend(raw(DATA, 0, 1, &[1; 16_384]));
        }
        let (out, result) = feed(&mut client, &mut events, &over);
        result.unwrap();
        assert!(events
            .log
            .iter()
            .any(refused(1, ErrorCode::FLOW_CONTROL_ERROR)));
        // Its octets came back to the connection: a grant of the whole.
        let out = frames(&out);
        assert!(out.iter().any(|f| f.0 == WINDOW_UPDATE && f.2 == 0));
    }

    #[test]
    fn the_connection_window_bounds_all_streams() {
        let (mut client, mut server, mut events) = connected();
        let mut bytes = Vec::new();
        for stream in [1u32, 3, 5, 7] {
            open(&mut client, &get("/", &[]));
            bytes.extend(server.headers(stream, &[(":status", "200")], false));
            for _ in 0..4 {
                bytes.extend(raw(DATA, 0, stream, &[1; 16_383]));
            }
        }
        // 4 × 65,532 octets leave 12 of 262,140; thirteen more do not fit.
        feed(&mut client, &mut events, &bytes).1.unwrap();
        let (out, result) = feed(&mut client, &mut events, &raw(DATA, 0, 1, &[1; 13]));
        assert_eq!(result.unwrap_err().code(), ErrorCode::FLOW_CONTROL_ERROR);
        assert_eq!(frames(&out).last().map(|f| f.0), Some(GOAWAY));
        let ended = events
            .log
            .iter()
            .filter(|e| matches!(e, Event::Ended(_, Ended::Connection(_))))
            .count();
        assert_eq!(ended, 4);
    }

    #[test]
    fn send_windows_and_frame_size_bound_what_is_sent() {
        let (mut client, _, mut events) = connected();
        feed(
            &mut client,
            &mut events,
            &settings(&[(frame::SETTINGS_INITIAL_WINDOW_SIZE, 10)]),
        )
        .1
        .unwrap();
        let request = Request {
            method: b"POST",
            end_stream: false,
            ..get("/", &[])
        };
        let (id, _) = open(&mut client, &request);
        let body = vec![5u8; 200_000];
        let mut out = vec![0u8; 1 << 20];
        assert_eq!(
            client.send_data(id, &body, true, &mut out).unwrap().taken,
            10
        );
        assert_eq!(
            client.send_data(id, &body[10..], true, &mut out),
            Ok(Sent {
                taken: 0,
                written: 0,
                ended: false,
            })
        );
        feed(
            &mut client,
            &mut events,
            &raw(WINDOW_UPDATE, 0, 1, &100_000u32.to_be_bytes()),
        )
        .1
        .unwrap();
        // The peer's frame size bounds one frame.
        let Sent {
            taken, written: n, ..
        } = client.send_data(id, &body[10..], true, &mut out).unwrap();
        assert_eq!(taken, 16_384);
        assert_eq!(frames(&out[..n])[0].1, 0);
        // The connection window: 65,535 less 10 less 16,384, three frames on.
        let mut sent = 10 + taken;
        loop {
            let Sent { taken, .. } = client.send_data(id, &body[sent..], true, &mut out).unwrap();
            if taken == 0 {
                break;
            }
            sent += taken;
        }
        assert_eq!(sent, 65_535);
        // A smaller initial window takes from open streams' windows.
        feed(
            &mut client,
            &mut events,
            &settings(&[(frame::SETTINGS_INITIAL_WINDOW_SIZE, 0)]),
        )
        .1
        .unwrap();
        feed(
            &mut client,
            &mut events,
            &raw(WINDOW_UPDATE, 0, 0, &100_000u32.to_be_bytes()),
        )
        .1
        .unwrap();
        // 100,010 granted, 65,535 sent, 10 taken away: 34,465 left.
        let mut more = 0;
        loop {
            let Sent { taken, .. } = client
                .send_data(id, &body[sent + more..], true, &mut out)
                .unwrap();
            if taken == 0 {
                break;
            }
            assert!(taken <= 16_384);
            more += taken;
        }
        assert_eq!(more, 34_465);
        // A window past 2^31-1 is an error: the stream's, then the connection's.
        let huge = frame::MAX_WINDOW.to_be_bytes();
        let mut updates = raw(WINDOW_UPDATE, 0, 1, &1u32.to_be_bytes());
        updates.extend(raw(WINDOW_UPDATE, 0, 1, &huge));
        feed(&mut client, &mut events, &updates).1.unwrap();
        assert!(events
            .log
            .iter()
            .any(refused(1, ErrorCode::FLOW_CONTROL_ERROR)));
        let (_, result) = feed(&mut client, &mut events, &raw(WINDOW_UPDATE, 0, 0, &huge));
        assert_eq!(result.unwrap_err().code(), ErrorCode::FLOW_CONTROL_ERROR);
    }

    #[test]
    fn resets_goaway_and_their_retry_advice() {
        let (mut client, mut server, mut events) = connected();
        for _ in 0..3 {
            open(&mut client, &get("/", &[]));
        }
        feed(
            &mut client,
            &mut events,
            &raw(RST_STREAM, 0, 5, &[0, 0, 0, 7]),
        )
        .1
        .unwrap();
        let refused = Ended::Reset {
            code: ErrorCode::REFUSED_STREAM,
            head_seen: false,
        };
        assert_eq!(events.log, vec![Event::Ended(5, refused)]);
        assert!(refused.unprocessed());
        assert!(!Ended::Reset {
            code: ErrorCode::CANCEL,
            head_seen: false,
        }
        .unprocessed());
        events.log.clear();
        open(&mut client, &get("/", &[]));
        // GOAWAY naming stream 1: 3 and 7 were not processed.
        feed(
            &mut client,
            &mut events,
            &raw(GOAWAY, 0, 0, &[0, 0, 0, 1, 0, 0, 0, 0]),
        )
        .1
        .unwrap();
        assert_eq!(
            events.log,
            vec![
                Event::Ended(3, Ended::Unprocessed),
                Event::Ended(7, Ended::Unprocessed),
            ]
        );
        assert!(Ended::Unprocessed.unprocessed());
        assert_eq!(client.goaway(), Some(1));
        assert!(!client.can_open());
        let mut out = vec![0u8; 4096];
        assert_eq!(
            client.open(&get("/", &[]), &mut out),
            Err(OpenError::GoingAway)
        );
        // Stream 1 still completes.
        events.log.clear();
        let head = server.headers(1, &[(":status", "204")], true);
        feed(&mut client, &mut events, &head).1.unwrap();
        assert_eq!(events.log, vec![Event::Head(1, 204), Event::End(1)]);
        assert_eq!(client.active(), 0);
    }

    #[test]
    fn pings_are_answered_and_settings_acknowledged() {
        let (mut client, _, mut events) = connected();
        let (out, result) = feed(&mut client, &mut events, &raw(PING, 0, 0, b"abcdefgh"));
        result.unwrap();
        assert_eq!(
            frames(&out),
            vec![(PING, frame::FLAG_ACK, 0, b"abcdefgh".to_vec())]
        );
        let (out, result) = feed(
            &mut client,
            &mut events,
            &raw(PING, frame::FLAG_ACK, 0, b"abcdefgh"),
        );
        result.unwrap();
        assert!(out.is_empty());
        // A flood waits on the output rather than growing it.
        let mut flood = Vec::new();
        for _ in 0..500 {
            flood.extend(raw(PING, 0, 0, b"12345678"));
        }
        let first = client.receive(&flood, &mut events).unwrap();
        assert!(first < flood.len());
        let (out, result) = feed(&mut client, &mut events, &flood[first..]);
        result.unwrap();
        assert_eq!(frames(&out).len(), 500);
    }

    #[test]
    fn push_and_illegal_settings_end_the_connection() {
        let cases: Vec<(Vec<u8>, ErrorCode)> = vec![
            (
                raw(PUSH_PROMISE, FLAG_END_HEADERS, 1, &[0, 0, 0, 2, 0x82]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                settings(&[(frame::SETTINGS_ENABLE_PUSH, 1)]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                settings(&[(frame::SETTINGS_MAX_FRAME_SIZE, 16_383)]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                settings(&[(frame::SETTINGS_MAX_FRAME_SIZE, 1 << 24)]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                settings(&[(frame::SETTINGS_INITIAL_WINDOW_SIZE, 1 << 31)]),
                ErrorCode::FLOW_CONTROL_ERROR,
            ),
            (raw(DATA, 0, 3, b"x"), ErrorCode::PROTOCOL_ERROR),
            (raw(DATA, 0, 2, b"x"), ErrorCode::PROTOCOL_ERROR),
            (
                raw(HEADERS, FLAG_END_HEADERS, 3, &[0x88]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                raw(RST_STREAM, 0, 9, &[0, 0, 0, 8]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                raw(WINDOW_UPDATE, 0, 9, &[0, 0, 0, 1]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            (
                raw(CONTINUATION, FLAG_END_HEADERS, 1, &[0x88]),
                ErrorCode::PROTOCOL_ERROR,
            ),
            // A header block that is not HPACK.
            (
                raw(HEADERS, FLAG_END_HEADERS, 1, &[0x80]),
                ErrorCode::COMPRESSION_ERROR,
            ),
            // A HEADERS frame on stream 1 naming itself as its dependency.
            (
                raw(
                    HEADERS,
                    FLAG_END_HEADERS | frame::FLAG_PRIORITY,
                    1,
                    &[0, 0, 0, 1, 0, 0x88],
                ),
                ErrorCode::PROTOCOL_ERROR,
            ),
        ];
        for (bytes, code) in cases {
            let (mut client, _, mut events) = connected();
            open(&mut client, &get("/", &[]));
            let (out, result) = feed(&mut client, &mut events, &bytes);
            assert_eq!(result.unwrap_err().code(), code, "{bytes:?}");
            let sent = frames(&out);
            assert_eq!(
                sent.last().map(|f| (f.0, f.3[4..8].to_vec())),
                Some((GOAWAY, code.0.to_be_bytes().to_vec()))
            );
            assert_eq!(
                events.log,
                vec![Event::Ended(
                    1,
                    Ended::Connection(client.failure().unwrap())
                )]
            );
        }
    }

    #[test]
    fn header_blocks_are_bounded_and_uninterrupted() {
        let (mut client, _, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut flood = raw(HEADERS, 0, 1, &[0x88]);
        for _ in 0..40 {
            flood.extend(raw(CONTINUATION, 0, 1, &[]));
        }
        let (_, result) = feed(&mut client, &mut events, &flood);
        assert_eq!(result.unwrap_err().code(), ErrorCode::ENHANCE_YOUR_CALM);

        let (mut client, _, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut long = raw(HEADERS, 0, 1, &[0; 16_384]);
        for _ in 0..4 {
            long.extend(raw(CONTINUATION, 0, 1, &[0; 16_384]));
        }
        let (_, result) = feed(&mut client, &mut events, &long);
        assert_eq!(result.unwrap_err().code(), ErrorCode::ENHANCE_YOUR_CALM);

        let (mut client, _, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut interrupted = raw(HEADERS, 0, 1, &[0x88]);
        interrupted.extend(raw(PING, 0, 0, &[0; 8]));
        let (_, result) = feed(&mut client, &mut events, &interrupted);
        assert_eq!(result.unwrap_err().code(), ErrorCode::PROTOCOL_ERROR);
    }

    #[test]
    fn a_cancelled_stream_is_reset_and_its_late_data_given_back() {
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        client.cancel(1);
        assert_eq!(
            frames(&drain(&mut client)),
            vec![(RST_STREAM, 0, 1, vec![0, 0, 0, 8])]
        );
        assert_eq!(client.active(), 0);
        let mut late = server.headers(1, &[(":status", "200")], false);
        for _ in 0..9 {
            late.extend(raw(DATA, 0, 1, &[0; 16_000]));
        }
        let (out, result) = feed(&mut client, &mut events, &late);
        result.unwrap();
        assert!(events.log.is_empty());
        // 144,000 octets, past half the connection window: granted back.
        assert!(frames(&out)
            .iter()
            .any(|f| f.0 == WINDOW_UPDATE && f.2 == 0));
        // The late head still went through the table.
        open(&mut client, &get("/", &[]));
        let head = server.headers(3, &[(":status", "200")], true);
        feed(&mut client, &mut events, &head).1.unwrap();
        assert_eq!(events.log, vec![Event::Head(3, 200), Event::End(3)]);
    }

    #[test]
    fn requests_are_checked_and_credentials_never_indexed() {
        let (mut client, mut server, _) = connected();
        let mut out = vec![0u8; 4096];
        let bad: &[&[(&[u8], &[u8])]] = &[
            &[(b"Accept", b"x")],
            &[(b"connection", b"close")],
            &[(b"host", b"example.org")],
            &[(b"x", b"a\r\nb")],
            &[(b"x", b" padded")],
            &[(b"", b"x")],
        ];
        for fields in bad {
            assert!(matches!(
                client.open(&get("/", fields), &mut out),
                Err(OpenError::Field(_))
            ));
        }
        assert!(matches!(
            client.open(&get("/a b", &[]), &mut out),
            Err(OpenError::Field(_))
        ));
        assert_eq!(
            client.open(&get("/", &[]), &mut out[..10]),
            Err(OpenError::TooSmall)
        );
        let fields: &[(&[u8], &[u8])] =
            &[(b"authorization", b"Bearer secret"), (b"cookie", b"a=b")];
        for _ in 0..2 {
            let (_, sent) = open(&mut client, &get("/", fields));
            let block = &frames(&sent)[0].3;
            let list = server.request(block);
            assert_eq!(list[4], ("authorization".into(), "Bearer secret".into()));
            assert_eq!(list[5], ("cookie".into(), "a=b".into()));
        }
        assert!(!client
            .encoder
            .table()
            .entries()
            .any(|(_, name, _)| name == b"authorization" || name == b"cookie"));
        assert!(server
            .decoder
            .table()
            .entries()
            .all(|(_, name, _)| name != b"cookie"));
    }

    #[test]
    fn streams_are_bounded_by_both_sides() {
        let (mut client, _, mut events) = connected();
        feed(
            &mut client,
            &mut events,
            &settings(&[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 2)]),
        )
        .1
        .unwrap();
        open(&mut client, &get("/", &[]));
        open(&mut client, &get("/", &[]));
        let mut out = vec![0u8; 4096];
        assert_eq!(client.open(&get("/", &[]), &mut out), Err(OpenError::Busy));
        feed(
            &mut client,
            &mut events,
            &settings(&[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 100)]),
        )
        .1
        .unwrap();
        open(&mut client, &get("/", &[]));
        open(&mut client, &get("/", &[]));
        assert_eq!(client.open(&get("/", &[]), &mut out), Err(OpenError::Busy));
        let (mut client, _, _) = connected();
        client.next_id = MAX_STREAM_ID + 2;
        assert_eq!(
            client.open(&get("/", &[]), &mut out),
            Err(OpenError::Exhausted)
        );
        let (mut client, _, _) = connected();
        client.shutdown();
        assert_eq!(
            frames(&drain(&mut client)),
            vec![(GOAWAY, 0, 0, vec![0; 8])]
        );
        assert_eq!(
            client.open(&get("/", &[]), &mut out),
            Err(OpenError::GoingAway)
        );
    }

    #[test]
    fn a_drained_response_is_not_stalled_by_held_ones() {
        // Streams 1, 3 and 5 hold a window each, unreleased; stream 7
        // fills what is left of the connection's window.
        let (mut client, mut server, mut events) = connected();
        let mut bytes = Vec::new();
        for stream in [1u32, 3, 5, 7] {
            open(&mut client, &get("/", &[]));
            bytes.extend(server.headers(stream, &[(":status", "200")], false));
            for _ in 0..3 {
                bytes.extend(raw(DATA, 0, stream, &[1; 16_384]));
            }
            bytes.extend(raw(DATA, 0, stream, &[1; 16_383]));
        }
        feed(&mut client, &mut events, &bytes).1.unwrap();
        // Draining stream 7 alone grants both its window and the
        // connection's, so 7 goes on.
        client.release(7, 65_535);
        let out = frames(&drain(&mut client));
        assert!(out.contains(&(WINDOW_UPDATE, 0, 7, 65_535u32.to_be_bytes().to_vec())));
        assert!(out.contains(&(WINDOW_UPDATE, 0, 0, 65_535u32.to_be_bytes().to_vec())));
        let mut more = Vec::new();
        for _ in 0..3 {
            more.extend(raw(DATA, 0, 7, &[2; 16_384]));
        }
        more.extend(raw(DATA, FLAG_END_STREAM, 7, &[2; 16_383]));
        feed(&mut client, &mut events, &more).1.unwrap();
        assert_eq!(events.log.last(), Some(&Event::End(7)));
    }

    #[test]
    fn bodyless_responses_keep_their_content_length() {
        let (mut client, mut server, mut events) = connected();
        let head = Request {
            method: b"HEAD",
            ..get("/", &[])
        };
        open(&mut client, &head);
        open(&mut client, &get("/", &[]));
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "200"), ("content-length", "1000")], true);
        bytes.extend(server.headers(3, &[(":status", "204"), ("content-length", "7")], true));
        bytes.extend(server.headers(5, &[(":status", "304"), ("content-length", "9")], true));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        for stream in [1, 3, 5] {
            assert!(
                events.log.contains(&Event::End(stream)),
                "{stream}: {:?}",
                events.log
            );
        }
        // A GET's 200 with the same head is short of its length.
        open(&mut client, &get("/", &[]));
        let bytes = server.headers(7, &[(":status", "200"), ("content-length", "1000")], true);
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert!(events.log.iter().any(refused(7, ErrorCode::PROTOCOL_ERROR)));
    }

    #[test]
    fn the_servers_table_and_list_sizes_shape_requests() {
        let (mut client, mut server, mut events) = connected();
        feed(
            &mut client,
            &mut events,
            &settings(&[
                (frame::SETTINGS_HEADER_TABLE_SIZE, 0),
                (frame::SETTINGS_MAX_HEADER_LIST_SIZE, 300),
            ]),
        )
        .1
        .unwrap();
        let x_a: &[(&[u8], &[u8])] = &[(b"x-a", b"1")];
        let (_, out) = open(&mut client, &get("/", x_a));
        let block = &frames(&out)[0].3;
        // The block starts by shrinking the table to 0.
        assert_eq!(block[0], 0x20);
        assert_eq!(server.request(block)[4], ("x-a".into(), "1".into()));
        assert!(client.encoder.table().is_empty());
        let big = [b'v'; 200];
        let fields: &[(&[u8], &[u8])] = &[(b"x-big", &big)];
        let mut out = vec![0u8; 4096];
        assert_eq!(
            client.open(&get("/", fields), &mut out),
            Err(OpenError::Field("request head over the server's limit"))
        );
    }

    #[test]
    fn output_keeps_the_order_it_was_made_in() {
        let (mut client, _, mut events) = connected();
        // A PING's acknowledgement waits; a short buffer takes five octets
        // of it; the next request's frames follow the rest of it.
        client
            .receive(&raw(PING, 0, 0, b"abcdefgh"), &mut events)
            .unwrap();
        let mut first = [0u8; 5];
        assert_eq!(client.poll_output(&mut first), 5);
        let (id, out) = open(&mut client, &get("/", &[]));
        let mut wire = first.to_vec();
        wire.extend(&out);
        let sent = frames(&wire);
        assert_eq!(sent[0], (PING, frame::FLAG_ACK, 0, b"abcdefgh".to_vec()));
        assert_eq!((sent[1].0, sent[1].2), (HEADERS, id));
        // A stream cancelled before anything is written is reset after
        // its HEADERS, and every cancelled stream's reset is kept.
        let mut heads = Vec::new();
        for _ in 0..3 {
            heads.extend(open(&mut client, &get("/", &[])).1);
        }
        for stream in [1, 3, 5, 7] {
            client.cancel(stream);
        }
        heads.extend(drain(&mut client));
        let kinds: Vec<(u8, u32)> = frames(&heads).iter().map(|f| (f.0, f.2)).collect();
        assert_eq!(
            kinds,
            vec![
                (HEADERS, 3),
                (HEADERS, 5),
                (HEADERS, 7),
                (RST_STREAM, 1),
                (RST_STREAM, 3),
                (RST_STREAM, 5),
                (RST_STREAM, 7),
            ]
        );
        // send_data writes what waits before its DATA.
        let request = Request {
            method: b"POST",
            end_stream: false,
            ..get("/", &[])
        };
        let (id, _) = open(&mut client, &request);
        let (other, _) = open(&mut client, &request);
        client.cancel(other);
        client
            .receive(&raw(PING, 0, 0, b"12345678"), &mut events)
            .unwrap();
        let mut out = vec![0u8; 1024];
        let Sent {
            taken, written: n, ..
        } = client.send_data(id, b"body", true, &mut out).unwrap();
        assert_eq!(taken, 4);
        let kinds: Vec<u8> = frames(&out[..n]).iter().map(|f| f.0).collect();
        assert_eq!(kinds, vec![PING, RST_STREAM, DATA]);
    }

    #[test]
    fn resets_are_kept_to_their_meaning() {
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "200")], false);
        bytes.extend(raw(RST_STREAM, 0, 1, &[0, 0, 0, 7]));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        let after = Ended::Reset {
            code: ErrorCode::REFUSED_STREAM,
            head_seen: true,
        };
        assert_eq!(events.log.last(), Some(&Event::Ended(1, after)));
        assert!(!after.unprocessed());
        // A stream error on a stream never opened resets nothing.
        let (out, result) = feed(
            &mut client,
            &mut events,
            &raw(frame::PRIORITY, 0, 9, &[0; 4]),
        );
        result.unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn te_trailers_is_the_one_connection_field_a_request_carries() {
        let (mut client, mut server, _) = connected();
        let te: &[(&[u8], &[u8])] = &[(b"te", b"trailers")];
        let (_, out) = open(&mut client, &get("/", te));
        assert_eq!(
            server.request(&frames(&out)[0].3)[4],
            ("te".into(), "trailers".into())
        );
        let mut out = vec![0u8; 4096];
        let gzip: &[(&[u8], &[u8])] = &[(b"te", b"gzip")];
        assert!(matches!(
            client.open(&get("/", gzip), &mut out),
            Err(OpenError::Field(_))
        ));
    }

    #[test]
    fn a_closed_transport_ends_streams_and_a_failure_grants_nothing() {
        let (mut client, _, mut events) = connected();
        open(&mut client, &get("/", &[]));
        client.closed(&mut events);
        let error = Error::connection(ErrorCode::NO_ERROR, "the connection closed");
        assert_eq!(events.log, vec![Event::Ended(1, Ended::Connection(error))]);
        assert!(drain(&mut client).is_empty());
        assert!(!client.can_open());
        // Credit due when a connection fails is not granted after it.
        let (mut client, mut server, mut events) = connected();
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "200")], false);
        bytes.extend(raw(DATA, 0, 1, &[1; 16_384]));
        bytes.extend(raw(DATA, 0, 1, &[1; 16_384]));
        client.receive(&bytes, &mut events).unwrap();
        client.release(1, 32_768);
        let (out, result) = feed(
            &mut client,
            &mut events,
            &raw(PUSH_PROMISE, FLAG_END_HEADERS, 1, &[0, 0, 0, 2]),
        );
        assert!(result.is_err());
        let kinds: Vec<u8> = frames(&out).iter().map(|f| f.0).collect();
        assert_eq!(kinds, vec![GOAWAY]);
    }

    #[test]
    fn data_on_a_bodyless_response_is_refused() {
        let (mut client, mut server, mut events) = connected();
        let head = Request {
            method: b"HEAD",
            ..get("/", &[])
        };
        open(&mut client, &head);
        open(&mut client, &get("/", &[]));
        let mut bytes = server.headers(1, &[(":status", "200"), ("content-length", "1000")], false);
        bytes.extend(raw(DATA, 0, 1, &[1; 500]));
        bytes.extend(server.headers(3, &[(":status", "204")], false));
        bytes.extend(raw(DATA, 0, 3, b"x"));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        let why = |stream| {
            Event::Ended(
                stream,
                Ended::Refused(Error::stream(
                    stream,
                    ErrorCode::PROTOCOL_ERROR,
                    "DATA on a response without a body",
                )),
            )
        };
        assert!(events.log.contains(&why(1)), "{:?}", events.log);
        assert!(events.log.contains(&why(3)), "{:?}", events.log);
        assert!(!events.log.iter().any(|e| matches!(e, Event::Data(..))));
        // An empty DATA ending a bodyless response is its end.
        open(&mut client, &head);
        let mut bytes = server.headers(5, &[(":status", "200"), ("content-length", "9")], false);
        bytes.extend(raw(DATA, FLAG_END_STREAM, 5, &[]));
        feed(&mut client, &mut events, &bytes).1.unwrap();
        assert_eq!(events.log.last(), Some(&Event::End(5)));
    }

    #[test]
    fn an_empty_end_of_body_says_whether_it_went() {
        let (mut client, _, _) = connected();
        let request = Request {
            method: b"POST",
            end_stream: false,
            ..get("/", &[])
        };
        let (id, _) = open(&mut client, &request);
        let mut short = [0u8; 5];
        assert_eq!(
            client.send_data(id, &[], true, &mut short),
            Ok(Sent {
                taken: 0,
                written: 0,
                ended: false,
            })
        );
        let mut out = [0u8; 64];
        let sent = client.send_data(id, &[], true, &mut out).unwrap();
        assert_eq!(
            sent,
            Sent {
                taken: 0,
                written: 9,
                ended: true,
            }
        );
        assert_eq!(frames(&out[..9]), vec![(DATA, FLAG_END_STREAM, id, vec![])]);
        assert_eq!(
            client.send_data(id, &[], true, &mut out),
            Err(SendError::Closed)
        );
    }

    #[test]
    fn closed_drops_waiting_output_and_windows_are_shared_out() {
        let (mut client, _, mut events) = connected();
        client
            .receive(&raw(PING, 0, 0, b"abcdefgh"), &mut events)
            .unwrap();
        assert!(client.wants_write());
        client.closed(&mut events);
        assert!(!client.wants_write());
        assert!(drain(&mut client).is_empty());
        // A stream window past an even share of the largest connection
        // window is cut to it.
        let mut wide = Box::new(Conn::new(Config {
            stream_window: frame::MAX_WINDOW,
            ..CONFIG
        }));
        let out = drain(&mut wide);
        let sent = frames(&out[24..]);
        let share = frame::MAX_WINDOW / 4;
        assert_eq!(&sent[0].3[14..18], &share.to_be_bytes());
        assert_eq!(sent[1].3, (4 * share - 65_535).to_be_bytes().to_vec());
    }
}
