//! Opt-in qualification of td-web against a real local forge's private
//! review site (td-forge/OPERATOR.md, "Review in a browser"): a fetcher
//! speaks SCGI to `td-forge review-scgi` as the private gateway does
//! (td-https's session profile), and the window pairs, browses, comments,
//! approves and lands, and signs out through the forge's own pages.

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

/// The private gateway's mapping (td-https `gateway.rs`, session
/// profile): the path must be `/`, the body at most 1024 bytes, the
/// session cookie once with a value; only its pair and
/// the browser's own `origin` are forwarded, and the reply is CGI's.
/// Refusals no request of td-web's can meet (framing, encodings, a
/// GET with a body, an explicitly empty `Origin`) are not modelled.
struct Gateway {
    socket: PathBuf,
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
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != "/" {
            return Ok(answer(400, b"Invalid request."));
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
        let mut stream = UnixStream::connect(&self.socket).map_err(|e| e.to_string())?;
        stream
            .write_all(format!("{}:{fields},", fields.len()).as_bytes())
            .and_then(|()| stream.write_all(bytes))
            .map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("no CGI head")?;
        let head = std::str::from_utf8(&raw[..split]).map_err(|e| e.to_string())?;
        let mut reply = Reply {
            body: raw[split + 4..].to_vec(),
            ..Reply::default()
        };
        for line in head.split("\r\n") {
            let (name, value) = line.split_once(": ").ok_or("bad CGI header")?;
            if name.eq_ignore_ascii_case("status") {
                reply.status = value[..3].parse().map_err(|_| "bad status")?;
            } else {
                reply
                    .headers
                    .push((name.to_ascii_lowercase(), value.to_string()));
            }
        }
        Ok(reply)
    }
}

fn answer(status: u16, body: &[u8]) -> Reply {
    Reply {
        status,
        headers: vec![("content-type".into(), "text/plain".into())],
        body: body.to_vec(),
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

/// A forge with one prepared, passing submission of a tracked task.
struct Forge {
    // The servers stop before their directory goes.
    _review: Service,
    _db: Service,
    tool: PathBuf,
    dir: td_fs::TempDir,
    ticket: String,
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

    fn start() -> Self {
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
        git(&["commit", "-am", "Reword the first note"], false);
        git(&["push", "host:td.git", "HEAD"], true);
        let tip = git(&["rev-parse", "HEAD"], false);
        let pin = format!("3:{tip}");
        let row = forge(&["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "0"], "");
        let fields: Vec<&str> = row.split_whitespace().collect();
        let (ticket, context) = (fields[1].to_owned(), fields[11]);
        forge(&["start-check", "repo", TOPIC, &pin, context, "0"], "");
        forge(
            &[
                "finish-check",
                "repo",
                TOPIC,
                &pin,
                context,
                "1",
                "pass",
                SUITE,
            ],
            "",
        );
        let socket = root.join("private/review.sock");
        let review = service(
            Command::new(&tool)
                .current_dir(&root)
                .env_clear()
                .env("TD_FORGE_RUN", root.join("run"))
                .args(["review-scgi", "repo", HOST, "alex", "private"]),
            || socket.exists(),
        );
        Self {
            _review: review,
            _db: db,
            tool,
            dir,
            ticket,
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
    let forge = Forge::start();
    let gateway = Arc::new(Gateway {
        socket: forge.dir.path().join("private/review.sock"),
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
    forge.run(&["pair-review", "private", code]);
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
    let queue = page_text(&app);
    assert!(
        queue.contains("Review queue") && queue.contains("Ready to approve"),
        "{queue}"
    );
    let ticket = format!("?pr={}", forge.ticket);
    follow(&mut app, &ticket);
    let review = page_text(&app);
    for shown in ["work/topic", "Add notes", "Reword the first note", "notes"] {
        assert!(review.contains(shown), "{shown}: {review}");
    }
    // The PR page shows the whole combined diff; its commit list leads
    // to the second commit's page, which shows that commit's diff.
    assert!(review.contains("@@ "), "{review}");
    follow(&mut app, &format!("{ticket}&commit=2"));
    let commit = page_text(&app);
    assert!(
        commit.contains("Reword the first note") && commit.contains("@@ "),
        "{commit}"
    );
    // A line comment on the second commit's file, before its change:
    // the side chosen in the select by the keyboard, the line and the
    // note typed, the save button the comment form's own.
    let file = format!("{ticket}&step=2&file=1");
    follow(&mut app, &file);
    assert!(
        page_text(&app).contains("Comment on a line"),
        "{}",
        page_text(&app)
    );
    let side = element(&app, |e| e.attribute("name") == Some("side"));
    app.focus_control(side);
    key(&mut app, "Down");
    let line = element(&app, |e| e.attribute("name") == Some("line"));
    app.focus_control(line);
    key(&mut app, "1");
    let note = element(&app, |e| e.attribute("name") == Some("note"));
    app.focus_control(note);
    for chord in ["s", "a", "y", "space", "w", "h", "y"] {
        key(&mut app, chord);
    }
    let form = element(&app, |e| {
        named(e, "form") && e.attribute("class") == Some("comment")
    });
    let save = within(&app, form, |e| named(e, "button"));
    press(&mut app, save);
    let feedback = forge.run(&["feedback", "repo", &forge.ticket]);
    assert!(
        feedback.starts_with("private") && feedback.contains("say why"),
        "{feedback}"
    );
    assert!(
        feedback.contains(" 2 1 old 1 "),
        "the second commit's first file, before, line 1: {feedback}"
    );
    // Builders by the queue's link, back to the ticket by the queue's,
    // then the decision: approve and land on main.
    follow(&mut app, "?");
    follow(&mut app, "?builders");
    assert!(page_text(&app).contains("Builders"), "{}", page_text(&app));
    follow(&mut app, "?");
    follow(&mut app, &ticket);
    let land = button(&app, "approve-land", "");
    press(&mut app, land);
    let audit = forge.run(&["review-audit", "repo", &forge.ticket]);
    assert!(
        audit.contains(" approve alex") && audit.contains(" land alex"),
        "{audit}: {}",
        page_text(&app)
    );
    // Signing out lets the session go: the sign-in page again.
    let out = button(&app, "pair", "logout");
    press(&mut app, out);
    typed(&mut app, &home);
    assert_eq!(app.title(), "Sign in · td-forge - td-web");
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
