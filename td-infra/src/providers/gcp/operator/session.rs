//! Foreground operator. Only typed local commands cross the private socket.
//! Each request re-locks the context and runs the ordinary operator path.
use super::{bootstrap, cleanup, context, dispatch, google, Credentials, Profile, Result, Task};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use td_json::arena::Token;

const TTL: Duration = Duration::from_secs(45 * 60);
const EXPIRED: &str = "operator session expired";
const UNAVAILABLE: &str = "private operator session unavailable";
const UNKNOWN: &str = "operator reply incomplete, inspect state before retry";
const DENIED: &str = "invalid or unauthorized operator request";
const CHANGED: &str = "operator context changed";
const OUTPUT: &str = "operator output failed";

pub(super) struct Lifetime {
    start: Instant,
    wall: SystemTime,
}

impl Lifetime {
    pub(super) fn remaining(&self) -> Result<Duration> {
        // Wall time includes suspend on Linux. Never extend the lease on rollback.
        let elapsed = self
            .start
            .elapsed()
            .max(self.wall.elapsed().map_err(|_| EXPIRED)?);
        TTL.checked_sub(elapsed)
            .filter(|v| !v.is_zero())
            .ok_or(EXPIRED)
    }
}

struct Bound<'a> {
    path: &'a Path,
    id: (u64, u64),
}

fn socket_id(path: &Path) -> Result<(u64, u64)> {
    let m = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
    if !m.file_type().is_socket()
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o600
        || m.uid() != fs::metadata("/proc/self").map_err(|_| UNAVAILABLE)?.uid()
    {
        return Err(UNAVAILABLE);
    }
    Ok((m.dev(), m.ino()))
}

impl Drop for Bound<'_> {
    fn drop(&mut self) {
        if socket_id(self.path) == Ok(self.id) {
            let _ = fs::remove_file(self.path);
        }
    }
}

fn listen(path: &Path) -> Result<(UnixListener, Bound<'_>)> {
    // The caller holds the independent session-directory lock.
    if path.try_exists().map_err(|_| UNAVAILABLE)? {
        socket_id(path)?;
        fs::remove_file(path).map_err(|_| UNAVAILABLE)?;
    }
    let listener = UnixListener::bind(path).map_err(|_| UNAVAILABLE)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| UNAVAILABLE)?;
    let bound = Bound {
        path,
        id: socket_id(path)?,
    };
    listener.set_nonblocking(true).map_err(|_| UNAVAILABLE)?;
    Ok((listener, bound))
}

fn receive<'a>(stream: &mut UnixStream, buf: &'a mut [u8], limit: Duration) -> Result<&'a [u8]> {
    let start = Instant::now();
    let mut n = 0;
    loop {
        let wait = limit.checked_sub(start.elapsed()).ok_or(UNKNOWN)?;
        stream.set_read_timeout(Some(wait)).map_err(|_| UNKNOWN)?;
        let rest = buf.get_mut(n..).filter(|b| !b.is_empty()).ok_or(UNKNOWN)?;
        let k = stream.read(rest).map_err(|_| UNKNOWN)?;
        if k == 0 {
            return buf.get(..n).ok_or(UNKNOWN);
        }
        n += k;
    }
}

fn request(path: &Path, digest: &[u8; 32], words: &[&str], out: &mut impl Write) -> Result<()> {
    let (action, arg) = match words {
        ["operator-logout"] => ("logout", ""),
        ["operator-status"] => ("status", ""),
        ["inventory", "forge", "--session"] => ("inventory", ""),
        ["apply", "forge", "teardown", "--session", id] => ("teardown ", *id),
        ["apply", "bootstrap", "--session", user] => ("bootstrap ", *user),
        _ => return Err(DENIED),
    };
    if arg.len() > 254 {
        return Err(DENIED);
    }
    socket_id(path)?;
    let mut stream = UnixStream::connect(path).map_err(|_| UNAVAILABLE)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|_| UNAVAILABLE)?;
    stream
        .write_all(digest)
        .and_then(|()| write!(stream, "{action}{arg}\0"))
        .and_then(|()| stream.shutdown(Shutdown::Write))
        .map_err(|_| UNKNOWN)?;
    let mut buf = [0; 8192];
    let reply = receive(&mut stream, &mut buf, TTL + Duration::from_secs(110))?;
    // No partial inventory can authorize a later teardown.
    match reply.split_last() {
        Some((0, body)) if body.ends_with(b"\n") => out.write_all(body).map_err(|_| OUTPUT),
        Some((1, error)) => {
            if let Ok(msg) = std::str::from_utf8(error) {
                eprintln!("td-infra: {msg}");
            }
            Err("operator command failed")
        }
        _ => Err(UNKNOWN),
    }
}

struct Session<'a> {
    dir: &'a str,
    digest: [u8; 32],
    user: Option<&'a str>,
    helper: &'a str,
    access: &'a str,
    clock: Lifetime,
}

impl Session<'_> {
    fn execute(&self, request: &[u8], out: &mut impl Write) -> Result<bool> {
        let remaining = self.clock.remaining()?;
        let (digest, command) = request
            .strip_suffix(&[0])
            .and_then(|r| r.split_at_checked(32))
            .ok_or(DENIED)?;
        let command = std::str::from_utf8(command).map_err(|_| DENIED)?;
        if command == "logout" {
            writeln!(out, r#"{{"operator":false}}"#).map_err(|_| OUTPUT)?;
            return Ok(true);
        }
        if digest != self.digest {
            return Err(CHANGED);
        }
        let _guard = context::directory(self.dir, !matches!(command, "inventory" | "status"))?;
        let mut raw = [0; 4096];
        let mut tokens = [Token::EMPTY; 64];
        let (deployment, current) = context::load(self.dir, &mut raw, &mut tokens)?;
        let p = deployment.forge()?;
        if current != self.digest {
            return Err(CHANGED);
        }
        let task = match command {
            "status" => {
                writeln!(
                    out,
                    r#"{{"operator":true,"project":"{}","remaining_seconds":{}}}"#,
                    p.project(),
                    remaining.as_secs()
                )
                .map_err(|_| OUTPUT)?;
                return Ok(false);
            }
            "inventory" => Task::Cleanup(None),
            _ => match command.split_once(' ') {
                Some(("teardown", id)) => Task::Cleanup(Some(id)),
                Some(("bootstrap", user)) if self.user == Some(user) => Task::Bootstrap(user),
                _ => return Err(DENIED),
            },
        };
        if let Task::Cleanup(confirm) = task {
            cleanup::allowed(&p, confirm)?;
        }
        dispatch(
            &p,
            task,
            Some(Credentials {
                helper: self.helper,
                access: self.access,
                limit: Some(&self.clock),
            }),
            out,
        )?;
        Ok(false)
    }

    fn handle(&self, mut stream: UnixStream) -> bool {
        let mut buf = [0; 320];
        let mut reply = [0; 8192];
        let mut output = io::Cursor::new(&mut reply[..]);
        let result = receive(&mut stream, &mut buf, Duration::from_secs(3))
            .and_then(|r| self.execute(r, &mut output));
        if stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .is_ok()
        {
            match result {
                Ok(_) => {
                    if let Some(data) = output.get_ref().get(..output.position() as usize) {
                        let _ = stream.write_all(data).and_then(|()| stream.write_all(&[0]));
                    }
                }
                Err(e) => {
                    let _ = stream
                        .write_all(e.as_bytes())
                        .and_then(|()| stream.write_all(&[1]));
                }
            }
        }
        result == Ok(true)
    }
}
fn directory(dir: &str, start: bool) -> Result<File> {
    let mut folder = [0; 4096];
    let folder = Path::new(context::path(dir, ".operator", &mut folder)?);
    if start {
        td_fs::private_dir(folder).map_err(|_| UNAVAILABLE)?;
    }
    td_fs::check_private_dir(folder).map_err(|_| UNAVAILABLE)?;
    File::open(folder).map_err(|_| UNAVAILABLE)
}

fn socket<'a>(endpoint: &File, name: &'a mut [u8]) -> Result<&'a Path> {
    // Use the pinned private directory even for long registry paths.

    Ok(Path::new(
        td_alloc::format_into(
            name,
            format_args!("/proc/self/fd/{}/session", endpoint.as_raw_fd()),
        )
        .map_err(|_| UNAVAILABLE)?,
    ))
}

pub(crate) fn logout(dir: &str, out: &mut impl Write) -> Result<()> {
    let endpoint = directory(dir, false)?;
    request(
        socket(&endpoint, &mut [0; 64])?,
        &[0; 32],
        &["operator-logout"],
        out,
    )
}

pub(crate) fn run(
    dir: &str,
    lock: td_fs::HeldLock,
    p: &Profile<'_>,
    digest: [u8; 32],
    words: &[&str],
    browser: crate::signin::Browser,
    out: &mut impl Write,
) -> Result<()> {
    let start = matches!(words.first(), Some(&"operator-session"));
    let endpoint = directory(dir, start)?;
    let mut name = [0; 64];
    let path = socket(&endpoint, &mut name)?;
    drop(lock);
    if !start {
        return request(path, &digest, words, out);
    }
    let (client, user) = match words {
        [_, file] => {
            cleanup::allowed(p, None)?;
            (*file, None)
        }
        [_, file, "--bootstrap", user] => {
            bootstrap::check(p, user)?;
            (*file, Some(*user))
        }
        _ => return Err(DENIED),
    };
    endpoint
        .try_lock()
        .map_err(|_| "operator session already running")?;
    let _endpoint = td_fs::HeldLock::new(endpoint);
    let mut net = [0; 4096];
    let helper = context::helper(&mut net)?;
    google::with_operator(helper, client, p.project(), browser, |access| {
        let session = Session {
            dir,
            digest,
            user,
            helper,
            access,
            clock: Lifetime {
                start: Instant::now(),
                wall: SystemTime::now(),
            },
        };
        let (listener, _bound) = listen(path)?;
        writeln!(
            out,
            r#"{{"operator":true,"project":"{}","lifetime_seconds":{}}}"#,
            p.project(),
            TTL.as_secs()
        )
        .and_then(|()| out.flush())
        .map_err(|_| OUTPUT)?;
        while let Ok(left) = session.clock.remaining() {
            match listener.accept() {
                Ok((stream, _)) => {
                    if session.handle(stream) {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(left.min(Duration::from_millis(100)))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(UNAVAILABLE),
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_or_wall_time_can_end_a_session() {
        let start = Instant::now();
        let wall = SystemTime::now();
        assert!(Lifetime { start, wall }.remaining().is_ok());
        for clock in [
            Lifetime {
                start: start - TTL,
                wall,
            },
            Lifetime {
                start,
                wall: wall - TTL,
            },
            Lifetime {
                start,
                wall: wall + TTL,
            },
        ] {
            assert_eq!(clock.remaining(), Err(EXPIRED));
        }
    }
}
