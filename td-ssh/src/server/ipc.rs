//! Framed messages between the stages, and the transport state that moves from
//! the pre-auth worker to the session. Peers here may be compromised, so reads
//! are bounded and every message is parsed as hostile.

use crate::error::{Error, Result};
use crate::kex::{self, ExchangeHash, Transcript};
use crate::packet::{Counters, TransportKey, IDENTIFICATION};
use crate::wire::{Reader, Wiped, Writer};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;
use td_primitives::sha::{Digest, Sha512};

pub const MAX_FRAME: usize = 64 * 1024;

/// Reads from a stream under one absolute deadline. `SO_RCVTIMEO` bounds a single
/// read and `read_exact` loops, so re-arming it per frame would let a peer that
/// sends one byte at a time multiply the time left by the frame's length. This
/// re-arms it from the deadline before every read instead.
pub struct UntilDeadline<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl<'a> UntilDeadline<'a> {
    pub fn new(stream: &'a UnixStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }
}

impl Read for UntilDeadline<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
        self.stream.set_read_timeout(Some(remaining))?;
        (&mut &*self.stream).read(out)
    }
}

/// Whether a read's error is a deadline passing rather than the stream failing.
pub fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

pub fn write_frame<W: Write>(stream: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(Error::protocol("frame is too long"));
    }
    let length = u32::try_from(payload.len())
        .map_err(|_| Error::protocol("frame is too long"))?
        .to_be_bytes();
    // Two writes, so as not to copy a payload that may carry the transport keys.
    stream.write_all(&length)?;
    stream.write_all(payload)?;
    stream.flush()?;
    Ok(())
}

/// Encode an optional message tag and RFC 4251 strings without staging a frame.
pub(super) fn write_strings(
    stream: &mut impl Write,
    tag: Option<u8>,
    fields: &[&[u8]],
) -> Result<()> {
    let length = fields
        .iter()
        .try_fold(usize::from(tag.is_some()), |n, field| {
            n.checked_add(4)?
                .checked_add(field.len())
                .filter(|&n| n <= MAX_FRAME)
        })
        .ok_or_else(|| Error::protocol("frame is too long"))?;
    stream.write_all(&(length as u32).to_be_bytes())?;
    if let Some(tag) = tag {
        stream.write_all(&[tag])?;
    }
    for field in fields {
        stream.write_all(&(field.len() as u32).to_be_bytes())?;
        stream.write_all(field)?;
    }
    stream.flush()?;
    Ok(())
}

/// Room for any frame `write_frame` sends, so filling it never grows it and leaves
/// no copy of what it holds behind. One that outgrows this is refused there.
pub fn frame_writer(admission: &td_alloc::Alloc) -> Result<Writer> {
    Writer::reserved_in(admission, MAX_FRAME)
}

/// Wiped when dropped: a frame may carry the transport keys.
pub fn read_frame<R: Read>(admission: &td_alloc::Alloc, stream: &mut R) -> Result<Wiped> {
    let mut payload = Wiped::default();
    fill_frame(admission, stream, &mut payload)?;
    Ok(payload)
}

pub(super) fn fill_frame<R: Read>(
    admission: &td_alloc::Alloc,
    stream: &mut R,
    payload: &mut Wiped,
) -> Result<()> {
    payload.clear();
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(Error::protocol("frame is too long"));
    }
    td_alloc::resize_in(admission, &mut payload.0, length, 0)?;
    stream.read_exact(&mut payload.0)?;
    Ok(())
}

/// The SHA-512 signer hashes the exchange itself. Giving a worker a raw
/// 64-byte signing operation would also admit messages in other protocols.
pub fn write_sign_request<W: Write>(
    stream: &mut W,
    worker: bool,
    hash: &ExchangeHash,
    transcript: &Transcript<'_>,
) -> Result<()> {
    let method = match hash {
        ExchangeHash::Sha256(h) => h.as_slice(),
        ExchangeHash::Sha512(_) => kex::KEX_SNTRUP.as_bytes(),
    };
    let mut header = [0u8; 1 + 4 + 32];
    let mut out = header.as_mut_slice();
    if worker {
        out.write_all(&[WORKER_SIGN])?;
    }
    out.write_all(&(method.len() as u32).to_be_bytes())?;
    out.write_all(method)?;
    let remaining = out.len();
    let (header, _) = header.split_at(header.len() - remaining);
    write_frame(stream, header)?;
    if matches!(hash, ExchangeHash::Sha512(_)) {
        for field in transcript.fields {
            write_frame(stream, field)?;
        }
        write_frame(stream, transcript.encoded_secret)?;
    }
    Ok(())
}

pub fn read_sign_hash<R: Read>(
    admission: &td_alloc::Alloc,
    header: &mut Reader<'_>,
    stream: &mut R,
    host_blob: &[u8],
    field: &mut Wiped,
) -> Result<ExchangeHash> {
    let method = header.string()?;
    header.finish()?;
    if method != kex::KEX_SNTRUP.as_bytes() {
        return method
            .try_into()
            .map(ExchangeHash::Sha256)
            .map_err(|_| Error::protocol("invalid signing request"));
    }
    let hash = hybrid_hash(admission, stream, host_blob, field);
    field.clear();
    hash
}

fn hybrid_hash<R: Read>(
    admission: &td_alloc::Alloc,
    stream: &mut R,
    host_blob: &[u8],
    field: &mut Wiped,
) -> Result<ExchangeHash> {
    let mut hash = Sha512::new();
    for index in 0..7 {
        fill_frame(admission, stream, field)?;
        let valid = match index {
            0 => {
                field.len() <= crate::packet::MAX_LINE
                    && (field.starts_with(b"SSH-2.0-") || field.starts_with(b"SSH-1.99-"))
            }
            1 => &**field == IDENTIFICATION.as_bytes(),
            2 | 3 => field.first() == Some(&crate::msg::KEXINIT),
            4 => &**field == host_blob,
            5 => field.len() == td_primitives::sntrup761::PUBLIC_LEN + 32,
            _ => field.len() == td_primitives::sntrup761::CIPHER_LEN + 32,
        };
        if !valid {
            return Err(Error::protocol("invalid signing transcript"));
        }
        kex::hash_field(&mut hash, field);
    }
    fill_frame(admission, stream, field)?;
    let mut encoded = Reader::new(field);
    if encoded.string()?.len() != Sha512::OUTPUT_LEN {
        return Err(Error::protocol("invalid hybrid secret length"));
    }
    encoded.finish()?;
    hash.update(field);
    Ok(ExchangeHash::Sha512(hash.finalize()))
}

pub const WORKER_SIGN: u8 = 1;
pub const WORKER_KEY_ACCEPTABLE: u8 = 2;
pub const WORKER_AUTHENTICATE: u8 = 3;
pub const WORKER_AUTHENTICATED: u8 = 4;

pub const MONITOR_INIT: u8 = 11;
pub const MONITOR_SIGNATURE: u8 = 12;
pub const MONITOR_ANSWER: u8 = 13;
pub const MONITOR_TOO_MANY: u8 = 14;

/// What moves from the worker to the session once authentication succeeded.
#[derive(Debug, PartialEq, Eq)]
pub struct TransportState {
    pub client_version: String,
    pub session_id: ExchangeHash,
    pub tx_key: TransportKey,
    pub rx_key: TransportKey,
    pub tx: Counters,
    pub rx: Counters,
}

fn put_counters(writer: &mut Writer, counters: Counters) {
    writer
        .u32(counters.seq)
        .u64(counters.bytes)
        .u64(counters.packets);
}

fn get_counters(reader: &mut Reader<'_>) -> Result<Counters> {
    Ok(Counters {
        seq: reader.u32()?,
        bytes: reader.u64()?,
        packets: reader.u64()?,
    })
}

impl TransportState {
    pub fn encode(&self, writer: &mut Writer) {
        writer.str(&self.client_version);
        writer.string(&self.session_id);
        writer.string(self.tx_key.bytes());
        writer.string(self.rx_key.bytes());
        put_counters(writer, self.tx);
        put_counters(writer, self.rx);
    }

    pub fn decode(admission: &td_alloc::Alloc, reader: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            client_version: td_alloc::string_in(admission, reader.str()?)?,
            session_id: ExchangeHash::parse(reader.string()?)?,
            tx_key: TransportKey::from_slice(reader.string()?)?,
            rx_key: TransportKey::from_slice(reader.string()?)?,
            tx: get_counters(reader)?,
            rx: get_counters(reader)?,
        })
    }
}

/// The resolved account and policy handed to a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionGrant {
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
    pub shell: String,
    pub force_command: Option<String>,
    pub permit_tty: bool,
    pub max_sessions: u32,
    pub peer_address: String,
    pub peer_port: u16,
    pub local_address: String,
    pub local_port: u16,
}

impl SessionGrant {
    pub fn encode(&self, writer: &mut Writer) {
        writer.str(&self.user).u32(self.uid).u32(self.gid);
        writer.u32(u32::try_from(self.groups.len()).unwrap_or(u32::MAX));
        for group in &self.groups {
            writer.u32(*group);
        }
        writer.str(&self.home).str(&self.shell);
        writer.bool(self.force_command.is_some());
        writer.str(self.force_command.as_deref().unwrap_or(""));
        writer.bool(self.permit_tty).u32(self.max_sessions);
        writer
            .str(&self.peer_address)
            .u32(u32::from(self.peer_port))
            .str(&self.local_address)
            .u32(u32::from(self.local_port));
    }

    pub fn decode(admission: &td_alloc::Alloc, reader: &mut Reader<'_>) -> Result<Self> {
        let user = td_alloc::string_in(admission, reader.str()?)?;
        let uid = reader.u32()?;
        let gid = reader.u32()?;
        let count = reader.u32()? as usize;
        if count > 65536 {
            return Err(Error::protocol("too many groups"));
        }
        let group_bytes = reader.bytes(count * 4)?;
        let mut groups = td_alloc::with_capacity_in(admission, count)?;
        for group in group_bytes.as_chunks::<4>().0 {
            td_alloc::push_in(admission, &mut groups, u32::from_be_bytes(*group))?;
        }
        let home = td_alloc::string_in(admission, reader.str()?)?;
        let shell = td_alloc::string_in(admission, reader.str()?)?;
        let has_force = reader.bool()?;
        let force = reader.str()?;
        let port =
            |value: u32| u16::try_from(value).map_err(|_| Error::protocol("port out of range"));
        Ok(Self {
            user,
            uid,
            gid,
            groups,
            home,
            shell,
            force_command: has_force
                .then(|| td_alloc::string_in(admission, force))
                .transpose()?,
            permit_tty: reader.bool()?,
            max_sessions: reader.u32()?,
            peer_address: td_alloc::string_in(admission, reader.str()?)?,
            peer_port: port(reader.u32()?)?,
            local_address: td_alloc::string_in(admission, reader.str()?)?,
            local_port: port(reader.u32()?)?,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::io::Cursor;
    use std::time::Duration;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    #[test]
    fn signing_refuses_raw_sha512_and_malformed_transcripts() {
        let mut header = Writer::new();
        header.string(&[7; 64]);
        assert!(read_sign_hash(
            &UNLIMITED,
            &mut Reader::new(header.as_slice()),
            &mut Cursor::new([]),
            &[],
            &mut Wiped::default(),
        )
        .is_err());
        let mut header = Writer::new();
        header.str(kex::KEX_SNTRUP);
        let mut frames = Vec::new();
        write_frame(&mut frames, b"invalid identification").unwrap();
        assert!(read_sign_hash(
            &UNLIMITED,
            &mut Reader::new(header.as_slice()),
            &mut Cursor::new(frames),
            &[],
            &mut Wiped::default(),
        )
        .is_err());
    }

    #[test]
    fn signing_consumes_the_stage_allowance_only_when_a_field_outgrows_scratch() {
        let client = b"SSH-2.0-td-client";
        let proposals = [crate::msg::KEXINIT; 32];
        let host = b"test host key";
        let public = [1; td_primitives::sntrup761::PUBLIC_LEN + 32];
        let ciphertext = [2; td_primitives::sntrup761::CIPHER_LEN + 32];
        let mut secret = Writer::new();
        secret.string(&[3; 64]);
        let fields: [&[u8]; 7] = [
            client,
            IDENTIFICATION.as_bytes(),
            &proposals,
            &proposals,
            host,
            &public,
            &ciphertext,
        ];
        let mut expected = Sha512::new();
        let mut frames = Vec::new();
        for field in fields {
            kex::hash_field(&mut expected, field);
            write_frame(&mut frames, field).unwrap();
        }
        write_frame(&mut frames, secret.as_slice()).unwrap();
        expected.update(secret.as_slice());
        let expected = ExchangeHash::Sha512(expected.finalize());
        let mut header = Writer::new();
        header.str(kex::KEX_SNTRUP);

        td_alloc::with_reservation_limit(0, || {
            let read = |policy: &td_alloc::Alloc, scratch: &mut Wiped| {
                read_sign_hash(
                    policy,
                    &mut Reader::new(header.as_slice()),
                    &mut frames.as_slice(),
                    host,
                    scratch,
                )
            };
            let mut succeeded = false;
            for n in 0..=7 {
                let mut scratch = Wiped::default();
                match read(&td_alloc::Alloc::new(n), &mut scratch) {
                    Ok(hash) => {
                        assert!(n > 0 && n < 8);
                        assert_eq!(hash, expected);
                        assert!(scratch.is_empty());
                        assert_eq!(
                            read(&td_alloc::Alloc::new(0), &mut scratch).unwrap(),
                            expected
                        );
                        assert!(scratch.is_empty());
                        succeeded = true;
                        break;
                    }
                    Err(Error::Io(e)) => {
                        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
                        assert!(scratch.is_empty());
                    }
                    other => assert!(other.is_ok(), "{other:?}"),
                }
            }
            assert!(succeeded);
            assert_eq!(read(&UNLIMITED, &mut Wiped::default()).unwrap(), expected);
            assert!(
                matches!(frame_writer(&td_alloc::Alloc::new(0)), Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
            );
            let frame = frame_writer(&td_alloc::Alloc::new(1)).unwrap();
            assert!(frame.capacity() >= MAX_FRAME);
        });
    }

    #[test]
    fn refused_frame_reservation_stops_before_the_body() {
        let mut input = Cursor::new([0, 0, 0, 2, 7, 8]);
        let read = read_frame(&td_alloc::Alloc::new(0), &mut input);
        assert!(matches!(read, Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory));
        assert_eq!(input.position(), 4);
        td_alloc::with_reservation_limit(0, || {
            input.set_position(0);
            assert_eq!(
                &*read_frame(&td_alloc::Alloc::new(1), &mut input).unwrap(),
                &[7, 8]
            );
            input.set_position(0);
            assert_eq!(&*read_frame(&UNLIMITED, &mut input).unwrap(), &[7, 8]);
        });
    }

    /// One byte per step would have taken the full frame's worth of timeouts
    /// when the timeout was armed once per frame.
    #[test]
    fn a_dribbled_frame_cannot_outlast_the_deadline() {
        let (reader, writer) = UnixStream::pair().unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(300);
        let dribbler = std::thread::spawn(move || {
            let mut writer = writer;
            // Stops at the far end's close, or by itself well past the deadline.
            for byte in [0u8, 0, 0, 200].into_iter().chain([1; 195]) {
                if writer.write_all(&[byte]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let error = read_frame(&UNLIMITED, &mut UntilDeadline::new(&reader, deadline)).unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            matches!(&error, Error::Io(io) if is_timeout(io)),
            "{error:?}"
        );
        // The whole frame would take about 10 s: a busy host must not make this flake.
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
        drop(reader);
        dribbler.join().unwrap();
    }

    #[test]
    fn a_passed_deadline_reads_nothing_and_a_frame_in_time_arrives() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        write_frame(&mut writer, b"hello").unwrap();
        let past = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        let mut adapter = UntilDeadline::new(&reader, past);
        assert!(matches!(
            read_frame(&UNLIMITED, &mut adapter),
            Err(Error::Io(io)) if is_timeout(&io)
        ));
        let mut adapter = UntilDeadline::new(&reader, Instant::now() + Duration::from_secs(5));
        assert_eq!(&*read_frame(&UNLIMITED, &mut adapter).unwrap(), b"hello");
    }

    #[test]
    fn segmented_frames_match_the_wire_format_and_validate_before_writing() {
        for tag in [None, Some(WORKER_AUTHENTICATE)] {
            let mut expected = Writer::new();
            if let Some(n) = tag {
                expected.u8(n);
            }
            expected.string(b"").string(b"abc");
            let mut frame = Vec::new();
            td_alloc::with_reservation_limit(0, || {
                write_strings(&mut frame, tag, &[b"", b"abc"]).unwrap()
            });
            assert_eq!(
                &*read_frame(&td_alloc::Alloc::new(1), &mut frame.as_slice()).unwrap(),
                expected.as_slice()
            );
        }
        let mut out = Vec::new();
        assert!(write_strings(&mut out, None, &[&vec![0; MAX_FRAME]]).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn frames_round_trip_and_oversize_is_refused_before_allocating() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"hello").unwrap();
        assert_eq!(
            &*read_frame(&UNLIMITED, &mut Cursor::new(&wire)).unwrap(),
            b"hello"
        );
        assert!(write_frame(&mut wire, &vec![0; MAX_FRAME + 1]).is_err());
        let hostile = (u32::MAX).to_be_bytes().to_vec();
        assert!(read_frame(&UNLIMITED, &mut Cursor::new(hostile)).is_err());
        assert!(read_frame(&UNLIMITED, &mut Cursor::new(vec![0, 0, 0, 9, 1])).is_err());
    }

    #[test]
    fn transport_state_and_grant_round_trip() {
        let state = TransportState {
            client_version: "SSH-2.0-x".into(),
            session_id: ExchangeHash::Sha256([1; 32]),
            tx_key: TransportKey::from_slice(&[2; 64]).unwrap(),
            rx_key: TransportKey::from_slice(&[3; 64]).unwrap(),
            tx: Counters {
                seq: 4,
                bytes: 5,
                packets: 6,
            },
            rx: Counters {
                seq: 7,
                bytes: 8,
                packets: 9,
            },
        };
        let grant = SessionGrant {
            user: "alice".into(),
            uid: 1000,
            gid: 1000,
            groups: vec![1000, 5],
            home: "/home/alice".into(),
            shell: "/bin/sh".into(),
            force_command: Some("cmd".into()),
            permit_tty: false,
            max_sessions: 1,
            peer_address: "10.0.0.1".into(),
            peer_port: 1234,
            local_address: "10.0.0.2".into(),
            local_port: 22,
        };
        let mut writer = Writer::new();
        state.encode(&mut writer);
        grant.encode(&mut writer);
        let bytes = writer.into_vec();
        let mut reader = Reader::new(&bytes);
        assert_eq!(
            TransportState::decode(&UNLIMITED, &mut reader).unwrap(),
            state
        );
        assert_eq!(
            SessionGrant::decode(&UNLIMITED, &mut reader).unwrap(),
            grant
        );
        assert!(reader.finish().is_ok());
        td_alloc::with_reservation_limit(0, || {
            let zero = td_alloc::Alloc::new(0);
            assert!(
                matches!(TransportState::decode(&zero,&mut Reader::new(&bytes)), Err(Error::Io(e)) if e.kind()==io::ErrorKind::OutOfMemory)
            );
            assert_eq!(
                TransportState::decode(&td_alloc::Alloc::new(1), &mut Reader::new(&bytes)).unwrap(),
                state
            );
            let mut grant = grant;
            for attempts in [7, 6] {
                let mut wire = Writer::new();
                grant.encode(&mut wire);
                for n in 0..attempts {
                    assert!(
                        matches!(SessionGrant::decode(&td_alloc::Alloc::new(n), &mut Reader::new(wire.as_slice())), Err(Error::Io(e)) if e.kind()==io::ErrorKind::OutOfMemory),
                        "attempts={n}"
                    );
                }
                assert_eq!(
                    SessionGrant::decode(
                        &td_alloc::Alloc::new(attempts),
                        &mut Reader::new(wire.as_slice())
                    )
                    .unwrap(),
                    grant
                );
                grant.force_command = None;
            }
        });
        // Truncation at every length fails without panicking.
        for cut in 0..bytes.len() {
            let mut reader = Reader::new(bytes.get(..cut).unwrap());
            assert!(
                TransportState::decode(&UNLIMITED, &mut reader).is_err()
                    || SessionGrant::decode(&UNLIMITED, &mut reader).is_err()
            );
        }
    }
}
