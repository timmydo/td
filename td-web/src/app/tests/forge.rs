//! Opt-in qualification of td-web against a real local forge's private
//! review site (td-forge/OPERATOR.md, "Review in a browser"): a fetcher
//! speaks SCGI to `td-forge review-scgi` as the private gateway does
//! (td-https's session profile), and the window pairs, browses, comments,
//! reviews and signs out. The CGI operator profile edits builder capacity.

use super::*;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

const HOST: &str = "review.example.test";
const COOKIE: &str = "__Host-td-review";
const TOPIC: &str = "refs/heads/work/topic";
const MAIN: &str = "refs/heads/main";
const SUITE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WHO: &str = "Tester <test@example.invalid> 1760000000 +0230";

/// The operator CGI profile and the private gateway's mapping (td-https `gateway.rs`, session
/// profile): the path must be `/`, the body at most 1024 bytes, the
/// session cookie once with a value; only its pair and
/// the browser's own `origin` are forwarded, and the reply is CGI's.
/// Refusals no request of td-web's can meet (framing, encodings, a
/// GET with a body, an explicitly empty `Origin`) are not modelled.
/// Tls forwards the request to the td-https fixture for real gateway handling.
enum Gateway {
    Session(PathBuf),
    Tls(PathBuf),
    Operator { tool: PathBuf, root: PathBuf },
}

impl Gateway {
    fn exchange(
        &self,
        method: &str,
        url: &str,
        cookie: &str,
        origin: &str,
        body: Option<crate::fetch::Body<'_>>,
    ) -> Result<Reply, String> {
        let url = td_url::Url::parse(url).map_err(|e| e.to_string())?;
        if !url.https || url.destination.host != HOST {
            return Err(format!("no route to {}", url.text()));
        }
        let target = url.path_and_query();
        if let Self::Tls(socket) = self {
            let mut request = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\n");
            if !cookie.is_empty() {
                request.push_str(&format!("Cookie: {cookie}\r\n"));
            }
            if !origin.is_empty() {
                request.push_str(&format!("Origin: {origin}\r\n"));
            }
            if let Some(body) = body {
                request.push_str(&format!("Content-Type: {}\r\n", body.media));
            }
            request.push_str("\r\n");
            let mut stream = UnixStream::connect(socket).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.set_write_timeout(Some(WAIT)).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            if let Some(body) = body {
                stream.write_all(body.bytes).unwrap();
            }
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            let mut raw = Vec::new();
            stream.take((4 << 20) + 1).read_to_end(&mut raw).unwrap();
            assert!(raw.len() <= 4 << 20);
            return parse_reply(&raw);
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != "/" {
            return Ok(answer(400, b"Invalid request."));
        }
        if let Self::Operator { tool, root } = self {
            let mut cmd = Command::new(tool);
            cmd.current_dir(root)
                .env_clear()
                .env("TD_FORGE_RUN", root.join("run"))
                .args(["review-cgi", "repo", HOST, "alex"])
                .env("HTTPS", "on")
                .env("HTTP_HOST", HOST)
                .env("REMOTE_USER", "alex")
                .env("REQUEST_METHOD", method)
                .env("QUERY_STRING", query);
            let mut input = "";
            if let Some(body) = body {
                cmd.env("CONTENT_LENGTH", body.bytes.len().to_string())
                    .env("CONTENT_TYPE", body.media)
                    .env("HTTP_ORIGIN", origin);
                input = std::str::from_utf8(body.bytes).unwrap();
            }
            return parse_reply(run(&mut cmd, input).as_bytes());
        }
        // The session profile's refusals that a browser's request can
        // meet: a body past 1024 bytes, and the session cookie twice or
        // without a value.
        let mut token = "";
        for pair in cookie.split(';').map(str::trim) {
            let named = pair.split_once('=').map_or(pair, |(n, _)| n);
            if named.trim() == COOKIE {
                if !token.is_empty() || named != COOKIE || !pair.contains('=') {
                    return Ok(answer(400, b"Invalid request."));
                }
                token = pair;
            }
        }
        let (bytes, media) = body.map_or((&b""[..], ""), |b| (b.bytes, b.media));
        if bytes.len() > 1024 {
            return Ok(answer(400, b"Invalid request."));
        }
        let fields = format!(
            "CONTENT_LENGTH\0{}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0{path}\0\
             QUERY_STRING\0{query}\0CONTENT_TYPE\0{media}\0HTTPS\0on\0HTTP_HOST\0{HOST}\0\
             HTTP_COOKIE\0{token}\0HTTP_ORIGIN\0{origin}\0",
            bytes.len()
        );
        let Self::Session(socket) = self else {
            return Err("expected a session gateway".into());
        };
        let mut stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
        stream
            .write_all(format!("{}:{fields},", fields.len()).as_bytes())
            .and_then(|()| stream.write_all(bytes))
            .map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        parse_reply(&raw)
    }
}

fn parse_reply(raw: &[u8]) -> Result<Reply, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no CGI head")?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|e| e.to_string())?;
    let mut reply = Reply {
        body: raw[split + 4..].to_vec(),
        ..Reply::default()
    };
    let status_code = |s: &str| -> Result<u16, &str> {
        let digits = s
            .split(' ')
            .next()
            .filter(|d| d.len() == 3)
            .ok_or("bad status")?;
        digits
            .parse()
            .ok()
            .filter(|&code| (100..600).contains(&code))
            .ok_or("bad status")
    };
    let http = head.starts_with("HTTP/1.1 ");
    for (index, line) in head.split("\r\n").enumerate() {
        if let Some(status) = line.strip_prefix("HTTP/1.1 ").filter(|_| index == 0) {
            reply.status = status_code(status)?;
            continue;
        }
        let (name, value) = line.split_once(": ").ok_or("bad CGI header")?;
        if !http && name.eq_ignore_ascii_case("status") {
            reply.status = status_code(value)?;
        } else {
            reply
                .headers
                .push((name.to_ascii_lowercase(), value.to_string()));
        }
    }
    if reply.status == 0 {
        return Err("missing status".into());
    }
    Ok(reply)
}

fn answer(status: u16, body: &[u8]) -> Reply {
    Reply {
        status,
        headers: vec![("content-type".into(), "text/plain".into())],
        body: body.to_vec(),
        ..Reply::default()
    }
}

impl Fetcher for Gateway {
    fn get(&self, url: &str, _: Ask, cookie: &str) -> Result<Reply, String> {
        self.exchange("GET", url, cookie, "", None)
    }

    fn post(
        &self,
        url: &str,
        _: Ask,
        cookie: &str,
        origin: &str,
        body: crate::fetch::Body<'_>,
    ) -> Result<Reply, String> {
        self.exchange("POST", url, cookie, origin, Some(body))
    }
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn service(cmd: &mut Command, ready: impl Fn() -> bool) -> Service {
    let mut child = Service(cmd.stdin(Stdio::null()).spawn().unwrap());
    let deadline = std::time::Instant::now() + WAIT;
    while !ready() {
        assert!(child.0.try_wait().unwrap().is_none(), "{cmd:?} ended");
        assert!(std::time::Instant::now() < deadline, "starting {cmd:?}");
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    child
}

fn run(cmd: &mut Command, input: &str) -> String {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn input(name: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("missing {name}")));
    assert!(path.is_absolute() && path.is_file(), "{name}: {path:?}");
    path
}

/// A forge with one prepared submission of a tracked task.
struct Forge {
    // The servers stop before their directory goes.
    _review: Service,
    _db: Service,
    tool: PathBuf,
    dir: td_fs::TempDir,
    ticket: String,
    candidate: String,
}

impl Forge {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.tool);
        cmd.current_dir(self.dir.path())
            .env_clear()
            .env("TD_FORGE_RUN", self.dir.path().join("run"))
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        run(&mut self.command(args), "")
    }

    fn start(large: bool, tls: Option<&std::path::Path>) -> Self {
        Self::prepared(large, tls, true)
    }
    fn prepared(large: bool, tls: Option<&std::path::Path>, passing: bool) -> Self {
        Self::session(large, tls, passing, false)
    }
    fn session(large: bool, tls: Option<&std::path::Path>, passing: bool, keys: bool) -> Self {
        let tool = input("TD_TEST_FORGE");
        let db = input("TD_TEST_DB_SERVER");
        let schema = input("TD_TEST_FORGE_SCHEMA");
        let dir = td_fs::TempDir::new("td-web-forge").unwrap();
        let root = dir.path().to_path_buf();
        for name in ["run", "private"] {
            td_fs::private_dir(&root.join(name)).unwrap();
        }
        let gid = std::os::unix::fs::MetadataExt::gid(&std::fs::metadata("/proc/self").unwrap());
        std::fs::write(
            root.join("config"),
            format!(
                "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {gid} quota 8\n"
            ),
        )
        .unwrap();
        run(
            Command::new(&db)
                .current_dir(&root)
                .args(["create", "--store", "db", "--size", "64M", "--schema"])
                .arg(&schema),
            "",
        );
        let db = service(
            Command::new(&db)
                .current_dir(&root)
                .args(["serve", "--store", "db", "--config", "config", "--run"])
                .arg(root.join("run")),
            || root.join("run/forge/socket").exists(),
        );
        let git = |args: &[&str], ssh: bool| {
            let mut cmd = Command::new("git");
            cmd.current_dir(&root)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("TD_FORGE_TEST", &tool)
                .env("TD_FORGE_RUN", root.join("run"))
                .args([
                    "-c",
                    "user.name=Tester",
                    "-c",
                    "user.email=test@example.invalid",
                ]);
            // The exact command Git sent to SSH, as data to the forced one.
            if ssh {
                cmd.env("GIT_SSH_VARIANT", "simple")
                    .env("TD_TEST_REPO", root.join("repo"))
                    .env(
                        "GIT_SSH_COMMAND",
                        r#"sh -c 'SSH_ORIGINAL_COMMAND="$2" exec "$TD_FORGE_TEST" ssh "$TD_TEST_REPO" td.git alpha' channel"#,
                    );
            }
            run(cmd.args(args), "")
        };
        let forge = |args: &[&str], stdin: &str| {
            run(
                Command::new(&tool)
                    .current_dir(&root)
                    .env_clear()
                    .env("TD_FORGE_RUN", root.join("run"))
                    .args(args),
                stdin,
            )
        };
        git(&["init", "-b", "main", "--object-format=sha256"], false);
        git(&["commit", "--allow-empty", "-m", "base"], false);
        let base = git(&["rev-parse", "HEAD"], false);
        git(&["bundle", "create", "base.bundle", MAIN], false);
        forge(&["init", "repo", "sha256"], "");
        forge(&["update-refs", "repo", MAIN, "-", "base.bundle"], "");
        forge(
            &["protect-main", "repo", &base, "0", "candidate", SUITE],
            "",
        );
        forge(&["set-agent", "repo", "alpha", "0", TOPIC, "write"], "");
        let agents = forge(&["agents", "repo"], "");
        let grant = agents.split_whitespace().nth(1).unwrap().to_owned();
        forge(
            &[
                "assign-task",
                "repo",
                "alpha",
                &grant,
                &base,
                "desk",
                "tools",
                "issue-42",
            ],
            "Correct the parser",
        );
        git(&["checkout", "-b", "work/topic"], false);
        std::fs::write(root.join("notes"), "line one\nline two\n").unwrap();
        git(&["add", "notes"], false);
        git(&["commit", "-m", "Add notes"], false);
        std::fs::write(root.join("notes"), "line zero\nline two\n").unwrap();
        if large {
            // Together these are more than one page may hold.
            for n in 0..18 {
                let line = format!("sample {n:02} {}\n", "abcdefghij".repeat(11));
                std::fs::write(root.join(format!("sample-{n:02}")), line.repeat(1024)).unwrap();
            }
            git(&["add", "--", "sample-*"], false);
        }
        git(&["commit", "-am", "Reword the first note"], false);
        git(&["push", "host:td.git", "HEAD"], true);
        let tip = git(&["rev-parse", "HEAD"], false);
        let pin = format!("3:{tip}");
        let row = forge(&["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "0"], "");
        let fields: Vec<&str> = row.split_whitespace().collect();
        let (ticket, context) = (fields[1].to_owned(), fields[11]);
        if passing {
            forge(&["set-builder", "repo", "desk", "0", "1", "1"], "");
            let verdict = format!("read -r id rest; cat > /dev/null; echo \"$id pass {SUITE}\"");
            let status = ["check-status", "repo", TOPIC, &pin, context];
            drop(service(
                Command::new(&tool)
                    .current_dir(&root)
                    .env_clear()
                    .env("TD_FORGE_RUN", root.join("run"))
                    .args(["work-checks", SUITE, "live", "--"])
                    .args(["/bin/sh", "-c", &verdict, "--connect"])
                    .arg(&tool)
                    .args([
                        "serve-builder",
                        "repo",
                        "desk",
                        "Tester <test@example.invalid>",
                        SUITE,
                    ]),
                || forge(&status, "").contains(" pass "),
            ));
        }
        let private = tls.unwrap_or(&root).join("private");
        let socket = private.join("review.sock");
        let review = service(
            Command::new(&tool)
                .current_dir(&root)
                .env_clear()
                .env("TD_FORGE_RUN", root.join("run"))
                .args(["review-scgi", "repo", HOST, "alex"])
                .arg(&private)
                .args(if keys {
                    &["--passkeys", "keys"][..]
                } else {
                    &[]
                }),
            || socket.exists(),
        );
        Self {
            _review: review,
            _db: db,
            tool,
            dir,
            ticket,
            candidate: fields[5].to_owned(),
        }
    }
}

/// The element of the page shown that `matches` picks.
fn element(app: &App, matches: impl Fn(&td_html::document::Element) -> bool) -> NodeId {
    laid(app)
        .tree()
        .document()
        .nodes()
        .find(|(_, n)| n.element().is_some_and(&matches))
        .map(|(node, _)| node)
        .unwrap_or_else(|| panic!("no such element on {}", page_text(app)))
}

/// The submit button named `name`, its value starting with `value`.
fn button(app: &App, name: &str, value: &str) -> NodeId {
    element(app, |e| {
        named(e, "button")
            && e.attribute("name") == Some(name)
            && e.attribute("value").is_some_and(|v| v.starts_with(value))
    })
}

/// Presses `node`, a button, by the keyboard as a person does.
fn press(app: &mut App, node: NodeId) {
    app.focus_control(node);
    assert_eq!(app.focused(), Some(node));
    key(app, "space");
    settle(app);
}

/// Follows the link of the focus ring whose `href` is `href`, as a click
/// does.
fn follow(app: &mut App, href: &str) {
    let laid = laid(app);
    let document = laid.tree().document();
    let index = app
        .current
        .view
        .ring(laid)
        .iter()
        .position(|(node, _)| {
            document
                .node(*node)
                .and_then(|n| n.element())
                .and_then(|e| e.attribute("href"))
                == Some(href)
        })
        .unwrap_or_else(|| panic!("no link to {href} on {}", page_text(app)));
    app.follow_link(index, false);
    settle(app);
}

/// The text of the page's first `code` element.
fn code_text(app: &App) -> String {
    let text = page_text(app);
    let node = element(app, |e| named(e, "code"));
    let laid = laid(app);
    let tree = laid.tree().document();
    let mut out = String::new();
    for (_, n) in tree.children(node) {
        if let Some(t) = n.text() {
            out.push_str(t);
        }
    }
    assert!(!out.is_empty(), "{text}");
    out
}

#[test]
#[ignore = "requires release forge, td-db-server, git and a private test root"]
fn qualify_forge_review_site() {
    if std::env::var("TD_WEB_FORGE_QUALIFY").as_deref() != Ok("1") {
        return;
    }
    if let Some(root) = std::env::var_os("TD_WEB_TLS_ROOT").map(PathBuf::from) {
        assert!(
            root.is_absolute() && root.is_dir(),
            "TD_WEB_TLS_ROOT: {root:?}"
        );
        qualify_decision("approve-land", Some(&root));
        return;
    }
    qualify_passkey();
    qualify_log();
    qualify_builder();
    for decision in [
        "approve-land",
        "land",
        "changes",
        "deferred",
        "rejected",
        "share",
    ] {
        qualify_decision(decision, None);
    }
}

// A throwaway authenticator at the browser boundary. The server supplies
// its own script and challenge, checks the proof and consumes the POST.
fn qualify_passkey() {
    use td_primitives::ec::p256::SecretKey;
    use td_primitives::sha::{Digest, Sha256};
    let forge = Forge::session(false, None, true, true);
    let mut app = app_over(Arc::new(Gateway::Session(
        forge.dir.path().join("private/review.sock"),
    )));
    app.script = true;
    typed(&mut app, &format!("https://{HOST}/"));
    let secret = SecretKey::generate().unwrap();
    let mut handle = None;
    let id = [41; 64];
    for action in ["register", "signin"] {
        let submit = button(&app, "passkey", action);
        press(&mut app, submit);
        wait(&mut app, |a| a.current.task.is_none());
        relaid(&mut app);
        let start = element(&app, |e| {
            named(e, "button") && e.attribute("type") == Some("button")
        });
        let hit = on_control(&app, start);
        app.click_at(hit, 5000);
        wait(&mut app, |a| a.current.task.is_none());
        assert!(app.passkey.is_some(), "{}: {}", action, page_text(&app));
        let _ = window_pixels(&mut app);
        let prompt = app.passkey.as_ref().unwrap();
        let site = prompt.ceremony().unwrap();
        assert_eq!(site.host, HOST);
        let mut auth = Sha256::digest(HOST.as_bytes()).to_vec();
        let signature;
        let (user, sig): (&[u8], &[u8]) = if action == "register" {
            handle = Some(site.handle.unwrap());
            auth.extend_from_slice(&[0x45, 0, 0, 0, 0]);
            auth.extend_from_slice(&[0; 16]);
            auth.extend_from_slice(&[0, 64]);
            auth.extend_from_slice(&id);
            let public = secret.public_key().unwrap();
            auth.extend_from_slice(&[0xa5, 1, 2, 3, 0x26, 0x20, 1, 0x21, 0x58, 32]);
            auth.extend_from_slice(&public[1..33]);
            auth.extend_from_slice(&[0x22, 0x58, 32]);
            auth.extend_from_slice(&public[33..]);
            (&[], &[])
        } else {
            assert!(site.handle.is_none());
            auth.extend_from_slice(&[5, 0, 0, 0, 1]);
            let mut message = auth.clone();
            message.extend_from_slice(&site.client_hash);
            signature = secret.sign_sha256(&message).unwrap();
            (handle.as_ref().unwrap(), &signature)
        };
        let answer = prompt
            .simulated(
                td_fido::fido_pin::SiteReply {
                    authenticator: &auth,
                    raw_id: &id,
                    user,
                    signature: sig,
                },
                &app.window_budget,
            )
            .unwrap();
        app.finish_key_prompt(Some(answer));
        wait(&mut app, |a| a.current.task.is_none());
        settle(&mut app);
        assert!(app.current.posted.as_ref().unwrap().body.is_none());
        if action == "register" {
            assert!(
                page_text(&app).contains("Approve this passkey"),
                "{}",
                page_text(&app)
            );
            let code = code_text(&app);
            forge.run(&[
                "register-passkey",
                "private",
                code.split_ascii_whitespace().last().unwrap(),
            ]);
            // The button carries the proposal, whose JSON opens it.
            let submit = button(&app, "passkey", "ey");
            press(&mut app, submit);
            wait(&mut app, |a| a.current.task.is_none());
            relaid(&mut app);
            assert!(
                page_text(&app).contains("Passkey registered"),
                "{}",
                page_text(&app)
            );
        }
    }
    assert!(page_text(&app).contains("Signed in"), "{}", page_text(&app));
    follow(&mut app, "/");
    assert_eq!(app.title(), "Review · td-forge - td-web");
}

// A real local worker channel with a test-owned log and no verdict.
fn qualify_log() {
    let forge = Forge::prepared(false, None, false);
    forge.run(&["set-builder", "repo", "desk", "0", "9", "1"]);
    let mut worker = Service(
        forge
            .command(&[
                "serve-ready",
                "repo",
                "desk",
                "Scheduler <s@example.test>",
                SUITE,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut tx = worker.0.stdin.take().unwrap();
    let mut rx = worker.0.stdout.take().unwrap();
    tx.write_all(b"td-forge check 4\n").unwrap();
    tx.write_all(&[0xaa; 32]).unwrap();
    let mut frame = [0; 19];
    rx.read_exact(&mut frame).unwrap();
    assert_eq!(&frame, b"td-forge check 1\n\0\0");
    tx.write_all(b"+").unwrap();
    rx.read_exact(&mut frame).unwrap();
    assert_eq!(&frame[..17], b"td-forge check 1\n");
    let size = u16::from_be_bytes(*frame.last_chunk().unwrap());
    assert_ne!(size, 0);
    let mut bytes = [0; 8];
    rx.read_exact(&mut bytes).unwrap();
    let mut header = vec![0; usize::from(size)];
    rx.read_exact(&mut header).unwrap();
    let header = String::from_utf8(header).unwrap();
    let job = header.split_whitespace().next().unwrap();
    let length = u64::from_be_bytes(bytes);
    assert!(length < 1024 * 1024);
    let mut bundle = vec![0; 4 + length as usize];
    rx.read_exact(&mut bundle).unwrap();
    let mut send = |output: &[u8]| {
        tx.write_all(&(0x8000_0000 | output.len() as u32).to_be_bytes())
            .unwrap();
        tx.write_all(output).unwrap();
    };
    let mut app = app_over(Arc::new(Gateway::Operator {
        tool: forge.tool.clone(),
        root: forge.dir.path().to_owned(),
    }));
    let href = format!("?log={job}");
    let url = format!("https://{HOST}/{href}");
    app.clock.fixed = Some(1);
    typed(&mut app, &url);
    let update = |app: &mut App, needle: &str| {
        let deadline = std::time::Instant::now() + WAIT;
        while !page_text(app).contains(needle) {
            assert!(std::time::Instant::now() < deadline, "{}", page_text(app));
            app.clock.fixed = Some(app.current.refresh.unwrap());
            app.poll(0);
            settle(app);
            assert_eq!(app.address.text(), url);
        }
    };
    assert_eq!(app.current.refresh, Some(2001), "{}", page_text(&app));
    send(b"first line\n</pre><script>literal</script>\r\n");
    update(&mut app, "<script>literal</script>");
    assert!(app.back.is_empty());
    check_palettes(&mut app, "Live");
    follow(&mut app, &format!("{href}&offset=0"));
    assert!(page_text(&app).contains("Paused"));
    assert!(app.current.refresh.is_none());
    follow(&mut app, &href);
    assert!(app.current.refresh.is_some());
    send(b"second line\n");
    update(&mut app, "second line");
    assert!(app.current.refresh.is_some());
    key(&mut app, "Escape");
    assert_eq!(app.status_text(), "automatic refresh stopped");
    assert!(app.current.refresh.is_none());
    drop(tx);
    assert!(!worker.0.wait().unwrap().success());
    follow(&mut app, &href);
    assert!(page_text(&app).contains("Stream closed"));
    assert!(app.current.refresh.is_none());
}

fn check_palettes(app: &mut App, label: &str) {
    use td_ui::theme::{DUSK, SAND};
    for (width, theme, paper) in [(390, &DUSK, 0x111f24), (1280, &SAND, 0xfcfcfa)] {
        resize(app, width);
        app.theme_changed(theme);
        relaid(app);
        assert_eq!(laid(app).want.dark, theme.prefers_dark());
        let glyphs: String = painted(app)
            .into_iter()
            .filter_map(|(_, c, _)| (!c.is_whitespace()).then_some(c))
            .collect();
        assert!(glyphs.contains(label), "{width}: {glyphs}");
        let frames = framed(app);
        assert!(
            frames.iter().any(
                |d| matches!(d.primitive, td_ui::raster::Primitive::Fill { color, .. } if color == paper)
            ),
            "{width}: {paper:x}"
        );
    }
}

// Only the CGI operator can edit capacity. The paired site is read-only.
fn qualify_builder() {
    let forge = Forge::prepared(false, None, false);
    forge.run(&["set-builder", "repo", "desk", "0", "9", "1"]);
    let mut app = app_over(Arc::new(Gateway::Operator {
        tool: forge.tool.clone(),
        root: forge.dir.path().to_owned(),
    }));
    let url = format!("https://{HOST}/?builders");
    typed(&mut app, &url);
    check_palettes(&mut app, "Builders");
    let edit = |app: &mut App, name: &str, digits: &[&str]| {
        let node = element(app, |e| e.attribute("name") == Some(name));
        app.focus_control(node);
        key(app, "C-a");
        key(app, "Backspace");
        for digit in digits {
            key(app, digit);
        }
        node
    };
    let save = element(&app, |e| {
        named(e, "button") && e.attribute("name").is_none()
    });
    for invalid in [&[][..], &["1", "7"]] {
        let capacity = edit(&mut app, "capacity", invalid);
        press(&mut app, save);
        assert_eq!(app.focused(), Some(capacity));
        assert_eq!(forge.run(&["builders", "repo"]), "desk 1 9 1 operator");
    }
    edit(&mut app, "priority", &["1", "0", "0"]);
    edit(&mut app, "capacity", &["0"]);
    press(&mut app, save);
    assert_eq!(app.address.text(), url);
    assert_eq!(forge.run(&["builders", "repo"]), "desk 2 100 0 alex");
    assert!(page_text(&app).contains("Drained"));
    // The form's version went stale in another window.
    forge.run(&["set-builder", "repo", "desk", "2", "1", "2"]);
    let save = element(&app, |e| {
        named(e, "button") && e.attribute("name").is_none()
    });
    press(&mut app, save);
    assert!(page_text(&app).contains("changed"), "{}", page_text(&app));
    assert_eq!(forge.run(&["builders", "repo"]), "desk 3 1 2 operator");
}

// Each decision closes a submission. Give each its own repository.
fn qualify_decision(decision: &str, tls: Option<&std::path::Path>) {
    let forge = Forge::start(decision == "rejected", tls);
    if decision == "land" {
        forge.run(&[
            "approve",
            "repo",
            &forge.ticket,
            &forge.candidate,
            "1",
            SUITE,
        ]);
    }
    let gateway = Arc::new(match tls {
        Some(root) => Gateway::Tls(root.join("client.sock")),
        None => Gateway::Session(forge.dir.path().join("private/review.sock")),
    });
    let mut app = app_over(gateway);
    let home = format!("https://{HOST}/");
    // Unpaired: the sign-in page, shown with its 401.
    typed(&mut app, &home);
    assert_eq!(app.title(), "Sign in · td-forge - td-web");
    assert!(page_text(&app).contains("Pair this browser"));
    // Pairing: a code the operator approves over SSH, claimed in the
    // same browser, which keeps the rotated host-only session cookie.
    let start = button(&app, "pair", "start");
    press(&mut app, start);
    assert!(
        page_text(&app).contains("Approve this device"),
        "{}",
        page_text(&app)
    );
    let command = code_text(&app);
    let code = command.rsplit(' ').next().unwrap();
    assert_eq!(code.len(), 16, "{command}");
    let private = tls.unwrap_or(forge.dir.path()).join("private");
    forge.run(&["pair-review", private.to_str().unwrap(), code]);
    let claim = button(&app, "pair", "claim");
    press(&mut app, claim);
    assert!(
        page_text(&app).contains("Browser paired"),
        "{}",
        page_text(&app)
    );
    follow(&mut app, "/");
    // The queue, its groups and the prepared submission.
    assert_eq!(app.title(), "Review · td-forge - td-web");
    if decision == "approve-land" {
        check_palettes(&mut app, "Reviewqueue");
    }
    let queue = page_text(&app);
    assert!(
        queue.contains("Review queue")
            && queue.contains(if decision == "land" {
                "Approved"
            } else {
                "Checks passed"
            }),
        "{queue}"
    );
    let ticket = format!("?pr={}", forge.ticket);
    follow(&mut app, &ticket);
    let review = page_text(&app);
    for shown in ["work/topic", "Add notes", "Reword the first note", "notes"] {
        assert!(review.contains(shown), "{shown}: {review}");
    }
    if decision == "rejected" {
        assert_eq!(app.current.doc.note, None);
        read_files(&mut app, &ticket);
        follow(&mut app, "#decision");
        let (x, y) = on_control(&app, button(&app, "approve-land", ""));
        assert!(app.page_rect().contains(x, y), "{x},{y}");
    }
    if matches!(decision, "approve-land" | "share") {
        comment(&mut app, &forge);
        follow(&mut app, "?");
        follow(&mut app, "?builders");
        assert!(page_text(&app).contains("Builders"), "{}", page_text(&app));
        follow(&mut app, "?");
        follow(&mut app, &ticket);
    }
    if decision == "approve-land" {
        for width in [390, 1280] {
            resize(&mut app, width);
            let node = button(&app, decision, "");
            app.focus_control(node);
            let (x, y) = on_control(&app, node);
            assert!(app.page_rect().contains(x, y), "{width}: {x},{y}");
            let at = app.link_at(x, y).unwrap();
            assert_eq!(app.current.view.ring(laid(&app))[at].0, node);
            let glyphs: String = painted(&mut app)
                .into_iter()
                .filter_map(|(_, c, _)| (!c.is_whitespace()).then_some(c))
                .collect();
            assert!(glyphs.contains("Approveandlandonmain"), "{width}: {glyphs}");
        }
    }
    let submit = button(&app, decision, "");
    if matches!(decision, "deferred" | "changes" | "rejected") {
        assert!(app.current.view.index_of(laid(&app), submit).is_none());
        let tree = laid(&app).tree();
        let summary = tree
            .document()
            .nodes()
            .find(|(id, _)| {
                tree.is_summary(*id)
                    && tree
                        .document()
                        .children(*id)
                        .any(|(_, n)| n.text() == Some("Other decisions"))
            })
            .unwrap()
            .0;
        app.focus_control(summary);
        assert_eq!(app.focused(), Some(summary));
        key(&mut app, "Return");
        relaid(&mut app);
        assert!(app.current.view.index_of(laid(&app), submit).is_some());
    }
    press(&mut app, submit);
    let audit = forge.run(&["review-audit", "repo", &forge.ticket]);
    let history = format!("{home}?history={}", forge.ticket);
    let shown = page_text(&app);
    if decision == "share" {
        assert_eq!(app.address.text(), format!("{history}#handoff"));
        assert!(
            shown.contains("Sent to the task")
                && shown.contains("delivery 1")
                && shown.contains("say why"),
            "{shown}"
        );
        let mut ssh = forge.command(&["ssh", "repo", "td.git", "alpha"]);
        let report = run(ssh.env("SSH_ORIGINAL_COMMAND", "feedback td.git"), "");
        for field in [&forge.ticket[..], "old 1", "say why"] {
            assert!(report.contains(field), "{report}");
        }
    } else {
        assert_eq!(app.address.text(), history);
    }
    let (action, label) = match decision {
        "approve-land" => {
            assert!(audit.contains(" approve alex"), "{audit}");
            ("land", "Landed")
        }
        "land" => ("land", "Landed"),
        "share" | "changes" => ("changes", "Changes requested"),
        "deferred" => ("deferred", "Deferred"),
        "rejected" => ("rejected", "Rejected"),
        _ => panic!("unknown decision {decision}"),
    };
    assert!(audit.ends_with(&format!(" {action} alex")), "{audit}");
    assert!(shown.contains(label), "{shown}");
    let out = button(&app, "pair", "logout");
    press(&mut app, out);
    typed(&mut app, &home);
    assert_eq!(app.title(), "Sign in · td-forge - td-web");
}

/// Reads a PR of 19 files from its list on, one page for each file.
fn read_files(app: &mut App, ticket: &str) {
    let list = page_text(app);
    for shown in ["sample-00", "sample-17", "19 files changed"] {
        assert!(list.contains(shown), "missing {shown}: {list}");
    }
    assert!(!list.contains("sample 00"), "{list}");
    let file = |n: usize| format!("{ticket}&step=0&file={n}");
    let at = |app: &App, n: usize| {
        let page = page_text(app);
        assert!(page.contains(&format!("{n} of 19")), "{n}: {page}");
        page
    };
    follow(app, &file(2));
    let page = at(app, 2);
    assert_eq!(app.current.doc.note, None);
    assert_eq!(page.matches("+sample 00").count(), 1024);
    for n in 3..=19 {
        follow(app, &file(n));
        at(app, n);
    }
    follow(app, &format!("{ticket}#f19"));
    assert!(page_text(app).contains("19 files changed"));
}

fn comment(app: &mut App, forge: &Forge) {
    let ticket = format!("?pr={}", forge.ticket);
    let review = page_text(app);
    // The PR page lists the files; its commit list leads to the second
    // commit's page, which lists those of that commit.
    assert!(!review.contains("@@ "), "{review}");
    follow(app, &format!("{ticket}&commit=2"));
    let commit = page_text(app);
    assert!(
        commit.contains("Reword the first note") && commit.contains("1 file changed"),
        "{commit}"
    );
    // A line comment on the second commit's file, before its change:
    // the side chosen in the select by the keyboard, the line and the
    // note typed, the save button the comment form's own.
    let file = format!("{ticket}&step=2&file=1");
    follow(app, &file);
    assert!(
        page_text(app).contains("Comment on a line"),
        "{}",
        page_text(app)
    );
    let side = element(app, |e| e.attribute("name") == Some("side"));
    app.focus_control(side);
    key(app, "Down");
    let line = element(app, |e| e.attribute("name") == Some("line"));
    app.focus_control(line);
    key(app, "1");
    let note = element(app, |e| e.attribute("name") == Some("note"));
    app.focus_control(note);
    for chord in ["s", "a", "y", "space", "w", "h", "y"] {
        key(app, chord);
    }
    let form = element(app, |e| {
        named(e, "form") && e.attribute("class") == Some("comment")
    });
    let save = within(app, form, |e| named(e, "button"));
    press(app, save);
    let feedback = forge.run(&["feedback", "repo", &forge.ticket]);
    assert!(
        feedback.starts_with("private") && feedback.contains("say why"),
        "{feedback}"
    );
    assert!(
        feedback.contains(" 2 1 old 1 "),
        "the second commit's first file, before, line 1: {feedback}"
    );
}

fn named(element: &td_html::document::Element, name: &str) -> bool {
    let own: &str = &element.name;
    own == name
}

/// The first element under `parent` that `matches` picks.
fn within(
    app: &App,
    parent: NodeId,
    matches: impl Fn(&td_html::document::Element) -> bool,
) -> NodeId {
    let laid = laid(app);
    let document = laid.tree().document();
    let under = |mut node: NodeId| loop {
        if node == parent {
            return true;
        }
        match document.node(node).and_then(|n| n.parent()) {
            Some(up) => node = up,
            None => return false,
        }
    };
    document
        .nodes()
        .find(|(node, n)| n.element().is_some_and(&matches) && under(*node))
        .map(|(node, _)| node)
        .unwrap_or_else(|| panic!("nothing so under the element"))
}
