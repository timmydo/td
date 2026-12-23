//! Opt-in host qualification of the actual forge, gateway, database and Git.
use super::*;
use std::{
    fs,
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use td_crypto::{ClientConfig, ClockHandle, TlsProtocol, TlsSession, TrustStore};
use td_transport::{
    clock::{RuntimeClock, TlsClockSource},
    ports::{Clock, Deadline, FlushProgress, IoProgress, Transport},
    tls_io::{TlsIo, TLS_WIRE_BYTES},
    transport::TcpTransport,
};

const REVIEW: &str = "review.example.test";
const RENAMED: &str = "code.example.test";
const TOPIC: &str = "refs/heads/work/topic";
const MAIN: &str = "refs/heads/main";
const SUITE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WAIT: Duration = Duration::from_secs(30);

struct Service(Child);
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn service(cmd: &mut Command, ready: impl Fn() -> bool) -> Service {
    let mut child = Service(cmd.stdin(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(
            child.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "starting {cmd:?}"
        );
        if ready() {
            return child;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

#[derive(Clone)]
struct Host {
    origin: &'static str,
    http: SocketAddr,
    tls: SocketAddr,
    checkpoint: PathBuf,
    ca: PathBuf,
}

impl Host {
    fn new(root: &Path, origin: &'static str) -> Self {
        let host = Self::unissued(root, origin);
        host.rotate();
        host
    }
    fn unissued(root: &Path, origin: &'static str) -> Self {
        let dir = root.join(origin);
        td_fs::private_dir(&dir).unwrap();
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let tls = TcpListener::bind("127.0.0.1:0").unwrap();
        Self {
            origin,
            http: http.local_addr().unwrap(),
            tls: tls.local_addr().unwrap(),
            checkpoint: dir.join("state"),
            ca: dir.join("root.pem"),
        }
    }
    fn rotate(&self) {
        let mut state = State::initial().unwrap();
        let pair = issue_for(&state, self.origin);
        let key = state.certificate_key.clone();
        state.expires_ms = 2051222400000;
        state.next_ms = state.expires_ms - 86400000;
        self.install(&state, Some((&pair, key.as_bytes())));
    }
    fn install(&self, state: &State, pair: Option<(&[u8], &[u8])>) {
        if let Some((pair, _)) = pair {
            let n = pair
                .windows(27)
                .enumerate()
                .filter(|(_, s)| *s == b"-----BEGIN CERTIFICATE-----")
                .nth(1)
                .unwrap()
                .0;
            fs::write(&self.ca, &pair[n..]).unwrap();
        }
        let settings = Settings {
            directory: "https://localhost/directory".into(),
            contact: "operator@example.test".into(),
            names: vec![self.origin.into()],
        };
        let current = std::sync::RwLock::new(acme::challenge::Current {
            names: settings.names.clone(),
            token: String::new(),
            authorization: String::new(),
            expires: Instant::now(),
        });
        let alloc = td_alloc::Alloc::UNLIMITED;
        let mut file =
            td_https::Account::open(&self.checkpoint, &settings, &current, &alloc).unwrap();
        file.save(state, pair).unwrap();
    }

    fn command(&self, socket: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-https"));
        cmd.env_clear()
            .args([
                self.origin,
                "operator@example.test",
                "https://localhost/directory",
            ])
            .arg(&self.checkpoint)
            .arg(socket);
        cmd.args([self.http.to_string(), self.tls.to_string()]);
        cmd.arg("--accept-terms");
        if self.origin != "localhost" {
            cmd.args(["--session-cookie", "__Host-td-review"]);
        }
        cmd
    }

    fn gateway(&self, socket: &Path) -> Service {
        service(&mut self.command(socket), || {
            self.try_http("GET / HTTP/1.1\r\nHost: ", "", "").is_some()
        })
    }

    fn stalled_clients(&self) {
        let peers: Vec<_> = (0..6)
            .map(|_| {
                let s = TcpStream::connect_timeout(&self.tls, WAIT).unwrap();
                s.set_nonblocking(true).unwrap();
                s
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        let count_closed = || {
            peers
                .iter()
                .filter(|s| match s.peek(&mut [0]) {
                    Ok(0) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
                    result => panic!("unexpected handshake read: {result:?}"),
                })
                .count()
        };
        while count_closed() < 2 {
            assert!(
                Instant::now() < deadline,
                "one peer consumed more than four workers"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Admissions race across eight acceptors. Either pair can be closed.
        let extra = TcpStream::connect_timeout(&self.tls, Duration::from_secs(2)).unwrap();
        extra
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(extra.peek(&mut [0]).unwrap(), 0);
        assert_eq!(count_closed(), 2);
        drop(peers);
        while self.try_http("GET / HTTP/1.1\r\nHost: ", "", "").is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(Instant::now() < deadline);
    }

    fn try_http(&self, line: &str, headers: &str, body: &str) -> Option<String> {
        self.request(self.origin, line, headers, body)
    }

    fn request(&self, authority: &str, line: &str, headers: &str, body: &str) -> Option<String> {
        let socket = TcpStream::connect_timeout(&self.tls, Duration::from_secs(1)).ok()?;
        let clock: Arc<dyn Clock> = Arc::new(RuntimeClock::new());
        let cap = Deadline::after(clock.monotonic().unwrap(), 30000).unwrap();
        let trust = TrustStore::from_pem(&fs::read(&self.ca).unwrap()).unwrap();
        let config = ClientConfig::new(
            &trust,
            Arc::new(ClockHandle::new(TlsClockSource::new(clock.clone()))),
            TlsProtocol::Http1,
        )
        .unwrap();
        let session = TlsSession::client(Arc::new(config), self.origin).unwrap();
        let mut conn = TlsIo::new(
            TcpTransport::from_stream(socket).ok()?,
            session,
            clock,
            cap,
            cap,
            Box::new([0; TLS_WIRE_BYTES]),
            Box::new([0; TLS_WIRE_BYTES]),
        )
        .unwrap();
        let deadline = Instant::now() + WAIT;
        let pause = || {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2))
        };
        while conn.handshake().ok()?.is_none() {
            pause();
        }
        let request = format!(
            "{line}{}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            authority,
            body.len()
        );
        let mut data = request.as_bytes();
        while !data.is_empty() {
            match conn.write(data).unwrap() {
                IoProgress::Bytes(n) if n > 0 => data = &data[n..],
                IoProgress::Pending => pause(),
                _ => panic!("write failed"),
            }
        }
        while conn.flush().unwrap() != FlushProgress::Complete {
            pause();
        }
        let mut response = Vec::new();
        let mut buf = [0; 16384];
        loop {
            match conn.read(&mut buf).unwrap() {
                IoProgress::Bytes(n) if n > 0 => response.extend_from_slice(&buf[..n]),
                IoProgress::Closed => break,
                IoProgress::Pending => pause(),
                _ => panic!("read failed"),
            }
            assert!(response.len() < 4 << 20);
        }
        Some(String::from_utf8(response).unwrap())
    }

    fn page(&self, path: &str, cookie: &str, body: &str, status: u16) -> String {
        let method = if body.is_empty() { "GET" } else { "POST" };
        let req = format!("{method} {path} HTTP/1.1\r\nHost: ");
        let headers=format!("Origin: https://{}\r\nSec-Fetch-Site: same-origin\r\nCookie: {cookie}\r\nContent-Type: application/x-www-form-urlencoded\r\n",self.origin);
        let response = self.try_http(&req, &headers, body).unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "unexpected response on {path}"
        );
        response
    }
    /// A POST that succeeds, answered by a redirect to the page showing it.
    fn submit(&self, cookie: &str, body: &str, target: &str) {
        let response = self.page("/", cookie, body, 303);
        let location = response.split_once("\r\nLocation: ").unwrap().1;
        let location = location.split_once("\r\n").unwrap().0;
        assert_eq!(location, target.trim_start_matches('/'));
    }
}

fn session(page: &str) -> &str {
    let value = page.split_once("\r\nSet-Cookie: ").unwrap().1;
    assert!(value.contains("; Path=/; Secure; HttpOnly; SameSite=Strict;"));
    value.split_once(';').unwrap().0
}
fn form(page: &str, action: &str) -> String {
    let button = page
        .split_once(&format!("name=\"{action}\" value=\""))
        .unwrap()
        .1;
    format!("{action}={}", button.split_once('"').unwrap().0)
}

// Keep the TLS fixture on this side of the crypto dependency boundary.
// The browser sends the request line, its own headers and body to this
// one-origin test transport; the gateway sees them over verified TLS.
#[test]
#[ignore = "requires the td-web test binary and the forge qualification inputs"]
fn qualify_td_web_https() {
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixListener;
    let Some(binary) = std::env::var_os("TD_TEST_WEB").map(PathBuf::from) else {
        return;
    };
    assert!(
        binary.is_absolute() && binary.is_file(),
        "TD_TEST_WEB: {binary:?}"
    );
    let tmp = td_fs::TempDir::new("browser-tls").unwrap();
    let private = tmp.join("private");
    td_fs::private_dir(&private).unwrap();
    let host = Host::new(tmp.path(), REVIEW);
    let _gateway = host.gateway(&private.join("review.sock"));
    let listener = UnixListener::bind(tmp.join("client.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut web = Service(
        Command::new(binary)
            .stdin(Stdio::null())
            .args([
                "--ignored",
                "--exact",
                "app::tests::forge::qualify_forge_review_site",
            ])
            .env("TD_WEB_FORGE_QUALIFY", "1")
            .env("TD_WEB_TLS_ROOT", tmp.path())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut requests = 0;
    loop {
        assert!(Instant::now() < deadline, "browser qualification timed out");
        if let Some(status) = web.0.try_wait().unwrap() {
            assert!(
                status.success() && requests > 0,
                "{status}, {requests} requests"
            );
            return;
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        let mut request = String::new();
        (&mut stream)
            .take(65537)
            .read_to_string(&mut request)
            .unwrap();
        assert!(request.len() <= 65536);
        let (line, rest) = request.split_once("\r\n").unwrap();
        let (headers, body) = rest.split_once("\r\n\r\n").unwrap();
        let reply = host
            .try_http(
                &format!("{line}\r\nHost: "),
                &format!("{headers}\r\n"),
                body,
            )
            .unwrap();
        stream.write_all(reply.as_bytes()).unwrap();
        requests += 1;
    }
}

#[test]
fn handshake_limit_and_recovery() {
    let tmp = td_fs::TempDir::new("https-peers").unwrap();
    let host = Host::new(tmp.path(), "localhost");
    let _gateway = host.gateway(&tmp.join("missing.sock"));
    host.stalled_clients();
}

#[test]
#[ignore = "requires release forge, td-db-server, git and a private test root"]
fn qualify_forge_https() {
    if std::env::var("TD_FORGE_HTTPS_QUALIFY").as_deref() != Ok("1") {
        return;
    }
    for format in ["sha1", "sha256"] {
        exercise(format);
    }
}

fn exercise(format: &str) {
    let input = |name: &str| {
        let path =
            PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("missing {name}")));
        assert!(path.is_absolute() && path.is_file(), "{name}: {path:?}");
        path
    };
    let tool = input("TD_TEST_FORGE");
    let db = input("TD_TEST_DB_SERVER");
    let schema = input("TD_TEST_FORGE_SCHEMA");
    let tmp = td_fs::TempDir::new("forge-tls").unwrap();
    let dir = tmp.path();
    let git = |args: &[&str]| {
        run(Command::new("git")
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TD_TEST_FORGE", &tool)
            .env("TD_FORGE_RUN", dir.join("run"))
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args))
    };
    let forge = |args: &[&str]| {
        let mut cmd = Command::new(&tool);
        cmd.current_dir(dir)
            .env_clear()
            .env("TD_FORGE_RUN", dir.join("run"))
            .args(args);
        cmd
    };
    let f = |args: &[&str]| run(&mut forge(args));
    for name in ["run", "private"] {
        td_fs::private_dir(&dir.join(name)).unwrap();
    }
    let gid = fs::metadata("/proc/self").unwrap().gid();
    fs::write(
        dir.join("config"),
        format!(
            "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {gid} quota 8\n"
        ),
    )
    .unwrap();
    run(Command::new(&db)
        .current_dir(dir)
        .args(["create", "--store", "db", "--size", "64M", "--schema"])
        .arg(schema));
    let _db = service(
        Command::new(&db)
            .current_dir(dir)
            .args(["serve", "--store", "db", "--config", "config", "--run"])
            .arg(dir.join("run")),
        || dir.join("run/forge/socket").exists(),
    );
    git(&["init", "-b", "main", &format!("--object-format={format}")]);
    git(&["commit", "--allow-empty", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["bundle", "create", "base.bundle", MAIN]);
    f(&["init", "repo", format]);
    f(&["update-refs", "repo", MAIN, "-", "base.bundle"]);
    f(&["protect-main", "repo", &base, "0", "candidate", SUITE]);
    f(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    git(&["branch", "work"]);
    git(&["symbolic-ref", "HEAD", "refs/heads/work"]);
    let review = Host::new(dir, REVIEW);
    let private = dir.join("private/review.sock");
    let app = service(
        &mut forge(&["review-scgi", "repo", REVIEW, "alex", "private"]),
        || private.exists(),
    );
    let mut gateway = review.gateway(&private);
    review.stalled_clients();
    review.page("/", "", "", 401);
    let page = review.page("/", "", "pair=start", 200);
    let code = page
        .split_once("td-forge pair-review RUN ")
        .unwrap()
        .1
        .split_once('<')
        .unwrap()
        .0;
    f(&["pair-review", "private", code]);
    let claim = review.page("/", session(&page), "pair=claim", 200);
    let auth = session(&claim);
    f(&[
        "set-advisor",
        "repo",
        "0",
        "critic",
        "vendor/reviewer-1",
        "103",
    ]);
    let mut prior = base.clone();
    for (i, revision) in [3, 5].into_iter().enumerate() {
        let name = format!("revision-{i}");
        fs::write(dir.join(&name), "content").unwrap();
        git(&["add", "--force", "--", &name]);
        git(&["commit", "-m", &name]);
        let topic = git(&["rev-parse", "HEAD"]);
        let reference = format!("{revision}:{topic}");
        git(&[
            "push",
            r#"--receive-pack="$TD_TEST_FORGE" receive-pack refs/heads/work/topic"#,
            &format!("file://{}/repo", dir.display()),
            &format!("HEAD:{TOPIC}"),
        ]);
        let row = f(&[
            "prepare",
            "repo",
            TOPIC,
            &reference,
            &prior,
            &topic,
            "Tester <test@example.invalid> 1760000000 +0230",
            "0",
        ]);
        let fields: Vec<_> = row.split_whitespace().collect();
        let (ticket, result, context) = (fields[1], fields[5], fields[11]);
        f(&["start-check", "repo", TOPIC, &reference, context, "0"]);
        f(&[
            "finish-check",
            "repo",
            TOPIC,
            &reference,
            context,
            "1",
            "pass",
            SUITE,
        ]);
        let link = format!("/?pr={ticket}");
        let page = review.page(&link, auth, "", 200);
        if i == 0 {
            assert!(page.contains("Preview before sending") && page.contains("USD 1.03"));
            let target = format!("/?brief={ticket}");
            let preview = review.page(&target, auth, "", 200);
            assert!(preview.contains("vendor/reviewer-1") && preview.contains(&name));
            let consent = form(&preview, "brief");
            review.page("/", "", &consent, 401);
            review.submit(auth, &consent, &target);
            review.page("/", auth, &consent, 409);
            let cancel = form(&review.page(&target, auth, "", 200), "brief");
            assert!(cancel.starts_with("brief=cancel."));
            review.submit(auth, &cancel, &target);
            assert!(review
                .page(&target, auth, "", 200)
                .contains("Canceled by alex"));
        }
        let land = form(&page, "approve-land");
        review.submit(auth, &land, &format!("/?history={ticket}"));
        review.page("/", auth, &land, 409);
        assert!(f(&["show-ref", "repo"])
            .lines()
            .any(|line| line == format!("{result} {MAIN}")));
        if i == 0 {
            // The session lives in the handler, so it survives a new
            // certificate and a gateway restart.
            drop(gateway);
            let old = fs::read(&review.ca).unwrap();
            review.rotate();
            assert_ne!(old, fs::read(&review.ca).unwrap());
            gateway = review.gateway(&private);
            review.page("/", auth, "", 200);
        }
        prior = result.to_owned();
    }
    f(&["revoke-review", "private"]);
    review.page("/", auth, "", 401);
    let start = review.page("/", "", "pair=start", 200);
    f(&["pair-review", "private", pairing_code(&start)]);
    let auth = session(&review.page("/", session(&start), "pair=claim", 200)).to_owned();
    review.page("/", &auth, "", 200);
    // A rename restarts both services for the new name.
    drop(gateway);
    drop(app);
    let stale = Host {
        origin: RENAMED,
        ..review.clone()
    };
    let mut refused = Service(
        stale
            .command(&private)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = refused.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the old name's checkpoint served"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(!status.success());
    fs::remove_file(&private).unwrap();
    let renamed = Host::new(dir, RENAMED);
    let _app = service(
        &mut forge(&["review-scgi", "repo", RENAMED, "alex", "private"]),
        || private.exists(),
    );
    let _gateway = renamed.gateway(&private);
    renamed.page("/", &auth, "", 401);
    let start = renamed.page("/", "", "pair=start", 200);
    assert!(start.contains(&format!("https://{RENAMED}/")));
    f(&["pair-review", "private", pairing_code(&start)]);
    let auth = session(&renamed.page("/", session(&start), "pair=claim", 200)).to_owned();
    assert!(f(&["show-ref", "repo"]).contains(&prior));
    renamed.page("/", &auth, "", 200);
}

fn pairing_code(page: &str) -> &str {
    page.split_once("td-forge pair-review RUN ")
        .unwrap()
        .1
        .split_once('<')
        .unwrap()
        .0
}
