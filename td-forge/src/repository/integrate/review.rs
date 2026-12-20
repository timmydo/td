//! Private review under a fixed integrator identity.
use super::*;
mod actions;
pub(crate) mod advisory;
mod capacity;
pub(super) use actions::{audit, commit, commit_both};
mod diff;
pub(super) mod feedback;
mod history;
mod lines;
mod log;
mod origin;
mod report;
mod sessions;
mod stat;
use crate::html::{Page, Render};
pub(super) use sessions::{control, listen};
use std::env;
use td_git::pack::Error;

#[derive(Clone, Copy)]
enum Target {
    Queue,
    Ticket(Id),
    Builders,
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

fn valid_actor(actor: &str) -> bool {
    (1..=64).contains(&actor.len())
        && actor
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && actor
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-' | b'@'))
}

fn respond(mut out: impl Write, status: &str, body: &[u8]) -> Result<(), Failure> {
    headers(&mut out, status)?;
    finish(out, body)
}

fn headers(out: impl Write, status: &str) -> io::Result<()> {
    page_headers(out, status, None)
}

fn page_headers(mut out: impl Write, status: &str, script: Option<&str>) -> io::Result<()> {
    write!(out, "Status: {status}\r\n")?;
    if status.starts_with("405 ") {
        out.write_all(b"Allow: GET, POST\r\n")?;
    }
    out.write_all(concat!("Content-Type: text/html; charset=utf-8\r\n",
        "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'").as_bytes())?;
    if let Some(script) = script {
        let mut hash = [0; 44];
        td_encoding::base64_into(&Sha256::digest(script.as_bytes()), &mut hash)
            .ok_or_else(invalid)?;
        out.write_all(b"; script-src 'sha256-")?;
        out.write_all(&hash)?;
        out.write_all(b"'")?;
    }
    out.write_all(
        concat!(
            "\r\n",
            "X-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n",
            "Referrer-Policy: same-origin\r\nCross-Origin-Resource-Policy: same-origin\r\n"
        )
        .as_bytes(),
    )?;
    Ok(())
}

fn finish(mut out: impl Write, body: &[u8]) -> Result<(), Failure> {
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(body)?;
    Ok(out.flush()?)
}

/// A response that may leave before its page is complete. Until it
/// starts, the page buffers as any other and an error still chooses
/// the status. Once started, the head says 200 with no length, the
/// connection's close ends the body, and an error can only end the
/// page early with a notice. Once a write fails, nothing more is sent.
pub(super) struct Stream<W> {
    out: W,
    state: Sending,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sending {
    Buffered,
    Started(usize),
    Failed,
}

impl<W: Write> Stream<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            state: Sending::Buffered,
        }
    }

    /// Body bytes already sent.
    pub(super) fn sent(&self) -> usize {
        match self.state {
            Sending::Started(n) => n,
            _ => 0,
        }
    }

    /// Send the head and what the page holds so far.
    pub(super) fn start(&mut self, page: &mut Page<'_, impl Reservations>) -> Result<(), Failure> {
        if self.state != Sending::Buffered {
            return Err(invalid().into());
        }
        self.state = Sending::Failed;
        headers(&mut self.out, "200 OK")?;
        self.out.write_all(b"\r\n")?;
        self.state = Sending::Started(0);
        self.flush(page)
    }

    /// Send what the page holds and empty it.
    pub(super) fn flush(&mut self, page: &mut Page<'_, impl Reservations>) -> Result<(), Failure> {
        if let Sending::Started(sent) = self.state {
            self.state = Sending::Failed;
            self.out.write_all(&page.body)?;
            self.out.flush()?;
            self.state = Sending::Started(sent.saturating_add(page.body.len()));
            page.body.clear();
        }
        Ok(())
    }

    /// End a started page: the rest of it, or after a failure the
    /// whole sections already rendered and a notice saying it stopped.
    fn end(mut self, body: &[u8], result: Result<&str, Failure>) -> Result<(), Failure> {
        self.out.write_all(body)?;
        if let Err(failure) = result {
            let why = match failure {
                Failure::Pack(Error::Limit) => "the review exceeds a repository limit. Use the CLI",
                _ => "review unavailable. Reload it before deciding",
            };
            write!(
                self.out,
                "<p class=\"cut\">This page stopped early: {why}.</p></main></body></html>"
            )?;
        }
        Ok(self.out.flush()?)
    }
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    path: &Path,
    host: &str,
    actor: &str,
    out: impl Write,
) -> Result<(), Failure> {
    if !valid_host(host) || !valid_actor(actor) {
        return Err(Failure::Usage);
    }
    if env::var("REMOTE_USER").as_deref() != Ok(actor)
        || env::var("HTTPS").as_deref() != Ok("on")
        || env::var("HTTP_HOST").as_deref() != Ok(host)
    {
        return respond(out, "403 Forbidden", b"Access denied.");
    }
    let info = env::var_os("PATH_INFO").unwrap_or_default();
    if !info.is_empty() && info != "/" {
        return respond(out, "404 Not Found", b"Unknown route.");
    }
    let post = match env::var("REQUEST_METHOD").as_deref() {
        Ok("GET") => false,
        Ok("POST") if actions::same_origin(host) => true,
        Ok("POST") => return respond(out, "403 Forbidden", b"Access denied."),
        _ => return respond(out, "405 Method Not Allowed", b"Unknown method."),
    };
    let query = env::var_os("QUERY_STRING").unwrap_or_default();
    let mut buf = [0; 1024];
    let form = if post {
        match actions::read(&mut buf) {
            Ok(body) => Some(body),
            Err(Failure::Usage) => {
                return respond(out, "400 Bad Request", b"Invalid review request.")
            }
            Err(_) => return respond(out, "500 Internal Server Error", b"Review unavailable."),
        }
    } else {
        None
    };
    dispatch(admission, path, actor, query.to_str(), form, None, out)
}

fn dispatch(
    admission: &(impl Reservations + Sync),
    path: &Path,
    actor: &str,
    query: Option<&str>,
    form: Option<&str>,
    sessions: Option<&std::sync::Mutex<sessions::Sessions>>,
    out: impl Write,
) -> Result<(), Failure> {
    let paired = sessions.is_some();
    let post = form.is_some();
    let mut page = Page {
        admission,
        body: Vec::new(),
    };
    let mut requested = Target::Queue;
    let mut stream = Stream::new(out);
    let result = query.ok_or(Failure::Usage).and_then(|query| {
        if post && !query.is_empty() {
            return Err(Failure::Usage);
        }
        let log = query.strip_prefix("log=")
            .map(|s| log::View::read(admission, path, s)).transpose()?;
        let template = include_str!("review.html");
        if log.as_ref().is_some_and(log::View::follows) {
            let (head, body) = template.split_once("</head>").ok_or_else(invalid)?;
            page.text(head)?;
            page.text(r#"<meta http-equiv="refresh" content="2"></head>"#)?;
            page.text(body)?;
        } else {
            page.text(template)?;
        }
        page.escape(actor.as_bytes(), false)?;
        page.text("</span>")?;
        if paired {
            page.text(r#"<form method="post" action="/"><button name="pair" value="logout">Sign out</button></form>"#)?;
        }
        page.text("</header><main>")?;
        let mut status = "200 OK";
        if let Some(body) = form {
            actions::submit(&mut page, path, actor, &mut requested,body,paired)?;
            if let Target::Ticket(key) = requested {
                history::link(&mut page, key)?;
            }
        } else if query == "keys" {
            sessions::inventory(&mut page, sessions.ok_or(Failure::Usage)?)?;
        } else if query == "builders" {
            capacity::show(&mut page, path,paired)?;
        } else if let Some(view) = log {
            status = view.show(&mut page)?;
        } else if let Some(id) = query.strip_prefix("brief=") {
            let token = checks::digest(id)?;
            requested = Target::Ticket(Id::Sha256(token));
            advisory::show(&mut page, path, &token)?;
        } else if let Some(id) = query.strip_prefix("report=") {
            let job = checks::digest(id)?;
            let data = match ready::read_report(admission, path, &job) {
                Err(Failure::Refs(refs::Error::Stale)) => return Err(Failure::MissingCandidate),
                result => result?,
            };
            report::show(&mut page, &data)?;
        } else if let Some(id) = query.strip_prefix("history=") {
            history::show(&mut page, path, id)?;
        } else if let Some(after) = query.strip_prefix("mirrors=") {
            destinations(&mut page, path, after)?;
        } else if query.is_empty() {
            inbox(&mut page, path, paired)?;
        } else {
            let (token, view) = diff::parse(query)?;
            requested = Target::Ticket(Id::Sha256(token));
            detail(&mut page, path, &token, view, &mut stream)?;
        }
        page.text("</main></body></html>")?;
        Ok(status)
    });
    match stream.state {
        Sending::Buffered => {}
        Sending::Started(_) => return stream.end(&page.body, result),
        // The response is broken: nothing more can reach the client.
        Sending::Failed => return result.map(drop),
    }
    let out = stream.out;
    match result {
        Ok(status) => respond(out, status, &page.body),
        Err(Failure::Usage) => respond(out, "400 Bad Request", b"Invalid review request."),
        Err(Failure::MissingCandidate) => respond(out, "404 Not Found", b"Not found."),
        Err(Failure::Refs(refs::Error::Stale) | Failure::StaleTip | Failure::CandidateMismatch) => {
            if matches!(requested, Target::Builders) {
                respond(
                    out,
                    "409 Conflict",
                    br#"Builder settings changed. <a href="?builders">Reload builders</a> before editing."#,
                )
            } else {
                history::problem(out, "409 Conflict", "Review inputs changed.", requested)
            }
        }
        Err(Failure::ChecksPass) => history::problem(
            out,
            "409 Conflict",
            "The checks already pass. Approve normally.",
            requested,
        ),
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) if post => respond(
            out,
            "422 Unprocessable Content",
            b"Review action exceeds repository limits.",
        ),
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => respond(
            out,
            "422 Unprocessable Content",
            b"Review exceeds the display limit. Use the CLI.",
        ),
        Err(_) if post && matches!(requested, Target::Builders) => respond(
            out,
            "500 Internal Server Error",
            br#"Save could not be confirmed. Check builder-log before retrying. <a href="?builders">Reload builders</a>"#,
        ),
        Err(_) if post => history::problem(
            out,
            "500 Internal Server Error",
            "Review response unavailable. Check decision history before retrying.",
            requested,
        ),
        Err(_) => respond(out, "500 Internal Server Error", b"Review unavailable."),
    }
}

fn label(state: &str) -> &'static str {
    match state {
        "pass" => "Checks passed",
        "approved" => "Approved",
        "deferred" => "Deferred",
        "changes" => "Changes requested",
        "rejected" => "Rejected",
        "unchecked" => "Waiting for a builder",
        "running" => "Check running",
        "fail" => "Check failed",
        "await-record" => "Result check waiting for a builder",
        "overridden" => "Checks overridden",
        "canceled" => "Check canceled",
        "landed" => "Prefix landed",
        "conflict" => "Merge conflict",
        "nonlinear" => "Nonlinear history",
        "headers" => "Unsupported commit headers",
        "empty" => "No commits to replay",
        "stale" => "Needs preparation",
        _ => "Waiting for preparation",
    }
}

fn actionable(state: &str) -> bool {
    matches!(state, "pass" | "approved" | "overridden")
}

/// Where a status leads: a check's log, what it waits on, or its PR.
#[derive(Clone, Copy)]
enum Lead {
    Log(Id),
    Builders,
    Pr(Id, &'static str),
    History(Id),
    Nowhere,
}

impl Lead {
    /// A check's log once a builder has it, the builders while it waits
    /// for one, else the PR's checks; a manual attempt has no log.
    fn check(check: &Check, ticket: Option<&[u8; 32]>) -> Self {
        match (check.state, check.job) {
            ("unchecked", _) => Self::Builders,
            (_, Some(job)) => Self::Log(Id::Sha256(job)),
            _ => ticket.map_or(Self::Nowhere, |t| Self::Pr(Id::Sha256(*t), "#checks")),
        }
    }

    /// Open the element, leaving its attributes open.
    fn open(self, page: &mut Page<'_, impl Reservations>) -> Render {
        match self {
            Self::Log(job) => page.markup(format_args!("<a href=\"?log={job}\"")),
            Self::Builders => page.text("<a href=\"?builders\""),
            Self::Pr(key, part) => page.markup(format_args!("<a href=\"?pr={key}{part}\"")),
            Self::History(key) => page.markup(format_args!("<a href=\"?history={key}\"")),
            Self::Nowhere => page.text("<span"),
        }
    }

    fn close(self) -> &'static str {
        match self {
            Self::Nowhere => "</span>",
            _ => "</a>",
        }
    }
}

/// A PR's state in plain words and where it leads.
fn status(state: &str, ticket: Option<&[u8; 32]>, checks: Option<&Checks>) -> (&'static str, Lead) {
    let key = ticket.map(|t| Id::Sha256(*t));
    let lead = |check: Option<&Check>| match check {
        Some(c) => Lead::check(c, ticket),
        None => key.map_or(Lead::Nowhere, |k| Lead::Pr(k, "#checks")),
    };
    let full = checks.map(|c| &c.full);
    let record = checks.and_then(|c| c.record.as_ref());
    match state {
        "approved" => (
            label(state),
            key.map_or(Lead::Nowhere, |k| Lead::Pr(k, "#decision")),
        ),
        "pass" => (label(state), lead(record.or(full))),
        "running" | "canceled" | "unchecked" => (label(state), lead(full)),
        // As classified: the result check fails only after a passing
        // submission check.
        "fail" => (
            label(state),
            lead(
                record
                    .filter(|r| r.state == "fail" && full.is_some_and(|f| f.state == "pass"))
                    .or(full),
            ),
        ),
        "await-record" => {
            let words = match record.map(|r| r.state) {
                Some("running") => "Result check running",
                Some("canceled") => "Result check canceled",
                _ => label(state),
            };
            (words, lead(record))
        }
        _ => (label(state), key.map_or(Lead::Nowhere, Lead::History)),
    }
}

fn badge(
    page: &mut Page<'_, impl Reservations>,
    state: &str,
    ticket: Option<&[u8; 32]>,
    checks: Option<&Checks>,
) -> Render {
    let style = if actionable(state) {
        "badge good"
    } else if matches!(
        state,
        "fail" | "conflict" | "headers" | "nonlinear" | "empty"
    ) {
        "badge del"
    } else {
        "badge"
    };
    let (words, lead) = status(state, ticket, checks);
    lead.open(page)?;
    page.markup(format_args!(" class=\"{style}\">{words}"))?;
    page.text(lead.close())
}

const GROUPS: &[(&str, &str)] = &[
    ("land", "Ready to land"),
    ("approve", "Ready to approve"),
    ("failed", "Failed checks"),
    ("blocked", "Preparation blocked"),
    ("checks", "Waiting for checks"),
    ("prepare", "Waiting for preparation"),
    ("held", "Prior decisions"),
];

fn status_of(item: &queue::Item) -> (&'static str, &'static str) {
    let state = if item.disposition != "pending" {
        item.disposition
    } else {
        item.blocked
            .unwrap_or_else(|| item.prepared.as_ref().map_or("unprepared", |p| p.state))
    };
    let group = match state {
        "approved" => "land",
        "pass" | "overridden" => "approve",
        "fail" => "failed",
        "conflict" | "nonlinear" | "headers" | "empty" => "blocked",
        "running" | "await-record" | "unchecked" | "canceled" => "checks",
        "changes" | "deferred" | "rejected" => "held",
        _ => "prepare",
    };
    (group, state)
}

/// One of a PR's checks in plain words and where it leads: its log, or
/// what it waits on. No builder claims a check whose PR's checks were
/// overridden, or a result check before the submission check passed.
fn progress(check: &Check, checks: &Checks, ticket: &[u8; 32]) -> (&'static str, Lead) {
    let lead = Lead::check(check, Some(ticket));
    match check.state {
        "pass" => ("passed", lead),
        "fail" => ("failed", lead),
        "running" => ("running", lead),
        "canceled" => ("canceled", lead),
        _ if checks.overridden => (
            "not run: checks overridden",
            Lead::Pr(Id::Sha256(*ticket), "#decision"),
        ),
        _ if !std::ptr::eq(check, &checks.full) && checks.full.state != "pass" => (
            "waits for the submission check",
            Lead::check(&checks.full, Some(ticket)),
        ),
        _ => ("waiting for a builder", Lead::Builders),
    }
}

/// Each check's state in plain words, leading to its log or to what it
/// waits on.
fn steps(
    page: &mut Page<'_, impl Reservations>,
    scope: Scope,
    checks: &Checks,
    ticket: &[u8; 32],
) -> Render {
    let first = if matches!(scope, Scope::Candidate) {
        "Result check"
    } else {
        "Submission check"
    };
    let both = [
        (first, Some(&checks.full)),
        ("Result check", checks.record.as_ref()),
    ];
    for (i, (stage, check)) in both.into_iter().enumerate() {
        let Some(check) = check else { continue };
        if i > 0 {
            page.text(" &middot; ")?;
        }
        let (words, lead) = progress(check, checks, ticket);
        lead.open(page)?;
        page.markup(format_args!(">{stage} {words}"))?;
        if check.attempt > 1 {
            page.markup(format_args!(", attempt {}", check.attempt))?;
        }
        page.text(lead.close())?;
    }
    Ok(())
}

fn branch(page: &mut Page<'_, impl Reservations>, name: &str) -> Render {
    let short = name.strip_prefix("refs/heads/").unwrap_or(name);
    page.text("<bdi>")?;
    page.review_text(short.as_bytes(), false)?;
    page.text("</bdi>")
}

/// A commit ID's first 12 hexadecimal digits.
fn short(page: &mut Page<'_, impl Reservations>, id: Id) -> Render {
    page.text("<code>")?;
    for byte in id.as_bytes().iter().take(6) {
        page.markup(format_args!("{byte:02x}"))?;
    }
    page.text("</code>")
}

fn inbox(page: &mut Page<'_, impl Reservations>, path: &Path, paired: bool) -> Result<(), Failure> {
    let queue =
        queue::select(page.admission, path, queue::View::Blockers).map_err(|err| match err {
            Failure::Refs(refs::Error::Stale) => Failure::Io(invalid()),
            other => other,
        })?;
    page.text(r#"<div class="row"><h1>Review queue</h1><nav class="tools">"#)?;
    if paired {
        page.text(r#"<a href="?keys">Keys</a>"#)?;
    }
    page.text(r#"<a href="?builders">Builders</a><a href="?mirrors=">Publication status</a><a href="?">Refresh</a></nav></div>"#)?;
    if queue.items.is_empty() {
        page.text("<p>No submissions.</p>")?;
    }
    page.text(r#"<nav class="groups" aria-label="Submissions by status">"#)?;
    for &(group, heading) in GROUPS {
        let count = queue
            .items
            .iter()
            .filter(|item| status_of(item).0 == group)
            .count();
        if count != 0 {
            page.markup(format_args!(
                r##"<a href="#{group}"><b>{count}</b> {heading}</a>"##
            ))?;
        }
    }
    page.text("</nav>")?;
    for &(group, heading) in GROUPS {
        let mut shown = false;
        for item in &queue.items {
            let (section, state) = status_of(item);
            if group != section {
                continue;
            }
            if !shown {
                page.markup(format_args!(r#"<h2 id="{group}">{heading}</h2>"#))?;
                shown = true;
            }
            let prepared = item.prepared.as_ref();
            page.text(r#"<article class="branch"><div>"#)?;
            let link = prepared.filter(|_| {
                item.blocked.is_none()
                    && !matches!(state, "stale" | "landed")
                    && item.disposition == "pending"
            });
            if let Some(p) = link {
                page.markup(format_args!("<a href=\"?pr={}\">", Id::Sha256(p.ticket)))?;
            }
            branch(page, &item.name)?;
            if link.is_some() {
                page.text("</a>")?;
            }
            // A push is told apart by its tip and when it was prepared.
            page.text("<small>")?;
            short(page, item.tip)?;
            if link.is_some_and(|p| p.through != item.tip) {
                page.text(" &middot; Prefix")?;
            }
            if let Some(p) = prepared {
                page.markup(format_args!(
                    " &middot; prepared {}",
                    overrides::Utc(p.prepared_ms)
                ))?;
            }
            if let Some(p) = link {
                page.text("<br>")?;
                steps(page, queue.policy.scope, &p.checks, &p.ticket)?;
            } else if let Some(p) = prepared {
                page.markup(format_args!(
                    r#"<br><a href="?history={}">Decision history</a>"#,
                    Id::Sha256(p.ticket)
                ))?;
            }
            page.text("</small></div>")?;
            badge(
                page,
                state,
                prepared.map(|p| &p.ticket),
                prepared.map(|p| &p.checks),
            )?;
            page.text("</article>")?;
        }
    }
    page.markup(format_args!(
        r#"<details class="meta"><summary>Repository details</summary><p>Main <code>{}</code></p>"#,
        queue.main
    ))?;
    policy_info(page, &queue.policy)?;
    main_sets(page, path)?;
    Ok(page.text("</details>")?)
}

/// The owner's latest moves of main, which no landing explains.
fn main_sets(page: &mut Page<'_, impl Reservations>, path: &Path) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let mut shown = false;
            db.query("recent_main_sets", &[], |r| {
                let set = set_main::MainSet::parse(&r, 0)?;
                if !shown {
                    page.text(r#"<h3 id="main-set">Main set by the owner</h3><ul>"#)?;
                    shown = true;
                }
                let kind = if set.forward {
                    "Fast-forward"
                } else {
                    "Rewrite"
                };
                page.markup(format_args!("<li>{kind} from "))?;
                branch(page, set.branch)?;
                page.text(" (by ")?;
                page.escape(set.actor.as_bytes(), false)?;
                page.markup(format_args!(", {})<br>", overrides::Utc(set.at_ms)))?;
                page.review_text(set.reason.as_bytes(), true)?;
                let id = |s: &str| {
                    [Format::Sha1, Format::Sha256]
                        .into_iter()
                        .find_map(|f| Id::from_hex(f, s))
                        .ok_or_else(invalid)
                };
                page.markup(format_args!(
                    "<br><code>{}</code> &rarr; <code>{}</code></li>",
                    id(set.old)?,
                    id(set.new)?
                ))?;
                Ok(())
            })?;
            if shown {
                page.text("</ul>")?;
            }
            Ok(())
        })
    })
}

fn policy_info(page: &mut Page<'_, impl Reservations>, policy: &Policy) -> Render {
    let scope = match policy.scope {
        Scope::Branch => "The submission must pass its checks. A clean replay can reuse a passing check.",
        Scope::Candidate => "Checks run on the exact result proposed for main.",
        Scope::Split => "The submission must pass its checks. A clean replay can reuse that pass, but the exact result proposed for main is always checked separately.",
    };
    page.markup(format_args!(
        "<p>{scope}</p><dl><dt>Rule version</dt><dd>{}</dd><dt>Check mode</dt><dd>{}</dd><dt>Check suite ID</dt><dd><code>{}</code></dd></dl><small>The suite ID identifies the tools, inputs and rules used for these checks.</small>",
        policy.version, policy.scope.name(), Id::Sha256(policy.suite)
    ))
}

fn check_info(
    page: &mut Page<'_, impl Reservations>,
    heading: &str,
    check: &Check,
    checks: &Checks,
    key: &[u8; 32],
    token: &[u8; 32],
    source: Option<origin::Origin>,
) -> Render {
    let (words, lead) = progress(check, checks, token);
    page.markup(format_args!(
        r#"<article class="check"><div class="row"><strong>{heading}</strong>"#
    ))?;
    lead.open(page)?;
    let mut chars = words.chars();
    let first = chars.next().unwrap_or(' ').to_ascii_uppercase();
    page.markup(format_args!(">{first}{}", chars.as_str()))?;
    page.text(lead.close())?;
    page.text("</div>")?;
    if check.attempt > 0 {
        origin::summary(page, token, source.as_ref(), check.state == "pass")?;
    }
    page.markup(format_args!("<details><summary>Check details</summary><dl><dt>Attempt</dt><dd>{}</dd><dt>Check key</dt><dd><code>{}</code></dd>",check.attempt, Id::Sha256(*key)))?;
    if let Some(evidence) = check.evidence {
        page.markup(format_args!(
            "<dt>Evidence</dt><dd><code>{}</code></dd>",
            Id::Sha256(evidence)
        ))?;
    }
    page.text("</dl>")?;
    origin::inputs(page, source.as_ref())?;
    page.text("</details></article>")
}

fn handoff(
    page: &mut Page<'_, impl Reservations>,
    builder: &str,
    session: &str,
    token: &[u8; 32],
    delivery: Option<u64>,
) -> Result<(), Failure> {
    // Only validated operator labels enter the selectable command text.
    check_name(builder)?;
    check_name(session)?;
    if session.len() > 32 {
        return Err(invalid().into());
    }
    page.text(r#"<section class="handoff" id="handoff"><h2>Resume task</h2>
        <p>Check the builder alias and session against the assignment. Use your operator login.</p>"#)?;
    page.markup(format_args!(
        "<pre><code>ssh -t {builder} td-mux attach {session}</code></pre>"
    ))?;
    page.text("<p>At a shell prompt inside the assigned workspace, use the original submission key. Adjust the example alias <code>agent</code> and project <code>td.git</code> for your setup.</p>")?;
    match delivery {
        Some(n) => page.markup(format_args!(
            "<pre><code>ssh agent resume td.git {n} {}</code></pre><p>Read the assignment and this delivery together. Verify the submitted tip before editing.</p>",
            Id::Sha256(*token)
        ))?,
        None => page.text("<pre><code>ssh agent task td.git</code></pre><p>No comments have been sent for this PR.</p>")?,
    }
    page.text("<small>Press Ctrl-] then d to detach. The forge cannot see session status.</small></section>")?;
    Ok(())
}

fn task(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    revision: u64,
    token: &[u8; 32],
    delivery: Option<u64>,
) -> Result<bool, Failure> {
    let mut active = false;
    let epoch = db.ready.store_epoch;
    db.query(
        "submission_task",
        &[Arg::Value(Uint(revision)), Arg::Value(Bytes(&epoch))],
        |row| {
            active = matches!(row.get(7), Some(Value::Bool(true)));
            page.text("<details><summary>Task &middot; ")?;
            page.escape(text(&row, 5)?.as_bytes(), false)?;
            page.text("</summary><dl>")?;
            for (i, name) in [
                (0, "Agent"),
                (3, "Builder"),
                (4, "Workspace"),
                (5, "td-mux session"),
                (2, "Starting main"),
            ] {
                page.markup(format_args!("<dt>{name}</dt><dd><code>"))?;
                page.escape(text(&row, i)?.as_bytes(), false)?;
                if i == 0 {
                    page.markup(format_args!(" &middot; grant {}", number(&row, 1)?))?;
                }
                page.text("</code></dd>")?;
            }
            page.text("</dl><p>")?;
            page.review_text(text(&row, 6)?.as_bytes(), true)?;
            page.text("</p></details>")?;
            if active {
                handoff(page, text(&row, 3)?, text(&row, 5)?, token, delivery)?;
            } else {
                page.text("<p>The original task grant is inactive.</p>")?;
            }
            Ok(())
        },
    )?;
    Ok(active)
}

fn detail<W: Write>(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    token: &[u8; 32],
    view: diff::View,
    stream: &mut Stream<W>,
) -> Result<(), Failure> {
    let mut advice = None;
    let mut notes = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    let mut drafts = None;
    let mut push = None;
    let mut waived = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    let (ticket, selected, (context, checks, state, policy, full_origin, record_origin)) =
        Ticket::load(
            page.admission,
            path,
            token,
            |db, format, revision, context, split| {
                let checks = Checks::read(db, revision, &context, token, split)?;
                let state = classify(db, token, true, &checks)?;
                if matches!(state, "stale" | "landed") {
                    return Err(refs::Error::Stale.into());
                }
                history::waiver(db, &mut waived, token)?;
                let policy = policy(db)?.ok_or_else(invalid)?;
                push = history::push_number(page.admission, db, token)?;
                if matches!(view, diff::View::Commit(_)) {
                    return Ok((context, checks, state, policy, None, None));
                }
                let (count, sent) = feedback::list(db, &mut notes, token, true)?;
                let active = task(db, &mut notes, revision, token, sent)?;
                if active {
                    drafts = Some(count);
                } else if count > 0 {
                    notes.text("<p>This grant is no longer active. Drafts cannot be sent.</p>")?;
                }
                if matches!(view, diff::View::File(_)) {
                    return Ok((context, checks, state, policy, None, None));
                }

                history::related(db, &mut notes, token, true)?;
                advice = advisory::lookup(db, token, state)?;
                let full = origin::read(
                    page.admission,
                    db,
                    format,
                    revision,
                    &context,
                    checks.full.attempt,
                )?;
                let record = origin::read(
                    page.admission,
                    db,
                    format,
                    revision,
                    token,
                    checks.record.as_ref().map_or(0, |c| c.attempt),
                )?;
                Ok((context, checks, state, policy, full, record))
            },
        )?;
    let key = Id::Sha256(*token);
    page.text(r#"<div class="row"><h1>"#)?;
    branch(page, &ticket.topic)?;
    page.text("</h1>")?;
    badge(page, state, Some(token), Some(&checks))?;
    page.text("</div>")?;
    let selection = if Some(ticket.through) == Id::from_hex(ticket.format, &ticket.tip) {
        "Full submission"
    } else {
        "Prefix only"
    };
    page.text(r#"<div class="tools"><span>"#)?;
    if let Some(tip) = Id::from_hex(ticket.format, &ticket.tip) {
        short(page, tip)?;
        page.text(" &middot; ")?;
    }
    if let Some(n) = push {
        page.markup(format_args!("{} push &middot; ", history::Nth(n)))?;
    }
    page.markup(format_args!("{selection}</span>"))?;
    if !matches!(view, diff::View::Pr) {
        page.markup(format_args!(r#"<a href="?pr={key}">PR</a>"#))?;
    }
    page.markup(format_args!(
        r#"<a href="?history={key}">Decision history</a></div>"#
    ))?;
    page.add(&waived.body)?;
    if drafts.is_some() {
        page.text(r##"<p><a href="#handoff">Resume task</a></p>"##)?;
    }
    let choice = match view {
        diff::View::File(choice) => choice,
        diff::View::Commit(step) => {
            return diff::commit(page, &ticket, selected, key, step, stream);
        }
        diff::View::Pr => {
            // What follows the changes is rendered first, so a failure
            // still chooses the status before any of the page is sent.
            let mut tail = Page {
                admission: page.admission,
                body: Vec::new(),
            };
            decision(
                &mut tail,
                &ticket,
                token,
                (&checks, &context, full_origin, record_origin),
                state,
                &policy,
                selection,
                advice,
                &notes.body,
                drafts,
            )?;
            return diff::pr(page, &ticket, selected, key, &tail.body, stream);
        }
    };
    diff::file(page, &ticket, selected, key, choice, drafts)?;
    Ok(page.add(&notes.body)?)
}

/// The PR page after its changes: checks, any advisory review, drafts
/// and the task, the decision, then the review's details.
#[allow(clippy::too_many_arguments)]
fn decision(
    page: &mut Page<'_, impl Reservations>,
    ticket: &Ticket,
    token: &[u8; 32],
    (checks, context, full_origin, record_origin): (
        &Checks,
        &[u8; 32],
        Option<origin::Origin>,
        Option<origin::Origin>,
    ),
    state: &str,
    policy: &Policy,
    selection: &str,
    advice: Option<advisory::Advice>,
    notes: &[u8],
    drafts: Option<u64>,
) -> Result<(), Failure> {
    page.text("<h2 id=\"checks\">Checks</h2>")?;
    check_info(
        page,
        if matches!(policy.scope, Scope::Candidate) {
            "Candidate check"
        } else {
            "Submission check"
        },
        &checks.full,
        checks,
        context,
        token,
        full_origin,
    )?;
    if let Some(record) = &checks.record {
        check_info(
            page,
            "Result check",
            record,
            checks,
            token,
            token,
            record_origin,
        )?;
    }
    if checks.full.attempt > 1 || checks.record.as_ref().is_some_and(|r| r.attempt > 1) {
        page.markup(format_args!(
            r#"<p><a href="?history={}#jobs">Check attempts and logs</a></p>"#,
            Id::Sha256(*token)
        ))?;
    }
    if let Some(advice) = advice {
        advice.link(page, token)?;
    }
    page.add(notes)?;
    page.markup(format_args!(
        r#"<section id="decision"><h2>Your decision</h2><p>{selection} &middot; "#
    ))?;
    branch(page, &ticket.topic)?;
    page.text(" → main</p>")?;
    actions::buttons(page, token, ticket.result, state, checks, drafts)?;
    page.text(r#"</section><details class="meta"><summary>Review details</summary><dl><dt>Branch</dt><dd><code>"#)?;
    page.review_text(ticket.topic.as_bytes(), false)?;
    page.markup(format_args!(
        "</code></dd><dt>Submitted tip</dt><dd><code>{}</code></dd><dt>Through</dt><dd><code>{}</code></dd>
        <dt>Main</dt><dd><code>{}</code></dd><dt>Result</dt><dd><code>{}</code></dd>
        <dt>PR</dt><dd><code>{}</code></dd></dl>",
        ticket.tip, ticket.through, ticket.against, ticket.result, Id::Sha256(*token)
    ))?;
    policy_info(page, policy)?;
    page.text("</details>")?;
    Ok(())
}

fn destinations(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    after: &str,
) -> Result<(), Failure> {
    let entries = mirror::page(page.admission, path, after, true)?;
    page.text(
        "<h1>Publication status</h1><p>Recorded progress for main. No live remote queries.</p>",
    )?;
    if !after.is_empty() {
        page.text("<p><a href=\"?mirrors=\">First page</a></p>")?;
    }
    if entries.is_empty() {
        page.text(if after.is_empty() {
            "<p>No destinations registered.</p>"
        } else {
            "<p>No further destinations.</p>"
        })?;
    }
    for (name, mirror) in &entries {
        let status = match mirror.state() {
            "pending" => "Pending",
            "current" => "Current",
            "sending" => "Sending",
            "retry" => "Retry needed",
            "diverged" => "Diverged",
            "refused" => "Refused, needs the owner",
            "restore" => "Restore reconciliation needed",
            _ => return Err(invalid().into()),
        };
        page.text("<h2>")?;
        page.escape(name.as_bytes(), false)?;
        page.markup(format_args!(
            "</h2><p><strong>{status}</strong> &middot; Attempt {}</p>",
            mirror.attempt
        ))?;
        if mirror.confirmed == 0 {
            page.text("<p>No confirmed landing.</p>")?;
        } else {
            let id = mirror.expected.ok_or_else(invalid)?;
            page.markup(format_args!(
                "<p>Last confirmed generation {}<br><code>{id}</code></p>",
                mirror.confirmed
            ))?;
        }
        match mirror.next.as_ref().map(|next| (next, next.entry)) {
            Some((next, mirror::Entry::Landing)) => {
                page.markup(format_args!("<p><a href=\"?history={}\">Next landing &middot; Generation {}</a><br><code>{}</code></p>",Id::Sha256(next.ticket),next.generation,next.result))?;
            }
            Some((next, entry)) => {
                let kind = if entry == mirror::Entry::Rewrite {
                    "rewrite, published with a lease on the previous main"
                } else {
                    "fast-forward"
                };
                page.markup(format_args!("<p>Next: main set by the owner ({kind}) &middot; Generation {}<br><code>{}</code></p>",next.generation,next.result))?;
            }
            None => {}
        }
    }
    if entries.len() == 32 {
        let (name, _) = entries.last().ok_or_else(invalid)?;
        page.markup(format_args!(
            "<p><a href=\"?mirrors={name}\">Next page</a></p>"
        ))?;
    }
    Ok(())
}
