//! The forge image's td-admin SSH interface. Never retry a mutation here.
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub(super) const USAGE: &str = "\
td-infra admin [--apply] HOST status|logs [JOB]
td-infra admin [--apply] HOST update-from-source|rollback --no-reboot
td-infra admin [--apply] HOST reboot";

// A 64 KiB log tail can expand to three bytes per invalid UTF-8 byte.
const MAX_REPLY: usize = 3 * 65536;
const DEADLINE: Duration = Duration::from_secs(45);
const SSH: &[&str] = &[
    "-T",
    "-a",
    "-x",
    "-oBatchMode=yes",
    "-oIdentitiesOnly=yes",
    "-oPreferredAuthentications=publickey",
    "-oStrictHostKeyChecking=yes",
    "-oUpdateHostKeys=no",
    "-oClearAllForwardings=yes",
    "-oControlPath=none",
    "-oPermitLocalCommand=no",
    "-oProxyCommand=none",
    "-oRemoteCommand=none",
    "-oConnectTimeout=15",
];

pub(super) fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) fn ssh(host: &str, user: Option<&'static str>, words: &[&str]) -> Command {
    ssh_command(host, user, words, false)
}

fn ssh_command(host: &str, user: Option<&'static str>, words: &[&str], input: bool) -> Command {
    let mut command = Command::new("ssh");
    if !input {
        command.arg("-n");
    }
    command.args(SSH);
    if let Some(user) = user {
        command.args(["-l", user]);
    }
    command
        .arg("--")
        .arg(host)
        .args(words)
        .env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    command
}

fn job(text: &str) -> bool {
    !text.starts_with('0')
        && text.bytes().all(|b| b.is_ascii_digit())
        && text.parse::<u64>().is_ok()
}

fn valid_status(text: &str) -> bool {
    let Some((phase, details)) = text.strip_suffix('\n').and_then(|s| s.split_once('\n')) else {
        return false;
    };
    let reboot = |line| matches!(line, "reboot true" | "reboot false");
    let hash = |line: &str, prefix: &str, commit: bool| {
        line.strip_prefix(prefix).is_some_and(|s| {
            (s.len() == 64 || commit && s.len() == 40)
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    };
    match phase {
        "queued update" | "queued source-update" | "queued rollback" => reboot(details),
        "building" => details
            .split_once('\n')
            .is_some_and(|(rev, r)| hash(rev, "commit ", true) && reboot(r)),
        "installing" | "installed" | "rolling back" | "rolled back" | "reboot requested" => {
            let mut parts = details.split('\n');
            let (Some(a), Some(b), Some(r), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return false;
            };
            if !reboot(r) || phase == "reboot requested" && r != "reboot true" {
                return false;
            }
            let install = hash(a, "commit ", true) && hash(b, "deployment ", false);
            let rollback = hash(a, "current ", false) && hash(b, "previous ", false);
            match phase {
                "installing" | "installed" => install,
                "rolling back" | "rolled back" => rollback,
                _ => install || rollback,
            }
        }
        "fetching main" | "downloading signed release" | "verifying signed release" => {
            !details.is_empty() && !details.contains('\n')
        }
        "failed" | "not running after service restart" => !details.is_empty(),
        _ => false,
    }
}

struct Request<'a> {
    host: &'a str,
    words: &'a [&'a str],
}

impl<'a> Request<'a> {
    fn parse(args: &'a [&'a str]) -> io::Result<Self> {
        let (&host, words) = args.split_first().ok_or(io::ErrorKind::InvalidInput)?;
        if !valid_host(host) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match words {
            ["status" | "logs" | "reboot"] | ["update-from-source" | "rollback", "--no-reboot"] => {
            }
            ["status" | "logs", id] if job(id) => (),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
        Ok(Self { host, words })
    }

    fn plan(&self, out: &mut impl Write) -> io::Result<()> {
        // All fields are restricted to unescaped ASCII tokens at parse time.
        write!(
            out,
            r#"{{"mode":"plan","host":"{}","user":"td-admin","command":["#,
            self.host
        )?;
        for (i, word) in self.words.iter().enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            write!(out, r#""{word}""#)?;
        }
        out.write_all(b"]}\n")
    }

    fn ssh(&self) -> Command {
        ssh(self.host, Some("td-admin"), self.words)
    }

    fn reply(&self, bytes: &[u8]) -> bool {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return false;
        };
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return false;
        }
        let header = text
            .strip_prefix("job ")
            .and_then(|s| s.split_once(": "))
            .filter(|(id, _)| job(id));
        match self.words {
            ["logs", ..] => true,
            ["reboot"] => text == "Reboot requested.\n",
            ["status"] if text == "No update has been requested.\n" => true,
            ["status", ..] => header.is_some_and(|(id, rest)| {
                self.words.get(1).is_none_or(|expected| *expected == id) && valid_status(rest)
            }),
            // A busy server can answer with the active job's unrelated status.
            ["update-from-source", ..] => {
                matches!(header, Some((_, "queued source-update\nreboot false\n")))
            }
            ["rollback", ..] => matches!(header, Some((_, "queued rollback\nreboot false\n"))),
            _ => false,
        }
    }
}

fn remaining(start: Instant, limit: Duration) -> io::Result<Duration> {
    limit
        .checked_sub(start.elapsed())
        .filter(|d| !d.is_zero())
        .ok_or(io::ErrorKind::TimedOut.into())
}

/// `limit` is for the whole exchange from `start`, or without one for each
/// single wait.
pub(super) struct ReplyStream {
    socket: UnixStream,
    start: Option<Instant>,
    limit: Duration,
}

impl ReplyStream {
    fn left(&self) -> io::Result<Duration> {
        self.start
            .map_or(Ok(self.limit), |start| remaining(start, self.limit))
    }
}

impl Read for ReplyStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(Some(self.left()?))?;
        match self.socket.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::ErrorKind::TimedOut.into()),
            other => other,
        }
    }
}

impl Write for ReplyStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.set_write_timeout(Some(self.left()?))?;
        self.socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

fn wait_for_exit<T>(
    child: &mut Child,
    start: Instant,
    limit: Duration,
    reply: T,
) -> io::Result<(ExitStatus, T)> {
    // EOF alone cannot acknowledge a request. Require the SSH exit status too.
    loop {
        if let Some(status) = child.try_wait()? {
            remaining(start, limit)?;
            return Ok((status, reply));
        }
        std::thread::sleep(remaining(start, limit)?.min(Duration::from_millis(10)));
    }
}

pub(super) fn exchange(cmd: Command, limit: Duration, buf: &mut [u8]) -> io::Result<usize> {
    let (status, size) = exchange_with_input(cmd, Stdio::null(), limit, buf)?;
    status
        .success()
        .then_some(size)
        .ok_or(io::ErrorKind::ConnectionAborted.into())
}

pub(super) fn exchange_with_input(
    cmd: Command,
    input: Stdio,
    limit: Duration,
    buf: &mut [u8],
) -> io::Result<(ExitStatus, usize)> {
    streamed(cmd, input, limit, true, |stream| {
        let mut size = 0;
        loop {
            let space = buf
                .get_mut(size..)
                .filter(|s| !s.is_empty())
                .ok_or(io::ErrorKind::InvalidData)?;
            match stream.read(space) {
                Ok(0) => return Ok(size),
                Ok(n) => size += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    })
}

/// A transfer as long as its data takes, that ends when neither side has
/// moved a byte for `limit`.
pub(super) fn duplex<T>(
    host: &str,
    words: &[&str],
    limit: Duration,
    receive: impl FnOnce(&mut dyn Read, ReplyStream) -> io::Result<T>,
) -> io::Result<(ExitStatus, T)> {
    let (input, socket) = UnixStream::pair()?;
    streamed(
        ssh_command(host, None, words, true),
        Stdio::from(OwnedFd::from(input)),
        limit,
        false,
        |reader| {
            receive(
                reader,
                ReplyStream {
                    socket,
                    start: None,
                    limit,
                },
            )
        },
    )
}

fn streamed<T>(
    mut cmd: Command,
    input: Stdio,
    limit: Duration,
    whole: bool,
    receive: impl FnOnce(&mut ReplyStream) -> io::Result<T>,
) -> io::Result<(ExitStatus, T)> {
    let (reader, writer) = UnixStream::pair()?;
    let mut child = cmd
        .stdin(input)
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn()?;
    drop(cmd);
    let start = whole.then(Instant::now);
    let mut reply = ReplyStream {
        socket: reader,
        start,
        limit,
    };
    let result = receive(&mut reply)
        .and_then(|out| wait_for_exit(&mut child, start.unwrap_or_else(Instant::now), limit, out));
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub(super) fn run(args: &[&str], out: &mut impl Write) -> io::Result<()> {
    let apply = args.strip_prefix(&["--apply"]);
    let request = Request::parse(apply.unwrap_or(args))?;
    if apply.is_none() {
        return request.plan(out);
    }
    let mut buf = [0; MAX_REPLY + 1];
    let len = exchange(request.ssh(), DEADLINE, &mut buf)?;
    let bytes = buf
        .get(..len)
        .filter(|data| request.reply(data))
        .ok_or(io::ErrorKind::InvalidData)?;
    out.write_all(bytes)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn plan_uses_only_the_pinned_account_and_exact_words() {
        let mut out = Vec::new();
        run(&["my-server", "status", "7"], &mut out).unwrap();
        assert_eq!(out, b"{\"mode\":\"plan\",\"host\":\"my-server\",\"user\":\"td-admin\",\"command\":[\"status\",\"7\"]}\n");
        for words in [
            &["status"][..],
            &["logs"],
            &["logs", "1"],
            &["reboot"],
            &["update-from-source", "--no-reboot"],
            &["rollback", "--no-reboot"],
        ] {
            let mut args = vec!["code.example.invalid"];
            args.extend_from_slice(words);
            let cmd = Request::parse(&args).unwrap().ssh();
            assert_eq!(cmd.get_program(), "ssh");
            let argv = cmd
                .get_args()
                .filter_map(|s| s.to_str())
                .collect::<Vec<_>>();
            assert!(argv.contains(&"-oStrictHostKeyChecking=yes"));
            assert!(argv.contains(&"-oBatchMode=yes"));
            assert!(argv.ends_with(&[&["-l", "td-admin", "--"][..], &args].concat()));
        }
    }

    #[test]
    fn refuses_unknown_hosts_options_and_mutation_arguments() {
        for host in [
            "",
            "-v",
            "root@host",
            "host:22",
            "a;echo",
            "x\ny",
            "h\"ost",
            "a b",
            &"x".repeat(254),
        ] {
            assert!(Request::parse(&[host, "status"]).is_err());
        }
        for words in [
            &[][..],
            &["status", "0"],
            &["status", "01"],
            &["status", "-1"],
            &["logs", "+3"],
            &["logs", "18446744073709551616"],
            &["logs", "1\nreboot"],
            &["logs", "1", "2"],
            &["update"],
            &["update-from-source"],
            &["rollback"],
            &["rollback", "--reboot"],
            &["reboot", "--apply"],
            &["cancel"],
            &["serve"],
            &["status --apply"],
        ] {
            let mut args = vec!["machine"];
            args.extend_from_slice(words);
            assert!(Request::parse(&args).is_err());
        }
    }

    #[test]
    fn unrelated_or_old_responses_cannot_acknowledge_the_request() {
        let source = Request::parse(&["host", "update-from-source", "--no-reboot"]).unwrap();
        let rollback = Request::parse(&["host", "rollback", "--no-reboot"]).unwrap();
        let current = Request::parse(&["host", "status", "7"]).unwrap();
        let queued = b"job 7: queued source-update\nreboot false\n";
        assert!(source.reply(queued));
        assert!(current.reply(queued));
        assert!(!rollback.reply(queued));
        assert!(rollback.reply(b"job 1: queued rollback\nreboot false\n"));
        for text in [
            &b"job 7: queued source-update\nreboot true\n"[..],
            b"job 7: fetching main\n",
            b"job 7: queued update\nreboot false\n",
            b"job 7: queued source-update\nreboot false\nmore",
            b"job 0: queued source-update\nreboot false\n",
        ] {
            assert!(!source.reply(text));
        }
        assert!(current.reply(b"job 7: failed\nbuilding\n"));
        assert!(!current.reply(b"job 8: failed\nbuilding\n"));
        assert!(!current.reply(b"No update has been requested.\n"));
        assert!(!current.reply(b"job 7: incomplete"));
        assert!(Request::parse(&["host", "status"])
            .unwrap()
            .reply(b"No update has been requested.\n"));
        assert!(Request::parse(&["host", "reboot"])
            .unwrap()
            .reply(b"Reboot requested.\n"));
        let logs = Request::parse(&["host", "logs"]).unwrap();
        assert!(logs.reply(b""));
        assert!(logs.reply(b"partial line\n\tstill working"));
        assert!(!logs.reply(b"\x1b[32m"));
        assert!(!logs.reply(&[0xff]));
    }

    #[test]
    fn terminal_receipts_must_be_complete() {
        let status = Request::parse(&["host", "status"]).unwrap();
        let d = "a".repeat(64);
        let e = "b".repeat(64);
        for text in [
            format!(
                "job 1: installed\ncommit {}\ndeployment {d}\nreboot false\n",
                "c".repeat(40)
            ),
            format!("job 1: rolled back\ncurrent {d}\nprevious {e}\nreboot false\n"),
            format!("job 1: reboot requested\ncurrent {d}\nprevious {e}\nreboot true\n"),
        ] {
            assert!(status.reply(text.as_bytes()));
            for (cut, _) in text.match_indices('\n') {
                if cut + 1 < text.len() {
                    assert!(!status.reply(text.as_bytes().get(..=cut).unwrap()));
                }
            }
        }
        assert!(!status.reply(b"job 1: unknown\nfoo\n"));
    }

    #[test]
    fn reply_requires_success_exit_and_has_deadline_and_output_limit() {
        // Use this test binary as a local child, never a live ssh client.
        let child = |arg| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.arg(arg);
            cmd
        };
        let mut exited = child("--list").stdout(Stdio::null()).spawn().unwrap();
        assert!(exited.wait().unwrap().success());
        assert_eq!(
            wait_for_exit(&mut exited, Instant::now(), Duration::ZERO, 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let mut buf = [0; MAX_REPLY + 1];
        assert!(exchange(child("--list"), DEADLINE, &mut buf).unwrap() > 0);
        assert_eq!(
            exchange(child("--list"), DEADLINE, &mut [0; 1])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            exchange(child("--invalid-argument"), DEADLINE, &mut buf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(
            exchange(child("--list"), Duration::ZERO, &mut buf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn a_transfer_is_bounded_by_its_pauses_and_not_its_length() {
        let (socket, mut other) = UnixStream::pair().unwrap();
        let limit = Duration::from_millis(400);
        let mut whole = ReplyStream {
            socket: socket.try_clone().unwrap(),
            start: Some(Instant::now()),
            limit,
        };
        let mut paused = ReplyStream {
            socket,
            start: None,
            limit,
        };
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(100));
            other.write_all(b"x").unwrap();
            assert_eq!(paused.read(&mut [0; 1]).unwrap(), 1);
        }
        assert_eq!(
            paused.read(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        other.write_all(b"x").unwrap();
        assert_eq!(
            whole.read(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
