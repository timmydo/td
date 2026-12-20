use super::*;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;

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
    let dir = f.scratch.join("gateway");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o2710)).unwrap();
    let mut child = schedule::Service(
        f.command(&["review-scgi", "repo", host, actor, "gateway"])
            .args(options)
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

fn visit(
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

fn send(fd: &fs::File, head: &str, form: &[u8], status: u16) -> String {
    let mut stream = socket(fd).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    write!(stream, "{}:{head},", head.len()).unwrap();
    stream.write_all(form).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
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
    visit(&fd, "", &key, &land, HOST, 200);
    visit(&fd, "", &key, &land, HOST, 409);
    let audit = f.run(&["review-audit", "repo", &plan.ticket]);
    assert!(audit.contains(" approve alex\n") && audit.contains(" land alex\n"));
    drop(service);
    let (_next, fd) = handler(&f);
    visit(&fd, "", &key, "", HOST, 401);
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
    visit(&fd, "", &token, &draft, HOST, 200);
    assert_eq!(ssh::read(&f, "feedback td.git", true), "none\n");
    let page = visit(&fd, &ticket, &token, "", HOST, 200);
    let release = form(&page, "share");
    visit(&fd, "", "", &release, HOST, 401);
    visit(&fd, "", &token, &release, "other.example", 403);
    let receipt = visit(&fd, "", &token, &release, HOST, 200);
    assert!(receipt.contains(&format!("?history={}#handoff", plan.ticket)));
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
    assert!(page.contains("class=\"badge good\">Checks overridden</a>"));
    // Nothing waits for a builder once the checks are overridden.
    assert!(page.contains("#decision\">Not run: checks overridden</a>"));
    assert!(!page.contains("Waiting for a builder"));
    assert!(!page.contains("name=\"override\""));
    let both = form(&page, "approve-land");
    visit(&fd, "", "", &both, HOST, 401);
    visit(&fd, "", &key, &both, HOST, 200);
    visit(&fd, "", &key, &both, HOST, 409);
    let audit = f.run(&["review-audit", "repo", &plan.ticket]);
    assert!(audit.starts_with("3 override operator "));
    assert!(audit.ends_with(" a <script> reason\n3 approve alex\n3 land alex\n"));
    assert!(plan.status(&f).starts_with("landed 0 - 0 -"));
}
