//! Disposable client for the two-boot forge oracle. Runs as the ordinary
//! primary in the isolated VM. The only candidate is the fixture below.
#![forbid(unsafe_code)]
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SUITE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const EVIDENCE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HOST: &str = "td-git@127.0.0.1";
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

fn check(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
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
    fs::write("/var/home/grace/worker", worker)?;
    writeln!(io::stdout(), "{job} pass {EVIDENCE}")
}

fn bind(name: &str, public: &str, role: &str, dest: &mut File) -> io::Result<()> {
    run(Command::new("/bin/ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f", name]))?;
    let key = fs::read_to_string(public)?;
    let blob = key.split_ascii_whitespace().nth(1).ok_or_else(invalid)?;
    writeln!(dest, "restrict,command=\"{role}\" ssh-ed25519 {blob}")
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
    operator(&["init-public"])?;
    check(operator(&["public-status"])? == "-\n")?;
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
    fs::write("checkout/README", "candidate\n")?;
    git(&["-C", "checkout", "commit", "-am", "candidate"])?;
    operator(&["set-builder", "low", "0", "1", "1"])?;
    operator(&["set-builder", "high", "0", "10", "1"])?;
    let _low = worker("low")?;
    let _high = worker("high")?;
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
    writeln!(io::stdout(), "TD-FORGE-PREPARED")?;
    wait(&["candidate-status", ticket], |s| s.starts_with("pass 1 "))?;
    check(fs::read_to_string("worker")? == "high")?;
    check(operator(&["queue"])?.starts_with(base.trim()))?;
    check(
        !ssh("operator", &["land", ticket, result])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success(),
    )?;
    operator(&["candidate-diff", ticket])?;
    check(
        !ssh("operator", &["publish-public", ticket, result, "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success(),
    )?;
    check(operator(&["public-status"])? == "-\n")?;
    operator(&["approve", ticket, result, "1", EVIDENCE])?;
    operator(&["land", ticket, result])?;
    check(operator(&["public-status"])? == "-\n")?;
    operator(&["publish-public", ticket, result, "-"])?;
    // Persist only the client's independent witness before the power cut.
    fs::write("result", result)?;
    for name in ["result", "agent", "known", "."] {
        File::open(name)?.sync_all()?;
    }
    writeln!(io::stdout(), "TD-FORGE-LANDED")?;
    for name in ["primary", "backup"] {
        operator(&["add-mirror", name, ticket, result, "-"])?;
    }
    verify()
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

fn web() -> io::Result<()> {
    use std::net::TcpStream;
    use std::os::unix::{fs::MetadataExt, net::UnixStream};
    for (path, owner, group, mode) in [
        ("/run/td-route", 977, 977, 0o700),
        ("/run/td-public-ingress", 978, 977, 0o2710),
        ("/run/td-review-ingress", 979, 977, 0o2710),
        ("/run/td-public", 982, 978, 0o2710),
        ("/run/td-review-web", 980, 979, 0o2710),
        ("/var/home/td-https", 978, 978, 0o700),
        ("/var/home/td-review-https", 979, 979, 0o700),
        ("/var/lib/td/forge-snapshots", 980, 982, 0o2750),
    ] {
        let attrs = fs::symlink_metadata(path)?;
        check(
            attrs.is_dir()
                && (attrs.uid(), attrs.gid(), attrs.mode() & 0o7777) == (owner, group, mode),
        )?;
        check(matches!(fs::read_dir(path), Err(e) if e.kind() == io::ErrorKind::PermissionDenied))?;
    }
    let ingress = &[
        "/run/td-public-ingress/http.sock",
        "/run/td-public-ingress/tls.sock",
        "/run/td-review-ingress/http.sock",
        "/run/td-review-ingress/tls.sock",
    ];
    let start = Instant::now();
    loop {
        let table = fs::read_to_string("/proc/net/unix")?;
        // Linux reports the original bind address, even after the
        // handler renames its private staging socket into place.
        let listeners = listening_paths(&table)
            .filter(|path| path.starts_with("/proc/self/fd/") && path.ends_with("/.listener"))
            .count();
        let routed = ingress
            .iter()
            .filter(|p| listening_paths(&table).any(|v| v == **p))
            .count();
        if listeners == 3 && routed == 4 && operator(&["revoke-review"]).is_ok() {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            writeln!(
                io::stderr(),
                "forge-probe: forge services unavailable ({listeners} SCGI and control, {routed} ingress)"
            )?;
            return Err(invalid());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for path in [
        "/run/td-public/public.sock",
        "/run/td-review-web/review.sock",
        "/run/td-review-web/operator/control.sock",
    ]
    .into_iter()
    .chain(ingress.iter().copied())
    {
        check(
            matches!(UnixStream::connect(path), Err(e) if e.kind() == io::ErrorKind::PermissionDenied),
        )?;
    }
    for port in [8081, 8444] {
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
        let start = Instant::now();
        let stream = loop {
            match TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)) {
                Err(e)
                    if e.kind() == io::ErrorKind::ConnectionRefused
                        && start.elapsed() < Duration::from_secs(20) =>
                {
                    std::thread::sleep(Duration::from_millis(250));
                }
                value => break value?,
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        io::Result::Ok(stream)
    };
    for host in ["forge.example.invalid", "review.example.invalid"] {
        writeln!(
            io::stdout(),
            "forge-probe: checking {host} HTTP-01 and TLS ports"
        )?;
        let mut listener = connect(8080)?;
        write!(listener, "GET / HTTP/1.1\r\nHost: {host}\r\n\r\n")?;
        let mut response = [0; 12];
        listener.read_exact(&mut response)?;
        check(&response == b"HTTP/1.1 404")?;
        // No issuer. This checks closure only. The loopback issuer
        // fixture separately exercises successful TLS through the router.
        let mut tls = connect(8443)?;
        client_hello(&mut tls, host)?;
        expect_closed(tls)?;
    }
    let mut unknown = connect(8080)?;
    unknown.write_all(b"GET / HTTP/1.1\r\nHost: unknown.example.invalid\r\n\r\n")?;
    expect_closed(unknown)?;
    writeln!(io::stdout(), "TD-FORGE-ORIGINS")
}

fn verify() -> io::Result<()> {
    let result = fs::read_to_string("result")?;
    web()?;
    check(
        operator(&["public-status"])?
            .trim_end()
            .strip_prefix("sha1 ")
            == Some(result.as_str()),
    )?;
    let queue = operator(&["queue"])?;
    check(queue.split_ascii_whitespace().next() == Some(&result))?;
    let log = operator(&["landing-log"])?;
    let mut fields = log.split_ascii_whitespace();
    let generation = fields.next().ok_or_else(invalid)?;
    check(fields.nth(6) == Some(&result))?;
    for name in ["primary", "backup"] {
        wait(&["mirror-status", name], |s| {
            let mut fields = s.split_ascii_whitespace();
            fields.next() == Some(name)
                && fields.next() == Some("current")
                && fields.next() == Some(generation)
                && fields.next() == Some(&result)
        })?;
    }
    check(git(&["ls-remote", "td-git@127.0.0.1:td.git", "refs/heads/main"])?.starts_with(&result))?;
    writeln!(io::stdout(), "TD-FORGE-CURRENT")
}

// This probe runs only inside the recipe's empty, offline root.
fn disabled(forge: &str) -> io::Result<()> {
    for args in [
        ["worker", "serve"],
        ["appliance", "https-router"],
        ["appliance", "public-https"],
        ["appliance", "public-scgi"],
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

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("check") => return verify_bundle(&args.next().ok_or_else(invalid)?),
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
                    "/public.sock",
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
        verify()
    } else {
        integration()
    }
}
