//! The HTTP/2 frame layer (RFC 9113, "HTTP Frames" and "Frame
//! Definitions"): splitting received bytes into frames no larger than the
//! receiver's `SETTINGS_MAX_FRAME_SIZE`, validating each frame's fixed
//! layout, and writing frames into caller buffers. Stream state, flow
//! control and settings semantics belong to the connection.

use crate::{Error, ErrorCode, TooSmall};

/// The client connection preface (RFC 9113, "HTTP/2 Connection Preface").
pub const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// The fixed frame header.
pub const HEADER_LEN: usize = 9;
/// `SETTINGS_MAX_FRAME_SIZE`'s initial value and least legal value.
pub const DEFAULT_MAX_FRAME_SIZE: u32 = 16_384;
/// `SETTINGS_MAX_FRAME_SIZE`'s greatest legal value.
pub const MAX_MAX_FRAME_SIZE: u32 = 16_777_215;
/// The greatest flow-control window and window increment.
pub const MAX_WINDOW: u32 = 0x7fff_ffff;
/// The initial flow-control window of a connection and, until settings
/// change it, of every stream.
pub const DEFAULT_WINDOW: u32 = 65_535;
const STREAM_MASK: u32 = 0x7fff_ffff;

pub const DATA: u8 = 0x0;
pub const HEADERS: u8 = 0x1;
pub const PRIORITY: u8 = 0x2;
pub const RST_STREAM: u8 = 0x3;
pub const SETTINGS: u8 = 0x4;
pub const PUSH_PROMISE: u8 = 0x5;
pub const PING: u8 = 0x6;
pub const GOAWAY: u8 = 0x7;
pub const WINDOW_UPDATE: u8 = 0x8;
pub const CONTINUATION: u8 = 0x9;

pub const FLAG_END_STREAM: u8 = 0x1;
pub const FLAG_ACK: u8 = 0x1;
pub const FLAG_END_HEADERS: u8 = 0x4;
pub const FLAG_PADDED: u8 = 0x8;
pub const FLAG_PRIORITY: u8 = 0x20;

pub const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
pub const SETTINGS_ENABLE_PUSH: u16 = 0x2;
pub const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 0x3;
pub const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
pub const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;
pub const SETTINGS_MAX_HEADER_LIST_SIZE: u16 = 0x6;

/// The fixed nine-octet header every frame begins with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub length: u32,
    pub kind: u8,
    pub flags: u8,
    /// The stream identifier, its reserved bit cleared.
    pub stream: u32,
}

impl Header {
    #[must_use]
    pub fn parse(bytes: &[u8; HEADER_LEN]) -> Header {
        let [l0, l1, l2, kind, flags, s0, s1, s2, s3] = *bytes;
        Header {
            length: u32::from_be_bytes([0, l0, l1, l2]),
            kind,
            flags,
            stream: u32::from_be_bytes([s0, s1, s2, s3]) & STREAM_MASK,
        }
    }

    /// The header's octets. `length` is cut to 24 bits and `stream` to
    /// 31: the writers below never pass more.
    #[must_use]
    pub fn bytes(&self) -> [u8; HEADER_LEN] {
        let [_, l0, l1, l2] = self.length.to_be_bytes();
        let [s0, s1, s2, s3] = (self.stream & STREAM_MASK).to_be_bytes();
        [l0, l1, l2, self.kind, self.flags, s0, s1, s2, s3]
    }

    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

/// A complete frame at the front of some input: its header, its payload
/// and the octets it took.
pub type Split<'a> = (Header, &'a [u8], usize);

/// The first complete frame at the front of `input`. `None` asks for more
/// input; a frame longer than `max_frame_size` is refused from its header
/// alone, so the caller never buffers more than one frame of that size.
pub fn split(input: &[u8], max_frame_size: u32) -> Result<Option<Split<'_>>, Error> {
    let Some(head) = input.first_chunk::<HEADER_LEN>() else {
        return Ok(None);
    };
    let header = Header::parse(head);
    if header.length > max_frame_size {
        return Err(Error::connection(
            ErrorCode::FRAME_SIZE_ERROR,
            "frame longer than SETTINGS_MAX_FRAME_SIZE",
        ));
    }
    // A u32 of at most 2^24 fits every usize td targets.
    let length = usize::try_from(header.length)
        .map_err(|_| Error::connection(ErrorCode::FRAME_SIZE_ERROR, "frame length does not fit"))?;
    let total = HEADER_LEN.saturating_add(length);
    match input.get(HEADER_LEN..total) {
        Some(payload) => Ok(Some((header, payload, total))),
        None => Ok(None),
    }
}

/// A HEADERS frame's priority fields, parsed and otherwise ignored: RFC
/// 9113 deprecates the priority scheme they signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Priority {
    pub exclusive: bool,
    pub dependency: u32,
    pub weight: u8,
}

/// A frame whose fixed layout has been checked. Payload slices borrow the
/// caller's input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Frame<'a> {
    Data {
        stream: u32,
        data: &'a [u8],
        end_stream: bool,
        /// The whole payload, padding included, which is what flow
        /// control counts.
        flow_len: u32,
    },
    Headers {
        stream: u32,
        fragment: &'a [u8],
        end_stream: bool,
        end_headers: bool,
        priority: Option<Priority>,
    },
    Priority {
        stream: u32,
        priority: Priority,
    },
    RstStream {
        stream: u32,
        code: ErrorCode,
    },
    Settings {
        ack: bool,
        params: Settings<'a>,
    },
    PushPromise {
        stream: u32,
        promised: u32,
        fragment: &'a [u8],
        end_headers: bool,
    },
    Ping {
        ack: bool,
        payload: [u8; 8],
    },
    GoAway {
        last_stream: u32,
        code: ErrorCode,
        debug: &'a [u8],
    },
    WindowUpdate {
        stream: u32,
        increment: u32,
    },
    Continuation {
        stream: u32,
        fragment: &'a [u8],
        end_headers: bool,
    },
    /// A frame type RFC 9113 does not define, which a receiver ignores.
    Unknown {
        kind: u8,
        stream: u32,
    },
}

/// A SETTINGS payload, whose length is a multiple of six.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings<'a>(&'a [u8]);

impl<'a> Settings<'a> {
    /// Each parameter in order: identifier and value. Unknown identifiers
    /// are the receiver's to ignore.
    pub fn iter(&self) -> impl Iterator<Item = (u16, u32)> + 'a {
        self.0
            .as_chunks::<6>()
            .0
            .iter()
            .map(|&[i0, i1, v0, v1, v2, v3]| {
                (
                    u16::from_be_bytes([i0, i1]),
                    u32::from_be_bytes([v0, v1, v2, v3]),
                )
            })
    }
}

fn protocol(reason: &'static str) -> Error {
    Error::connection(ErrorCode::PROTOCOL_ERROR, reason)
}

fn frame_size(reason: &'static str) -> Error {
    Error::connection(ErrorCode::FRAME_SIZE_ERROR, reason)
}

fn be32(bytes: &[u8]) -> Option<u32> {
    bytes.first_chunk::<4>().map(|b| u32::from_be_bytes(*b))
}

/// Strip a PADDED frame's padding: the pad length octet first, the
/// padding last, padding as long as the rest or longer refused.
fn padded<'a>(header: &Header, payload: &'a [u8]) -> Result<&'a [u8], Error> {
    if !header.has(FLAG_PADDED) {
        return Ok(payload);
    }
    let (&pad, rest) = payload
        .split_first()
        .ok_or_else(|| frame_size("padded frame without its pad length"))?;
    let keep = rest
        .len()
        .checked_sub(usize::from(pad))
        .ok_or_else(|| protocol("padding longer than the frame"))?;
    rest.get(..keep)
        .ok_or_else(|| protocol("padding longer than the frame"))
}

/// Check one frame's fixed layout (RFC 9113, "Frame Definitions"). The
/// payload is the one `split` returned for `header`.
pub fn decode<'a>(header: Header, payload: &'a [u8]) -> Result<Frame<'a>, Error> {
    let stream = header.stream;
    let on_stream = |kind: &'static str| {
        if stream == 0 {
            Err(protocol(kind))
        } else {
            Ok(())
        }
    };
    let on_connection = |kind: &'static str| {
        if stream == 0 {
            Ok(())
        } else {
            Err(protocol(kind))
        }
    };
    match header.kind {
        DATA => {
            on_stream("DATA on stream 0")?;
            let data = padded(&header, payload)?;
            Ok(Frame::Data {
                stream,
                data,
                end_stream: header.has(FLAG_END_STREAM),
                flow_len: header.length,
            })
        }
        HEADERS => {
            on_stream("HEADERS on stream 0")?;
            let rest = padded(&header, payload)?;
            let (priority, fragment) = if header.has(FLAG_PRIORITY) {
                let short = if header.has(FLAG_PADDED) && payload.len() > 5 {
                    // The frame holds its priority fields; the padding
                    // claims them.
                    protocol("padding longer than the frame")
                } else {
                    frame_size("HEADERS too short for its priority")
                };
                let (fields, fragment) = rest.split_first_chunk::<5>().ok_or(short)?;
                let priority = parse_priority(fields);
                if priority.dependency == stream {
                    return Err(Error::stream(
                        stream,
                        ErrorCode::PROTOCOL_ERROR,
                        "stream depends on itself",
                    ));
                }
                (Some(priority), fragment)
            } else {
                (None, rest)
            };
            Ok(Frame::Headers {
                stream,
                fragment,
                end_stream: header.has(FLAG_END_STREAM),
                end_headers: header.has(FLAG_END_HEADERS),
                priority,
            })
        }
        PRIORITY => {
            on_stream("PRIORITY on stream 0")?;
            let fields = payload.first_chunk::<5>().filter(|_| payload.len() == 5);
            let Some(fields) = fields else {
                return Err(Error::stream(
                    stream,
                    ErrorCode::FRAME_SIZE_ERROR,
                    "PRIORITY not five octets",
                ));
            };
            let priority = parse_priority(fields);
            if priority.dependency == stream {
                return Err(Error::stream(
                    stream,
                    ErrorCode::PROTOCOL_ERROR,
                    "stream depends on itself",
                ));
            }
            Ok(Frame::Priority { stream, priority })
        }
        RST_STREAM => {
            on_stream("RST_STREAM on stream 0")?;
            let code = be32(payload)
                .filter(|_| payload.len() == 4)
                .ok_or_else(|| frame_size("RST_STREAM not four octets"))?;
            Ok(Frame::RstStream {
                stream,
                code: ErrorCode(code),
            })
        }
        SETTINGS => {
            on_connection("SETTINGS on a stream")?;
            let ack = header.has(FLAG_ACK);
            if ack && !payload.is_empty() {
                return Err(frame_size("SETTINGS acknowledgement with a payload"));
            }
            if !payload.len().is_multiple_of(6) {
                return Err(frame_size("SETTINGS not a multiple of six octets"));
            }
            Ok(Frame::Settings {
                ack,
                params: Settings(payload),
            })
        }
        PUSH_PROMISE => {
            on_stream("PUSH_PROMISE on stream 0")?;
            let rest = padded(&header, payload)?;
            let promised = be32(rest).ok_or_else(|| frame_size("PUSH_PROMISE too short"))?;
            let fragment = rest.get(4..).unwrap_or_default();
            Ok(Frame::PushPromise {
                stream,
                promised: promised & STREAM_MASK,
                fragment,
                end_headers: header.has(FLAG_END_HEADERS),
            })
        }
        PING => {
            on_connection("PING on a stream")?;
            let payload = payload
                .first_chunk::<8>()
                .filter(|_| payload.len() == 8)
                .ok_or_else(|| frame_size("PING not eight octets"))?;
            Ok(Frame::Ping {
                ack: header.has(FLAG_ACK),
                payload: *payload,
            })
        }
        GOAWAY => {
            on_connection("GOAWAY on a stream")?;
            let (fixed, debug) = payload
                .split_first_chunk::<8>()
                .ok_or_else(|| frame_size("GOAWAY shorter than eight octets"))?;
            let [l0, l1, l2, l3, c0, c1, c2, c3] = *fixed;
            Ok(Frame::GoAway {
                last_stream: u32::from_be_bytes([l0, l1, l2, l3]) & STREAM_MASK,
                code: ErrorCode(u32::from_be_bytes([c0, c1, c2, c3])),
                debug,
            })
        }
        WINDOW_UPDATE => {
            let increment = be32(payload)
                .filter(|_| payload.len() == 4)
                .ok_or_else(|| frame_size("WINDOW_UPDATE not four octets"))?
                & STREAM_MASK;
            if increment == 0 {
                return Err(if stream == 0 {
                    protocol("WINDOW_UPDATE of zero")
                } else {
                    Error::stream(stream, ErrorCode::PROTOCOL_ERROR, "WINDOW_UPDATE of zero")
                });
            }
            Ok(Frame::WindowUpdate { stream, increment })
        }
        CONTINUATION => {
            on_stream("CONTINUATION on stream 0")?;
            Ok(Frame::Continuation {
                stream,
                fragment: payload,
                end_headers: header.has(FLAG_END_HEADERS),
            })
        }
        kind => Ok(Frame::Unknown { kind, stream }),
    }
}

fn parse_priority(fields: &[u8; 5]) -> Priority {
    let [d0, d1, d2, d3, weight] = *fields;
    let dependency = u32::from_be_bytes([d0, d1, d2, d3]);
    Priority {
        exclusive: dependency & !STREAM_MASK != 0,
        dependency: dependency & STREAM_MASK,
        weight,
    }
}

/// Write a frame header and payload into `out`, returning the octets
/// written. The payload must fit 24 bits; the callers below pass at most
/// one SETTINGS_MAX_FRAME_SIZE.
fn write(
    out: &mut [u8],
    kind: u8,
    flags: u8,
    stream: u32,
    payload: &[&[u8]],
) -> Result<usize, TooSmall> {
    let length: usize = payload.iter().map(|part| part.len()).sum();
    let length32 = u32::try_from(length)
        .ok()
        .filter(|&n| n <= MAX_MAX_FRAME_SIZE)
        .ok_or(TooSmall)?;
    let total = HEADER_LEN.checked_add(length).ok_or(TooSmall)?;
    let out = out.get_mut(..total).ok_or(TooSmall)?;
    let (head, mut body) = out.split_at_mut_checked(HEADER_LEN).ok_or(TooSmall)?;
    head.copy_from_slice(
        &Header {
            length: length32,
            kind,
            flags,
            stream,
        }
        .bytes(),
    );
    for part in payload {
        let (dest, rest) = body.split_at_mut_checked(part.len()).ok_or(TooSmall)?;
        dest.copy_from_slice(part);
        body = rest;
    }
    Ok(total)
}

/// A SETTINGS frame carrying `params` in order.
pub fn write_settings(out: &mut [u8], params: &[(u16, u32)]) -> Result<usize, TooSmall> {
    let length = params.len().checked_mul(6).ok_or(TooSmall)?;
    let total = HEADER_LEN.checked_add(length).ok_or(TooSmall)?;
    let length = u32::try_from(length)
        .ok()
        .filter(|&n| n <= MAX_MAX_FRAME_SIZE)
        .ok_or(TooSmall)?;
    let out = out.get_mut(..total).ok_or(TooSmall)?;
    let (head, body) = out.split_at_mut_checked(HEADER_LEN).ok_or(TooSmall)?;
    head.copy_from_slice(
        &Header {
            length,
            kind: SETTINGS,
            flags: 0,
            stream: 0,
        }
        .bytes(),
    );
    for ((id, value), entry) in params.iter().zip(body.as_chunks_mut::<6>().0) {
        let [i0, i1] = id.to_be_bytes();
        let [v0, v1, v2, v3] = value.to_be_bytes();
        *entry = [i0, i1, v0, v1, v2, v3];
    }
    Ok(total)
}

pub fn write_settings_ack(out: &mut [u8]) -> Result<usize, TooSmall> {
    write(out, SETTINGS, FLAG_ACK, 0, &[])
}

pub fn write_ping(out: &mut [u8], ack: bool, payload: &[u8; 8]) -> Result<usize, TooSmall> {
    write(out, PING, if ack { FLAG_ACK } else { 0 }, 0, &[payload])
}

pub fn write_window_update(out: &mut [u8], stream: u32, increment: u32) -> Result<usize, TooSmall> {
    write(
        out,
        WINDOW_UPDATE,
        0,
        stream,
        &[&(increment & STREAM_MASK).to_be_bytes()],
    )
}

pub fn write_rst_stream(out: &mut [u8], stream: u32, code: ErrorCode) -> Result<usize, TooSmall> {
    write(out, RST_STREAM, 0, stream, &[&code.0.to_be_bytes()])
}

pub fn write_goaway(
    out: &mut [u8],
    last_stream: u32,
    code: ErrorCode,
    debug: &[u8],
) -> Result<usize, TooSmall> {
    write(
        out,
        GOAWAY,
        0,
        0,
        &[
            &(last_stream & STREAM_MASK).to_be_bytes(),
            &code.0.to_be_bytes(),
            debug,
        ],
    )
}

/// A DATA frame, unpadded.
pub fn write_data(
    out: &mut [u8],
    stream: u32,
    data: &[u8],
    end_stream: bool,
) -> Result<usize, TooSmall> {
    let flags = if end_stream { FLAG_END_STREAM } else { 0 };
    write(out, DATA, flags, stream, &[data])
}

/// A HEADERS frame or, with `first` false, a CONTINUATION frame, carrying
/// one fragment of a header block, unpadded and without priority.
pub fn write_headers(
    out: &mut [u8],
    stream: u32,
    fragment: &[u8],
    first: bool,
    end_stream: bool,
    end_headers: bool,
) -> Result<usize, TooSmall> {
    let mut flags = 0;
    if end_headers {
        flags |= FLAG_END_HEADERS;
    }
    if first && end_stream {
        flags |= FLAG_END_STREAM;
    }
    let kind = if first { HEADERS } else { CONTINUATION };
    write(out, kind, flags, stream, &[fragment])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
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

    fn parse(bytes: &[u8]) -> Result<Frame<'_>, Error> {
        let (header, payload, used) = split(bytes, DEFAULT_MAX_FRAME_SIZE).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        decode(header, payload)
    }

    fn connection(code: ErrorCode) -> impl Fn(Result<Frame<'_>, Error>) -> bool {
        move |result| matches!(result, Err(Error::Connection { code: c, .. }) if c == code)
    }

    fn stream_error(id: u32, code: ErrorCode) -> impl Fn(Result<Frame<'_>, Error>) -> bool {
        move |result| matches!(result, Err(Error::Stream { stream, code: c, .. }) if c == code && stream == id)
    }

    #[test]
    fn the_preface_is_rfc_9113s() {
        // RFC 9113, "HTTP/2 Connection Preface".
        let hex = "505249202a20485454502f322e300d0a0d0a534d0d0a0d0a";
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(&bytes[..], &PREFACE[..]);
    }

    #[test]
    fn a_header_round_trips_and_its_reserved_bit_is_ignored() {
        let header = Header {
            length: 0x00ab_cdef,
            kind: 0x1,
            flags: 0x25,
            stream: 0x7fff_fffe,
        };
        let bytes = header.bytes();
        assert_eq!(
            bytes,
            [0xab, 0xcd, 0xef, 0x01, 0x25, 0x7f, 0xff, 0xff, 0xfe]
        );
        assert_eq!(Header::parse(&bytes), header);
        let mut reserved = bytes;
        reserved[5] |= 0x80;
        assert_eq!(Header::parse(&reserved).stream, 0x7fff_fffe);
    }

    #[test]
    fn split_waits_for_a_whole_frame_and_refuses_an_oversized_one_from_its_header() {
        let bytes = frame(PING, 0, 0, &[1; 8]);
        for cut in 0..bytes.len() {
            assert_eq!(split(&bytes[..cut], DEFAULT_MAX_FRAME_SIZE), Ok(None));
        }
        let mut two = bytes.clone();
        two.extend_from_slice(&bytes);
        let (_, payload, used) = split(&two, DEFAULT_MAX_FRAME_SIZE).unwrap().unwrap();
        assert_eq!((payload, used), (&[1u8; 8][..], 17));
        // A header naming 16,385 octets is refused before any payload arrives.
        let big = Header {
            length: DEFAULT_MAX_FRAME_SIZE + 1,
            kind: DATA,
            flags: 0,
            stream: 1,
        }
        .bytes();
        assert!(matches!(
            split(&big, DEFAULT_MAX_FRAME_SIZE),
            Err(Error::Connection {
                code: ErrorCode::FRAME_SIZE_ERROR,
                ..
            })
        ));
        assert_eq!(split(&big, DEFAULT_MAX_FRAME_SIZE + 1), Ok(None));
    }

    #[test]
    fn data_and_its_padding() {
        let plain = frame(DATA, FLAG_END_STREAM, 1, b"hello");
        assert_eq!(
            parse(&plain),
            Ok(Frame::Data {
                stream: 1,
                data: b"hello",
                end_stream: true,
                flow_len: 5,
            })
        );
        let padded = frame(DATA, FLAG_PADDED, 3, b"\x02hi\0\0");
        assert_eq!(
            parse(&padded),
            Ok(Frame::Data {
                stream: 3,
                data: b"hi",
                end_stream: false,
                flow_len: 5,
            })
        );
        // Padding that leaves nothing is allowed; padding past the end is not.
        assert!(matches!(
            parse(&frame(DATA, FLAG_PADDED, 3, b"\x02\0\0")),
            Ok(Frame::Data { data: b"", .. })
        ));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            DATA,
            FLAG_PADDED,
            3,
            b"\x03\0\0"
        ))));
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            DATA,
            FLAG_PADDED,
            3,
            b""
        ))));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            DATA, 0, 0, b"x"
        ))));
    }

    #[test]
    fn headers_with_padding_and_priority() {
        let mut payload = vec![1u8];
        payload.extend_from_slice(&[0x80, 0, 0, 3, 15]);
        payload.extend_from_slice(b"\x82\x84");
        payload.push(0);
        let bytes = frame(
            HEADERS,
            FLAG_PADDED | FLAG_PRIORITY | FLAG_END_HEADERS | FLAG_END_STREAM,
            5,
            &payload,
        );
        assert_eq!(
            parse(&bytes),
            Ok(Frame::Headers {
                stream: 5,
                fragment: b"\x82\x84",
                end_stream: true,
                end_headers: true,
                priority: Some(Priority {
                    exclusive: true,
                    dependency: 3,
                    weight: 15,
                }),
            })
        );
        // Too short for its priority fields.
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            HEADERS,
            FLAG_PRIORITY,
            5,
            &[0, 0, 0]
        ))));
        // Padding that eats the priority fields is padding past the frame.
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            HEADERS,
            FLAG_PADDED | FLAG_PRIORITY,
            5,
            &[4, 0, 0, 0, 1, 15, 0, 0, 0]
        ))));
        // A stream depending on itself is that stream's error.
        assert!(stream_error(5, ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            HEADERS,
            FLAG_PRIORITY,
            5,
            &[0, 0, 0, 5, 0]
        ))));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            HEADERS, 0, 0, b""
        ))));
    }

    #[test]
    fn fixed_length_frames_are_held_to_their_lengths() {
        assert_eq!(
            parse(&frame(PRIORITY, 0, 7, &[0, 0, 0, 1, 255])),
            Ok(Frame::Priority {
                stream: 7,
                priority: Priority {
                    exclusive: false,
                    dependency: 1,
                    weight: 255,
                },
            })
        );
        assert!(stream_error(7, ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            PRIORITY, 0, 7, &[0; 4]
        ))));
        assert!(stream_error(7, ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            PRIORITY,
            0,
            7,
            &[0, 0, 0, 7, 0]
        ))));
        assert_eq!(
            parse(&frame(RST_STREAM, 0, 1, &[0, 0, 0, 8])),
            Ok(Frame::RstStream {
                stream: 1,
                code: ErrorCode::CANCEL,
            })
        );
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            RST_STREAM, 0, 1, &[0; 5]
        ))));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            RST_STREAM, 0, 0, &[0; 4]
        ))));
        assert_eq!(
            parse(&frame(PING, FLAG_ACK, 0, b"12345678")),
            Ok(Frame::Ping {
                ack: true,
                payload: *b"12345678",
            })
        );
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            PING, 0, 0, b"1234567"
        ))));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            PING,
            0,
            1,
            b"12345678"
        ))));
        assert_eq!(
            parse(&frame(WINDOW_UPDATE, 0, 0, &[0x80, 0, 0, 1])),
            Ok(Frame::WindowUpdate {
                stream: 0,
                increment: 1,
            })
        );
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            WINDOW_UPDATE,
            0,
            1,
            &[0, 0, 1]
        ))));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            WINDOW_UPDATE,
            0,
            0,
            &[0x80, 0, 0, 0]
        ))));
        assert!(stream_error(3, ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            WINDOW_UPDATE,
            0,
            3,
            &[0, 0, 0, 0]
        ))));
    }

    #[test]
    fn settings_goaway_push_promise_continuation_and_unknown() {
        let bytes = frame(SETTINGS, 0, 0, &[0, 4, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0]);
        let Ok(Frame::Settings { ack: false, params }) = parse(&bytes) else {
            panic!("settings");
        };
        assert_eq!(params.iter().collect::<Vec<_>>(), vec![(4, 65_536), (2, 0)]);
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            SETTINGS, 0, 0, &[0; 5]
        ))));
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            SETTINGS, FLAG_ACK, 0, &[0; 6]
        ))));
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            SETTINGS,
            0,
            1,
            &[]
        ))));
        assert_eq!(
            parse(&frame(GOAWAY, 0, 0, &[0x80, 0, 0, 5, 0, 0, 0, 0xb, b'x'])),
            Ok(Frame::GoAway {
                last_stream: 5,
                code: ErrorCode::ENHANCE_YOUR_CALM,
                debug: b"x",
            })
        );
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            GOAWAY, 0, 0, &[0; 7]
        ))));
        assert_eq!(
            parse(&frame(
                PUSH_PROMISE,
                FLAG_END_HEADERS,
                1,
                &[0, 0, 0, 2, 0x82]
            )),
            Ok(Frame::PushPromise {
                stream: 1,
                promised: 2,
                fragment: b"\x82",
                end_headers: true,
            })
        );
        assert!(connection(ErrorCode::FRAME_SIZE_ERROR)(parse(&frame(
            PUSH_PROMISE,
            0,
            1,
            &[0, 0, 2]
        ))));
        assert_eq!(
            parse(&frame(CONTINUATION, FLAG_END_HEADERS, 1, b"\x82")),
            Ok(Frame::Continuation {
                stream: 1,
                fragment: b"\x82",
                end_headers: true,
            })
        );
        assert!(connection(ErrorCode::PROTOCOL_ERROR)(parse(&frame(
            CONTINUATION,
            0,
            0,
            b""
        ))));
        assert_eq!(
            parse(&frame(0xfa, 0xff, 9, b"anything")),
            Ok(Frame::Unknown {
                kind: 0xfa,
                stream: 9,
            })
        );
    }

    #[test]
    fn writers_produce_what_the_parser_reads_and_refuse_short_buffers() {
        let mut out = [0u8; 64];
        let n = write_settings(
            &mut out,
            &[
                (SETTINGS_ENABLE_PUSH, 0),
                (SETTINGS_INITIAL_WINDOW_SIZE, 1 << 20),
            ],
        )
        .unwrap();
        let Ok(Frame::Settings { ack: false, params }) = parse(&out[..n]) else {
            panic!("settings");
        };
        assert_eq!(
            params.iter().collect::<Vec<_>>(),
            vec![(2, 0), (4, 1 << 20)]
        );
        let n = write_settings_ack(&mut out).unwrap();
        assert!(matches!(
            parse(&out[..n]),
            Ok(Frame::Settings { ack: true, .. })
        ));
        let n = write_ping(&mut out, true, b"abcdefgh").unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::Ping {
                ack: true,
                payload: *b"abcdefgh",
            })
        );
        let n = write_window_update(&mut out, 3, 1000).unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::WindowUpdate {
                stream: 3,
                increment: 1000,
            })
        );
        let n = write_rst_stream(&mut out, 3, ErrorCode::CANCEL).unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::RstStream {
                stream: 3,
                code: ErrorCode::CANCEL,
            })
        );
        let n = write_goaway(&mut out, 7, ErrorCode::NO_ERROR, b"bye").unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::GoAway {
                last_stream: 7,
                code: ErrorCode::NO_ERROR,
                debug: b"bye",
            })
        );
        let n = write_data(&mut out, 1, b"body", true).unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::Data {
                stream: 1,
                data: b"body",
                end_stream: true,
                flow_len: 4,
            })
        );
        let n = write_headers(&mut out, 1, b"\x82", true, true, false).unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::Headers {
                stream: 1,
                fragment: b"\x82",
                end_stream: true,
                end_headers: false,
                priority: None,
            })
        );
        let n = write_headers(&mut out, 1, b"\x84", false, true, true).unwrap();
        assert_eq!(
            parse(&out[..n]),
            Ok(Frame::Continuation {
                stream: 1,
                fragment: b"\x84",
                end_headers: true,
            })
        );
        assert_eq!(
            write_ping(&mut out[..16], false, b"abcdefgh"),
            Err(TooSmall)
        );
        assert_eq!(write_settings(&mut out[..14], &[(1, 1)]), Err(TooSmall));
        assert_eq!(write_data(&mut out[..12], 1, b"body", false), Err(TooSmall));
    }

    #[test]
    fn error_codes_are_named() {
        assert_eq!(ErrorCode::ENHANCE_YOUR_CALM.name(), "ENHANCE_YOUR_CALM");
        assert_eq!(ErrorCode::HTTP_1_1_REQUIRED.name(), "HTTP_1_1_REQUIRED");
        assert_eq!(ErrorCode(0xe).name(), "UNKNOWN");
        let error = Error::stream(3, ErrorCode::CANCEL, "why");
        assert_eq!((error.code(), error.reason()), (ErrorCode::CANCEL, "why"));
    }
}
