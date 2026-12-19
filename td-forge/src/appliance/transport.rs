//! One fixed receive-pack peer per socket. Only the publisher opens keys.
//! Frame stdout so a failed peer or broken socket never looks like clean EOF.
use super::{invalid, success};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use td_alloc::format_into;

const LIMIT: Duration = Duration::from_secs(600);

struct Peer {
    socket: &'static str,
    public: &'static str,
    config: &'static str,
    key: &'static str,
    bare: &'static str,
}

fn peer(name: &str) -> io::Result<Peer> {
    match name {
        "primary" => Ok(Peer {
            socket: "/run/td-publish/primary",
            public: "/run/td-publish/primary.pub",
            config: "/var/lib/td/forge-primary",
            key: "primary",
            bare: "primary.git",
        }),
        "backup" => Ok(Peer {
            socket: "/run/td-publish/backup",
            public: "/run/td-publish/backup.pub",
            config: "/var/lib/td/forge-backup",
            key: "backup",
            bare: "backup.git",
        }),
        _ => Err(invalid()),
    }
}

pub(super) fn listening(name: &str) -> bool {
    peer(name)
        .and_then(|p| fs::symlink_metadata(p.socket))
        .is_ok_and(|m| m.file_type().is_socket() && m.permissions().mode() & 0o060 == 0o060)
}

pub(super) fn public_files(name: &str) -> io::Result<(&'static str, &'static str)> {
    let p = peer(name)?;
    Ok((p.config, p.public))
}

pub(super) fn public_key(name: &str) -> io::Result<()> {
    io::copy(
        &mut File::open(peer(name)?.public)?,
        &mut io::stdout().lock(),
    )?;
    Ok(())
}

fn receive(mut stream: UnixStream, mut out: impl Write) -> io::Result<()> {
    let mut buf = [0; 16384];
    loop {
        let mut len = [0; 2];
        stream.read_exact(&mut len)?;
        let n = usize::from(u16::from_be_bytes(len));
        if n == 0 {
            return Ok(());
        }
        let bytes = buf.get_mut(..n).ok_or_else(invalid)?;
        stream.read_exact(bytes)?;
        out.write_all(bytes)?;
        out.flush()?;
    }
}

pub(super) fn connect(name: &str) -> io::Result<()> {
    let stream = UnixStream::connect(peer(name)?.socket)?;
    stream.set_read_timeout(Some(LIMIT))?;
    let mut writer = stream.try_clone()?;
    let input = thread::Builder::new().spawn(move || {
        let result = io::copy(&mut io::stdin().lock(), &mut writer);
        writer.shutdown(Shutdown::Write)?;
        result
    })?;
    receive(stream, io::stdout().lock())?;
    thread::JoinHandle::join(input).map_err(|_| invalid())??;
    Ok(())
}

fn timed(
    start: Instant,
    timeout: Duration,
    mut transfer: impl FnMut(Duration) -> io::Result<usize>,
) -> io::Result<usize> {
    loop {
        let left = timeout
            .checked_sub(start.elapsed())
            .filter(|d| !d.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        match transfer(left) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn exchange(mut stream: UnixStream, cmd: &mut Command, timeout: Duration) -> io::Result<()> {
    // Socket timeouts bound the relay even if a helper inherits stdout.
    let (mut output, writer) = UnixStream::pair()?;
    let spawned = cmd
        .stdin(Stdio::from(OwnedFd::from(stream.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .spawn();
    // Command retains its Stdio even on spawn failure.
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    let mut child = spawned?;
    let start = Instant::now();
    let result = (|| {
        let mut send = |mut part: &[u8]| -> io::Result<()> {
            while !part.is_empty() {
                let n = timed(start, timeout, |left| {
                    stream.set_write_timeout(Some(left))?;
                    stream.write(part)
                })?;
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                part = part.get(n..).ok_or_else(invalid)?;
            }
            Ok(())
        };
        let mut buf = [0; 16386];
        loop {
            let (header, data) = buf.split_at_mut(2);
            let n = timed(start, timeout, |left| {
                output.set_read_timeout(Some(left))?;
                output.read(data)
            })?;
            if n == 0 {
                break;
            }
            header.copy_from_slice(&(n as u16).to_be_bytes());
            send(buf.get(..n + 2).ok_or_else(invalid)?)?;
        }
        while child.try_wait()?.is_none() {
            let left = timeout
                .checked_sub(start.elapsed())
                .ok_or(io::ErrorKind::TimedOut)?;
            thread::sleep(left.min(Duration::from_millis(10)));
        }
        if !child.wait()?.success() {
            return Err(invalid());
        }
        send(&[0, 0])
    })();
    if result.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn target(config: &str) -> io::Result<(&str, &str)> {
    let (host, repo) = config.split_once(' ').ok_or_else(invalid)?;
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    let name = |s: &str| s.starts_with(|c: char| c.is_ascii_alphanumeric()) && s.bytes().all(safe);
    if !host
        .split_once('@')
        .map_or_else(|| name(host), |(user, host)| name(user) && name(host))
        || repo.is_empty()
        || repo.starts_with('-')
        || !repo.bytes().all(|b| safe(b) || b == b'/')
    {
        return Err(invalid());
    }
    Ok((host, repo))
}

fn command(p: &Peer, config: &str) -> io::Result<Command> {
    if let Some(format @ ("sha1" | "sha256")) = config.strip_prefix("local ") {
        if !Path::new(p.bare).try_exists()? {
            success(Command::new("/bin/git").args([
                "init",
                "--bare",
                "-b",
                "main",
                "--object-format",
                format,
                p.bare,
            ]))?;
        }
        let mut git = Command::new("/bin/git");
        git.args(["receive-pack", p.bare]);
        return Ok(git);
    }
    let (host, repo) = target(config)?;
    if !Path::new(p.key).try_exists()? {
        success(
            Command::new("/bin/ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", p.key, "-f", p.key]),
        )?;
    }
    let mut buf = [0; 2048];
    let public = format_into(&mut buf, format_args!("{}.pub", p.key)).map_err(|_| invalid())?;
    let data = td_fs::read_bounded(Path::new(public), 2048)?;
    td_fs::replace(Path::new(p.public), &data, 0o640)?;
    let mut ssh = Command::new("/bin/ssh");
    ssh.args([
        "-F",
        "/dev/null",
        "-T",
        "-i",
        p.key,
        "-oBatchMode=yes",
        "-oIdentitiesOnly=yes",
        "-oStrictHostKeyChecking=yes",
        "-oGlobalKnownHostsFile=none",
        "-oUserKnownHostsFile=/var/lib/td/forge-hosts",
        host,
        format_into(&mut buf, format_args!("git-receive-pack '{repo}'")).map_err(|_| invalid())?,
    ]);
    Ok(ssh)
}

pub(super) fn serve(name: &str) -> io::Result<()> {
    let p = peer(name)?;
    std::env::set_current_dir("/var/home/td-publish")?;
    let config = td_fs::read_bounded(Path::new(p.config), 1024)?;
    let config = std::str::from_utf8(&config)
        .map_err(|_| invalid())?
        .trim_end();
    let mut cmd = command(&p, config)?;
    if Path::new(p.socket).try_exists()? {
        fs::remove_file(p.socket)?
    }
    let listener = UnixListener::bind(p.socket)?;
    fs::set_permissions(p.socket, Permissions::from_mode(0o660))?;
    for stream in listener.incoming() {
        if let Err(error) = exchange(stream?, &mut cmd, LIMIT) {
            let _ = writeln!(io::stderr().lock(), "{name} receive-pack failed ({error})");
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fixed_peers_only() {
        assert_eq!(
            target("git@host owner/foo.git").unwrap(),
            ("git@host", "owner/foo.git")
        );
        for config in [
            "-Ffoo foo",
            "git@ foo",
            "git@-option foo",
            "git@@host foo",
            "a -bar",
            "host 'evil'",
            "host a;id",
            "host a b",
            "host ",
        ] {
            assert!(target(config).is_err());
        }
        assert!(peer("../primary").is_err());
    }

    #[test]
    fn interrupted_transfers_keep_the_deadline() {
        let start = Instant::now();
        let limit = Duration::from_secs(5);
        let mut calls = 0;
        let n = timed(start, limit, |left| {
            assert!(left <= limit);
            calls += 1;
            if calls == 1 {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(17)
            }
        })
        .unwrap();
        assert_eq!((n, calls), (17, 2));
        assert_eq!(
            timed(start, Duration::ZERO, |_| Ok(1)).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn failed_spawn_and_stalled_peer_close_client() {
        for bin in ["/no/such/receive-pack", "cat"] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut cmd = Command::new(bin);
            assert!(exchange(server, &mut cmd, Duration::from_millis(100)).is_err());
            assert_eq!(client.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn completion_requires_successful_peer() {
        for (cmd, ok) in [("cat", true), ("false", false)] {
            let (mut a, b) = UnixStream::pair().unwrap();
            a.write_all(b"hello").unwrap();
            a.shutdown(Shutdown::Write).unwrap();
            let result = exchange(b, &mut Command::new(cmd), Duration::from_secs(5));
            assert_eq!(result.is_ok(), ok, "{cmd}: {result:?}");
            let mut reply = Vec::new();
            assert_eq!(receive(a, &mut reply).is_ok(), ok);
            if ok {
                assert_eq!(reply, b"hello")
            }
        }
    }
}
