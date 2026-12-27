//! A single transcription turn. The client supplies PCM, never WebSocket
//! frames. The origin worker owns the TLS socket and its stream deadlines.

use super::{
    build_agent, write_fault, Fault, Policy, Request, Timing, MAX_CHUNK, MAX_LINE, PROTOCOL,
};
use std::io::{self, BufReader, Read, Write};
use std::time::{Duration, Instant};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) fn endpoint(url: &str) -> Result<td_url::Url, Fault> {
    let target = td_url::Url::parse_within(url, MAX_LINE)
        .map_err(|_| Fault::Malformed("transcription URL".into()))?;
    if target.https
        && target
            .path_and_query()
            .split_once('?')
            .is_some_and(|(path, query)| {
                path.ends_with("/realtime")
                    && path.bytes().all(|v| v.is_ascii_graphic())
                    && query == "intent=transcription"
            })
    {
        Ok(target)
    } else {
        Err(Fault::Refused(
            "requires HTTPS Realtime transcription".into(),
        ))
    }
}

pub(super) fn serve(
    request: Request,
    policy: Policy,
    idle: Duration,
    output: &mut impl Write,
) -> io::Result<()> {
    let origin = || {
        let target = endpoint(&request.url)?;
        let (model, pcm) =
            clip(&request.body).ok_or_else(|| Fault::Malformed("invalid model or PCM".into()))?;
        let [(name, auth)] = request.headers.as_slice() else {
            return Err(Fault::Malformed("authorization required".into()));
        };
        if name != "authorization"
            || !auth.starts_with("Bearer ")
            || !auth.bytes().all(|v| v == b' ' || v.is_ascii_graphic())
        {
            return Err(Fault::Malformed("invalid authorization".into()));
        }
        let timing = Timing::Idle(idle.min(Duration::from_secs(12)));
        let agent = build_agent(&request, policy, timing, &[], None)?;
        let failed = || Fault::Transport("Realtime transcription failed".into());
        let mut conn = agent
            .client
            .transcription_socket(&target, timing.exchange(Instant::now()))
            .map_err(|e| super::origin_fault(&request.url, e))?;
        let mut nonce = [0; 16];
        td_primitives::random::fill(&mut nonce).map_err(|_| failed())?;
        let key = crate::base64::encode(&nonce);
        write!(conn,"GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\nAuthorization: {auth}\r\n\r\n",target.path_and_query(),crate::transport::authority(&target)).and_then(|_|conn.flush()).map_err(|_|failed())?;
        let mut reader = BufReader::new(conn);
        upgrade(&mut reader, &key)
            .and_then(|_| send_turn(reader.get_mut(), model, pcm))
            .map_err(|_| failed())?;
        Ok(reader)
    };
    let mut reader = match origin() {
        Ok(r) => r,
        Err(f) => return write_fault(output, &f),
    };
    write!(output, "{PROTOCOL}\nstatus 200\nstream\n\n")?;
    output.flush()?;
    forward(&mut reader, output, request.limit)
}

// One delta per transcript byte plus session and completion events.
const MAX_EVENTS: usize = 2048 + 128;

fn forward(
    conn: &mut BufReader<impl Read + Write>,
    output: &mut impl Write,
    mut left: u64,
) -> io::Result<()> {
    let mut fault = Fault::Refused("too many transcription events".into());
    let mut data = [0; MAX_CHUNK];
    for count in 0..=MAX_EVENTS {
        match event(conn, &mut data) {
            Ok(Some(_)) if count == MAX_EVENTS => break,
            Ok(Some(text)) if !text.is_empty() && text.len() as u64 <= left => {
                left -= text.len() as u64;
                writeln!(output, "chunk {}", text.len())?;
                output.write_all(text)?;
                output.flush()?;
            }
            Ok(None) => {
                writeln!(output, "end")?;
                return output.flush();
            }
            Ok(Some(text)) if !text.is_empty() => {
                fault = Fault::Refused("transcription over response limit".into());
                break;
            }
            _ => {
                fault = Fault::Transport("invalid or incomplete transcription".into());
                break;
            }
        }
    }
    writeln!(output, "{}", fault.line())?;
    output.flush()
}

fn clip(body: &[u8]) -> Option<(&str, &[u8])> {
    let n = body.iter().position(|b| *b == b'\n')?;
    let model = std::str::from_utf8(body.get(..n)?).ok()?;
    let pcm = body.get(n + 1..)?;
    ((1..=128).contains(&n)
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
        && (4800..=60 * 48000).contains(&pcm.len())
        && pcm.len().is_multiple_of(2))
    .then_some((model, pcm))
}

fn upgrade(reader: &mut impl Read, key: &str) -> io::Result<()> {
    let mut data = [0; 16384];
    let mut len = 0;
    while len < data.len() {
        let mut b = [0];
        reader.read_exact(&mut b)?;
        *data.get_mut(len).ok_or_else(invalid)? = *b.first().ok_or_else(invalid)?;
        len += 1;
        if b == [b'\n'] && len >= 4 && data.get(len - 4..len) == Some(b"\r\n\r\n") {
            break;
        }
    }
    let text = std::str::from_utf8(data.get(..len).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let mut lines = text
        .strip_suffix("\r\n\r\n")
        .ok_or_else(invalid)?
        .split("\r\n");
    if !lines.next().is_some_and(|l| l.starts_with("HTTP/1.1 101 ")) {
        return Err(invalid());
    }
    let mut challenge = [0; 60];
    let mut buf = challenge.as_mut_slice();
    buf.write_all(key.as_bytes())?;
    buf.write_all(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11")?;
    let expected = crate::base64::encode(&td_primitives::sha::sha1(&challenge));
    let (mut switched, mut connection, mut accepted) = (false, false, false);
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(invalid)?;
        let value = value.trim_ascii();
        if name.eq_ignore_ascii_case("upgrade") {
            if switched || !value.eq_ignore_ascii_case("websocket") {
                return Err(invalid());
            }
            switched = true;
        } else if name.eq_ignore_ascii_case("connection") {
            connection |= value
                .split(',')
                .any(|v| v.trim_ascii().eq_ignore_ascii_case("upgrade"));
        } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
            if accepted || value != expected {
                return Err(invalid());
            }
            accepted = true;
        } else if name.eq_ignore_ascii_case("sec-websocket-extensions")
            || name.eq_ignore_ascii_case("sec-websocket-protocol")
        {
            return Err(invalid());
        }
    }
    (switched && connection && accepted)
        .then_some(())
        .ok_or_else(invalid)
}

fn send_turn(conn: &mut impl Write, model: &str, pcm: &[u8]) -> io::Result<()> {
    let mut buf = [0; 8192];
    let mut out = buf.as_mut_slice();
    write!(
        out,
        r#"{{"type":"session.update","session":{{"type":"transcription","audio":{{"input":{{"format":{{"type":"audio/pcm","rate":24000}},"transcription":{{"model":"{model}"}},"turn_detection":null}}}}}}}}"#
    )?;
    let end = 8192 - out.len();
    send(conn, 1, buf.get_mut(..end).ok_or_else(invalid)?)?;
    for chunk in pcm.chunks(4800) {
        let mut out = buf.as_mut_slice();
        write!(
            out,
            r#"{{"type":"input_audio_buffer.append","audio":"{}"}}"#,
            crate::base64::encode(chunk)
        )?;
        let end = 8192 - out.len();
        send(conn, 1, buf.get_mut(..end).ok_or_else(invalid)?)?;
    }
    let mut commit = *br#"{"type":"input_audio_buffer.commit"}"#;
    send(conn, 1, &mut commit)?;
    conn.flush()
}

fn send(w: &mut impl Write, op: u8, data: &mut [u8]) -> io::Result<()> {
    let mut key = [0; 4];
    td_primitives::random::fill(&mut key).map_err(|_| invalid())?;
    let n = u16::try_from(data.len()).map_err(|_| invalid())?;
    if n < 126 {
        w.write_all(&[128 | op, 128 | n as u8])?;
    } else {
        w.write_all(&[128 | op, 254])?;
        w.write_all(&n.to_be_bytes())?;
    }
    w.write_all(&key)?;
    for (b, k) in data.iter_mut().zip(key.iter().cycle()) {
        *b ^= k;
    }
    w.write_all(data)
}

fn event<'a, T: Read + Write>(
    conn: &mut BufReader<T>,
    out: &'a mut [u8],
) -> io::Result<Option<&'a [u8]>> {
    let mut used = 0usize;
    let mut continued = false;
    for _ in 0..128 {
        let mut header = [0; 2];
        conn.read_exact(&mut header)?;
        let [flags, size] = header;
        if flags & 112 != 0 || size & 128 != 0 {
            return Err(invalid());
        }
        let op = flags & 15;
        let fin = flags & 128 != 0;
        if op >= 8 {
            if !fin || size > 125 {
                return Err(invalid());
            }
            let mut buf = [0; 125];
            let data = buf.get_mut(..usize::from(size)).ok_or_else(invalid)?;
            conn.read_exact(data)?;
            match op {
                8 if !continued && size != 1 => return Ok(None),
                9 => {
                    send(conn.get_mut(), 10, data)?;
                    conn.get_mut().flush()?;
                }
                10 => {}
                _ => return Err(invalid()),
            }
            continue;
        }
        if op != u8::from(!continued) {
            return Err(invalid());
        }
        let n = match size {
            126 => {
                let mut n = [0; 2];
                conn.read_exact(&mut n)?;
                let v = usize::from(u16::from_be_bytes(n));
                if v < 126 {
                    return Err(invalid());
                }
                v
            }
            127 => {
                let mut n = [0; 8];
                conn.read_exact(&mut n)?;
                if u64::from_be_bytes(n) != 65536 {
                    return Err(invalid());
                }
                65536
            }
            _ => usize::from(size),
        };
        let end = used.checked_add(n).ok_or_else(invalid)?;
        conn.read_exact(out.get_mut(used..end).ok_or_else(invalid)?)?;
        used = end;
        if fin {
            let text = out.get(..used).ok_or_else(invalid)?;
            std::str::from_utf8(text).map_err(|_| invalid())?;
            return Ok(Some(text));
        }
        continued = true;
    }
    Err(invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transcription_upgrade_verifies_the_challenge() {
        let answer=b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
        assert!(upgrade(&mut answer.as_slice(), "dGhlIHNhbXBsZSBub25jZQ==").is_ok());
        assert!(upgrade(&mut answer.as_slice(), "bGhlIHNhbXBsZSBub25jZQ==").is_err());
        for extra in [
            "Sec-WebSocket-Extensions: deflate",
            "Sec-WebSocket-Protocol: test",
            "Upgrade: websocket",
            "Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
        ] {
            let mut input = answer[..answer.len() - 2].to_vec();
            write!(input, "{extra}\r\n\r\n").unwrap();
            assert!(upgrade(&mut input.as_slice(), "dGhlIHNhbXBsZSBub25jZQ==").is_err());
        }
    }
    #[test]
    fn transcription_request_carries_only_masked_text() {
        let mut output = Vec::new();
        send_turn(&mut output, "m", &[0; 4800]).unwrap();
        let mut input = output.as_slice();
        for expected in [
            "session.update",
            "input_audio_buffer.append",
            "input_audio_buffer.commit",
        ] {
            let mut h = [0; 2];
            input.read_exact(&mut h).unwrap();
            assert_eq!(h[0], 129);
            assert_ne!(h[1] & 128, 0);
            let mut len = (h[1] & 127) as usize;
            if len == 126 {
                let mut n = [0; 2];
                input.read_exact(&mut n).unwrap();
                len = u16::from_be_bytes(n) as usize;
            }
            let mut key = [0; 4];
            input.read_exact(&mut key).unwrap();
            let mut bytes = vec![0; len];
            input.read_exact(&mut bytes).unwrap();
            for (b, k) in bytes.iter_mut().zip(key.iter().cycle()) {
                *b ^= k;
            }
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(text.starts_with(&format!("{{\"type\":\"{expected}\"")));
            if expected == "session.update" {
                assert_eq!(
                    text,
                    r#"{"type":"session.update","session":{"type":"transcription","audio":{"input":{"format":{"type":"audio/pcm","rate":24000},"transcription":{"model":"m"},"turn_detection":null}}}}"#
                );
            }
        }
        assert!(input.is_empty());
    }
    #[test]
    fn transcription_endpoint_and_address_policy() {
        for (url, stream, len, valid) in [
            (
                "http://h/realtime?intent=transcription",
                "stream\n",
                4802,
                false,
            ),
            ("https://h/realtime?intent=transcription", "", 4802, false),
            ("https://h/realtime", "stream\n", 4802, false),
            (
                "https://h/v1/realtime?intent=transcription",
                "stream\n",
                0,
                false,
            ),
            (
                "https://h/v1?x=/realtime?intent=transcription",
                "stream\n",
                4802,
                false,
            ),
            (
                "https://127.0.0.1/v1/realtime?intent=transcription",
                "stream\n",
                4802,
                true,
            ),
        ] {
            let request=format!("td-fetch 1\nmethod TRANSCRIBE\nurl {url}\nheader authorization: Bearer test\nlimit 1000\nredirects 0\n{stream}body {len}\n\nm\n{}", "x".repeat(4800));
            let read = super::super::read_request(&mut request.as_bytes());
            assert_eq!(read.is_ok(), valid);
            if let Ok(r) = read {
                let mut response = Vec::new();
                serve(
                    r,
                    Policy {
                        allow_loopback: false,
                        allow_private_loopback: false,
                    },
                    Duration::from_secs(1),
                    &mut response,
                )
                .unwrap();
                assert!(String::from_utf8(response)
                    .unwrap()
                    .contains("error refused:"));
            }
        }
    }

    #[test]
    fn a_full_transcript_can_arrive_one_character_at_a_time() {
        let mut data = Vec::new();
        let delta = format!(
            r#"{{"type":"conversation.item.input_audio_transcription.delta","event_id":"{}","delta":"a"}}"#,
            "x".repeat(96)
        );
        let done = format!(
            r#"{{"type":"conversation.item.input_audio_transcription.completed","transcript":"{}"}}"#,
            "a".repeat(2048)
        );
        for text in std::iter::repeat_n(&delta, 2048).chain([&done]) {
            data.extend_from_slice(&[129, 126]);
            data.extend_from_slice(&(text.len() as u16).to_be_bytes());
            data.extend_from_slice(text.as_bytes());
        }
        data.extend_from_slice(&[136, 0]);
        let mut out = Vec::new();
        forward(
            &mut BufReader::new(io::Cursor::new(data)),
            &mut out,
            td_fetch_protocol::protocol::MAX_TRANSCRIPTION_RESPONSE,
        )
        .unwrap();
        assert!(out.ends_with(format!("{done}end\n").as_bytes()));
    }

    #[test]
    fn transcription_stream_terminals() {
        for count in [MAX_EVENTS, MAX_EVENTS + 1] {
            let mut data = [129, 1, 65].repeat(count);
            data.extend_from_slice(&[136, 0]);
            let mut reader = BufReader::new(io::Cursor::new(data));
            let mut out = Vec::new();
            forward(&mut reader, &mut out, (MAX_EVENTS + 1) as u64).unwrap();
            let tail = if count == MAX_EVENTS {
                "end\n"
            } else {
                "error refused: too many transcription events\n"
            };
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "chunk 1\nA".repeat(MAX_EVENTS) + tail
            );
        }
        for (data, limit, expected) in [
            (
                vec![137, 0, 138, 0, 129, 1, 65, 136, 0],
                1,
                "chunk 1\nAend\n",
            ),
            (vec![129, 1, 65], 0, "error refused:"),
            (vec![1, 1, 65, 136, 0], 1, "error transport:"),
            ([138, 0].repeat(128), 1, "error transport:"),
        ] {
            let mut reader = BufReader::new(io::Cursor::new(data));
            let mut out = Vec::new();
            forward(&mut reader, &mut out, limit).unwrap();
            assert!(String::from_utf8(out).unwrap().starts_with(expected));
        }
    }
    #[test]
    fn transcription_event_bounds_fragmented_input() {
        let mut buf = [0; 4];
        let read = |data: Vec<u8>, buf: &mut [u8]| {
            event(&mut BufReader::new(io::Cursor::new(data)), buf).map(|s| s.map(|t| t.len()))
        };
        assert!(matches!(
            read(vec![1, 1, 123, 128, 1, 125], &mut buf),
            Ok(Some(2))
        ));
        assert_eq!(&buf[..2], b"{}");
        for bad in [
            vec![129, 129],
            vec![128, 0],
            vec![130, 0],
            vec![129, 1, 255],
            vec![129, 126, 0, 1, 65],
            vec![129, 5],
            vec![129, 127, 255, 255, 255, 255, 255, 255, 255, 255],
        ] {
            assert!(read(bad, &mut buf).is_err());
        }
        let mut minute = b"m\n".to_vec();
        minute.resize(2 + 60 * 48000, 0);
        assert!(clip(&minute).is_some());
        minute.extend([0, 0]);
        assert!(clip(&minute).is_none());
        assert!(clip(b"bad\"name\nx").is_none());
    }
}
