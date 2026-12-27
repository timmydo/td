//! One fixed receive-pack peer per socket. Only the publisher opens keys.
//! Frame stdout so a failed peer or broken socket never looks like clean EOF.
use super::{invalid, success};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::parent_id;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use td_alloc::format_into;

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

/// The length that a sign of life has in place of a frame's.
const ALIVE: u16 = u16::MAX;
/// How often the receiver gives one, which fails once the publisher has gone.
const PULSE: Duration = Duration::from_secs(1);

/// Pass the frames on. At each sign of life `wanted` says whether anybody
/// still waits for them.
fn receive(
    mut stream: UnixStream,
    mut out: impl Write,
    wanted: impl Fn() -> bool,
) -> io::Result<()> {
    let mut buf = [0; 16384];
    loop {
        let mut len = [0; 2];
        stream.read_exact(&mut len)?;
        let n = match u16::from_be_bytes(len) {
            0 => return Ok(()),
            ALIVE if wanted() => continue,
            ALIVE => return Err(io::ErrorKind::BrokenPipe.into()),
            n => usize::from(n),
        };
        let bytes = buf.get_mut(..n).ok_or_else(invalid)?;
        stream.read_exact(bytes)?;
        out.write_all(bytes)?;
        out.flush()?;
    }
}

/// Relay for the publisher, which ends this process once the destination
/// stands still (DESIGN.md, "Publish a landing").
pub(super) fn connect(name: &str) -> io::Result<()> {
    let publisher = parent_id();
    if publisher == 1 {
        // It died before this looked, as init starts no relay.
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    let stream = UnixStream::connect(peer(name)?.socket)?;
    let mut writer = stream.try_clone()?;
    let input = thread::Builder::new().spawn(move || {
        let result = io::copy(&mut io::stdin().lock(), &mut writer);
        writer.shutdown(Shutdown::Write)?;
        result
    })?;
    receive(stream, io::stdout().lock(), || parent_id() == publisher)?;
    thread::JoinHandle::join(input).map_err(|_| invalid())??;
    Ok(())
}

/// One exchange. It has no limit of its own and lasts while its publisher is
/// there, which alone knows whether it waits for the destination.
fn exchange(mut stream: UnixStream, cmd: &mut Command) -> io::Result<()> {
    // A socket's timeout gives the pulse, and ends the relay even if a
    // helper inherits stdout.
    let (mut output, writer) = UnixStream::pair()?;
    let spawned = cmd
        .stdin(Stdio::from(OwnedFd::from(stream.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .spawn();
    // Command retains its Stdio even on spawn failure.
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    let mut child = spawned?;
    let result = (|| {
        output.set_read_timeout(Some(PULSE))?;
        let mut buf = [0; 16386];
        loop {
            let (header, data) = buf.split_at_mut(2);
            let n = match output.read(data) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    stream.write_all(&ALIVE.to_be_bytes())?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            header.copy_from_slice(&(n as u16).to_be_bytes());
            stream.write_all(buf.get(..n + 2).ok_or_else(invalid)?)?;
        }
        let mut told = Instant::now();
        while child.try_wait()?.is_none() {
            if told.elapsed() >= PULSE {
                stream.write_all(&ALIVE.to_be_bytes())?;
                told = Instant::now();
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !child.wait()?.success() {
            return Err(invalid());
        }
        stream.write_all(&[0, 0])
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
        if let Err(error) = exchange(stream?, &mut cmd) {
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
    fn a_failed_spawn_closes_the_client() {
        let (mut client, server) = UnixStream::pair().unwrap();
        assert!(exchange(server, &mut Command::new("/no/such/receive-pack")).is_err());
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn a_silent_destination_ends_with_its_publisher_and_not_before() {
        // Both say nothing: one that reads, and one that has closed its
        // output and goes on.
        for script in ["exec sleep 600", "exec >&-; exec sleep 600"] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let relay = thread::spawn(move || {
                let mut cmd = Command::new("sh");
                exchange(server, cmd.args(["-c", script]))
            });
            for _ in 0..3 {
                let mut sign = [0; 2];
                client.read_exact(&mut sign).unwrap();
                assert_eq!(sign, ALIVE.to_be_bytes());
            }
            assert!(!relay.is_finished());
            // It has no more to send, but still waits for the answer.
            client.shutdown(Shutdown::Write).unwrap();
            client.read_exact(&mut [0; 2]).unwrap();
            drop(client);
            let until = Instant::now() + Duration::from_secs(30);
            while !relay.is_finished() {
                assert!(Instant::now() < until, "{script}");
                thread::sleep(Duration::from_millis(10));
            }
            assert!(relay.join().unwrap().is_err());
        }
    }

    #[test]
    fn signs_of_life_are_no_data_and_end_a_relay_nobody_wants() {
        let frames = [&[0xff; 2][..], &[0, 2, b'h', b'i'], &[0xff; 2], &[0; 2]].concat();
        for wanted in [true, false] {
            let (mut server, client) = UnixStream::pair().unwrap();
            server.write_all(&frames).unwrap();
            let mut out = Vec::new();
            assert_eq!(receive(client, &mut out, || wanted).is_ok(), wanted);
            assert_eq!(out, if wanted { &b"hi"[..] } else { b"" });
        }
    }

    #[test]
    fn completion_requires_successful_peer() {
        for (cmd, ok) in [("cat", true), ("false", false)] {
            let (mut a, b) = UnixStream::pair().unwrap();
            a.write_all(b"hello").unwrap();
            a.shutdown(Shutdown::Write).unwrap();
            let result = exchange(b, &mut Command::new(cmd));
            assert_eq!(result.is_ok(), ok, "{cmd}: {result:?}");
            let mut reply = Vec::new();
            assert_eq!(receive(a, &mut reply, || true).is_ok(), ok);
            if ok {
                assert_eq!(reply, b"hello")
            }
        }
    }
}
