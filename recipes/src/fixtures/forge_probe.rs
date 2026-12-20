//! Disposable client for the forge oracle. Only the diskless SSH peer
//! gets the rollback credential. The primary account generates submissions.
#![forbid(unsafe_code)]
// The recipe stages this sibling. Rustfmt checks its source in td-fs.
#[rustfmt::skip]
pub mod temp_dir;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SUITE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const EVIDENCE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HOST: &str = "td-git@127.0.0.1";
const ROUNDS: usize = 8;
const OPTIONS: &[&str] = &[
    "-F",
    "/dev/null",
    "-oBatchMode=yes",
    "-oIdentitiesOnly=yes",
    "-oStrictHostKeyChecking=accept-new",
    "-oUserKnownHostsFile=/var/home/grace/known",
];
const GIT: &str = "/bin/ssh -F /dev/null -oBatchMode=yes -oIdentitiesOnly=yes -oStrictHostKeyChecking=yes -oUserKnownHostsFile=/var/home/grace/known -i /var/home/grace/agent";

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

#[track_caller]
fn check(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        writeln!(
            io::stderr(),
            "forge-probe: assertion at {}",
            std::panic::Location::caller()
        )?;
        Err(invalid())
    }
}

fn run(cmd: &mut Command) -> io::Result<String> {
    let result = cmd.stderr(Stdio::inherit()).output()?;
    if !result.status.success() {
        writeln!(io::stderr(), "forge-probe: command failed {cmd:?}")?;
        return Err(invalid());
    }
    String::from_utf8(result.stdout).map_err(|_| invalid())
}

fn ssh(key: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("/bin/ssh");
    cmd.args(OPTIONS).args(["-i", key, HOST]).args(args);
    cmd
}

fn operator(args: &[&str]) -> io::Result<String> {
    run(&mut ssh("operator", args))
}

fn git(args: &[&str]) -> io::Result<String> {
    run(Command::new("/bin/git")
        .env("GIT_SSH_COMMAND", GIT)
        .env("GIT_SSH_VARIANT", "ssh")
        .args([
            "-c",
            "protocol.version=0",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args))
}

fn wait(args: &[&str], ready: impl Fn(&str) -> bool) -> io::Result<String> {
    let start = Instant::now();
    loop {
        let text = operator(args)?;
        if ready(&text) {
            return Ok(text);
        }
        if start.elapsed() > Duration::from_secs(40) {
            writeln!(io::stderr(), "forge-probe: timeout {args:?} {text}")?;
            return Err(invalid());
        }
        std::thread::sleep(Duration::from_millis(350));
    }
}

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn worker(name: &str) -> io::Result<Worker> {
    Ok(Worker(
        Command::new("/bin/td-forge")
            .args([
                "work-checks",
                SUITE,
                "live",
                "--",
                "/var/home/grace/probe",
                "check",
                name,
                "--connect",
                "/bin/ssh",
            ])
            .args(OPTIONS)
            .args(["-i", name, HOST, "checks"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    ))
}

fn verify_bundle(worker: &str) -> io::Result<()> {
    // The dummy project has no td build graph. Verify the actual bundle
    // against the cloned main in a separate stock Git process.
    let mut input = io::stdin().lock();
    let mut line = [0; 2048];
    let mut n = 0;
    for b in &mut line {
        input.read_exact(std::slice::from_mut(b))?;
        n += 1;
        if *b == b'\n' {
            break;
        }
    }
    let header = std::str::from_utf8(line.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let job = header.split_ascii_whitespace().next().ok_or_else(invalid)?;
    let mut bundle = File::create_new("/var/home/grace/candidate.bundle")?;
    io::copy(&mut input, &mut bundle)?;
    run(Command::new("/bin/git").args([
        "-C",
        "/var/home/grace/checkout",
        "bundle",
        "verify",
        "/var/home/grace/candidate.bundle",
    ]))?;
    fs::remove_file("/var/home/grace/candidate.bundle")?;
    fs::write("/var/home/grace/worker", worker)?;
    writeln!(io::stdout(), "{job} pass {EVIDENCE}")
}

fn bind(name: &str, public: &str, role: &str, dest: &mut File) -> io::Result<()> {
    run(Command::new("/bin/ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f", name]))?;
    let key = fs::read_to_string(public)?;
    let blob = key.split_ascii_whitespace().nth(1).ok_or_else(invalid)?;
    writeln!(dest, "restrict,command=\"{role}\" ssh-ed25519 {blob}")
}

fn backup() -> io::Result<()> {
    git(&["init", "--bare", "-b", "main", "backup.git"])?;
    let key = operator(&["publish-key", "backup"])?;
    let blob = key
        .strip_prefix("ssh-ed25519 ")
        .and_then(|k| k.split_ascii_whitespace().next())
        .ok_or_else(invalid)?;
    check(
        blob.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
    )?;
    if !Path::new(".ssh").try_exists()? {
        fs::DirBuilder::new().mode(0o700).create(".ssh")?;
    }
    let mut keys = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(".ssh/authorized_keys")?;
    writeln!(
        keys,
        "restrict,command=\"/var/home/grace/probe receive\" ssh-ed25519 {blob}"
    )?;
    keys.sync_all()?;
    File::open(".ssh")?.sync_all()?;
    File::create_new("pressure")?;
    Ok(())
}

// Fill only this disposable guest's separate /tmp. Bound the ballast even
// if a later image changes the mount or the 2 GiB guest memory size.
fn full_volume(dir: &Path) -> io::Result<File> {
    check(
        fs::read_to_string("/proc/mounts")?
            .lines()
            .any(|l| l.starts_with("tmpfs /tmp tmpfs ")),
    )?;
    std::env::set_current_dir(dir)?;
    let mut file = File::create_new("ballast")?;
    fs::remove_file("ballast")?;
    std::env::set_current_dir("/var/home/grace")?;
    let block = [0; 65536];
    for _ in 0..16384 {
        match file.write_all(&block) {
            Err(e) if e.kind() == io::ErrorKind::StorageFull => return Ok(file),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
    }
    Err(invalid())
}

// A forced SSH receiver. Only the backup's first, empty object store
// goes to tmpfs. Never put the live appliance store under pressure.
fn receive() -> io::Result<()> {
    check(std::env::current_dir()? == Path::new("/var/home/grace"))?;
    check(std::env::var("SSH_ORIGINAL_COMMAND").as_deref() == Ok("git-receive-pack 'backup.git'"))?;
    let mut git = Command::new("/bin/git");
    git.args(["-c", "core.fsync=all", "receive-pack", "backup.git"]);
    if Path::new("pressure").try_exists()? {
        check(!Path::new("backup.git/refs/heads/main").try_exists()?)?;
        let dir = temp_dir::TempDir::new_in(Path::new("/tmp"), "objects")?;
        let ballast = full_volume(dir.path())?;
        // receive-pack can report unpack failure in-band and exit zero.
        let _ = git
            .env("GIT_OBJECT_DIRECTORY", dir.path())
            .stderr(File::create("receiver-error")?)
            .status()?;
        drop(ballast);
        return Ok(());
    }
    check(git.status()?.success())?;
    if Path::new("hold").try_exists()? {
        check(
            fs::read_to_string("backup.git/refs/heads/main")?.trim_end()
                == fs::read_to_string("hold")?,
        )?;
        // Git has updated the receiver. Hold SSH completion until the VM
        // loses power, before the publisher can start its readback.
        File::create_new("delivered")?;
        std::thread::sleep(Duration::from_secs(180));
        return Err(invalid());
    }
    Ok(())
}

fn verify_backup(result: &str) -> io::Result<()> {
    check(git(&["-C", "backup.git", "rev-parse", "refs/heads/main"])?.trim_end() == result)?;
    git(&["-C", "backup.git", "fsck", "--strict"])?;
    Ok(())
}

fn listening_paths(table: &str) -> impl Iterator<Item = &str> {
    table.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        // Only listening streams, never accepted connections on the same path.
        if fields.nth(3)? != "00010000" || fields.next()? != "0001" || fields.next()? != "01" {
            return None;
        }
        fields.nth(1)
    })
}

fn integration() -> io::Result<()> {
    git(&["init", "-b", "main", "origin"])?;
    fs::write("origin/README", "base\n")?;
    git(&["-C", "origin", "add", "README"])?;
    git(&["-C", "origin", "commit", "-m", "base"])?;
    git(&[
        "-C",
        "origin",
        "bundle",
        "create",
        "../base.bundle",
        "refs/heads/main",
    ])?;
    let base = git(&["-C", "origin", "rev-parse", "HEAD"])?;
    // SSH can be usable before the database has bound both sockets.
    let start = Instant::now();
    while !listening_paths(&fs::read_to_string("/proc/net/unix")?)
        .any(|path| path.strip_prefix("/run/td-forge") == Some("/admin/socket"))
    {
        if start.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other("forge database unavailable"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    operator(&["init", "sha1"])?;
    run(ssh("operator", &["import"]).stdin(File::open("base.bundle")?))?;
    operator(&["protect-main", base.trim(), "0", "topic", SUITE])?;
    operator(&[
        "set-agent",
        "alpha",
        "0",
        "refs/heads/work/alpha",
        "trusted-sha1",
    ])?;
    let agents = operator(&["agents"])?;
    let grant = agents.split_ascii_whitespace().nth(1).ok_or_else(invalid)?;
    let mut keys = File::create_new("keys")?;
    let mut role = [0; 128];
    let mut dst = &mut role[..];
    write!(dst, "agent alpha {grant}")?;
    let n = 128 - dst.len();
    bind(
        "agent",
        "agent.pub",
        std::str::from_utf8(role.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?,
        &mut keys,
    )?;
    bind("low", "low.pub", "worker low", &mut keys)?;
    bind("high", "high.pub", "worker high", &mut keys)?;
    run(ssh("operator", &["keys"]).stdin(File::open("keys")?))?;
    check(
        !ssh("agent", &["operator"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success(),
    )?;
    git(&["clone", "td-git@127.0.0.1:td.git", "checkout"])?;
    check(git(&["-C", "checkout", "rev-parse", "HEAD"])? == base)?;
    writeln!(io::stdout(), "TD-FORGE-CLONE")?;
    backup()?;
    operator(&["set-builder", "low", "0", "1", "1"])?;
    operator(&["set-builder", "high", "0", "10", "1"])?;
    let _low = worker("low")?;
    let _high = worker("high")?;
    for n in 1..=ROUNDS {
        let previous = git(&["-C", "checkout", "rev-parse", "HEAD"])?;
        landing(n, previous.trim())?;
    }
    verify(Phase::Interrupt)
}

fn landing(n: usize, base: &str) -> io::Result<()> {
    writeln!(File::create("checkout/README")?, "round {n}")?;
    git(&["-C", "checkout", "commit", "-am", "candidate"])?;
    let tip = git(&["-C", "checkout", "rev-parse", "HEAD"])?;
    wait(&["builder-status"], |s| s == "high 1 0\nlow 1 0\n")?;
    git(&[
        "-C",
        "checkout",
        "push",
        "origin",
        "HEAD:refs/heads/work/alpha",
    ])?;
    let queue = wait(&["queue"], |s| {
        s.lines().nth(1).is_some_and(|line| {
            line.contains(" ready ")
                || line
                    .split_ascii_whitespace()
                    .nth(6)
                    .is_some_and(|v| v.len() == 64)
        })
    })?;
    let mut row = queue
        .lines()
        .nth(1)
        .ok_or_else(invalid)?
        .split_ascii_whitespace();
    let ticket = row.nth(6).ok_or_else(invalid)?;
    let result = row.nth(1).ok_or_else(invalid)?;
    check(tip.trim() == result)?;
    wait(&["candidate-status", ticket], |s| s.starts_with("pass 1 "))?;
    check(fs::read_to_string("worker")? == "high")?;
    fs::remove_file("worker")?;
    check(operator(&["queue"])?.starts_with(base))?;
    check(
        !ssh("operator", &["land", ticket, result])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success(),
    )?;
    operator(&["candidate-diff", ticket])?;
    operator(&["approve", ticket, result, "1", EVIDENCE])?;
    if n == ROUNDS {
        fs::write("hold", result)?;
    }
    operator(&["land", ticket, result])?;
    if n == 1 {
        for name in ["primary", "backup"] {
            operator(&["add-mirror", name, ticket, result, "-"])?;
        }
    }
    let current = |s: &str| {
        s.split_ascii_whitespace().nth(1) == Some("current")
            && s.split_ascii_whitespace().nth(3) == Some(result)
    };
    wait(&["mirror-status", "primary"], current)?;
    if n == 1 {
        wait(&["mirror-status", "backup"], |s| {
            s.starts_with("backup retry 0 - ")
        })?;
        let diagnostic = fs::read_to_string("receiver-error")?;
        if !diagnostic.contains("No space left on device") {
            writeln!(
                io::stderr(),
                "forge-probe: expected exhausted object storage, got {diagnostic:?}"
            )?;
            return Err(invalid());
        }
        check(!Path::new("backup.git/refs/heads/main").try_exists()?)?;
        fs::remove_file("pressure")?;
        writeln!(io::stdout(), "TD-FORGE-ENOSPC")?;
    }
    if n == ROUNDS {
        wait(&["mirror-status", "backup"], |s| {
            s.starts_with("backup sending ") && Path::new("delivered").exists()
        })?;
        // Persist only the independent Git receiver and client witnesses.
        fs::write("result", result)?;
        for name in [
            "result",
            "hold",
            "agent",
            "known",
            "backup.git/refs/heads",
            "backup.git/refs",
            "backup.git",
            ".",
        ] {
            File::open(name)?.sync_all()?;
        }
    } else {
        wait(&["mirror-status", "backup"], current)?;
    }
    verify_backup(result)?;
    writeln!(
        io::stdout(),
        "forge-probe: verified landing {n} of {ROUNDS}"
    )
}

// A single handshake record with only the routing extension. The VM
// has no CA, so the gateway cannot produce a certificate.
fn client_hello(mut wire: impl Write, host: &str) -> io::Result<()> {
    let n = u8::try_from(host.len())
        .ok()
        .filter(|n| *n < 128)
        .ok_or_else(invalid)?;
    wire.write_all(&[22, 3, 1, 0, 56 + n, 1, 0, 0, 52 + n, 3, 3])?;
    wire.write_all(&[0; 32])?;
    wire.write_all(&[0, 0, 2, 0xc0, 0x2b, 1, 0, 0, 9 + n])?;
    wire.write_all(&[0, 0, 0, 5 + n, 0, 3 + n, 0, 0, n])?;
    wire.write_all(host.as_bytes())
}

// The review-https unit's current process: the waiting launcher until
// the operator approves issuance, then the gateway itself.
fn status_of(pid: &str) -> io::Result<String> {
    let mut path = [0; 32];
    let mut dst = &mut path[..];
    write!(dst, "/proc/{pid}/status")?;
    let n = 32 - dst.len();
    let path = std::str::from_utf8(path.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    fs::read_to_string(path)
}

/// A unit's current leader from td-svc.
fn unit_pid(unit: &str) -> io::Result<String> {
    let status = run(Command::new("/bin/td-svc").args(["status", unit]))?;
    status
        .split_ascii_whitespace()
        .find_map(|s| s.strip_prefix("pid="))
        .filter(|s| s.parse::<u32>().is_ok())
        .map(str::to_owned)
        .ok_or_else(invalid)
}

/// The review-https unit's leader: the launcher, as the gateway account.
fn gateway_process() -> io::Result<String> {
    status_of(&unit_pid("review-https")?)
}

/// The launcher supervises td-https as its child once HTTPS is approved.
fn gateway_child() -> io::Result<String> {
    let leader = gateway_process()?;
    let pid = leader
        .lines()
        .find_map(|line| line.strip_prefix("Pid:\t"))
        .ok_or_else(invalid)?;
    for entry in fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(id) = name
            .to_str()
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        if let Ok(status) = status_of(id) {
            if status
                .lines()
                .any(|line| line.strip_prefix("PPid:\t") == Some(pid))
            {
                return Ok(status);
            }
        }
    }
    Err(invalid())
}

fn web(recovered: bool) -> io::Result<()> {
    use std::net::TcpStream;
    use std::os::unix::{fs::MetadataExt, net::UnixStream};
    for (path, owner, group, mode) in [
        ("/run/td-review-web", 980, 979, 0o2710),
        ("/var/home/td-review-https", 979, 979, 0o700),
        ("/var/lib/td/forge-acme", 980, 980, 0o711),
    ] {
        let attrs = fs::symlink_metadata(path)?;
        check(
            attrs.is_dir()
                && (attrs.uid(), attrs.gid(), attrs.mode() & 0o7777) == (owner, group, mode),
        )?;
        check(matches!(fs::read_dir(path), Err(e) if e.kind() == io::ErrorKind::PermissionDenied))?;
    }
    let state = operator(&["https-status"])?;
    let (first, settings) = state.split_once('\n').ok_or_else(invalid)?;
    let (mode, digest) = first.split_once(' ').ok_or_else(invalid)?;
    check(
        digest.len() == 64
            && settings
                == "review review.example.invalid ops@example.invalid https://ca.invalid/directory\nlisten direct 80 443\n",
    )?;
    witness("https-digest", digest, recovered)?;
    let identity = |process: &str| {
        [
            "Uid:\t979\t979\t979\t979",
            "Gid:\t979\t979\t979\t979",
            "CapEff:\t0000000000000000",
        ]
        .iter()
        .all(|expected| process.lines().any(|line| line == *expected))
    };
    if !recovered {
        check(mode == "deferred")?;
        for (key, id) in [("agent", digest), ("operator", SUITE)] {
            check(
                !ssh(key, &["enable-https", id, "--accept-terms"])
                    .output()?
                    .status
                    .success(),
            )?;
        }
        check(operator(&["https-status"])? == state)?;
        // The launcher holds the listeners but waits for approval.
        let start = Instant::now();
        while !gateway_process()
            .is_ok_and(|p| identity(&p) && p.lines().any(|line| line == "Name:\ttd-forge"))
        {
            check(start.elapsed() < Duration::from_secs(20))?;
            std::thread::sleep(Duration::from_millis(250));
        }
        check(operator(&["enable-https", digest, "--accept-terms"])?.starts_with("enabled "))?;
        writeln!(io::stdout(), "TD-FORGE-HTTPS-ENABLED")?;
    } else {
        check(mode == "enabled")?;
    }
    let start = Instant::now();
    loop {
        let table = fs::read_to_string("/proc/net/unix")?;
        // Linux reports the original bind address, even after the
        // handler renames its private staging socket into place.
        let listeners = listening_paths(&table)
            .filter(|path| path.starts_with("/proc/self/fd/") && path.ends_with("/.listener"))
            .count();
        let serving = gateway_child()
            .is_ok_and(|p| identity(&p) && p.lines().any(|line| line == "Name:\ttd-https"));
        if listeners == 2 && serving && operator(&["revoke-review"]).is_ok() {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            writeln!(
                io::stderr(),
                "forge-probe: review services unavailable ({listeners} SCGI and control, gateway {serving})"
            )?;
            return Err(invalid());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for path in [
        "/run/td-review-web/review.sock",
        "/run/td-review-web/operator/control.sock",
    ] {
        check(
            matches!(UnixStream::connect(path), Err(e) if e.kind() == io::ErrorKind::PermissionDenied),
        )?;
    }
    for port in [8080, 8081, 8443, 8444] {
        check(
            matches!(TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)), Err(e) if e.kind() == io::ErrorKind::ConnectionRefused),
        )?;
    }
    let expect_closed = |mut stream: TcpStream| match stream.read(&mut [0; 1]) {
        Ok(0) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => Ok(()),
        _ => Err(invalid()),
    };
    let connect = |port| {
        let stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        io::Result::Ok(stream)
    };
    let host = "review.example.invalid";
    writeln!(
        io::stdout(),
        "forge-probe: checking {host} HTTP-01 and TLS ports"
    )?;
    let mut listener = connect(80)?;
    write!(listener, "GET / HTTP/1.1\r\nHost: {host}\r\n\r\n")?;
    let mut response = [0; 12];
    listener.read_exact(&mut response)?;
    check(&response == b"HTTP/1.1 404")?;
    // No issuer. This checks closure only. The loopback issuer
    // fixture separately exercises successful TLS through the gateway.
    // The gateway closes on accept without reading, so a later write
    // can meet its reset: that is the closure too.
    let mut tls = connect(443)?;
    match client_hello(&mut tls, host) {
        Ok(()) => expect_closed(tls)?,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) => {}
        Err(e) => return Err(e),
    }
    check(identity(&gateway_process()?) && identity(&gateway_child()?))?;
    if !recovered {
        rename(digest, &identity)?;
    }
    writeln!(io::stdout(), "TD-FORGE-ORIGINS")
}

/// Waits up to 20 seconds for `ready`.
fn within(ready: impl Fn() -> bool) -> io::Result<()> {
    let start = Instant::now();
    while !ready() {
        check(start.elapsed() < Duration::from_secs(20))?;
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

/// Renames the review origin in place and back. Both units restart under
/// the new name with HTTPS deferred; the original digest then approves
/// the original name again for the later phases. The VM has no issuer,
/// so the session cookie's refusal is the loopback fixture's to check.
fn rename(digest: &str, identity: &dyn Fn(&str) -> bool) -> io::Result<()> {
    // What follows `text`'s settings line for `host`, if it starts with one.
    fn after_settings<'a>(text: &'a str, host: &str) -> Option<&'a str> {
        text.strip_prefix("review ")?
            .strip_prefix(host)?
            .strip_prefix(" ops@example.invalid https://ca.invalid/directory\n")
    }
    // What follows `text`'s `deferred DIGEST` line, if it starts with one.
    fn after_deferred<'a>(text: &'a str, digest: &str) -> Option<&'a str> {
        text.strip_prefix("deferred ")?
            .strip_prefix(digest)?
            .strip_prefix('\n')
    }
    let (scgi, gateway) = (unit_pid("review-scgi")?, unit_pid("review-https")?);
    let renamed = operator(&["set-review-host", "code.example.invalid"])?;
    let (first, rest) = renamed.split_once('\n').ok_or_else(invalid)?;
    let new = first.strip_prefix("deferred ").ok_or_else(invalid)?;
    check(
        new.len() == 64
            && new != digest
            && after_settings(rest, "code.example.invalid")
                == Some("renamed review.example.invalid code.example.invalid\n"),
    )?;
    // New leaders for both units; the gateway's waits for approval.
    within(|| {
        unit_pid("review-scgi").is_ok_and(|pid| pid != scgi)
            && unit_pid("review-https").is_ok_and(|pid| pid != gateway)
            && gateway_process()
                .is_ok_and(|p| identity(&p) && p.lines().any(|line| line == "Name:\ttd-forge"))
            && gateway_child().is_err()
    })?;
    let status = operator(&["https-status"])?;
    check(
        after_deferred(&status, new).and_then(|t| after_settings(t, "code.example.invalid"))
            == Some("listen direct 80 443\n"),
    )?;
    check(
        operator(&["set-review-host", "code.example.invalid"])?
            .ends_with("\nunchanged code.example.invalid\n"),
    )?;
    // The renamed leaders, so the return must replace both again before
    // the later phases talk to the handler.
    let (scgi, gateway) = (unit_pid("review-scgi")?, unit_pid("review-https")?);
    let back = operator(&["set-review-host", "review.example.invalid"])?;
    check(after_deferred(&back, digest).is_some())?;
    check(operator(&["enable-https", digest, "--accept-terms"])?.starts_with("enabled "))?;
    within(|| {
        unit_pid("review-scgi").is_ok_and(|pid| pid != scgi)
            && unit_pid("review-https").is_ok_and(|pid| pid != gateway)
            && gateway_child()
                .is_ok_and(|p| identity(&p) && p.lines().any(|line| line == "Name:\ttd-https"))
            && operator(&["revoke-review"]).is_ok()
    })?;
    writeln!(
        io::stdout(),
        "forge-probe: renamed the review origin and back"
    )
}

fn witness(name: &str, data: &str, recovered: bool) -> io::Result<()> {
    if recovered {
        check(fs::read_to_string(name)? == data)
    } else {
        let mut file = File::create_new(name)?;
        file.write_all(data.as_bytes())?;
        file.sync_all()?;
        File::open(".")?.sync_all()
    }
}

fn contiguous(history: &str, expected: u64) -> bool {
    let mut last = 0_u64;
    for line in history.lines() {
        let Some(next) = last.checked_add(1) else {
            return false;
        };
        if line
            .split_ascii_whitespace()
            .next()
            .and_then(|id| id.parse().ok())
            != Some(next)
        {
            return false;
        }
        last = next;
    }
    last == expected
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Interrupt,
    Recover,
    Steady,
}

fn verify(phase: Phase) -> io::Result<()> {
    let recovered = phase != Phase::Interrupt;
    let result = fs::read_to_string("result")?;
    web(recovered)?;
    let queue = operator(&["queue"])?;
    check(queue.split_ascii_whitespace().next() == Some(&result))?;
    witness("agent-policy", &operator(&["agents"])?, recovered)?;
    let log = operator(&["landing-log"])?;
    check(log.lines().count() == ROUNDS)?;
    witness("landings", &log, recovered)?;
    let mut fields = log
        .lines()
        .next_back()
        .ok_or_else(invalid)?
        .split_ascii_whitespace();
    let generation = fields.next().ok_or_else(invalid)?;
    let ticket = fields.next().ok_or_else(invalid)?;
    let previous = fields.nth(4).ok_or_else(invalid)?;
    check(fields.next() == Some(&result))?;
    verify_backup(&result)?;
    let status = if phase == Phase::Steady {
        fs::read_to_string("sending")?
    } else {
        let status = operator(&["mirror-status", "backup"])?;
        witness("sending", &status, recovered)?;
        status
    };
    let mut fields = status.split_ascii_whitespace();
    check(
        fields.next() == Some("backup")
            && fields.next() == Some("sending")
            && fields.nth(1) == Some(previous)
            && fields.next() == Some(generation)
            && fields.next() == Some(ticket)
            && fields.next() == Some(&result),
    )?;
    let attempt = fields.next().ok_or_else(invalid)?;
    let held = attempt.parse::<u64>().map_err(|_| invalid())?;
    if phase == Phase::Recover {
        fs::remove_file("hold")?;
        operator(&["publish", "backup", ticket, &result, attempt])?;
    }
    if recovered {
        let clone = temp_dir::TempDir::new_in(Path::new("."), "restored")?;
        let path = clone.path().to_str().ok_or_else(invalid)?;
        git(&["clone", "td-git@127.0.0.1:td.git", path])?;
        check(git(&["-C", path, "rev-parse", "HEAD"])?.trim() == result)?;
        git(&["-C", path, "fsck", "--strict"])?;
    }
    for name in ["primary", "backup"] {
        let history = operator(&["mirror-log", name])?;
        let last = if name == "backup" {
            held.checked_add(u64::from(recovered)).ok_or_else(invalid)?
        } else {
            ROUNDS as u64
        };
        check(contiguous(&history, last))?;
        let mut deliveries = history.lines().peekable();
        if name == "backup" {
            let mut first = log
                .lines()
                .next()
                .ok_or_else(invalid)?
                .split_ascii_whitespace();
            let generation = first.next().ok_or_else(invalid)?;
            let ticket = first.next().ok_or_else(invalid)?;
            let mut retried = false;
            while let Some(line) =
                deliveries.next_if(|l| l.split_ascii_whitespace().nth(3) == Some("retry"))
            {
                let mut retry = line.split_ascii_whitespace();
                check(
                    retry.nth(1) == Some(generation)
                        && retry.next() == Some(ticket)
                        && retry.nth(1) == Some("-"),
                )?;
                retried = true;
            }
            check(retried)?;
        }
        for row in log.lines() {
            let mut entry = row.split_ascii_whitespace();
            let mut delivered = deliveries
                .next()
                .ok_or_else(invalid)?
                .split_ascii_whitespace();
            check(delivered.nth(1) == entry.next() && delivered.next() == entry.next())?;
            let id = entry.nth(5).ok_or_else(invalid)?;
            if name == "backup" && id == result {
                check(delivered.next() == Some(if recovered { "uncertain" } else { "sending" }))?;
                check(delivered.next() == Some("-"))?;
                if !recovered {
                    continue;
                }
                delivered = deliveries
                    .next()
                    .ok_or_else(invalid)?
                    .split_ascii_whitespace();
                check(
                    delivered.nth(1) == Some(generation)
                        && delivered.next() == Some(ticket)
                        && delivered.next() == Some("observed"),
                )?;
            } else {
                check(delivered.next() == Some("sent"))?;
            }
            check(delivered.next() == Some(id))?;
        }
        check(deliveries.next().is_none())?;
        if name == "primary" || recovered {
            let current = operator(&["mirror-status", name])?;
            let mut fields = current.split_ascii_whitespace();
            check(
                fields.next() == Some(name)
                    && fields.next() == Some("current")
                    && fields.next() == Some(generation)
                    && fields.next() == Some(&result)
                    && fields.nth(3).and_then(|id| id.parse().ok()) == Some(last),
            )?;
        }
    }
    check(git(&["ls-remote", "td-git@127.0.0.1:td.git", "refs/heads/main"])?.starts_with(&result))?;
    match phase {
        Phase::Interrupt => writeln!(io::stdout(), "TD-FORGE-INTERRUPT"),
        Phase::Recover => writeln!(io::stdout(), "TD-FORGE-RECONCILED"),
        Phase::Steady => writeln!(io::stdout(), "TD-FORGE-CURRENT"),
    }
}

// Only the peer runs this verb. Its known host was checked at login.
fn rollback() -> io::Result<()> {
    let admin = |args: &[&str]| {
        run(Command::new("/bin/td-ssh")
            .args([
                "-F",
                "/dev/null",
                "-oBatchMode=yes",
                "-oIdentitiesOnly=yes",
                "-oStrictHostKeyChecking=yes",
                "-oUserKnownHostsFile=/run/known",
                "-i",
                "/root/rollback",
                "td-admin@192.0.2.2",
            ])
            .args(args))
    };
    let expected = fs::read_to_string("/root/receipt")?;
    check(admin(&["rollback", "--no-reboot"])? == "job 1: queued rollback\nreboot false\n")?;
    let start = Instant::now();
    loop {
        let status = admin(&["status", "1"])?;
        if status == expected {
            return writeln!(io::stdout(), "TD-FORGE-ROLLED-BACK");
        }
        check(
            matches!(
                status.lines().next(),
                Some("job 1: queued rollback" | "job 1: rolling back")
            ) && start.elapsed() < Duration::from_secs(40),
        )?;
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
#[test]
fn deliveries_cover_every_attempt_through_the_pinned_end() {
    let history = "1 retry\n2 sent\n3 uncertain\n4 observed\n";
    assert!(contiguous(history, 4));
    assert!(!contiguous(history, 3));
    assert!(!contiguous(history, 5));
    assert!(!contiguous("2 sent\n3 uncertain\n4 observed\n", 4));
    assert!(!contiguous("1 retry\n2 sent\n4 uncertain\n3 observed\n", 4));
    assert!(!contiguous("1 retry\n2 sent\n2 uncertain\n4 observed\n", 4));
}

// This probe runs only inside the recipe's empty, offline root.
fn disabled(forge: &str) -> io::Result<()> {
    for args in [
        ["worker", "serve"],
        ["appliance", "review-https"],
        ["appliance", "review-scgi"],
    ] {
        let mut child = Worker(
            Command::new(forge)
                .env_clear()
                .env("HOME", std::env::current_dir()?)
                .args(args)
                .spawn()?,
        );
        let start = Instant::now();
        while child.0.try_wait()?.is_none() {
            if start.elapsed() > Duration::from_secs(10) {
                writeln!(
                    io::stderr(),
                    "forge-probe: disabled service {args:?} still running"
                )?;
                return Err(invalid());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        check(child.0.wait()?.success())?;
    }
    Ok(())
}

/// Reports an error as a `forge-probe:` line, the only console lines the
/// oracle records.
fn main() -> io::Result<()> {
    let result = probe();
    if let Err(e) = &result {
        writeln!(io::stderr(), "forge-probe: error {e}")?;
    }
    result
}

fn probe() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("rollback") => return rollback(),
        Some("steady") => {
            std::env::set_current_dir("/var/home/grace")?;
            writeln!(io::stdout(), "TD-FORGE-STEADY")?;
            return verify(Phase::Steady);
        }
        Some("check") => return verify_bundle(&args.next().ok_or_else(invalid)?),
        Some("receive") => return receive(),
        Some("disabled") => return disabled(&args.next().ok_or_else(invalid)?),
        Some("gateway") => {
            let gateway = args.next().ok_or_else(invalid)?;
            let host = "forge.example.invalid";
            let contact = "operator@example.invalid";
            let directory = "https://ca.example.invalid/directory";
            for (name, email, url, ok) in [
                (host, contact, directory, true),
                ("forge.123", contact, directory, false),
                ("127.0.0.1", contact, directory, false),
                (host, "bad..name@example.invalid", directory, false),
                (host, contact, "https://ca.invalid:0/d", false),
                (host, contact, "https://ca.invalid/%XX", false),
            ] {
                let checked = Command::new(&gateway)
                    .env_clear()
                    .args(["--check", name, email, url])
                    .output()?;
                check(
                    checked.status.code() == Some(i32::from(!ok))
                        && checked.stdout.is_empty()
                        && checked.stderr.is_empty() == ok,
                )?;
            }
            let result = Command::new(&gateway)
                .args([
                    host,
                    contact,
                    directory,
                    "/account",
                    "/review.sock",
                    "127.0.0.1:8080",
                    "127.0.0.1:8443",
                ])
                .output()?;
            return check(
                result.status.code() == Some(1)
                    && result.stdout.is_empty()
                    && result.stderr.starts_with(b"td-https: usage: td-https ")
                    && result
                        .stderr
                        .windows(b"--accept-terms".len())
                        .any(|s| s == b"--accept-terms"),
            );
        }
        _ => {}
    }
    std::env::set_current_dir("/var/home/grace")?;
    if std::path::Path::new("result").try_exists()? {
        writeln!(io::stdout(), "TD-FORGE-RECOVERED")?;
        verify(Phase::Recover)
    } else {
        integration()
    }
}
