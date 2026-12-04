//! SSH carries two request/reply streams so a frame cannot monopolize the
//! writer. The installed helper relays validated requests to one local seat.
use crate::diagnostic;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetShared};
use td_desktop_protocol::{Reply, Request, MAX_REPLY, MAX_REQUEST};
use td_remote::{Hello, Inbox, Link, Options, Sender};

pub const DISPLAY: u32 = 1;
pub const CONTROL: u32 = 2;
const SOCKET: &str = "/run/td-compositor/1000/desktop";

pub fn options() -> Options {
    Options {
        hello: Hello {
            program: td_desktop_protocol::PROGRAM,
            version: td_desktop_protocol::VERSION,
        },
        streams: &[DISPLAY, CONTROL],
        max_message: MAX_REPLY,
        unread: 1,
    }
}

// td-remote uses one bound for sending and receiving. Enforce each
// direction's smaller bound before dispatch or copying into the local socket.
pub fn serve() -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let socket = td_fs::unix_connect_until(Path::new(SOCKET), deadline).map_err(diagnostic)?;
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(diagnostic)?;
    socket
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(diagnostic)?;
    let mut link = Link::over(io::stdin(), io::stdout(), options()).map_err(diagnostic)?;
    let budget = Budget::with_reservation_limit(4096, usize::MAX).map_err(|_| String::new())?;
    let socket = BudgetShared::new(&budget, Mutex::new(socket)).map_err(|_| String::new())?;
    let frames = link
        .take_inbox(DISPLAY)
        .ok_or_else(|| diagnostic("missing frame stream"))?;
    let control = link
        .take_inbox(CONTROL)
        .ok_or_else(|| diagnostic("missing input stream"))?;
    let sender = link.sender();
    let output = socket.try_clone().map_err(|_| String::new())?;
    let (done, ended) = std::sync::mpsc::sync_channel(2);
    let done = BudgetShared::new(&budget, done).map_err(|_| String::new())?;
    let display_done = done.try_clone().map_err(|_| String::new())?;
    std::thread::Builder::new()
        .spawn(move || {
            let _ = display_done.send(relay(frames, sender, DISPLAY, &output));
        })
        .map_err(diagnostic)?;
    let sender = link.sender();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = done.send(relay(control, sender, CONTROL, &socket));
        })
        .map_err(diagnostic)?;
    ended.recv().map_err(diagnostic)?
}

fn relay(
    inbox: Inbox,
    sender: Sender,
    channel: u32,
    socket: &BudgetShared<Mutex<UnixStream>>,
) -> Result<(), String> {
    loop {
        let bytes = inbox.recv().map_err(diagnostic)?;
        if bytes.len() > MAX_REQUEST {
            return Err(diagnostic("desktop request too large"));
        }
        let request = Request::decode(&bytes).map_err(diagnostic)?;
        if matches!(request, Request::Frame | Request::SizedFrame { .. }) != (channel == DISPLAY) {
            return Err(diagnostic("desktop request on the wrong stream"));
        }
        let reply = local_reply(socket, channel, &bytes)?;
        Reply::decode(&reply).map_err(diagnostic)?;
        sender.send(channel, &reply).map_err(diagnostic)?;
    }
}

fn local_reply(
    socket: &BudgetShared<Mutex<UnixStream>>,
    channel: u32,
    bytes: &[u8],
) -> Result<Vec<u8>, String> {
    let mut stream = socket
        .lock()
        .map_err(|_| diagnostic("desktop socket failed"))?;
    let length = u32::try_from(bytes.len()).map_err(diagnostic)?;
    stream
        .write_all(&length.to_be_bytes())
        .map_err(diagnostic)?;
    stream.write_all(bytes).map_err(diagnostic)?;
    let mut header = [0; 4];
    stream.read_exact(&mut header).map_err(diagnostic)?;
    let size = usize::try_from(u32::from_be_bytes(header)).map_err(diagnostic)?;
    let limit = if channel == DISPLAY {
        MAX_REPLY
    } else {
        1 + td_desktop_protocol::MAX_TEXT
    };
    if size == 0 || size > limit {
        return Err(diagnostic("invalid local reply size"));
    }
    let mut bytes = td_alloc::filled_vec(socket.budget(), size, 0u8).map_err(|_| String::new())?;
    stream.read_exact(&mut bytes).map_err(diagnostic)?;
    Ok(bytes)
}

pub fn encode(
    admission: &impl td_alloc::Reservations,
    request: Request<'_>,
) -> Result<Vec<u8>, String> {
    request
        .with_bytes(|fields| -> Result<_, td_alloc::Error> {
            let size = fields.iter().map(|field| field.len()).sum();
            let mut payload = Vec::new();
            td_alloc::reserve_vec_exact(admission, &mut payload, size)?;
            for field in fields {
                td_alloc::extend_from_slice_in(admission, &mut payload, field)?;
            }
            Ok(payload)
        })
        .map_err(|invalid| match request {
            Request::WriteText { .. } => diagnostic("clipboard exceeds 64 KiB"),
            _ => diagnostic(invalid),
        })?
        .map_err(|_| String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn local_reply_uses_the_session_budget_on_another_thread() {
        for attempts in [1, 2] {
            let budget = Budget::with_reservation_limit(4096, attempts).unwrap();
            let (local, mut peer) = UnixStream::pair().unwrap();
            let socket = BudgetShared::new(&budget, Mutex::new(local)).unwrap();
            peer.write_all(b"\0\0\0\x02ok").unwrap();
            let result = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        td_alloc::with_reservation_limit(0, || local_reply(&socket, CONTROL, b"x"))
                    })
                    .join()
                    .unwrap()
            });
            if attempts == 1 {
                assert_eq!(result, Err(String::new()));
            } else {
                assert_eq!(result.unwrap(), b"ok");
            }
            let mut request = [0; 5];
            peer.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"\0\0\0\x01x");
        }
    }

    #[test]
    fn encoding_a_request_needs_one_reservation() {
        let request = Request::WriteText {
            revision: 42,
            text: "hello",
        };
        assert_eq!(
            encode(&td_alloc::Alloc::new(0), request),
            Err(String::new())
        );
        let payload =
            td_alloc::with_reservation_limit(0, || encode(&td_alloc::Alloc::new(1), request));
        assert_eq!(payload.as_deref(), Ok(&b"\x08\0\0\0\0\0\0\0\x2ahello"[..]));
    }
}
