use super::*;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;

#[path = "console.rs"]
mod console;
#[path = "fixes.rs"]
mod fixes;
#[path = "issues.rs"]
pub(in super::super) mod issues;
#[path = "passkeys.rs"]
mod passkeys;

fn handler(f: &Fixture) -> (schedule::Service, fs::File) {
    configured(f, USER, &[])
}
fn configured(f: &Fixture, actor: &str, options: &[&str]) -> (schedule::Service, fs::File) {
    configured_at(f, HOST, actor, options)
}

fn configured_at(
    f: &Fixture,
    host: &str,
    actor: &str,
    options: &[&str],
) -> (schedule::Service, fs::File) {
    logged_at(f, host, actor, options, std::process::Stdio::inherit())
}

fn logged_at(
    f: &Fixture,
    host: &str,
    actor: &str,
    options: &[&str],
    log: std::process::Stdio,
) -> (schedule::Service, fs::File) {
    let dir = f.scratch.join("gateway");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o2710)).unwrap();
    let mut child = schedule::Service(
        f.command(&["review-scgi", "repo", host, actor, "gateway"])
            .args(options)
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let fd = fs::File::open(&dir).unwrap();
    for _ in 0..1000 {
        assert!(child.0.try_wait().unwrap().is_none());
        if socket(&fd).is_ok() {
            for (file, mode) in [
                ("operator", 0o700),
                ("operator/control.sock", 0o600),
                ("review.sock", 0o660),
            ] {
                assert_eq!(
                    dir.join(file).metadata().unwrap().permissions().mode() & 0o777,
                    mode
                );
            }
            return (child, fd);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(socket(&fd).is_ok(), "handler failed to start");
    (child, fd)
}

fn socket(fd: &fs::File) -> std::io::Result<UnixStream> {
    UnixStream::connect(format!("/proc/self/fd/{}/review.sock", fd.as_raw_fd()))
}

pub(in super::super) fn visit(
    fd: &fs::File,
    query: &str,
    cookie: &str,
    form: &str,
    origin: &str,
    status: u16,
) -> String {
    visit_at(fd, HOST, query, cookie, form, origin, status)
}

fn visit_at(
    fd: &fs::File,
    host: &str,
    query: &str,
    cookie: &str,
    form: &str,
    origin: &str,
    status: u16,
) -> String {
    let method = if form.is_empty() { "GET" } else { "POST" };
    let head=format!("CONTENT_LENGTH\0{}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0/\0QUERY_STRING\0{query}\0HTTPS\0on\0HTTP_HOST\0{host}\0HTTP_COOKIE\0{cookie}\0CONTENT_TYPE\0application/x-www-form-urlencoded\0HTTP_ORIGIN\0https://{origin}\0HTTP_SEC_FETCH_SITE\0same-origin\0",form.len());
    send(fd, &head, form.as_bytes(), status)
}

pub(in super::super) fn exchange(fd: &fs::File, head: &str, form: &[u8]) -> String {
    let mut stream = socket(fd).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    write!(stream, "{}:{head},", head.len()).unwrap();
    stream.write_all(form).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    text
}

fn send(fd: &fs::File, head: &str, form: &[u8], status: u16) -> String {
    let text = exchange(fd, head, form);
    assert!(text.starts_with(&format!("Status: {status} ")), "{text}");
    assert!(!text.contains("ticket="), "{text}");
    assert!(
        text.contains("Cache-Control: no-store\r\n") && text.contains("frame-ancestors 'none'")
    );
    text
}

fn cookie(text: &str) -> &str {
    let raw = text.split_once("Set-Cookie: ").unwrap().1;
    let (key, flags) = raw.split_once(';').unwrap();
    assert!(flags.starts_with(" Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age="));
    key
}

fn pair(f: &Fixture, fd: &fs::File) -> String {
    let start = visit(fd, "", "", "pair=start", HOST, 200);
    let code = start
        .split_once("td-forge pair-review RUN ")
        .unwrap()
        .1
        .split_once('<')
        .unwrap()
        .0;
    assert!(start.contains("Max-Age=300\r\n"));
    let pending = cookie(&start);
    visit(fd, "", pending, "pair=claim", HOST, 403);
    f.run(&["pair-review", "gateway", code]);
    f.reject(&["pair-review", "gateway", code]);
    visit(fd, "", pending, "", HOST, 401);
    let result = visit(fd, "", pending, "pair=claim", HOST, 200);
    assert!(result.contains("Max-Age=86400\r\n"));
    assert!(result.contains("24 hours"));
    visit(fd, "", pending, "pair=claim", HOST, 403);
    assert_ne!(pending, cookie(&result));
    cookie(&result).to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn paired_review_and_revoke() {
    let (f, base) = start("sha256", "candidate");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let plan = prepare(&f, &pin, &base, &tip, "0");
    plan.pass(&f, &pin, 0);
    f.run(&["set-builder", "repo", "laptop", "0", "10", "2"]);
    let (service, fd) = handler(&f);
    let query = format!("pr={}", plan.ticket);
    let anon = visit(&fd, &query, "", "", HOST, 401);
    assert!(!anon.contains(&plan.ticket));
    let log = format!("log={SUITE}");
    assert!(!visit(&fd, &log, "", "", HOST, 401).contains(SUITE));
    assert!(anon.contains("24 hours"));
    visit(&fd, "", "", "pair=start", "other.example", 403);
    visit(&fd, "other", "", "pair=start", HOST, 400);
    let head=format!("CONTENT_LENGTH\x001\0SCGI\x001\0REQUEST_METHOD\0POST\0PATH_INFO\0/\0QUERY_STRING\0\0HTTPS\0on\0HTTP_HOST\0{HOST}\0CONTENT_TYPE\0application/x-www-form-urlencoded\0HTTP_ORIGIN\0https://{HOST}\0HTTP_SEC_FETCH_SITE\0same-origin\0");
    send(&fd, &head, &[255], 400);
    for (from, to, status) in [
        ("POST", "GET", 400),
        ("POST", "HEAD", 405),
        ("same-origin", "cross-site", 403),
        ("application/x-www-form-urlencoded", "text/plain", 400),
    ] {
        send(&fd, &head.replace(from, to), b"x", status);
    }
    f.reject(&["pair-review", "gateway", "bad"]);
    f.reject(&["review-scgi", "repo", HOST, USER, "gateway"]);
    let token = pair(&f, &fd);
    let second = pair(&f, &fd);
    visit(&fd, &log, &token, "", HOST, 404);
    visit(&fd, &log, &token, "pair=logout", HOST, 400);
    let view = visit(&fd, "builders", &token, "", HOST, 200);
    assert!(view.contains("Priority 10") && !view.contains("name=\"builder\""));
    visit(
        &fd,
        "",
        &token,
        "builder=laptop.1.bad&priority=2&capacity=0",
        HOST,
        400,
    );
    let ticket = visit(&fd, &query, &token, "", HOST, 200);
    let both = form(&ticket, "approve-land");
    visit(&fd, "", &token, &both, "other.example", 403);
    visit(&fd, "", "", &both, HOST, 401);
    assert!(!ticket.contains("name=\"approve\""));
    visit(&fd, "", &token, "pair=logout", HOST, 200);
    visit(&fd, "", &token, "", HOST, 401);
    let land = form(&visit(&fd, &query, &second, "", HOST, 200), "approve-land");
    f.run(&["revoke-review", "gateway"]);
    visit(&fd, &log, &second, "", HOST, 401);
    visit(&fd, "", &second, &land, HOST, 401);
    let key = pair(&f, &fd);
    let landed = visit(&fd, "", &key, &land, HOST, 303);
    let history = format!("history={}", plan.ticket);
    assert!(landed.contains(&format!("\r\nLocation: ?{history}\r\n")));
    assert!(
        visit(&fd, &history, &key, "", HOST, 200).contains("<strong>Landed on main</strong> as")
    );
    visit(&fd, "", &key, &land, HOST, 409);
    let audit = f.run(&["review-audit", "repo", &plan.ticket]);
    assert!(audit.contains(" approve alex\n") && audit.contains(" land alex\n"));
    drop(service);
    let (_next, fd) = handler(&f);
    visit(&fd, "", &key, "", HOST, 401);
}

#[test]
#[ignore = "requires host Git"]
fn a_long_form_is_read_whole_before_it_is_refused() {
    let (f, _) = start("sha1", "branch");
    let (_service, fd) = handler(&f);
    let token = pair(&f, &fd);
    let head = |cookie: &str, length: usize| {
        format!("CONTENT_LENGTH\0{length}\0SCGI\x001\0REQUEST_METHOD\0POST\0PATH_INFO\0/issue\0QUERY_STRING\0\0HTTPS\0on\0HTTP_HOST\0{HOST}\0HTTP_COOKIE\0{cookie}\0CONTENT_TYPE\0application/x-www-form-urlencoded\0HTTP_ORIGIN\0https://{HOST}\0HTTP_SEC_FETCH_SITE\0same-origin\0")
    };
    let form = vec![255; 32 << 10];
    let anon = send(&fd, &head("", form.len()), &form, 401);
    assert!(anon.contains("24 hours"), "{anon}");
    // The answer waits for the whole body, not only for its fields.
    assert_eq!(
        exchange(&fd, &head("", form.len()), form.get(1..).unwrap()),
        ""
    );
    let paired = head(&token, form.len());
    send(&fd, &paired, &form, 400);
    for (from, to, status) in [
        ("same-origin", "cross-site", 403),
        ("ORIGIN\0https://", "ORIGIN\0http://", 403),
        ("QUERY_STRING\0", "QUERY_STRING\0a", 400),
        ("application/x-www-form-urlencoded", "text/plain", 400),
    ] {
        assert!(paired.contains(from));
        send(&fd, &paired.replace(from, to), &form, status);
    }
    // Empty, and not a POST: refused before the session is looked at.
    let empty = head("", 0);
    send(&fd, &empty, &[], 400);
    send(&fd, &empty.replace("\0POST\0", "\0GET\0"), &[], 400);
}

#[test]
#[ignore = "requires host Git"]
fn a_missed_index_is_rebuilt_in_the_background() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let plan = prepare(&f, &pin, &base, &tip, "0");
    let log = f.scratch.join("handler.log");
    let (service, fd) = logged_at(&f, HOST, USER, &[], fs::File::create(&log).unwrap().into());
    let token = pair(&f, &fd);
    let query = format!("pr={}", plan.ticket);
    visit(&fd, &query, &token, "", HOST, 200);
    super::drop_indexes(&f);
    // The gateway waits a bounded time for a head: the page answers at
    // once while the branch, then main, is verified on another thread.
    let head = format!("CONTENT_LENGTH\x000\0SCGI\x001\0REQUEST_METHOD\0GET\0PATH_INFO\0/\0QUERY_STRING\0{query}\0HTTPS\0on\0HTTP_HOST\0{HOST}\0HTTP_COOKIE\0{token}\0");
    let mut indexing = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let text = exchange(&fd, &head, b"");
        if text.starts_with("Status: 200 ") {
            break;
        }
        assert!(text.starts_with("Status: 503 "), "{text}");
        assert!(text.contains("\r\nRetry-After: 10\r\n"), "{text}");
        assert!(text.contains(r#"<meta http-equiv="refresh" content="10">"#));
        indexing += 1;
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(indexing >= 2);
    // A rebuild publishes its index before it logs.
    let done = format!("td-forge: indexed {MAIN} in ");
    while !fs::read_to_string(&log).unwrap().contains(&done) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(service);
    let log = fs::read_to_string(log).unwrap();
    for name in [TOPIC, MAIN] {
        assert!(
            log.contains(&format!("td-forge: indexing {name} in the background\n")),
            "{log}"
        );
        assert!(
            log.contains(&format!("td-forge: indexed {name} in ")),
            "{log}"
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_failed_background_rebuild_answers_once_then_retries() {
    let (f, base) = start("sha1", "branch");
    let root = packs(f.scratch.path()).pop().unwrap();
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let plan = prepare(&f, &pin, &base, &tip, "0");
    let log = f.scratch.join("handler.log");
    let (_service, fd) = logged_at(&f, HOST, USER, &[], fs::File::create(&log).unwrap().into());
    let token = pair(&f, &fd);
    let query = format!("pr={}", plan.ticket);
    super::drop_indexes(&f);
    // Damage the branch's increment past its header and trailer.
    let increment = packs(f.scratch.path())
        .into_iter()
        .find(|file| file != &root)
        .unwrap();
    let original = fs::read(&increment).unwrap();
    let mut bad = original.clone();
    *bad.get_mut(12).unwrap() ^= 1;
    fs::write(&increment, &bad).unwrap();
    let head = format!("CONTENT_LENGTH\x000\0SCGI\x001\0REQUEST_METHOD\0GET\0PATH_INFO\0/\0QUERY_STRING\0{query}\0HTTPS\0on\0HTTP_HOST\0{HOST}\0HTTP_COOKIE\0{token}\0");
    let status = || {
        let text = exchange(&fd, &head, b"");
        text.get(8..11).unwrap().to_owned()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let until = |want: &str| loop {
        let got = status();
        if got == want {
            return;
        }
        assert_eq!(got, "503");
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(status(), "503");
    // Once the rebuild fails, one read says so; the next tries again.
    until("500");
    fs::write(&increment, &original).unwrap();
    assert_eq!(status(), "503");
    until("200");
    let log = fs::read_to_string(log).unwrap();
    assert!(
        log.contains(&format!("td-forge: indexing {TOPIC} failed after ")),
        "{log}"
    );
    assert!(
        log.contains("the last rebuild of this index failed"),
        "{log}"
    );
}

#[test]
#[ignore = "requires host Git"]
fn review_runtime() {
    let f = Fixture::new("sha1");
    let dir = f.scratch.join("gateway");
    fs::create_dir(&dir).unwrap();
    let args = ["review-scgi", "repo", HOST, USER, "gateway"];
    for mode in [0o755, 0o710] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        f.reject(&args);
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let file = dir.join("operator/control.sock");
    fs::create_dir(dir.join("operator")).unwrap();
    fs::set_permissions(dir.join("operator"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&file, b"keep").unwrap();
    f.reject(&args);
    assert_eq!(fs::read(file).unwrap(), b"keep");
    f.reject(&["review-scgi", "repo", HOST, USER, "repo"]);
}

#[test]
#[ignore = "requires host Git"]
fn paired_line_comments_are_private_until_sent() {
    let (f, _, _, plan) = feedback::setup("sha256");
    let (_service, fd) = handler(&f);
    let ticket = format!("pr={}", plan.ticket);
    let token = pair(&f, &fd);
    let page = visit(
        &fd,
        &format!("{ticket}&step=1&file=1"),
        &token,
        "",
        HOST,
        200,
    );
    let draft = format!(
        "{}&side=new&line=1&note=Check+the+parser",
        form(&page, "comment")
    );
    visit(&fd, "", "", &draft, HOST, 401);
    visit(&fd, "", &token, &draft, "other.example", 403);
    let saved = visit(&fd, "", &token, &draft, HOST, 303);
    let file = format!("{ticket}&step=1&file=1");
    assert!(saved.contains(&format!("\r\nLocation: ?{file}\r\n")));
    assert!(visit(&fd, &file, &token, "", HOST, 200).contains("Check the parser"));
    assert_eq!(ssh::read(&f, "feedback td.git", true), "none\n");
    let page = visit(&fd, &ticket, &token, "", HOST, 200);
    let release = form(&page, "share");
    visit(&fd, "", "", &release, HOST, 401);
    visit(&fd, "", &token, &release, "other.example", 403);
    let receipt = visit(&fd, "", &token, &release, HOST, 303);
    let to = format!("\r\nLocation: ?history={}#handoff\r\n", plan.ticket);
    assert!(receipt.contains(&to));
    let history = format!("history={}", plan.ticket);
    visit(&fd, &history, "", "", HOST, 401);
    let handoff = visit(&fd, &history, &token, "", HOST, 200);
    let read = format!("resume td.git 1 {}", plan.ticket);
    assert!(handoff.contains(&format!("ssh agent {read}")));
    assert!(handoff.contains("td-mux attach issue-42"));
    let resumed = ssh::read(&f, &read, true);
    assert!(resumed.contains("Correct the parser") && resumed.contains("Check the parser"));
    let reply = ssh::read(&f, "feedback td.git", true);
    assert!(reply.contains("Check the parser") && !reply.contains(USER));
}

#[test]
#[ignore = "requires host Git"]
fn paired_owner_lands_without_checks() {
    let (f, base) = start("sha1", "candidate");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let plan = prepare(&f, &pin, &base, &tip, "0");
    let (_service, fd) = handler(&f);
    let query = format!("pr={}", plan.ticket);
    let token = pair(&f, &fd);
    let page = visit(&fd, &query, &token, "", HOST, 200);
    let body = format!("{}&reason=catch-up", form(&page, "override"));
    visit(&fd, "", "", &body, HOST, 401);
    visit(&fd, "", &token, &body, "other.example", 403);
    f.run(&["revoke-review", "gateway"]);
    visit(&fd, "", &token, &body, HOST, 401);
    assert_eq!(f.run(&["review-audit", "repo", &plan.ticket]), "");
    // An operator override shows on the page; the page's own form is stale.
    f.run(&[
        "override-checks",
        "repo",
        &plan.ticket,
        &plan.tip,
        "a",
        "<script>",
        "reason",
    ]);
    let key = pair(&f, &fd);
    visit(&fd, "", &key, &body, HOST, 409);
    let page = visit(&fd, &query, &key, "", HOST, 200);
    assert!(
        page.contains("<strong>Checks overridden:</strong> a &lt;script&gt; reason (by operator, ")
    );
    assert!(page.contains("#decision\" class=\"badge good\">Checks overridden</a>"));
    // Nothing waits for a builder once the checks are overridden.
    assert!(page.contains("#decision\">Not run</a>"));
    assert!(!page.contains("Waiting for a builder"));
    assert!(!page.contains("name=\"override\""));
    let both = form(&page, "approve-land");
    visit(&fd, "", "", &both, HOST, 401);
    let landed = visit(&fd, "", &key, &both, HOST, 303);
    let history = format!("history={}", plan.ticket);
    assert!(landed.contains(&format!("\r\nLocation: ?{history}\r\n")));
    let page = visit(&fd, &history, &key, "", HOST, 200);
    assert!(page.contains("<strong>Landed on main without checks</strong> as"));
    visit(&fd, "", &key, &both, HOST, 409);
    let audit = f.run(&["review-audit", "repo", &plan.ticket]);
    assert!(audit.starts_with("3 override operator "));
    assert!(audit.ends_with(" a <script> reason\n3 approve alex\n3 land alex\n"));
    assert!(plan.status(&f).starts_with("landed 0 - 0 -"));
}
