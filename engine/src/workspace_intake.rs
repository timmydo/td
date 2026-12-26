//! Shared client transport for root's workspace intake. A launch consumes
//! exactly its answer line; every following byte belongs to the workload.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

fn refused<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// Encode a launch command line, reserving room within the same wire limit for its trailer.
pub(crate) fn command_line(
    admission: &impl td_alloc::Reservations,
    fields: &[&str],
    argv: &[String],
    trailer_bytes: usize,
    limit: usize,
    too_long: &'static str,
) -> io::Result<String> {
    let mut bytes = fields.len().saturating_sub(1) + 1;
    for field in fields {
        bytes = bytes.saturating_add(field.len());
    }
    for word in argv {
        bytes = bytes
            .saturating_add(2)
            .saturating_add(word.len().saturating_mul(2));
    }
    bytes = bytes.saturating_add(trailer_bytes);
    if bytes > limit {
        return Err(io::Error::other(too_long));
    }
    let mut line = String::new();
    td_alloc::reserve_string_in(admission, &mut line, bytes).map_err(refused)?;
    let mut append =
        |part: &str| td_alloc::push_str_in(admission, &mut line, part).map_err(refused);
    for (index, field) in fields.iter().enumerate() {
        if index != 0 {
            append(" ")?;
        }
        append(field)?;
    }
    let digit = |n: u8| if n < 10 { b'0' + n } else { b'a' + (n - 10) };
    for word in argv {
        append(" x")?;
        for byte in word.bytes() {
            let pair = [digit(byte >> 4), digit(byte & 15)];
            append(std::str::from_utf8(&pair).map_err(io::Error::other)?)?;
        }
    }
    append("\n")?;
    Ok(line)
}

/// Where root's intake listens; the primary human alone may connect.
pub const SOCKET: &str = crate::workload_accounts::WORKSPACE_INTAKE;
/// Where root reports what happens after a launch's answer, and why one
/// that ended before its relay began did not start.
pub const LOG: &str = "/var/log/svc/workspace-intake.log";
/// The longest answer read: a listing of an account's every directory row
/// at the longest path.
const MAX_ANSWER: usize = 64 * 1024;
/// A launch's answer, `ok` or a refusal, read byte by byte so nothing of
/// the relay after it is taken.
const MAX_LINE: usize = 256;
/// How long root may take to answer: a launch prepares the account and
/// publishes its views; a deletion has the account empty its home.
pub(crate) const LAUNCH_PATIENCE: Duration = Duration::from_secs(120);
const ANSWER_PATIENCE: Duration = Duration::from_secs(600);
/// Root's refusals by their words: a creation over a sandbox that holds
/// files or grants, and a launch or grant change of a deleted one.
pub const EXISTS: &str = "exists";
pub const DELETED: &str = "deleted";
/// Before a refusal asking again cannot change: root's or the writer's
/// refusal of the request itself. Any other may pass.
const FINAL: &str = "final: ";

/// Before a deletion's refusal that came before the account began to empty
/// its home: every file is there. An answer without it, and none at all,
/// says files may be gone.
const UNTOUCHED: &str = "no file deleted: ";

/// The reason of a refused deletion that left every file, by root's own
/// word.
pub fn untouched(reason: &str) -> Option<&str> {
    reason.strip_prefix(UNTOUCHED)
}

/// The reason of a refusal that asking again cannot change, none for one
/// that may pass.
pub fn lasting(reason: &str) -> Option<&str> {
    untouched(reason).unwrap_or(reason).strip_prefix(FINAL)
}

/// A refusal's reason as the human reads it.
pub fn shown(reason: &str) -> &str {
    let reason = untouched(reason).unwrap_or(reason);
    reason.strip_prefix(FINAL).unwrap_or(reason)
}

/// An answer: `ok` and what follows it, or the reason root refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer<'a> {
    Ok(&'a str),
    Refused(&'a str),
}

pub fn accepted<'a>(
    admission: &impl td_alloc::Reservations,
    answer: Answer<'a>,
) -> io::Result<&'a str> {
    match answer {
        Answer::Ok(rest) => Ok(rest),
        Answer::Refused(reason) => Err(refusal(admission, reason)),
    }
}

pub(crate) fn refusal(admission: &impl td_alloc::Reservations, reason: &str) -> io::Error {
    match shown(reason) {
        DELETED => io::Error::other(IntakeError::Deleted),
        EXISTS => io::Error::other(IntakeError::Exists),
        other => td_alloc::string_in(admission, other)
            .map_or_else(|_| io::ErrorKind::Other.into(), io::Error::other),
    }
}

/// Known intake diagnostics need no owned text.
#[derive(Debug)]
enum IntakeError {
    Closed,
    Deleted,
    Exists,
}

impl std::fmt::Display for IntakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(
                f,
                "root's workspace intake closed without an answer; {LOG} says why"
            ),
            Self::Deleted => f.write_str(DELETED),
            Self::Exists => f.write_str(EXISTS),
        }
    }
}

impl std::error::Error for IntakeError {}

/// Root's intake as td-sandbox asks it, or a stand-in in the tests.
pub trait Intake {
    /// One request that root answers whole and closes.
    fn ask_into<'a>(
        &self,
        admission: &impl td_alloc::Reservations,
        line: &str,
        answer: &'a mut Vec<u8>,
    ) -> io::Result<Answer<'a>>;
}

/// Send a name-only sandbox or workspace slot request from fixed storage.
pub fn query_name<'a>(
    admission: &impl td_alloc::Reservations,
    intake: &impl Intake,
    verb: &str,
    name: &str,
    reply: &'a mut Vec<u8>,
) -> io::Result<Answer<'a>> {
    let mut buffer = [0; "workspace delete \n".len() + crate::workload_accounts::MAX_NAME_BYTES];
    let mut line = io::Cursor::new(buffer.as_mut_slice());
    writeln!(line, "{verb} {name}")?;
    let len = line.position() as usize;
    let bytes = buffer.get(..len).ok_or(io::ErrorKind::InvalidData)?;
    intake.ask_into(
        admission,
        std::str::from_utf8(bytes).map_err(io::Error::other)?,
        reply,
    )
}

/// The intake at a socket path.
pub struct Root<'a, const MAX_REQUEST: usize> {
    pub socket: &'a Path,
    /// How long a connection may wait for the socket to appear: at boot,
    /// the intake's service may still be binding it.
    pub patience: Duration,
}

impl<const MAX_REQUEST: usize> Root<'_, MAX_REQUEST> {
    pub fn new() -> Self {
        Self {
            socket: Path::new(SOCKET),
            patience: Duration::ZERO,
        }
    }

    fn connect(&self, admission: &impl td_alloc::Reservations) -> io::Result<UnixStream> {
        let deadline = Instant::now() + self.patience;
        loop {
            match td_fs::unix_connect_until(self.socket, Instant::now() + Duration::from_secs(2)) {
                Ok(stream) => return Ok(stream),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => {
                    return Err(
                        match td_alloc::format_in(
                            admission,
                            format_args!(
                                "root's workspace intake at {} cannot be reached ({e}); \
                         workloads need td's workspace-intake service",
                                self.socket.display()
                            ),
                        ) {
                            Ok(message) => io::Error::new(e.kind(), message),
                            Err(_) => e,
                        },
                    );
                }
            }
        }
    }

    /// Sends a launch request and reads its one answer line: on `ok` the
    /// connection, which is now the relay's.
    pub fn launch(
        &self,
        admission: &impl td_alloc::Reservations,
        line: &str,
    ) -> io::Result<UnixStream> {
        let mut stream = self.connect(admission)?;
        send::<MAX_REQUEST>(&mut stream, line)?;
        let deadline = Instant::now() + LAUNCH_PATIENCE;
        let mut answer = [0; MAX_LINE];
        let mut used = 0;
        loop {
            let byte = answer.get_mut(used).ok_or_else(amiss)?;
            stream.set_read_timeout(Some(remaining(deadline)?))?;
            match stream.read(std::slice::from_mut(byte)) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        IntakeError::Closed,
                    ))
                }
                Ok(_) => {
                    used += 1;
                    if *byte == b'\n' {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        stream.set_read_timeout(None)?;
        match fields(answer.get(..used).ok_or_else(amiss)?)? {
            Answer::Ok("") => Ok(stream),
            Answer::Ok(_) => Err(amiss()),
            Answer::Refused(reason) => Err(refusal(admission, reason)),
        }
    }
}

/// Admit capacity for a complete query reply and its oversize sentinel.
pub(crate) fn reserve_reply(
    admission: &impl td_alloc::Reservations,
    answer: &mut Vec<u8>,
) -> io::Result<()> {
    let additional = (MAX_ANSWER + 1).saturating_sub(answer.len());
    td_alloc::reserve_vec_exact(admission, answer, additional).map_err(refused)
}

fn send<const MAX_REQUEST: usize>(stream: &mut UnixStream, line: &str) -> io::Result<()> {
    if line.len() > MAX_REQUEST || !line.ends_with('\n') {
        return Err(io::Error::other(
            "the request is too long for root's intake",
        ));
    }
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(line.as_bytes())?;
    stream.set_write_timeout(None)
}

impl<const MAX_REQUEST: usize> Intake for Root<'_, MAX_REQUEST> {
    /// Read a whole reply into reusable storage. Borrow only a validated reply.
    fn ask_into<'a>(
        &self,
        admission: &impl td_alloc::Reservations,
        line: &str,
        answer: &'a mut Vec<u8>,
    ) -> io::Result<Answer<'a>> {
        reserve_reply(admission, answer)?;
        let mut stream = self.connect(admission)?;
        send::<MAX_REQUEST>(&mut stream, line)?;
        answer.clear();
        let deadline = Instant::now() + ANSWER_PATIENCE;
        let mut chunk = [0u8; 4096];
        while answer.len() <= MAX_ANSWER {
            stream.set_read_timeout(Some(remaining(deadline)?))?;
            let bound = chunk.len().min(MAX_ANSWER + 1 - answer.len());
            let buffer = chunk
                .get_mut(..bound)
                .ok_or_else(|| io::Error::other("answer bound"))?;
            match stream.read(buffer) {
                Ok(0) => break,
                Ok(n) => td_alloc::extend_from_slice_in(
                    admission,
                    answer,
                    buffer
                        .get(..n)
                        .ok_or_else(|| io::Error::other("answer read"))?,
                )
                .map_err(refused)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if answer.len() > MAX_ANSWER {
            return Err(io::Error::other(
                "root's workspace intake answered too much",
            ));
        }
        fields(answer)
    }
}

fn amiss() -> io::Error {
    io::Error::other("root's workspace intake answered amiss")
}

pub(crate) fn fields(answer: &[u8]) -> io::Result<Answer<'_>> {
    let text = std::str::from_utf8(answer).map_err(|_| amiss())?;
    if let Some(reason) = text
        .strip_prefix("refused ")
        .and_then(|rest| rest.strip_suffix('\n'))
    {
        if reason.is_empty() || reason.contains('\n') {
            return Err(amiss());
        }
        return Ok(Answer::Refused(reason));
    }
    match text.strip_prefix("ok") {
        Some("\n") => Ok(Answer::Ok("")),
        Some(rest) => match rest.strip_prefix(' ').filter(|rest| rest.ends_with('\n')) {
            Some(rest) => Ok(Answer::Ok(rest)),
            None => Err(amiss()),
        },
        None => Err(amiss()),
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn refused_query_capacity_preserves_the_buffer_and_never_connects() -> io::Result<()> {
        let dir = td_fs::TempDir::new("workspace-query-refusal")?;
        let socket = dir.join("socket");
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let root = Root::<8192> {
            socket: &socket,
            patience: Duration::ZERO,
        };
        let mut storage = b"previous reply".to_vec();
        assert_eq!(
            root.ask_into(&td_alloc::Alloc::new(0), "x\n", &mut storage)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::OutOfMemory)
        );
        assert_eq!(storage, b"previous reply");
        assert_eq!(
            listener.accept().err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        Ok(())
    }

    #[test]
    fn query_reuses_storage_and_checks_the_byte_after_the_bound() -> io::Result<()> {
        let dir = td_fs::TempDir::new("workspace-query")?;
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path)?;
        let root = Root::<8192> {
            socket: &path,
            patience: Duration::ZERO,
        };
        let server = std::thread::spawn(move || -> io::Result<()> {
            for len in [MAX_ANSWER, MAX_ANSWER + 1, 3] {
                let (mut stream, _) = listener.accept()?;
                let mut request = [0; 2];
                stream.read_exact(&mut request)?;
                assert_eq!(&request, b"x\n");
                let mut answer = b"ok".to_vec();
                if len > 3 {
                    answer.push(b' ');
                    answer.resize(len - 1, b'x');
                }
                answer.push(b'\n');
                stream.write_all(&answer)?;
            }
            Ok(())
        });
        let once = td_alloc::Alloc::new(1);
        let mut storage = Vec::new();
        (|| -> io::Result<()> {
            let Answer::Ok(rest) = root.ask_into(&once, "x\n", &mut storage)? else {
                return Err(amiss());
            };
            assert_eq!(rest.len(), MAX_ANSWER - 3);
            let error = root
                .ask_into(&once, "x\n", &mut storage)
                .err()
                .ok_or_else(amiss)?;
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(
                error.to_string(),
                "root's workspace intake answered too much"
            );
            assert_eq!(root.ask_into(&once, "x\n", &mut storage)?, Answer::Ok(""));
            Ok(())
        })()?;
        server
            .join()
            .map_err(|_| io::Error::other("query server panicked"))?
    }

    #[test]
    fn launch_refuses_malformed_long_and_missing_answers() -> io::Result<()> {
        let dir = td_fs::TempDir::new("workspace-transport")?;
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path)?;
        let root = Root::<8192> {
            socket: &path,
            patience: Duration::ZERO,
        };
        let server = std::thread::spawn(move || -> io::Result<()> {
            for answer in [
                b"ok extra\n".to_vec(),
                vec![b'a'; MAX_LINE],
                b"ok \xff\n".to_vec(),
                vec![],
                b"refused final: bad plan\n".to_vec(),
                format!("refused {}\n", "a".repeat(MAX_LINE - "refused \n".len())).into_bytes(),
                b"refused final: bad plan\n".to_vec(),
                b"refused final: deleted\n".to_vec(),
                b"refused exists\n".to_vec(),
                b"ok\nA".to_vec(),
            ] {
                let (mut stream, _) = listener.accept()?;
                let mut request = [0; 2];
                stream.read_exact(&mut request)?;
                assert_eq!(&request, b"x\n");
                stream.write_all(&answer)?;
            }
            Ok(())
        });
        let admission = td_alloc::Alloc::UNLIMITED;
        for _ in 0..3 {
            assert!(root.launch(&admission, "x\n").is_err());
        }
        let missing = root
            .launch(&td_alloc::Alloc::new(0), "x\n")
            .err()
            .ok_or_else(|| io::Error::other("accepted EOF"))?;
        assert_eq!(missing.kind(), io::ErrorKind::UnexpectedEof);
        assert!(missing.to_string().contains(LOG));
        let refused = root
            .launch(&admission, "x\n")
            .err()
            .ok_or_else(|| io::Error::other("accepted refusal"))?;
        assert_eq!(refused.to_string(), "bad plan");
        (|| -> io::Result<()> {
            let zero = td_alloc::Alloc::new(0);
            let full = root
                .launch(&td_alloc::Alloc::new(1), "x\n")
                .err()
                .ok_or_else(amiss)?;
            assert_eq!(full.to_string(), "a".repeat(MAX_LINE - "refused \n".len()));
            let refused = root.launch(&zero, "x\n").err().ok_or_else(amiss)?;
            assert_eq!(refused.kind(), io::ErrorKind::Other);
            assert!(refused.get_ref().is_none());
            for reason in [DELETED, EXISTS] {
                assert_eq!(
                    root.launch(&zero, "x\n")
                        .err()
                        .ok_or_else(amiss)?
                        .to_string(),
                    reason
                );
            }
            let mut first = [0];
            root.launch(&zero, "x\n")?.read_exact(&mut first)?;
            assert_eq!(first, *b"A");
            Ok(())
        })()?;
        server
            .join()
            .map_err(|_| io::Error::other("server panicked"))??;
        let absent = dir.join("absent");
        let missing = Root::<8192> {
            socket: &absent,
            patience: Duration::ZERO,
        }
        .launch(&td_alloc::Alloc::new(0), "x\n")
        .err()
        .ok_or_else(amiss)?;
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(missing.raw_os_error().is_some());
        Ok(())
    }

    #[test]
    fn known_refusals_survive_an_exhausted_reply_allowance() -> io::Result<()> {
        let denied = td_alloc::Alloc::new(0);
        for (wire, expected) in [
            ("deleted", DELETED),
            ("final: exists", EXISTS),
            ("no file deleted: final: exists", EXISTS),
        ] {
            let error = accepted(&denied, Answer::Refused(wire))
                .err()
                .ok_or_else(amiss)?;
            assert_eq!(error.to_string(), expected);
        }
        let error = accepted(&denied, Answer::Refused("unknown"))
            .err()
            .ok_or_else(amiss)?;
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.get_ref().is_none());
        Ok(())
    }

    #[test]
    fn answer_storage_and_request_sizes_are_bounded() -> io::Result<()> {
        let dir = td_fs::TempDir::new("workspace-answer")?;
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path)?;
        let root = Root::<8192> {
            socket: &path,
            patience: Duration::ZERO,
        };
        let server = std::thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut request = [0; 2];
            stream.read_exact(&mut request)?;
            stream.write_all(&vec![b'x'; MAX_ANSWER + 1])
        });
        assert!(root
            .ask_into(&td_alloc::Alloc::new(1), "x\n", &mut Vec::new())
            .is_err());
        server
            .join()
            .map_err(|_| io::Error::other("server panicked"))??;
        let (mut a, mut b) = UnixStream::pair()?;
        assert!(send::<2>(&mut a, "abc\n").is_err());
        assert!(send::<2>(&mut a, "xx").is_err());
        send::<2>(&mut a, "x\n")?;
        let mut got = [0; 2];
        b.read_exact(&mut got)?;
        assert_eq!(&got, b"x\n");
        assert!(remaining(Instant::now()).is_err());
        Ok(())
    }
}
