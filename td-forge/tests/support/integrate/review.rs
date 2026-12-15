use super::*;

const HOST: &str = "review.example.org";
const USER: &str = "alex";

fn request(f: &Fixture, query: &str) -> Command {
    let mut cmd = f.command(&["review-cgi", "repo", HOST, USER]);
    cmd.env_clear()
        .env("TD_FORGE_RUN", f.db.run())
        .env("HTTPS", "on")
        .env("HTTP_HOST", HOST)
        .env("REMOTE_USER", USER)
        .env("REQUEST_METHOD", "GET")
        .env("QUERY_STRING", query);
    cmd
}

fn response(output: std::process::Output, status: u16) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let html = String::from_utf8(output.stdout).unwrap();
    let (headers, body) = html.split_once("\r\n\r\n").unwrap();
    assert!(
        headers.starts_with(&format!("Status: {status} ")),
        "{headers} {body}"
    );
    for field in [
        "Cache-Control: no-store",
        "Content-Type: text/html; charset=utf-8",
        "frame-ancestors 'none'",
        "base-uri 'none'",
        "default-src 'none'",
        "form-action 'self'",
        "nosniff",
    ] {
        assert!(headers.contains(field), "{headers}");
    }
    assert!(headers.contains(&format!("Content-Length: {}", body.len())));
    if status == 405 {
        assert!(headers.contains("Allow: GET\r\n"));
    }
    body.to_owned()
}

fn get(cmd: &mut Command, status: u16) -> String {
    response(cmd.output().unwrap(), status)
}

#[test]
#[ignore = "requires host Git"]
fn private_gateway_and_errors() {
    get(&mut request(&Fixture::new("sha1"), ""), 500);
    let (f, base) = start("sha1", "topic");
    f.reject(&["review-cgi", "repo", HOST]);
    f.reject(&["review-cgi", "repo", HOST, USER, "extra"]);
    f.reject(&["review-cgi", "repo", "review/host", USER]);
    f.reject(&["review-cgi", "repo", HOST, ""]);
    for (key, value) in [
        ("HTTPS", "off"),
        ("HTTP_HOST", "other.example.org"),
        ("REMOTE_USER", "other"),
        ("REMOTE_USER", "alex "),
        ("REMOTE_USER", ""),
    ] {
        let mut cmd = request(&f, "");
        let body = get(
            cmd.env(key, value)
                .env("HTTP_REMOTE_USER", USER)
                .env_remove("TD_FORGE_RUN"),
            403,
        );
        assert!(!body.contains(&base) && !body.contains(USER));
        get(cmd.env_remove(key), 403);
    }
    get(request(&f, "").env("REQUEST_METHOD", "PUT"), 405);
    get(request(&f, "").env("PATH_INFO", "/git-upload-pack"), 404);
    for bad in [
        "approve=1",
        "ticket=",
        "ticket=00",
        "ticket=1&ticket=1",
        "file=test",
    ] {
        get(&mut request(&f, bad), 400);
    }
    get(&mut request(&f, &format!("ticket={EVIDENCE}")), 404);
    let body = get(request(&f, "").env_remove("TD_FORGE_RUN"), 500);
    assert!(!body.contains("TD_FORGE_RUN"));
    let empty = get(request(&f, "").env("PATH_INFO", "/"), 200);
    assert!(empty.contains("No submissions") && empty.contains(&base));
}

#[test]
#[ignore = "requires host Git"]
fn displaced_approval_is_unlinked() {
    let (f, base) = start("sha1", "candidate");
    let first = f.submit("one");
    let tip = f.submit("two");
    let pin = format!("4:{tip}");
    let p = prepare(&f, &pin, &base, &first, "0");
    let key = format!("ticket={}", p.ticket);
    assert!(get(&mut request(&f, ""), 200).contains("Waiting or blocked"));
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    let page = get(&mut request(&f, ""), 200);
    for value in ["Needs your decision", "Approved", "Prefix", &key] {
        assert!(page.contains(value));
    }
    f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "1"]);
    get(&mut request(&f, &key), 409);
    for (n, state) in ["changes", "rejected", "deferred"].into_iter().enumerate() {
        let page = get(&mut request(&f, ""), 200);
        assert!(!page.contains("Prefix") && !page.contains(&key));
        f.run(&["mark-review", "repo", TOPIC, &pin, &n.to_string(), state]);
        get(&mut request(&f, &key), 409);
    }
}

#[test]
#[ignore = "requires host Git"]
fn review_queue_and_ticket() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "split");
        let tip = f.submit("first");
        let pin = format!("3:{tip}");
        let queue = get(&mut request(&f, ""), 200);
        assert!(queue.contains(TOPIC) && queue.contains("Unprepared"));
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("ticket={}", p.ticket);
        let queue = get(&mut request(&f, ""), 200);
        assert!(queue.contains(&format!("href=\"?{key}\"")));
        let detail = get(&mut request(&f, &key), 200);
        for value in [
            &p.context,
            &p.ticket,
            &base,
            &tip,
            SUITE,
            TOPIC,
            "Unchecked",
            "Result check",
        ] {
            assert!(detail.contains(value), "{value}");
        }
        p.pass(&f, &pin, 0);
        let detail = get(&mut request(&f, &key), 200);
        assert!(detail.contains(EVIDENCE) && detail.contains("Awaiting result check"));
        p.records().pass(&f, &pin, 0);
        assert!(get(&mut request(&f, ""), 200).contains("Ready to approve"));
        prepare(&f, &pin, &base, &tip, "1");
        get(&mut request(&f, &key), 409);
        f.submit("second");
        get(&mut request(&f, &key), 409);
    }
}
