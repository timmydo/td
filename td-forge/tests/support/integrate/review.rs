use super::*;

pub(super) const HOST: &str = "review.example.org";
pub(super) const USER: &str = "alex";

#[path = "review/feedback.rs"]
mod feedback;
#[path = "review/sessions.rs"]
pub(super) mod sessions;

pub(super) fn request(f: &Fixture, query: &str) -> Command {
    let mut cmd = f.command(&["review-cgi", "repo", HOST, USER]);
    cmd.env_clear()
        .env("TD_FORGE_RUN", f.db.run())
        .envs(f.restart())
        .env("HTTPS", "on")
        .env("HTTP_HOST", HOST)
        .env("REMOTE_USER", USER)
        .env("REQUEST_METHOD", "GET")
        .env("QUERY_STRING", query);
    cmd
}

pub(super) fn response(output: std::process::Output, status: u16) -> String {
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
    // The web surface names a PR; no served link may name a ticket.
    assert!(!body.contains("ticket="), "{body}");
    if status == 405 {
        assert!(headers.contains("Allow: GET, POST\r\n"));
    }
    body.to_owned()
}

pub(super) fn get(cmd: &mut Command, status: u16) -> String {
    response(cmd.output().unwrap(), status)
}

#[test]
#[ignore = "requires host Git"]
fn private_gateway_and_errors() {
    get(&mut request(&Fixture::new("sha1"), ""), 500);
    get(&mut request(&Fixture::new("sha1"), "mirrors="), 500);
    {
        let f = Fixture::new("sha1");
        let query = format!("report={SUITE}");
        get(&mut request(&f, &query), 404);
        fs::rename(f.scratch.join("repo"), f.scratch.join("offline")).unwrap();
        // The page says only that the review is unavailable; the
        // handler's log says what failed.
        let output = request(&f, &query).output().unwrap();
        let log = String::from_utf8(output.stderr.clone()).unwrap();
        response(output, 500);
        let line = format!("td-forge: review ?{query} failed after ");
        assert!(log.starts_with(&line) && log.ends_with(")\n"), "{log}");
    }
    let (f, base) = start("sha1", "branch");
    f.reject(&["review-cgi", "repo", HOST]);
    f.reject(&["review-cgi", "repo", HOST, USER, "extra"]);
    f.reject(&["review-cgi", "repo", "review/host", USER]);
    f.reject(&["review-cgi", "repo", HOST, ""]);
    // The issue pages belong to the paired site.
    for query in ["issues=open", "issues=closed", "issues=new", "issue=1001"] {
        response(request(&f, query).output().unwrap(), 400);
    }
    assert!(!response(request(&f, "").output().unwrap(), 200).contains("issues=open"));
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
    for bad in ["approve=1", "pr=", "pr=00", "pr=1&pr=1", "file=test"] {
        get(&mut request(&f, bad), 400);
    }
    get(&mut request(&f, &format!("pr={EVIDENCE}")), 404);
    // No alias survives the rename.
    get(&mut request(&f, &format!("ticket={EVIDENCE}")), 400);
    get(
        &mut request(&f, &format!("ticket={EVIDENCE}&step=0&file=1")),
        400,
    );
    let body = get(request(&f, "").env_remove("TD_FORGE_RUN"), 500);
    assert!(!body.contains("TD_FORGE_RUN"));
    let empty = get(request(&f, "").env("PATH_INFO", "/"), 200);
    assert!(empty.contains("No submissions") && empty.contains(&base));
}

#[test]
#[ignore = "requires host Git"]
fn scheduled_log_links_survive_retries_and_ticket_displacement() {
    let (f, base) = start("sha256", "candidate");
    let tip = f.submit("one");
    let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let ticket = format!("pr={}", plan.ticket);
    let history = format!("history={}", plan.ticket);
    assert!(!view(&f, &ticket).contains("?log="));
    let id = |line: String| line.split_ascii_whitespace().next().unwrap().to_owned();
    let first = id(f.run(&["claim-check", "repo", SUITE]));
    let log = format!("log={first}");
    // A running check's state leads to its live log, in the header
    // badge and the check list.
    let page = view(&f, &ticket);
    // The candidate check is the result check.
    let running = format!("<a href=\"?{log}\" class=\"badge\">Result check running</a>");
    assert!(page.contains(&running), "{page}");
    assert!(page.contains("<strong>Result check</strong>"), "{page}");
    let queue = get(&mut request(&f, ""), 200);
    assert!(queue.contains(&running), "{queue}");
    assert!(view(&f, &history).contains(&running));
    assert!(
        page.contains(&format!("<a href=\"?{log}\">Running</a>")),
        "{page}"
    );
    // No output yet: the page says so, under the summary.
    let log_page = get(&mut request(&f, &log), 404);
    let summary = format!("<h1>Full check of <bdi>work/topic</bdi> @ <code>{}</code></h1><span class=\"badge\">Running</span></div><p><a href=\"?history={}\">Decision history</a>", &tip[..12], plan.ticket);
    assert!(log_page.contains(&summary), "{log_page}");
    assert!(!log_page.contains("Waiting for a builder") && !log_page.contains("Turn "));
    get(request(&f, &log).env_remove("REMOTE_USER"), 403);
    let absent = get(&mut request(&f, &log), 404);
    assert!(absent.contains("No log") && !absent.contains("http-equiv"));
    for bad in [
        "log=/".to_owned(),
        format!("{log}&offset=+1"),
        format!("{log}&offset=01"),
        format!("{log}&offset=18446744073709551616"),
        format!("{log}&offset=1&offset=0"),
        format!("{history}&through=0"),
    ] {
        get(&mut request(&f, &bad), 400);
    }
    let mut last = first.clone();
    for _ in 0..32 {
        f.run(&["retry-check", "repo", SUITE, &plan.ticket, &last, "running"]);
        last = id(f.run(&["claim-check", "repo", SUITE]));
    }
    assert!(view(&f, &ticket).contains(&format!("?{history}#jobs")));
    f.submit("two");
    let recent = view(&f, &history);
    // The page holds 32 attempts, and half of them wait for a retry, with no job.
    assert_eq!(recent.matches("?log=").count(), 16);
    assert!(!recent.contains(&first) && recent.contains(&last));
    assert!(recent.contains("Canceled") && recent.contains("Superseded"));
    assert!(recent.contains(&format!("?{history}&amp;through=33#jobs")));
    // Past the last push there is none more to show.
    let whole = view(&f, &format!("{history}&through={}", u64::MAX));
    assert_eq!(whole.matches("?log=").count(), 16);
    let old = view(&f, &format!("{history}&through=1"));
    assert!(old.contains(&format!("?{log}")) && !old.contains(&last));
    assert!(old.contains("Latest attempts") && !old.contains("Earlier attempts"));
}

#[test]
#[ignore = "requires host Git"]
fn displaced_approval_is_unlinked() {
    let (f, base) = start("sha1", "candidate");
    let first = f.submit("one");
    let tip = f.submit("two");
    let pin = format!("4:{tip}");
    let p = prepare(&f, &pin, &base, &first, "0");
    let key = format!("pr={}", p.ticket);
    assert!(get(&mut request(&f, ""), 200).contains("Waiting for checks"));
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    let page = get(&mut request(&f, ""), 200);
    for value in ["Ready to land", "Approved", "Prefix", &key] {
        assert!(page.contains(value));
    }
    f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "1"]);
    moved(&f, &key);
    let displaced = get(&mut request(&f, ""), 200);
    assert!(displaced.contains("Waiting for preparation"));
    assert!(displaced.contains(&format!("?history={}", p.ticket)));
    for (n, state) in ["changes", "rejected", "deferred"].into_iter().enumerate() {
        let page = get(&mut request(&f, ""), 200);
        assert!(!page.contains("Prefix") && !page.contains(&key));
        f.run(&["mark-review", "repo", TOPIC, &pin, &n.to_string(), state]);
        moved(&f, &key);
    }
}

/// A page's text without attributes (links and the exact POST binding
/// among them) and closed panels.
pub(super) fn visible(html: &str) -> String {
    let mut body = html.split_once("<main>").unwrap().1;
    let mut shown = String::new();
    let mut depth = 0_u32;
    let mut summary = false;
    while let Some((text, tail)) = body.split_once('<') {
        if depth == 0 || (depth == 1 && summary) {
            shown.push_str(text);
        }
        let (tag, rest) = tail.split_once('>').unwrap();
        if tag == "details" || tag.starts_with("details ") {
            depth += 1;
        } else if tag == "/details" {
            depth -= 1;
        } else if tag == "summary" {
            summary = true;
        } else if tag == "/summary" {
            summary = false;
        }
        body = rest;
    }
    assert_eq!(depth, 0);
    shown
}

#[test]
#[ignore = "requires host Git"]
fn identifiers_stay_out_of_the_review_path() {
    let (f, base) = start("sha1", "split");
    fs::write(f.scratch.join("guide"), "draft\n").unwrap();
    f.git(&["add", "guide"]);
    let tip = f.submit("Make navigation faster");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    p.records().pass(&f, &pin, 0);
    let queue = get(&mut request(&f, ""), 200);
    let detail = get(&mut request(&f, &format!("pr={}", p.ticket)), 200);
    for html in [&queue, &detail] {
        let shown = visible(html);
        for id in [&base, &tip, &p.ticket, &p.context, SUITE, EVIDENCE] {
            assert!(!shown.contains(id));
        }
        assert!(html.contains(SUITE) && html.contains(&base));
        assert!(!html.contains("Policy 1 &middot; split"));
        assert!(html.contains("exact result"));
        assert!(!shown.contains("refs/heads/"));
    }
    let view = visible(&detail);
    assert!(view.contains("Make navigation faster") && view.contains("Approve and land on main"));
    assert!(view.contains("guide added +1 −0"), "{view}");
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]);
    assert!(view.contains("Review details") && view.contains("Check details"));
    assert!(!view.contains("100644") && !view.contains(&tree));
    assert!(!view.contains("+draft"), "{view}");
    let commit = get(&mut request(&f, &format!("pr={}&commit=1", p.ticket)), 200);
    assert!(commit.contains("<pre class=\"commit\"><span>Make navigation faster"));
    assert!(commit.contains(&tip));
    let shown = visible(&commit);
    for id in [&base, &tip, &p.ticket, &p.context] {
        assert!(!shown.contains(id.as_str()));
    }
    assert!(shown.contains("guide added +1 −0") && !shown.contains("+draft"));
    let change = get(
        &mut request(&f, &format!("pr={}&step=1&file=1", p.ticket)),
        200,
    );
    let blob = f.git(&["rev-parse", "HEAD:guide"]);
    assert!(change.contains(&blob) && change.contains("File details"));
    let file = visible(&change);
    assert!(file.contains("+draft") && file.contains("File details"));
    assert!(change.contains(&format!(
        r#"<a href="?pr={}#decision">Decision</a>"#,
        p.ticket
    )));
    assert!(!file.contains(&blob) && !file.contains(&tip) && !file.contains("100644"));
    assert!(detail.contains(EVIDENCE) && detail.contains(&tip) && detail.contains(&p.context));
}

#[test]
#[ignore = "requires host Git"]
fn review_queue_and_pr() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "split");
        let tip = f.submit("first");
        let pin = format!("3:{tip}");
        let queue = get(&mut request(&f, ""), 200);
        assert!(
            queue.contains("<a href=\"?push=3\"><bdi>work/topic</bdi></a><small><code>")
                && queue.contains("<span class=\"badge\">Waiting for preparation</span>"),
            "{queue}"
        );
        // A push is told apart by its short tip, not an internal number.
        assert!(queue.contains(&format!("<small><code>{}</code>", &tip[..12])));
        assert!(!queue.contains("Revision"));
        assert!(queue.contains(r##"href="#prepare"><b>1</b>"##));
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", p.ticket);
        let queue = get(&mut request(&f, ""), 200);
        assert!(queue.contains(&format!("href=\"?{key}\"")));
        assert!(queue.contains(" &middot; prepared "));
        // One status per PR, its step now: the blocked result check is
        // not mentioned.
        let waiting = "<a href=\"?builders\" class=\"badge\">Waiting for a builder</a>";
        assert!(queue.contains(waiting), "{queue}");
        assert!(!queue.contains("Result check") && !queue.contains("Submission check"));
        let detail = get(&mut request(&f, &key), 200);
        for value in [
            &p.context,
            &p.ticket,
            &base,
            &tip,
            SUITE,
            TOPIC,
            "Result check",
        ] {
            assert!(detail.contains(value), "{value}");
        }
        let short = &tip[..12];
        let tools =
            format!("<span><code>{short}</code> &middot; 1st push &middot; Full submission</span>");
        assert!(detail.contains(&tools), "{detail}");
        assert!(!detail.contains("Revision"));
        // Waiting states lead to what they wait on.
        assert!(detail.contains(waiting), "{detail}");
        assert!(detail.contains("<a href=\"?builders\">Waiting for a builder</a>"));
        // No builder claims the result check before the submission check
        // passes: it leads to that check.
        assert!(detail.contains("<a href=\"?builders\">Not started</a>"));
        p.pass(&f, &pin, 0);
        let detail = get(&mut request(&f, &key), 200);
        let waiting = "<a href=\"?builders\" class=\"badge\">Result check waiting</a>";
        assert!(
            detail.contains(EVIDENCE) && detail.contains(waiting),
            "{detail}"
        );
        let id = format!("<dt>PR</dt><dd><code>{}</code>", p.ticket);
        assert!(detail.contains(&id), "{detail}");
        let history = get(&mut request(&f, &format!("history={}", p.ticket)), 200);
        assert!(history.contains(&id) && history.contains(&format!("?{key}\">Current review")));
        assert!(history.contains(&format!("<p><code>{short}</code> &middot; 1st push</p>")));
        assert!(history.contains(waiting) && !history.contains("Revision"));
        // The passed submission check is no longer the step: the queue
        // names only the result check.
        let queue = get(&mut request(&f, ""), 200);
        assert!(queue.contains(waiting), "{queue}");
        assert!(!queue.contains("Submission check"), "{queue}");
        assert!(!detail.contains("?report="));
        p.records().pass(&f, &pin, 0);
        let queue = get(&mut request(&f, ""), 200);
        let passed = format!("<a href=\"?{key}#checks\" class=\"badge good\">Checks passed</a>");
        assert!(queue.contains(&passed), "{queue}");
        prepare(&f, &pin, &base, &tip, "1");
        moved(&f, &key);
        f.submit("second");
        moved(&f, &key);
    }
}

#[test]
#[ignore = "requires host Git"]
fn prepared_topics_have_adjacent_history_across_pushes() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("earlier");
    let pin = format!("3:{tip}");
    let first = prepare(&f, &pin, &base, &tip, "0");
    let before = prepare(&f, &pin, &base, &tip, "1");
    let onto = advance_main(&f, &base, 5);
    let rechecked = prepare(&f, &pin, &onto, &tip, "2");
    f.submit("never prepared");
    let tip = f.submit("new round");
    let pin = format!("8:{tip}");
    let next = prepare(&f, &pin, &onto, &tip, "0");
    let last = prepare(&f, &pin, &onto, &tip, "1");
    let history = |p: &Plan| get(&mut request(&f, &format!("history={}", p.ticket)), 200);
    let middle = history(&before);
    for (p, label) in [
        (&first, "Previous preparation"),
        (&rechecked, "Next preparation"),
        (&next, "Next push"),
        (&last, "Latest preparation"),
    ] {
        assert!(
            middle.contains(&format!("?history={}\">{label}", p.ticket)),
            "{label}"
        );
    }
    assert!(!middle.contains("Previous push"));
    // Each names the push by its tip and when it was prepared.
    assert!(middle.contains(&format!(
        "Next push <small><code>{}</code> · prepared ",
        &tip[..12]
    )));
    assert!(!middle.contains("<form"));
    let current = get(&mut request(&f, &format!("pr={}", last.ticket)), 200);
    assert!(current.contains(&format!("?history={}\">Previous push", rechecked.ticket)));
    assert!(current.contains(&format!("?history={}\">Previous preparation", next.ticket)));
    assert!(!current.contains("Next push") && !current.contains("Latest preparation"));
    assert!(!current.contains(&before.ticket));
    moved(&f, &format!("pr={}", first.ticket));
}

#[test]
#[ignore = "requires host Git"]
fn reviewed_commits_and_paths_are_the_replay() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "branch");
        let file = "x<&.txt";
        fs::write(f.scratch.join(file), b"first\nremoved\nlast\n").unwrap();
        f.git(&["add", file]);
        f.git(&["commit", "-m", "first <script> & 'test'"]);
        let original = f.git(&["rev-parse", "HEAD"]);
        fs::write(f.scratch.join(file), b"first\nadded<&>\nlast\n").unwrap();
        f.git(&["add", file]);
        let tip = f.submit("second");
        let pin = format!("3:{tip}");
        let plan = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", plan.ticket);
        let page = get(&mut request(&f, &key), 200);
        assert!(page.contains("first &lt;script&gt; &amp; &#39;test&#39;"));
        assert!(page.contains("2 commits") && page.contains("1 file"));
        assert!(page.contains("1 added") && page.contains("0 modified"));
        let link = |n: usize| format!("href=\"?{}&amp;commit={n}\"", key);
        assert!(page.contains(&format!("{}><bdi>first &lt;script&gt;", link(1))));
        assert!(page.contains(&format!("{}><bdi>second</bdi>", link(2))));
        assert!(!page.contains("<script>"));
        assert!(page.contains("x&lt;&amp;.txt"));
        assert!(page.contains(&f.git(&["rev-parse", "HEAD^{tree}"])));
        // The files, then the commits, then checks and the decision.
        let at_mark = |page: &str, mark: &str| {
            assert!(page.contains(mark), "{mark}\n{page}");
            page.find(mark).unwrap()
        };
        let row = |step: usize, stat: &str| {
            format!(
                "<h2 id=\"files\">Files</h2><ul class=\"files\"><li id=\"f1\"><a href=\"?{key}&amp;step={step}&amp;file=1\"><span><bdi>x&lt;&amp;.txt</bdi></span> <span class=\"stat\">{stat}</span></a></li></ul>"
            )
        };
        let row_of = |step: usize, added: u32, removed: u32, status: &str| {
            row(
                step,
                &format!("{status}<b class=\"add\">+{added}</b> <b class=\"del\">−{removed}</b>"),
            )
        };
        let files = row_of(0, 3, 0, "added ");
        let order = [
            &*files,
            "<h2 id=\"commits\">",
            "<h2 id=\"checks\">",
            "<section id=\"decision\">",
        ];
        let marks: Vec<usize> = order.iter().map(|m| at_mark(&page, m)).collect();
        assert!(marks.is_sorted(), "{marks:?}");
        assert!(!page.contains("removed") && !page.contains("id=\"commit1\""));
        assert!(!page.contains("<pre class=\"patch\">"), "{page}");
        // Each commit's page: its message and its files.
        let commit = |n: usize| get(&mut request(&f, &format!("{key}&commit={n}")), 200);
        let first = commit(1);
        assert!(first.contains(&original) && first.contains("first &lt;script&gt; &amp;"));
        let files = row_of(1, 3, 0, "added ");
        let order = [
            "<h2 id=\"commit1\">Commit 1</h2><pre class=\"commit\"><span>first &lt;script&gt;",
            &*files,
        ];
        let marks: Vec<usize> = order.iter().map(|m| at_mark(&first, m)).collect();
        assert!(marks.is_sorted(), "{marks:?}");
        assert!(first.contains(&format!("{}>Next commit</a>", link(2))));
        assert!(!first.contains("Previous commit") && !first.contains("id=\"decision\""));
        let second = commit(2);
        assert!(second.contains(&row_of(2, 1, 1, "")), "{second}");
        assert!(second.contains(&format!("{}>Previous commit</a>", link(1))));
        assert!(second.contains(&format!("href=\"?{key}#decision\">Decision</a>")));
        for bad in ["0", "3", "01", "1&commit=1", "1&step=1"] {
            get(&mut request(&f, &format!("{key}&commit={bad}")), 400);
        }
        let at = |step: usize, n: usize| format!("{key}&step={step}&file={n}");
        let combined = get(&mut request(&f, &at(0, 1)), 200);
        assert!(combined.contains("added&lt;&amp;&gt;") && !combined.contains("removed"));
        let earlier = get(&mut request(&f, &at(1, 1)), 200);
        assert!(earlier.contains("removed") && !earlier.contains("added&lt;"));
        let last = get(&mut request(&f, &at(2, 1)), 200);
        assert!(last.contains("-removed") && last.contains("+added&lt;&amp;&gt;"));
        assert!(last.contains(" first") && last.contains(" last"));
        for bad in [
            at(3, 1),
            at(0, 2),
            at(0, 0),
            format!("{key}&step=1&file=01"),
            format!("{key}&step=0&file=1&file=2"),
        ] {
            get(&mut request(&f, &bad), 400);
        }
        let prefix = prepare(&f, &pin, &base, &original, "1");
        let summary = get(&mut request(&f, &format!("pr={}", prefix.ticket)), 200);
        assert!(summary.contains("Prefix only") && !summary.contains("second"));
        assert!(summary.contains("1 commit") && !summary.contains("2 commits"));
        moved(&f, &at(1, 1));
        let row = see_other(request(&f, &at(0, 1)).output().unwrap());
        assert_eq!(row, "push=3#f1");
        assert!(follow(&f, &row).contains("<li id=\"f1\">"));
    }
}

/// The list of commits, and what follows it.
fn commits(page: &str) -> (&str, &str) {
    let (_, rest) = page.split_once("<h2 id=\"commits\">").unwrap();
    rest.split_once("</section>").unwrap()
}
#[test]
#[ignore = "requires host Git"]
fn compact_summary_limits_subjects_and_uses_combined_modes() {
    let (f, base) = start("sha256", "branch");
    fs::write(f.scratch.join("run"), "first").unwrap();
    f.git(&["add", "run"]);
    let subject = format!("{}界end", "a".repeat(95));
    f.git(&["commit", "-m", &subject]);
    let mut two_hundred = String::new();
    for n in 2..205 {
        f.git(&["commit", "--allow-empty", "-m", &format!("commit {n}")]);
        if n == 200 {
            two_hundred = f.git(&["rev-parse", "HEAD"]);
        }
    }
    f.git(&["update-index", "--chmod=+x", "run"]);
    let tip = f.submit("Last");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let page = get(&mut request(&f, &format!("pr={}", p.ticket)), 200);
    let (summary, rest) = commits(&page);
    assert!(page.contains("205 commits · 1 file") && page.contains("1 newly executable"));
    assert!(summary.contains(&format!("<bdi>{}…</bdi>", "a".repeat(95))));
    // The cut subject is whole in its row's details, and nowhere else.
    assert!(summary.contains(&format!("<pre class=\"commit\"><span>{subject}</span>")));
    assert_eq!(summary.matches("界end").count(), 1);
    assert_eq!(summary.matches("<details").count(), 1);
    assert!(!summary.contains("Last"));
    let link = |n: usize| format!("href=\"?pr={}&amp;commit={n}\"", p.ticket);
    assert!(summary.contains(&format!("{}><bdi>commit 200</bdi>", link(200))));
    assert!(!summary.contains("commit 201"));
    assert_eq!(summary.matches("<li>").count(), 200);
    assert!(summary.contains(&format!("{}>5 more in series", link(201))));
    assert!(!rest.contains("界end") && !rest.contains("id=\"commit"));
    let commit = |n: usize| {
        get(
            &mut request(&f, &format!("pr={}&commit={n}", p.ticket)),
            200,
        )
    };
    assert!(commit(1).contains(&subject));
    let last = commit(205);
    assert!(last.contains("id=\"commit205\"") && last.contains("Last"));
    assert!(last.contains("regular file → executable"));
    get(
        &mut request(&f, &format!("pr={}&commit=206", p.ticket)),
        400,
    );
    let exact = prepare(&f, &pin, &base, &two_hundred, "1");
    let page = get(&mut request(&f, &format!("pr={}", exact.ticket)), 200);
    let (summary, _) = commits(&page);
    assert!(page.contains("200 commits") && summary.contains("<bdi>commit 200</bdi>"));
    assert!(!summary.contains("more in series"));
}

#[test]
#[ignore = "requires host Git"]
fn the_list_shows_line_stats_and_totals() {
    let (f, base) = start("sha1", "branch");
    let write = |path: &str, body: &[u8]| fs::write(f.scratch.join(path), body).unwrap();
    write("text.txt", b"one\ntwo\nthree\n");
    write("bin.dat", b"\0\x01");
    write("old name.txt", b"moved\ncontent\n");
    write("gone.txt", b"a\nb\nc\n");
    write("big.txt", &b"line\n".repeat(4097));
    write("mod", b"m\n");
    let seeded = [
        "text.txt",
        "bin.dat",
        "old name.txt",
        "gone.txt",
        "big.txt",
        "mod",
    ];
    f.git(&[&["add"][..], &seeded].concat());
    f.git(&["commit", "-m", "seed"]);
    write("text.txt", b"one\nTWO\nthree\nfour\n");
    write("bin.dat", b"\0\x02");
    f.git(&["mv", "old name.txt", "new<name>.txt"]);
    f.git(&["rm", "-q", "gone.txt"]);
    f.git(&["add", "text.txt", "bin.dat"]);
    f.git(&["update-index", "--cacheinfo", &format!("160000,{base},mod")]);
    let tip = f.submit("edit");
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let page = get(&mut request(&f, &key), 200);
    assert!(!page.contains("<script") && !page.contains("<name>"));
    assert!(page.contains("5 added · 0 modified · 0 deleted · 0 renamed"));
    let (_, files) = page.split_once("<h2 id=\"files\">").unwrap();
    let (files, _) = files.split_once("<h2 id=\"commits\">").unwrap();
    let combined = "5 files changed, 4103 insertions(+)</p>";
    assert!(files.contains(combined), "{files}");
    let row = |step: usize, n: usize, path: &str, stat: &str| {
        format!(
            r#"<li id="f{n}"><a href="?{key}&amp;step={step}&amp;file={n}"><span>{path}</span> <span class="stat">{stat}</span></a></li>"#
        )
    };
    let lines = |added: u32, removed: u32| {
        format!(r#"<b class="add">+{added}</b> <b class="del">−{removed}</b>"#)
    };
    for (n, path, stat) in [
        (1, "<bdi>big.txt</bdi>", format!("added {}", lines(4097, 0))),
        (2, "<bdi>bin.dat</bdi>", "added binary".to_owned()),
        (
            3,
            "<bdi>mod</bdi> <small>Added · submodule</small>",
            "added submodule".to_owned(),
        ),
        (
            4,
            "<bdi>new&lt;name&gt;.txt</bdi>",
            format!("added {}", lines(2, 0)),
        ),
        (5, "<bdi>text.txt</bdi>", format!("added {}", lines(4, 0))),
    ] {
        let row = row(0, n, path, &stat);
        assert!(files.contains(&row), "{row}\n{files}");
    }
    assert_eq!(files.matches("<li id=").count(), 5);
    let commit = |n: usize| get(&mut request(&f, &format!("{key}&commit={n}")), 200);
    let first = commit(1);
    let added = |n: u32| format!("added {}", lines(n, 0));
    assert!(first.contains(&row(1, 3, "<bdi>gone.txt</bdi>", &added(3))));
    assert!(first.contains(&row(1, 4, "<bdi>mod</bdi>", &added(1))));
    assert!(first.contains("6 files changed, 4106 insertions(+)</p>"));
    let second = commit(2);
    let submodule = "Type changed · regular file → submodule";
    for value in [
        row(2, 1, "<bdi>bin.dat</bdi>", "binary"),
        row(
            2,
            2,
            "<bdi>gone.txt</bdi>",
            &format!("deleted {}", lines(0, 3)),
        ),
        row(
            2,
            3,
            &format!("<bdi>mod</bdi> <small>{submodule}</small>"),
            &format!("type changed {}", lines(0, 1)),
        ),
        row(
            2,
            4,
            "<bdi>new&lt;name&gt;.txt</bdi> <small>from <bdi>old name.txt</bdi></small>",
            &format!("renamed {}", lines(0, 0)),
        ),
        row(2, 6, "<bdi>text.txt</bdi>", &lines(2, 1)),
        "5 files changed, 2 insertions(+), 5 deletions(−)</p>".to_owned(),
    ] {
        assert!(second.contains(&value), "{value}\n{second}");
    }
    assert_eq!(second.matches("<li id=").count(), 5);
    let file = |n: usize| get(&mut request(&f, &format!("{key}&step=2&file={n}")), 200);
    // The page of each half of the rename shows the move, agreeing with
    // +0 −0, at the one place that it has in the list.
    for n in [4, 5] {
        let moved = file(n);
        let heading = "<h2 class=\"path\"><bdi>old name.txt</bdi> → <bdi>new&lt;name&gt;.txt</bdi></h2><p class=\"about\">4 of 5 · Renamed</p>";
        assert!(moved.contains(heading), "{moved}");
        assert!(moved.contains("<p>No content change.</p>"));
        assert!(!moved.contains("</i>+") && !moved.contains("</i>-"));
        let list = format!("?{key}&amp;commit=2#f4\">All files <small>4 of 5</small></a>");
        assert!(moved.contains(&list), "{moved}");
        for (rel, to) in [("prev", 3), ("next", 6)] {
            let link = format!("<a rel=\"{rel}\" href=\"?{key}&amp;step=2&amp;file={to}\">");
            assert!(moved.contains(&link), "{link}\n{moved}");
        }
    }
    let module = file(3);
    assert!(
        module.contains(&format!("3 of 5 · {submodule}")),
        "{module}"
    );
    let ids = format!("<p>Submodule <code>none</code> → <code>{base}</code></p>");
    assert!(module.contains(&ids) && module.contains("</i>-m</span>"));
    let text = file(6);
    assert_eq!(text.matches("</i>+").count(), 2);
    assert_eq!(text.matches("</i>-").count(), 1);
}

/// The keys are the one script on a page of review, admitted by its digest,
/// and only where they lead somewhere.
#[test]
#[ignore = "requires host Git"]
fn only_a_file_page_carries_the_keys() {
    let (f, base) = start("sha1", "branch");
    for name in ["a", "b"] {
        fs::write(f.scratch.join(name), "<script>alert(1)</script>\n").unwrap();
        f.git(&["add", name]);
    }
    let tip = f.submit("two");
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let raw = |query: &str| {
        let output = request(&f, query).output().unwrap();
        let html = String::from_utf8(output.stdout).unwrap();
        let (head, body) = html.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("Status: 200 OK\r\n"), "{head}");
        (head.to_owned(), body.to_owned())
    };
    for query in [&key, &format!("{key}&commit=1"), "push=3", ""] {
        let (head, body) = raw(query);
        assert!(!head.contains("script-src"), "{query} {head}");
        assert!(!body.contains("<script"), "{query} {body}");
    }
    let script = include_str!("../../../src/repository/integrate/review/files.js");
    for query in [
        format!("{key}&step=0&file=1"),
        format!("{key}&step=1&file=2"),
        "push=3&step=0&file=1".to_owned(),
    ] {
        let (head, body) = raw(&query);
        let digest = td_encoding::base64(&td_primitives::sha::Sha256::digest(script.as_bytes()));
        assert!(
            head.contains(&format!("; script-src 'sha256-{digest}'")),
            "{query} {head}"
        );
        assert!(!head.contains("connect-src"), "{query} {head}");
        assert_eq!(body.matches("<script").count(), 1, "{query} {body}");
        let end = format!("<script>{script}</script></main></body></html>");
        assert!(body.ends_with(&end), "{query} {body}");
    }
}

/// A small change in a large file and a change larger than a page: all of
/// both can be read in the browser.
#[test]
#[ignore = "requires host Git"]
fn large_files_and_large_changes_are_read_in_parts() {
    let (f, base) = start("sha1", "branch");
    let line = |i: usize| format!("{i:05} {}\n", "words ".repeat(6));
    let old: String = (1..=18_000).map(line).collect();
    assert!(old.len() > 700_000);
    let path = f.scratch.join("large.md");
    fs::write(&path, &old).unwrap();
    f.git(&["add", "large.md"]);
    f.git(&["commit", "-m", "large"]);
    let new = old.replace(&line(9), "nine\n").replace(&line(17_500), "");
    fs::write(&path, new).unwrap();
    let added: String = (0..5000).map(|i| format!("added {i}\n")).collect();
    fs::write(f.scratch.join("new.txt"), added).unwrap();
    fs::write(f.scratch.join("pic"), [0; 3000]).unwrap();
    f.git(&["add", "large.md", "new.txt", "pic"]);
    let tip = f.submit("edit");
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let html = |query: &str| get(&mut request(&f, &format!("{key}{query}")), 200);
    let page = html("&commit=2");
    assert!(!page.contains("CLI"), "{page}");
    assert!(page.contains("3 files changed, 5001 insertions(+), 2 deletions(−)</p>"));
    let file = html("&step=2&file=1");
    for part in [
        "@@ -6,7 +6,7 @@</a>\n",
        "9 </i><i class=\"n\">      </i>-00009 words",
        "9 </i>+nine</span>",
        "@@ -17497,7 +17497,6 @@</a>\n",
        "file=1&amp;context=all&amp;from=17297\">17484 unchanged lines</a>",
    ] {
        assert!(file.contains(part), "{part}\n{file}");
    }
    let next = |n: usize| format!("<a rel=\"next\" href=\"?{key}&amp;step=2&amp;file={n}\">");
    assert!(file.contains(&next(2)), "{file}");
    let picture = html("&step=2&file=3");
    assert!(picture.contains("<p>Binary data, so it has no lines to show: 2.9 KiB.</p>"));
    // What one page does not hold follows on the next, every line of it.
    let first = html("&step=2&file=2");
    let more = "&amp;step=2&amp;file=2&amp;from=2000\">Next lines <small>3000 more</small></a>";
    assert!(first.contains(more), "{first}");
    assert!(first.contains("</i>+added 1999</span>") && !first.contains("added 2000<"));
    assert!(first.contains(&next(3)) && !first.contains("CLI"));
    let whole = html("&step=2&file=1&context=all&from=17297");
    assert!(whole.contains("17297 </i> 17297 words") && whole.contains("</i>-17500 words"));
    let last = html("&step=2&file=2&from=4000");
    assert!(last.contains("</i>+added 4999</span>") && !last.contains("Next lines"));
    assert!(last.contains("&amp;file=2&amp;from=2000\">Previous lines</a>"));
    for bad in ["&context=3", "&from=x", "&from=1&context=all", "&from=1.0"] {
        get(&mut request(&f, &format!("{key}&step=2&file=1{bad}")), 400);
    }
    get(&mut request(&f, &format!("{key}&step=2&file=4")), 400);
    // The largest number an address can hold is past the end, no fault.
    let most = u64::MAX;
    let all = html(&format!("&step=2&file=2&context=all&from=0.{most}"));
    assert!(all.contains("<em>from byte 8:</em>"), "{all}");
    let past = html(&format!("&step=2&file=2&from={most}.{most}"));
    assert!(past.contains("<p>Past the last of the 5000 lines shown.</p>"));
    for bad in [
        format!("&step={most}&file=1"),
        format!("&step=2&file={most}"),
        format!("&commit={most}"),
    ] {
        get(&mut request(&f, &format!("{key}{bad}")), 400);
    }
}

#[test]
#[ignore = "requires host Git"]
fn empty_steps_and_non_regular_files() {
    let (f, base) = start("sha1", "branch");
    f.git(&["commit", "--allow-empty", "-m", "empty step"]);
    std::os::unix::fs::symlink("nowhere", f.scratch.join("link")).unwrap();
    f.git(&["add", "link"]);
    f.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{base},module"),
    ]);
    let tip = f.submit("links");
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let page = get(&mut request(&f, &key), 200);
    assert!(page.contains("empty step"));
    let empty = get(&mut request(&f, &format!("{key}&commit=1")), 200);
    assert!(empty.contains("<pre class=\"commit\"><span>empty step"));
    assert!(empty.contains("<p>No file changes.</p><nav"));
    assert!(page.contains("2 added") && page.contains("1 symlink") && page.contains("1 submodule"));
    get(&mut request(&f, &format!("{key}&step=1&file=1")), 400);
    let file = |n| get(&mut request(&f, &format!("{key}&step=2&file={n}")), 200);
    let link = file(1);
    assert!(link.contains("120000") && link.contains("+nowhere"));
    let to = |rel, n| format!("<a rel=\"{rel}\" href=\"?{key}&amp;step=2&amp;file={n}\">");
    assert!(link.contains(&to("next", 2)));
    assert!(!link.contains("Previous file"));
    let module = file(2);
    assert!(module.contains(&to("prev", 1)));
    assert!(module.contains(&format!("?{key}&amp;commit=2#f2\">All files")));
    assert!(!module.contains("Next file"));
    assert!(module.contains("2 of 2 · Added · submodule</p><p>Submodule <code>none"));
    assert!(!module.contains("No content change") && !module.contains("File details"));
}

#[test]
#[ignore = "requires host Git"]
fn executable_transitions_remain_visible_on_mode_only_changes() {
    let (f, base) = start("sha1", "branch");
    fs::write(f.scratch.join("tool"), "script\n").unwrap();
    f.git(&["add", "--chmod=-x", "tool"]);
    f.git(&["commit", "-m", "add tool"]);
    f.git(&["update-index", "--chmod=+x", "tool"]);
    let tip = f.submit("make executable");
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let page = get(&mut request(&f, &key), 200);
    assert!(page.contains("1 newly executable") && page.contains("Added · executable"));
    let change = "Modified · regular file → executable";
    let commit = get(&mut request(&f, &format!("{key}&commit=2")), 200);
    let row =
        format!("&amp;step=2&amp;file=1\"><span><bdi>tool</bdi> <small>{change}</small></span>");
    assert!(commit.contains(&row), "{commit}");
    let file = get(&mut request(&f, &format!("{key}&step=2&file=1")), 200);
    assert!(file.contains(change) && file.contains("No content change."));
}

#[test]
#[ignore = "requires host Git"]
fn retargeted_review_uses_proposed_ids() {
    let (f, base) = start("sha1", "branch");
    fs::write(f.scratch.join("work"), b"local").unwrap();
    f.git(&["add", "work"]);
    let tip = f.submit("author text");
    let pin = format!("3:{tip}");
    let old = prepare(&f, &pin, &base, &tip, "0");
    let onto = advance_main(&f, &base, 5);
    moved(&f, &format!("pr={}", old.ticket));
    let p = prepare(&f, &pin, &onto, &tip, "1");
    assert_ne!(p.tip, tip);
    let key = format!("pr={}", p.ticket);
    let html = get(&mut request(&f, &key), 200);
    assert!(html.contains(&onto) && html.contains(&p.tip) && html.contains("author text"));
    // The commit's page names its submitted and proposed IDs.
    let html = get(&mut request(&f, &format!("{key}&commit=1")), 200);
    for value in [
        "Integrator &lt;i@example.test&gt;",
        &tip,
        &p.tip,
        &onto,
        "author text",
    ] {
        assert!(html.contains(value), "{value}");
    }
    let file = get(&mut request(&f, &format!("{key}&step=0&file=1")), 200);
    assert!(file.contains("+local") && file.contains("No final LF"));
}

pub(super) fn form(html: &str, name: &str) -> String {
    let (_, value) = html
        .split_once(&format!("name=\"{name}\" value=\""))
        .unwrap();
    format!("{name}={}", value.split_once('"').unwrap().0)
}

pub(super) fn submit(f: &Fixture, body: &str) -> Command {
    let mut c = request(f, "");
    c.env("REQUEST_METHOD", "POST")
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("CONTENT_TYPE", "application/x-www-form-urlencoded")
        .env("HTTP_ORIGIN", format!("https://{HOST}"));
    c
}
pub(super) fn send(c: &mut Command, body: &str) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(e) = child.stdin.take().unwrap().write_all(body.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}
pub(super) fn post(f: &Fixture, body: &str, status: u16) -> String {
    response(send(&mut submit(f, body), body), status)
}

/// A POST that changed state answers 303 with no page of its own, so a
/// reload repeats the read of where it leads, never the form. Returns
/// that same-origin query, with any fragment.
pub(super) fn see_other(output: std::process::Output) -> String {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    let (headers, _) = text.split_once("\r\n\r\n").unwrap();
    let location = headers
        .split("\r\n")
        .find_map(|l| l.strip_prefix("Location: "));
    assert!(location.is_some_and(|l| l.starts_with('?')), "{text}");
    let query = location.unwrap().strip_prefix('?').unwrap().to_owned();
    let body = response(output, 303);
    let href = query.replace('&', "&amp;");
    assert_eq!(body, format!("<a href=\"?{href}\">See the result</a>"));
    query
}

/// Post a form that succeeds and return where it leads.
pub(super) fn done(f: &Fixture, body: &str) -> String {
    see_other(send(&mut submit(f, body), body))
}

/// The page that the link to a PR which is over leads to: what its push
/// changes.
pub(super) fn moved(f: &Fixture, query: &str) -> String {
    let to = see_other(request(f, query).output().unwrap());
    assert!(to.starts_with("push="), "{to}");
    follow(f, &to)
}

/// The page a redirect leads to, as the browser then reads it.
pub(super) fn follow(f: &Fixture, query: &str) -> String {
    let query = query.split_once('#').map_or(query, |(q, _)| q);
    get(&mut request(f, query), 200)
}

#[test]
#[ignore = "requires host Git"]
fn a_landing_answers_see_other_and_a_reload_lands_nothing() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    let land = form(
        &get(&mut request(&f, &format!("pr={}", p.ticket)), 200),
        "approve-land",
    );
    let output = send(&mut submit(&f, &land), &land);
    let head = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(head.starts_with("Status: 303 See Other\r\n"), "{head}");
    assert!(!head.contains("<main>"), "{head}");
    let history = see_other(output);
    assert_eq!(history, format!("history={}", p.ticket));
    // The history says what the POST did, from stored state.
    let page = follow(&f, &history);
    let short = &p.tip[..12];
    assert!(page.contains(&format!(
        "<strong>Landed on main</strong> as <code>{short}</code>"
    )));
    assert!(page.contains(&format!(
        "<summary>Commit ID</summary><code>{}</code>",
        p.tip
    )));
    assert!(page.contains("<strong>Landed on main</strong><span>alex</span>"));
    // Resubmitting the form, as a reload of a POST would, is refused.
    let before = f.run(&["ref-log", "repo"]);
    post(&f, &land, 409);
    assert_eq!(f.run(&["ref-log", "repo"]), before);
    assert_eq!(
        f.run(&["review-audit", "repo", &p.ticket]),
        "3 approve alex\n3 land alex\n"
    );
}

#[test]
#[ignore = "requires host Git"]
fn one_click_lands_only_the_displayed_checks_once() {
    for (fmt, scope) in [
        ("sha1", "split"),
        ("sha256", "candidate"),
        ("sha1", "branch"),
    ] {
        let (mut f, base) = start(fmt, scope);
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", p.ticket);
        let page = || get(&mut request(&f, &key), 200);
        let audit = ["review-audit", "repo", &p.ticket];
        let before = f.run(&["ref-log", "repo"]);
        let unchecked = page();
        assert!(!unchecked.contains("name=\"approve-land\""));
        post(
            &f,
            &form(&unchecked, "changes").replace("changes=", "approve-land="),
            409,
        );
        p.pass(&f, &pin, 0);
        if scope == "split" {
            assert!(!page().contains("name=\"approve-land\""));
            p.records().pass(&f, &pin, 0);
        }
        let html = page();
        assert!(html.contains("Approve and land on main"));
        let old = form(&html, "approve-land");
        response(send(submit(&f, &old).env_remove("HTTP_ORIGIN"), &old), 403);
        post(&f, &old.replace(&tip, &base), 409);
        if scope == "split" {
            p.records().pass(&f, &pin, 1);
        } else {
            p.pass(&f, &pin, 1);
        }
        post(&f, &old, 409);
        assert_eq!(f.run(&audit), "");
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        let now = form(&page(), "approve-land");
        race(&f, &now);
        f.db.restart();
        post(&f, &now, 409);
        assert_eq!(f.run(&audit), "3 approve alex\n3 land alex\n");
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{before}4 {MAIN} {base} {tip}\n4 {TOPIC} {tip} -\n")
        );
        assert!(p.status(&f).starts_with("landed "));
    }
}

// Only a debug build takes the allowed memory from the environment.
#[cfg(debug_assertions)]
#[test]
#[ignore = "requires host Git"]
fn the_page_says_that_a_full_forge_lands_nothing() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    let html = get(&mut request(&f, &format!("pr={}", p.ticket)), 200);
    let body = form(&html, "approve-land");
    let before = f.run(&["show-ref", "repo"]);
    let said = response(
        send(submit(&f, &body).env("TD_FORGE_TEST_MEMORY", "1"), &body),
        507,
    );
    assert!(said.contains("The repository is full, and nothing is lost."));
    assert!(said.contains("repack-main"), "{said}");
    assert_eq!(f.run(&["show-ref", "repo"]), before);
    // Nothing was decided, so the same button works once there is room.
    see_other(send(&mut submit(&f, &body), &body));
    assert!(p.status(&f).starts_with("landed "));
}

#[test]
#[ignore = "requires host Git"]
fn land_existing_cli_approval_from_the_browser() {
    for (fmt, scope) in [("sha1", "candidate"), ("sha256", "split")] {
        let (mut f, base) = start(fmt, scope);
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", p.ticket);
        let audit = ["review-audit", "repo", &p.ticket];
        let before = f.run(&["ref-log", "repo"]);
        p.pass(&f, &pin, 0);
        if scope == "split" {
            assert!(!get(&mut request(&f, &key), 200).contains("name=\"approve\""));
            p.records().pass(&f, &pin, 0);
        }
        let html = get(&mut request(&f, &key), 200);
        assert!(!html.contains("name=\"land\""));
        assert!(!html.contains("name=\"approve\""));
        let both = form(&html, "approve-land");
        post(&f, &both.replace("approve-land=", "approve="), 400);
        post(&f, &both.replace("approve-land=", "land="), 409);
        if scope == "split" {
            f.run(&[
                "approve", "repo", &p.ticket, &tip, "1", EVIDENCE, "1", EVIDENCE,
            ]);
        } else {
            p.approve(&f, "1");
        }
        post(&f, &both, 409);
        assert_eq!(f.run(&audit), "");
        assert!(p.status(&f).starts_with("approved "));
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        let land = form(&get(&mut request(&f, &key), 200), "land");
        let history = done(&f, &land);
        assert_eq!(history, format!("history={}", p.ticket));
        assert!(follow(&f, &history).contains(&format!(
            "<strong>Landed on main</strong> as <code>{}</code>",
            &p.tip[..12]
        )));
        f.db.restart();
        post(&f, &land, 409);
        assert_eq!(f.run(&audit), "3 land alex\n");
        assert!(f
            .run(&["ref-log", "repo"])
            .ends_with(&format!("4 {MAIN} {base} {}\n4 {TOPIC} {tip} -\n", p.tip)));
        assert!(get(&mut request(&f, ""), 200).contains("No submissions"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn retry_invalidates_a_saved_landing_after_cli_approval() {
    let (f, base) = start("sha1", "split");
    let tip = f.submit("two");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    p.records().pass(&f, &pin, 0);
    f.run(&[
        "approve", "repo", &p.ticket, &tip, "1", EVIDENCE, "1", EVIDENCE,
    ]);
    let key = format!("pr={}", p.ticket);
    let land = form(&get(&mut request(&f, &key), 200), "land");
    let before = f.run(&["ref-log", "repo"]);
    p.pass(&f, &pin, 1);
    post(&f, &land, 409);
    assert_eq!(f.run(&["ref-log", "repo"]), before);
    assert_eq!(f.run(&["review-audit", "repo", &p.ticket]), "");
    let history = get(&mut request(&f, &format!("history={}", p.ticket)), 200);
    assert!(history.contains("No longer eligible") && !history.contains("Current review"));
}

#[test]
#[ignore = "requires host Git"]
fn approval_requires_origin_and_fresh_checks() {
    let (f, base) = start("sha1", "split");
    let tip = f.submit("two");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    p.pass(&f, &pin, 0);
    p.records().pass(&f, &pin, 0);
    let old = form(&get(&mut request(&f, &key), 200), "approve-land");
    for (field, value, code) in [
        ("HTTP_ORIGIN", "null", 403),
        ("HTTP_ORIGIN", "https://review.example.org.other", 403),
        ("HTTP_SEC_FETCH_SITE", "cross-site", 403),
        ("REMOTE_USER", "guest", 403),
        ("HTTP_TRANSFER_ENCODING", "chunked", 400),
        ("HTTP_CONTENT_ENCODING", "gzip", 400),
        ("CONTENT_TYPE", "text/plain", 400),
        ("CONTENT_LENGTH", "1025", 400),
        ("CONTENT_LENGTH", "999", 400),
        ("QUERY_STRING", &key, 400),
    ] {
        response(send(submit(&f, &old).env(field, value), &old), code);
    }
    response(send(submit(&f, &old).env_remove("HTTP_ORIGIN"), &old), 403);
    for body in [
        format!("approve-land={}.garbage", p.ticket),
        format!("approve-land={EVIDENCE}."),
        old.replace(".pass.", ".bogus."),
        old.replace(".1.", ".01."),
        old.replace(&p.tip, "00"),
        format!("{old}.extra"),
    ] {
        response(
            send(submit(&f, &body).env_remove("TD_FORGE_RUN"), &body),
            400,
        );
    }
    post(&f, &format!("{old}&{old}"), 400);
    post(&f, &old.replace("approve-land=", "push="), 400);
    p.records().pass(&f, &pin, 1);
    post(&f, &old, 409);
    assert_eq!(f.run(&["review-audit", "repo", &p.ticket]), "");
    let fresh = form(&get(&mut request(&f, &key), 200), "approve-land");
    see_other(send(
        submit(&f, &fresh)
            .env("HTTP_SEC_FETCH_SITE", "same-origin")
            .env("CONTENT_TYPE", "Application/X-WWW-Form-Urlencoded")
            .env("HTTP_CONTENT_ENCODING", "identity"),
        &fresh,
    ));
    post(&f, &fresh, 409);
    let history = get(&mut request(&f, &format!("history={}", p.ticket)), 200);
    assert!(history.contains("Landed on main") && !history.contains("Current review"));
    assert!(history.contains("<summary>Full check evidence</summary>Attempt 1<br>"));
    assert!(history.contains("<summary>Result check evidence</summary>Attempt 2<br>"));
    assert!(history.contains("<strong>Approved</strong><span>alex</span>"));
    assert_eq!(
        f.run(&["review-audit", "repo", &p.ticket]),
        "3 approve alex\n3 land alex\n"
    );
}

#[test]
#[ignore = "requires host Git"]
fn land_without_checks_from_the_browser() {
    const WHY: &str = "reason=Landed+on+the+old+forge%3A+%3Cb%3E";
    for (fmt, scope) in [("sha1", "branch"), ("sha256", "split")] {
        let (mut f, base) = start(fmt, scope);
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", p.ticket);
        let audit = ["review-audit", "repo", &p.ticket];
        let before = f.run(&["ref-log", "repo"]);
        let html = get(&mut request(&f, &key), 200);
        assert!(html.contains("Land without checks"));
        assert!(!html.contains("name=\"approve-land\""));
        let waive = form(&html, "override");
        let body = format!("{waive}&{WHY}");
        // The consent rules of approve and land.
        for (field, value) in [
            ("HTTP_ORIGIN", "null"),
            ("HTTP_SEC_FETCH_SITE", "cross-site"),
            ("REMOTE_USER", "guest"),
        ] {
            response(send(submit(&f, &body).env(field, value), &body), 403);
        }
        response(
            send(submit(&f, &body).env_remove("HTTP_ORIGIN"), &body),
            403,
        );
        for bad in [
            waive.clone(),
            format!("{waive}&reason="),
            format!("{waive}&reason=+"),
            format!("{waive}&reason=a%0Ab"),
            format!("{waive}&reason=%E2%80%AEx"),
            format!("{waive}&reason=%FF"),
            format!("{waive}&reason={}", "x".repeat(201)),
            format!("{WHY}&{waive}"),
            format!("{waive}&{WHY}&{WHY}"),
            body.replace("override=", "override=x"),
        ] {
            post(&f, &bad, 400);
        }
        // A page drawn before a check started is stale.
        f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "0"]);
        post(&f, &body, 409);
        assert_eq!(f.run(&audit), "");
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        let fresh = format!(
            "{}&{WHY}",
            form(&get(&mut request(&f, &key), 200), "override")
        );
        let landed = race(&f, &fresh);
        assert_eq!(landed, format!("history={}", p.ticket));
        f.db.restart();
        post(&f, &fresh, 409);
        let log = f.run(&audit);
        let (first, rest) = log.split_once('\n').unwrap();
        let fields: Vec<&str> = first.splitn(5, ' ').collect();
        let [revision, op, actor, _, reason]: [&str; 5] = fields.try_into().unwrap();
        assert_eq!([revision, op, actor], ["3", "override", "alex"]);
        assert_eq!(reason, "Landed on the old forge: <b>");
        assert_eq!(rest, "3 approve alex\n3 land alex\n");
        assert_eq!(
            f.run(&["check-log", "repo", TOPIC, &pin, &p.context]),
            "1 canceled -\n"
        );
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{before}4 {MAIN} {base} {tip}\n4 {TOPIC} {tip} -\n")
        );
        assert!(f
            .run(&["landing-log", "repo"])
            .ends_with(" 0 - override unreviewed -\n"));
        let history = follow(&f, &landed);
        assert!(history.contains(&format!(
            "<strong>Landed on main without checks</strong> as <code>{}</code>",
            &tip[..12]
        )));
        assert!(history.contains(&format!("<summary>Commit ID</summary><code>{tip}</code>")));
        assert!(history.contains(
            "<strong>Checks overridden:</strong> Landed on the old forge: &lt;b&gt; (by alex, "
        ));
        assert!(history.contains("Approved without check results"));
    }
}
/// Send one form twice at once: one applies, the other is stale. Returns
/// where the one that applied leads.
fn race(f: &Fixture, body: &str) -> String {
    let mut a = submit(f, body);
    let mut b = submit(f, body);
    std::thread::scope(|s| {
        let one = s.spawn(|| send(&mut a, body));
        let two = send(&mut b, body);
        let mut results = [one.join().unwrap(), two];
        results.sort_by(|l, r| l.stdout.cmp(&r.stdout));
        let [ok, stale] = results;
        response(stale, 409);
        see_other(ok)
    })
}

#[test]
#[ignore = "requires host Git"]
fn racing_prefix_decision_applies_to_the_whole_submission() {
    for scope in ["branch", "candidate"] {
        let (f, base) = start("sha256", scope);
        let first = f.submit("first");
        let last = f.submit("last");
        let pin = format!("4:{last}");
        let plan = prepare(&f, &pin, &base, &first, "0");
        if scope == "candidate" {
            plan.pass(&f, &pin, 0);
        }
        let key = format!("pr={}", plan.ticket);
        let html = get(&mut request(&f, &key), 200);
        assert!(html.contains("Prefix only"));
        race(&f, &form(&html, "rejected"));
        assert_eq!(
            f.run(&["review-audit", "repo", &plan.ticket]),
            "4 rejected alex\n"
        );
        assert_eq!(f.run(&["review-log", "repo", TOPIC, &pin]), "1 rejected\n");
        f.reject(&["prepare", "repo", TOPIC, &pin, &base, &last, WHO, "1"]);
        let html = get(&mut request(&f, ""), 200);
        assert!(html.contains("Rejected") && html.contains(&last[..12]));
        moved(&f, &key);
    }
}

#[test]
#[ignore = "requires host Git"]
fn concurrent_reviews_and_cli_interoperate() {
    let (f, base) = start("sha1", "branch");
    let first = f.submit("one");
    let last = f.submit("two");
    let pin = format!("4:{last}");
    let p = prepare(&f, &pin, &base, &first, "0");
    let key = format!("pr={}", p.ticket);
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    let body = form(&get(&mut request(&f, &key), 200), "land");
    race(&f, &body);
    assert_eq!(f.run(&["review-audit", "repo", &p.ticket]), "4 land alex\n");
    assert!(get(&mut request(&f, ""), 200).contains("Prefix landed"));
    let q = prepare(&f, &pin, &p.tip, &last, "1");
    q.pass(&f, &pin, 0);
    let html = get(&mut request(&f, &format!("pr={}", q.ticket)), 200);
    race(&f, &form(&html, "approve-land"));
    f.reject(&q.land());
    assert_eq!(
        f.run(&["review-audit", "repo", &q.ticket]),
        "4 approve alex\n4 land alex\n"
    );
    f.reject(&["review-audit", "repo", EVIDENCE]);
}

#[test]
#[ignore = "requires host Git"]
fn web_dispositions_are_bound_to_the_review() {
    for action in ["deferred", "changes", "rejected"] {
        let (f, base) = start("sha1", "split");
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", p.ticket);
        let decision = || form(&get(&mut request(&f, &key), 200), action);
        let before = f.run(&["ref-log", "repo"]);
        let old = decision();
        p.pass(&f, &pin, 0);
        post(&f, &old, 409);
        if action != "deferred" {
            let awaiting = decision();
            p.records().pass(&f, &pin, 0);
            post(&f, &awaiting, 409);
        }
        if action == "changes" {
            let html = get(&mut request(&f, &key), 200);
            f.run(&[
                "approve", "repo", &p.ticket, &tip, "1", EVIDENCE, "1", EVIDENCE,
            ]);
            post(&f, &form(&html, action), 409);
        }
        let expected = match action {
            "changes" => "Changes requested",
            "deferred" => "Deferred",
            _ => "Rejected",
        };
        let outcome = format!("<strong>{expected}</strong>. This PR did not land.");
        let body = decision();
        let history = done(&f, &body);
        assert_eq!(history, format!("history={}", p.ticket));
        assert!(follow(&f, &history).contains(&outcome));
        post(&f, &body, 409);
        assert_eq!(
            f.run(&["review-log", "repo", TOPIC, &pin]),
            format!("1 {action}\n")
        );
        assert_eq!(
            f.run(&["review-audit", "repo", &p.ticket]),
            format!("3 {action} alex\n")
        );
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        let page = get(&mut request(&f, ""), 200);
        assert!(!page.contains(&key));
        assert!(
            page.contains("Prior decisions") && page.contains(&format!("?history={}", p.ticket))
        );
        f.reject(&p.land());
        f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
        post(&f, &body, 409);
        let q = prepare(&f, &pin, &base, &tip, "1");
        let html = get(&mut request(&f, &format!("pr={}", q.ticket)), 200);
        let stale = form(&html, action);
        f.submit("new work");
        post(&f, &stale, 409);
        // The decision still names itself once the branch moved on.
        let history = get(&mut request(&f, &format!("history={}", p.ticket)), 200);
        assert!(history.contains(&outcome) && !history.contains("Current review"));
        assert!(history.contains(&format!("<strong>{expected}</strong><span>alex</span>")));
        let displaced = get(&mut request(&f, &format!("history={}", q.ticket)), 200);
        assert!(displaced.contains("No longer eligible") && displaced.contains("No approval"));
        assert_eq!(f.run(&["review-audit", "repo", &q.ticket]), "");
    }
}

#[test]
#[ignore = "requires host Git"]
fn history_recovers_a_lost_landing_response() {
    let (mut f, base) = start("sha256", "candidate");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    let key = format!("pr={}", p.ticket);
    let history = format!("history={}", p.ticket);
    let read = |f: &Fixture| get(&mut request(f, &history), 200);
    let first = get(&mut request(&f, &key), 200);
    assert!(first.contains(&history));
    let pending = read(&f);
    assert!(!pending.contains("<form") && pending.contains("No approval"));
    p.approve(&f, "1");
    let page = read(&f);
    assert!(
        page.contains("Approved")
            && page.contains(EVIDENCE)
            && page.contains("No browser decisions")
    );
    let land = form(&get(&mut request(&f, &key), 200), "land");
    let error = response(
        send(submit(&f, &land).env_remove("TD_FORGE_RUN"), &land),
        500,
    );
    assert!(error.contains(&history) && !error.contains("TD_FORGE_RUN"));
    assert_eq!(done(&f, &land), history);
    f.db.restart();
    assert!(post(&f, &land, 409).contains(&history));
    assert!(moved(&f, &key).contains(&history));
    let page = read(&f);
    for value in [
        &tip,
        &base,
        &p.ticket,
        TOPIC,
        "Landed on main",
        "alex",
        EVIDENCE,
    ] {
        assert!(page.contains(value), "{value}");
    }
    assert!(!page.contains("<form"));
    for q in [format!("{history}&{key}"), "history=".to_owned()] {
        get(&mut request(&f, &q), 400);
    }
    get(&mut request(&f, &format!("history={EVIDENCE}")), 404);
}

pub(super) fn view(f: &Fixture, query: &str) -> String {
    get(&mut request(f, query), 200)
}

#[test]
#[ignore = "requires host Git"]
fn reject_bad_publication_queries() {
    let (f, _) = start("sha1", "branch");
    for q in [
        "mirrors=/",
        "mirrors=a&mirrors=b",
        "mirrors=../",
        "mirrors=%00",
        "mirrors=-",
        "mirrors",
    ] {
        get(&mut request(&f, q), 400);
    }
}

#[test]
#[ignore = "requires host Git"]
fn private_builder_controls() {
    get(&mut request(&Fixture::new("sha1"), "builders"), 500);
    let (mut f, _) = start("sha1", "branch");
    assert!(get(&mut request(&f, ""), 200).contains("href=\"?builders\""));
    assert!(get(&mut request(&f, "builders"), 200).contains("No builders"));
    get(request(&f, "builders").env_remove("REMOTE_USER"), 403);
    let name = "laptop.a_1-2";
    f.run(&["set-builder", "repo", name, "0", "9", "1"]);
    let page = get(&mut request(&f, "builders"), 200);
    for expected in [
        name,
        "Offline",
        "No live slots",
        "name=\"priority\"",
        "name=\"capacity\"",
        "operator",
    ] {
        assert!(page.contains(expected), "{page}");
    }
    let key = page
        .split_once("name=\"builder\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let body = format!("builder={key}&priority=100&capacity=0");
    response(
        send(submit(&f, &body).env_remove("HTTP_ORIGIN"), &body),
        403,
    );
    for bad in [
        body.replace(name, "other"),
        body.replace(".1.", ".0."),
        body.replace("priority=100", "priority=0100"),
        body.replace("capacity=0", "capacity=17"),
        format!("{body}&capacity=1"),
    ] {
        let status = if bad.contains("other") { 409 } else { 400 };
        post(&f, &bad, status);
    }
    let lost = response(
        send(submit(&f, &body).env_remove("TD_FORGE_RUN"), &body),
        500,
    );
    assert!(
        lost.contains("builder-log")
            && lost.contains("?builders")
            && !lost.contains("TD_FORGE_RUN")
    );
    race(&f, &body);
    let stale = post(&f, &body, 409);
    assert!(stale.contains("changed") && stale.contains("?builders"));
    assert_eq!(
        f.run(&["builder-log", "repo", name]),
        "1 9 1 operator\n2 100 0 alex\n"
    );
    let page = get(&mut request(&f, "builders"), 200);
    assert!(page.contains("Drained") && page.contains("alex"));
    let key = page
        .split_once("name=\"builder\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let saved = done(&f, &format!("builder={key}&priority=5&capacity=2"));
    assert_eq!(saved, "builders");
    // Builders shows the saved settings and who saved them.
    let page = follow(&f, &saved);
    for expected in [name, "value=\"5\"", "value=\"2\"", "Last edited by alex"] {
        assert!(page.contains(expected), "{page}");
    }
    assert_eq!(f.run(&["builders", "repo"]), "laptop.a_1-2 3 5 2 alex\n");
    let page = get(&mut request(&f, "builders"), 200);
    let key = page
        .split_once("name=\"builder\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let pre_restore = format!("builder={key}&priority=3&capacity=4");
    f.db.restore(f.scratch.path());
    post(&f, &pre_restore, 409);
    assert_eq!(f.run(&["builders", "repo"]), "laptop.a_1-2 3 5 2 alex\n");
}

/// Remove every cached verified index, as an index layout change makes
/// each one a miss.
pub(super) fn drop_indexes(f: &Fixture) {
    let repo = f.scratch.join("repo");
    for entry in fs::read_dir(&repo).unwrap() {
        let name = entry.unwrap().file_name();
        if name.to_str().unwrap().starts_with("verified-") {
            fs::remove_file(repo.join(name)).unwrap();
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_missed_index_is_verified_once_and_kept() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("first");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let stages = || {
        let output = request(&f, &key)
            .env("TD_FORGE_TIMINGS", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr.clone()).unwrap();
        response(output, 200);
        stderr
    };
    drop_indexes(&f);
    // Both the branch and main verify completely, once each.
    let first = stages();
    assert_eq!(first.matches("stage verify-snapshot ").count(), 2);
    let second = stages();
    assert!(!second.contains("verify"), "{second}");
    assert_eq!(second.matches("stage indexed-reader ").count(), 2);
}

#[test]
#[ignore = "requires host Git"]
fn a_rebuild_never_replaces_the_current_branch_index() {
    let (f, _) = start("sha1", "branch");
    fs::write(f.scratch.join("file"), "one\n").unwrap();
    f.git(&["add", "file"]);
    let first = f.submit("first");
    fs::write(f.scratch.join("file"), "two\n").unwrap();
    f.git(&["add", "file"]);
    let second = f.submit("second");
    let hex: String = Sha256::digest(TOPIC.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let slot = f.scratch.join("repo").join(format!("verified-ref-{hex}"));
    let current = fs::read(&slot).unwrap();
    let read = |pin: &str, want: &str| {
        let output = f
            .command(&["cat-path", "repo", TOPIC, pin, "file"])
            .env("TD_FORGE_TIMINGS", "1")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, want.as_bytes());
        String::from_utf8(output.stderr).unwrap()
    };
    // The earlier revision misses the branch's index and is verified,
    // but its index does not displace the current one.
    let earlier = format!("3:{first}");
    assert!(read(&earlier, "one\n").contains("stage verify-snapshot "));
    assert_eq!(fs::read(&slot).unwrap(), current);
    assert!(!read(&format!("4:{second}"), "two\n").contains("verify"));
    // Each read of it still verifies, as before a rebuild published.
    assert!(read(&earlier, "one\n").contains("stage verify-snapshot "));
}
