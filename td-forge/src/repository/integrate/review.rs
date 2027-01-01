//! Private review under a fixed integrator identity.
use super::*;
mod actions;
pub(super) use actions::OVERRIDABLE;
mod automatic;
mod capacity;
pub(super) use actions::{audit, commit, commit_both};
mod diff;
pub(super) use diff::{field, Change, Side};
mod again;
pub(super) mod feedback;
mod files;
mod history;
mod issues;
mod landed;
pub(super) use landed::findings::file as file_findings;
mod lines;
pub(super) use lines::readable;
mod log;
mod opinions;
mod origin;
mod report;
mod sessions;
mod several;
pub(super) use automatic::offered;
pub(super) use several::lacking;
mod stat;
mod talk;
use crate::html::{Page, Render};
pub(super) use sessions::{control, listen};
use standing::{Main, Mark, Place};
use std::env;
use td_git::pack::Error;

#[derive(Clone, Copy)]
enum Target {
    Queue,
    Ticket(Id),
    Builders,
    /// What a refused form finds instead, and the PR whose history says
    /// more.
    Notice(&'static str, Option<Id>),
}

/// Where the queue shows a branch's PR: its name's digest, so that a new
/// push or candidate leaves a link to it good.
#[derive(Clone, Copy)]
struct Spot([u8; 8]);

impl Spot {
    fn of(branch: &str) -> Self {
        let mut hash = Sha256::new();
        hash.update(branch.as_bytes());
        let mut spot = [0; 8];
        for (to, from) in spot.iter_mut().zip(hash.finalize()) {
            *to = from;
        }
        Self(spot)
    }
}

impl std::fmt::Display for Spot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pr-{:016x}", u64::from_be_bytes(self.0))
    }
}

/// The page that shows what a POST changed, where its 303 sends the
/// browser. `{:#}` writes it for an HTML attribute.
#[derive(Clone, Copy)]
enum After {
    History(Id),
    Handoff(Id),
    File(Id, usize, usize),
    Builders,
    Pr(Id),
    Queue,
    /// A push and what it changes.
    Push(u64),
    /// A push, at one file of its list.
    PushFile(u64, usize),
    /// The queue, at one PR.
    Row(Spot),
    Issue(u64),
    /// What landed on main.
    Landed,
    /// One landing, on the page that goes on before a generation.
    Entry(Option<u64>, Id),
    /// What was said of an open PR, or of a push without one.
    Said(Id),
    SaidOf(u64),
    /// What came of a "Land all when ready".
    Approved(Id),
}

impl std::fmt::Display for After {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let and = if f.alternate() { "&amp;" } else { "&" };
        match self {
            Self::History(key) => write!(f, "?history={key}"),
            Self::Handoff(key) => write!(f, "?history={key}#handoff"),
            Self::File(key, step, file) => write!(f, "?pr={key}{and}step={step}{and}file={file}"),
            Self::Builders => f.write_str("?builders"),
            Self::Pr(key) => write!(f, "?pr={key}"),
            Self::Push(revision) => write!(f, "?push={revision}"),
            Self::PushFile(revision, file) => {
                write!(f, "?push={revision}#f{file}")
            }
            Self::Queue => f.write_str("?"),
            Self::Row(spot) => write!(f, "?#{spot}"),
            // Its form went to another path than the page is at.
            Self::Issue(number) => write!(f, "/?issue={number}"),
            Self::Landed => f.write_str("?landed"),
            Self::Entry(before, commit) => {
                f.write_str("/?landed")?;
                if let Some(before) = before {
                    write!(f, "={before}")?;
                }
                write!(f, "#c{}", landed::forward::Short(*commit))
            }
            Self::Said(key) => write!(f, "/?pr={key}#said"),
            Self::SaidOf(revision) => write!(f, "/?push={revision}#said"),
            Self::Approved(id) => write!(f, "/?approved={id}"),
        }
    }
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
    actor != standing::BY_POLICY
        && (1..=64).contains(&actor.len())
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

enum Script<'a> {
    Keys,
    Passkey(&'a str),
    Console(&'a str),
}

fn page_headers(mut out: impl Write, status: &str, script: Option<Script<'_>>) -> io::Result<()> {
    write!(out, "Status: {status}\r\n")?;
    if status.starts_with("405 ") {
        out.write_all(b"Allow: GET, POST\r\n")?;
    }
    out.write_all(concat!("Content-Type: text/html; charset=utf-8\r\n",
        "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'").as_bytes())?;
    if let Some(script) = script {
        let script = match script {
            Script::Keys => files::KEYS,
            Script::Passkey(text) => text,
            Script::Console(text) => {
                out.write_all(b"; connect-src 'self'")?;
                text
            }
        };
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

/// Send the browser to the page showing a POST's result, so a reload
/// reads that page again instead of repeating the form.
fn redirect(mut out: impl Write, to: After) -> Result<(), Failure> {
    headers(&mut out, "303 See Other")?;
    write!(out, "Location: {to}\r\n")?;
    let mut buf = [0; 256];
    let body = format_into(
        &mut buf,
        format_args!("<a href=\"{to:#}\">See the result</a>"),
    )
    .map_err(|_| invalid())?;
    finish(out, body.as_bytes())
}

fn finish(mut out: impl Write, body: &[u8]) -> Result<(), Failure> {
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(body)?;
    Ok(out.flush()?)
}

/// The status and the words for a request that the store refused for now, or
/// `None` for another failure. Whatever answers a request asks this first.
fn for_now(failure: &Failure, post: bool) -> Option<(&'static str, &'static str)> {
    let applied = crate::repository::applied();
    Some(match (failure.passing()?, post, applied) {
        (Passing::Room, true, false) => (
            "507 Insufficient Storage",
            "The forge's store has no room now, so this was not done. Try it again later.",
        ),
        (Passing::Room, true, true) => (
            "507 Insufficient Storage",
            "The forge's store has no room now, so only a part of this was done. Look at what changed before you try it again.",
        ),
        (Passing::Room, false, _) => (
            "507 Insufficient Storage",
            "The forge's store has no room now, so this page cannot be shown. Try it again later.",
        ),
        (Passing::Busy, true, false) => (
            "503 Service Unavailable",
            "The forge's store is busy, so this was not done. Try it again later.",
        ),
        (Passing::Busy, true, true) => (
            "503 Service Unavailable",
            "The forge's store is busy, so only a part of this was done. Look at what changed before you try it again.",
        ),
        (Passing::Busy, false, _) => (
            "503 Service Unavailable",
            "The forge's store is busy, so this page cannot be shown. Try it again later.",
        ),
    })
}

/// Answer for a failure of what `dispatch` does not serve: as `for_now` says,
/// or else with 500 and `other`.
fn failed(out: impl Write, failure: &Failure, post: bool, other: &str) -> Result<(), Failure> {
    let Some((status, why)) = for_now(failure, post) else {
        return respond(out, "500 Internal Server Error", other.as_bytes());
    };
    let mut buf = [0; 512];
    let body = format_into(&mut buf, format_args!("{why} <a href=\"/?\">Queue</a>"));
    respond(out, status, body.map_err(|_| invalid())?.as_bytes())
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
    crate::repository::page(|| dispatch(admission, path, actor, query.to_str(), form, None, out))
}

/// Finish the head the template starts: who is signed in, and a way out.
fn greet(page: &mut Page<'_, impl Reservations>, actor: &str, paired: bool) -> Render {
    page.escape(actor.as_bytes(), false)?;
    page.text("</span>")?;
    if paired {
        page.text(r#"<form method="post" action="/"><button name="pair" value="logout">Sign out</button></form>"#)?;
    }
    page.text("</header><main>")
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
    let started = std::time::Instant::now();
    let paired = sessions.is_some();
    let post = form.is_some();
    let mut page = Page {
        admission,
        body: Vec::new(),
    };
    let mut requested = Target::Queue;
    let mut after = None;
    // Whether the page takes the keys that lead from file to file.
    let mut keys = false;
    let result = query.ok_or(Failure::Usage).and_then(|query| {
        if post && !query.is_empty() {
            return Err(Failure::Usage);
        }
        if let Some(body) = form {
            let to = actions::submit(admission, path, actor, &mut requested, body, paired)?;
            after = Some(to);
            return Ok("303 See Other");
        }
        let log = query
            .strip_prefix("log=")
            .map(|s| log::View::read(admission, path, s))
            .transpose()?;
        let template = include_str!("review.html");
        if log.as_ref().is_some_and(log::View::follows) {
            let (head, body) = template.split_once("</head>").ok_or_else(invalid)?;
            page.text(head)?;
            page.text(r#"<meta http-equiv="refresh" content="2"></head>"#)?;
            page.text(body)?;
        } else {
            page.text(template)?;
        }
        greet(&mut page, actor, paired)?;
        let mut status = "200 OK";
        if query == "keys" {
            sessions::inventory(&mut page, sessions.ok_or(Failure::Usage)?)?;
        } else if let Some(query) = query.strip_prefix("issues=new").filter(|_| paired) {
            issues::new(&mut page, query)?;
        } else if let Some(query) = query.strip_prefix("issues=").filter(|_| paired) {
            issues::list(&mut page, query)?;
        } else if let Some(query) = query.strip_prefix("issue=").filter(|_| paired) {
            issues::show(&mut page, query)?;
        } else if query == "landed" {
            landed::show(&mut page, path, None, paired)?;
        } else if let Some(before) = query.strip_prefix("landed=") {
            landed::show(&mut page, path, Some(before), paired)?;
        } else if query == "builders" {
            capacity::show(&mut page, path, paired)?;
        } else if let Some(view) = log {
            status = view.show(&mut page)?;
        } else if let Some(value) = query.strip_prefix("since=") {
            let (id, one) = match value.split_once("&file=") {
                Some((id, file)) => (id, Some(diff::file_view(file)?)),
                None => (value, None),
            };
            let token = checks::digest(id)?;
            requested = Target::Ticket(Id::Sha256(token));
            keys = automatic::since(&mut page, path, &token, one)?;
        } else if let Some(id) = query.strip_prefix("report=") {
            let job = checks::digest(id)?;
            let data = match ready::read_report(admission, path, &job) {
                Err(Failure::Refs(refs::Error::Stale)) => return Err(Failure::MissingCandidate),
                result => result?,
            };
            report::show(&mut page, &data)?;
        } else if let Some(id) = query.strip_prefix("history=") {
            history::show(&mut page, path, id)?;
        } else if let Some(id) = query.strip_prefix("approved=").filter(|_| paired) {
            several::show(&mut page, path, id)?;
        } else if let Some(at) = query.strip_prefix("said=") {
            talk::earlier(&mut page, path, at)?;
        } else if let Some(after) = query.strip_prefix("mirrors=") {
            destinations(&mut page, path, after)?;
        } else if query.is_empty() {
            inbox(&mut page, path, paired)?;
        } else if let Some(query) = query.strip_prefix("push=") {
            keys = diff::push::show(&mut page, path, query, paired)?;
        } else {
            let (token, view) = diff::parse(query)?;
            requested = Target::Ticket(Id::Sha256(token));
            keys = matches!(view, diff::View::File(..));
            match detail(&mut page, path, &token, view, paired) {
                // The PR is over, or is prepared anew: what it changes is
                // there to read, and what became of it.
                Err(Failure::Refs(refs::Error::Stale) | Failure::MissingBranch) => {
                    let revision = pushed(path, &token)?;
                    after = Some(match view {
                        // Files of a commit may be others there.
                        diff::View::File(at, _) if at.step == 0 => {
                            After::PushFile(revision, at.file)
                        }
                        _ => After::Push(revision),
                    });
                    return Ok("303 See Other");
                }
                other => other?,
            }
        }
        if keys {
            page.text("<script>")?;
            page.text(files::KEYS)?;
            page.text("</script>")?;
        }
        page.text("</main></body></html>")?;
        Ok(status)
    });
    if let Err(failure) = &result {
        log(query, started, failure);
    }
    if let (Ok(_), Some(to)) = (&result, after) {
        return redirect(out, to);
    }
    match result {
        Ok(status) => {
            let mut out = out;
            page_headers(&mut out, status, keys.then_some(Script::Keys))?;
            finish(out, &page.body)
        }
        // A reload must not repeat a form.
        Err(Failure::Indexing) if post => respond(
            out,
            "503 Service Unavailable",
            b"The repository is being indexed. Reload the review before retrying.",
        ),
        Err(Failure::Indexing) => {
            let mut out = out;
            headers(&mut out, "503 Service Unavailable")?;
            out.write_all(b"Retry-After: 10\r\n")?;
            finish(out, INDEXING)
        }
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
        Err(Failure::MergeUnchecked) => history::problem(
            out,
            "409 Conflict",
            "The checks passed before this was merged with main's changes. Use Land when ready, or rebase the branch.",
            requested,
        ),
        Err(e) if e.is_full() => history::problem(
            out,
            "507 Insufficient Storage",
            "The repository is full, and nothing is lost. The operator can make room with repack-main or more memory.",
            requested,
        ),
        Err(e) if standing::lack(&e).is_some() => history::problem(
            out,
            "507 Insufficient Storage",
            "The forge's disk is full. Look whether this was done; the operator can free space on it.",
            requested,
        ),
        Err(e) if e.passing().is_some() => {
            let (status, why) = for_now(&e, post).ok_or_else(invalid)?;
            let to = match requested {
                Target::Ticket(_) => requested,
                _ => Target::Notice(why, None),
            };
            history::problem(out, status, why, to)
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
            b"This needs more than one page may read or hold. The pages of a PR's commits and files hold less.",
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

/// The page a read gets while the index it needs is rebuilt.
const INDEXING: &[u8] = br#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta http-equiv="refresh" content="10"><title>Indexing</title></head><body><h1>Indexing the repository</h1><p>The forge is verifying this repository's history to rebuild its index, as it does once after an update. This page reloads in 10 seconds.</p></body></html>"#;

/// Log a failure the client sees only as an error page, a cut page or
/// a closed connection, with the query and how long it ran. A refused
/// request or a changed review is the client's to see, not the log's.
fn log(query: Option<&str>, started: std::time::Instant, failure: &Failure) {
    if matches!(
        failure,
        Failure::Usage
            | Failure::MissingCandidate
            | Failure::Refs(refs::Error::Stale)
            | Failure::StaleTip
            | Failure::CandidateMismatch
            | Failure::ChecksPass
            | Failure::MergeUnchecked
            | Failure::Indexing
    ) {
        return;
    }
    let query = query.unwrap_or_default();
    let shown = query
        .as_bytes()
        .get(..query.len().min(160))
        .unwrap_or_default();
    let mut err = io::stderr().lock();
    let _ = write!(
        err,
        "td-forge: review ?{} failed after {} ms: ",
        shown.escape_ascii(),
        started.elapsed().as_millis()
    );
    let _ = crate::report(failure, &mut err);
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
        "again" => "Failed once, runs again",
        "await-record" => "Result check waiting",
        "overridden" => "Checks overridden",
        "canceled" => "Check canceled",
        "landed" => "Prefix landed",
        "conflict" => "Merge conflict",
        "stacked" => "On another PR",
        "waits" => "Waiting for the PR below",
        "clash" => "Conflicts with the PR below",
        "nonlinear" => "Nonlinear history",
        "headers" => "Unsupported commit headers",
        "empty" => "No commits to replay",
        "stale" => "Needs preparation",
        "draft" => "Draft",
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
            _ if check.asked => Self::Builders,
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

/// A PR's state in plain words and where it leads. A check state names
/// only the step that matters now: the first check until it passes,
/// then the result check. `candidate` says the first check is itself
/// the result check.
fn status(
    state: &str,
    candidate: bool,
    ticket: Option<&[u8; 32]>,
    checks: Option<&Checks>,
) -> (&'static str, Lead) {
    let key = ticket.map(|t| Id::Sha256(*t));
    let lead = |check: Option<&Check>| match check {
        Some(c) => Lead::check(c, ticket),
        None => key.map_or(Lead::Nowhere, |k| Lead::Pr(k, "#checks")),
    };
    let full = checks.map(|c| &c.full);
    let record = checks.and_then(|c| c.record.as_ref());
    // As classified: the result check fails only after a passing
    // submission check.
    let failed = record.filter(|r| r.state == "fail" && full.is_some_and(|f| f.state == "pass"));
    let (result, step, check) = match state {
        "approved" | "overridden" => {
            let decision = key.map_or(Lead::Nowhere, |k| Lead::Pr(k, "#decision"));
            return (label(state), decision);
        }
        "pass" => return (label(state), lead(record.or(full))),
        "await-record" => (true, record.map_or("unchecked", |r| r.state), record),
        "fail" if failed.is_some() => (true, state, failed),
        "running" | "canceled" | "unchecked" | "fail" | "again" => (candidate, state, full),
        _ => return (label(state), key.map_or(Lead::Nowhere, Lead::History)),
    };
    // An operator's retry leaves an attempt that no job has had yet.
    let step = match check {
        Some(c) if step == "canceled" && c.asked => "unchecked",
        _ => step,
    };
    let words = match (result, step) {
        (_, "again") | (false, "running" | "fail" | "canceled") => label(step),
        (false, _) => label("unchecked"),
        (true, "running") => "Result check running",
        (true, "fail") => "Result check failed",
        (true, "canceled") => "Result check canceled",
        (true, _) => label("await-record"),
    };
    (words, lead(check))
}

fn badge(
    page: &mut Page<'_, impl Reservations>,
    state: &str,
    candidate: bool,
    ticket: Option<&[u8; 32]>,
    checks: Option<&Checks>,
) -> Render {
    let style = if actionable(state) {
        "badge good"
    } else if matches!(
        state,
        "fail" | "conflict" | "clash" | "headers" | "nonlinear" | "empty"
    ) || (matches!(state, "await-record" | "canceled")
        && checks.is_some_and(Checks::given_up))
    {
        "badge del"
    } else {
        "badge"
    };
    let (words, lead) = status(state, candidate, ticket, checks);
    lead.open(page)?;
    page.markup(format_args!(" class=\"{style}\">{words}"))?;
    page.text(lead.close())
}

/// The badge of a PR that may be approved to land when ready: the check its
/// landing waits for, if that is not one of its own. `landing` says that
/// branches may land by themselves now.
fn landing_badge(
    page: &mut Page<'_, impl Reservations>,
    state: &str,
    candidate: bool,
    ticket: Option<&[u8; 32]>,
    checks: Option<&Checks>,
    (mark, landing): (Option<&Mark>, bool),
) -> Render {
    let group = mark.and_then(|m| m.group.as_ref()).map(|g| &g.check);
    let (check, style, words) = match (group, mark, mark.and_then(|m| m.unmet(state))) {
        (Some(check), ..) => {
            let style = match check.state {
                "pass" => "badge good",
                "fail" => "badge del",
                _ => "badge",
            };
            (check, style, label(check.state))
        }
        (_, Some(mark), Some(check)) => match check.state {
            _ if check.failed() => (check, "badge del", "Failed on the current main"),
            "running" => (check, "badge", "Check running on the current main"),
            _ if landing && mark.may() && !mark.part => {
                (check, "badge", "Check on the current main waiting")
            }
            _ => {
                let own = checks.map_or(check, |c| &c.full);
                (own, "badge", "Passed on an older main")
            }
        },
        _ => return badge(page, state, candidate, ticket, checks),
    };
    let lead = Lead::check(check, ticket);
    lead.open(page)?;
    page.markup(format_args!(" class=\"{style}\">{words}"))?;
    page.text(lead.close())
}

/// A PR's standing approval for its badge, with what its group does, and
/// whether branches may land by themselves, where the badge depends on it.
fn marked(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    path: &Path,
    topic: &str,
    token: &[u8; 32],
) -> Result<(Option<Mark>, bool), Failure> {
    let gate = opinion::gate(db, token)?;
    let mut mark = standing::mark(admission, db, topic, token, gate)?;
    if mark.is_some() {
        group::tell(admission, db, mark.as_mut_slice())?;
    }
    if !mark.as_ref().is_some_and(|m| m.waits.is_some()) {
        return Ok((mark, true));
    }
    let objects = Objects::open(path, &db.ready.store_id, false)?;
    let on = !standing::pause(db)?.paused
        && standing::MainTip::read(admission, db, objects)?.policy(admission)?
            == standing::Policy::Valid;
    Ok((mark, on))
}

const GROUPS: &[(&str, &str)] = &[
    ("standing", "Landing when ready"),
    ("land", "Ready to land"),
    ("approve", "Ready to approve"),
    ("hold", "On hold"),
    ("fix", "Waiting for a fix"),
    ("issue", "Waiting for an issue"),
    ("failed", "Failed checks"),
    ("blocked", "Preparation blocked"),
    ("checks", "Waiting for checks"),
    ("stack", "On another PR"),
    ("prepare", "Waiting for preparation"),
    ("draft", "Drafts"),
    ("held", "Prior decisions"),
];

pub(super) fn status_of(item: &queue::Item, mark: Option<&Mark>) -> (&'static str, &'static str) {
    if is_draft(&item.name) {
        return ("draft", "draft");
    }
    let state = if item.disposition != "pending" {
        item.disposition
    } else {
        item.blocked
            .unwrap_or_else(|| item.prepared.as_ref().map_or("unprepared", |p| p.state))
    };
    let state = match state {
        "conflict" if item.below().is_some() => "clash",
        "stale" | "unprepared" if item.waits() => "waits",
        other => other,
    };
    let given_up = item.prepared.as_ref().is_some_and(|p| p.checks.given_up());
    let group = match state {
        "await-record" | "canceled" if given_up => "failed",
        "approved" => "land",
        "pass" | "overridden" => "approve",
        "fail" => "failed",
        "conflict" | "clash" | "nonlinear" | "headers" | "empty" => "blocked",
        "stacked" | "waits" => "stack",
        "running" | "await-record" | "unchecked" | "canceled" | "again" => "checks",
        "changes" | "deferred" | "rejected" => "held",
        _ => "prepare",
    };
    // On another PR's candidate it waits for its checks as on main.
    let waits = group == "checks" || state == "stacked";
    let open = waits || matches!(group, "approve" | "failed");
    let group = match mark {
        Some(mark) if mark.consent.held && open && state != "overridden" => "hold",
        _ if open && item.gate.asks_fix() => "fix",
        Some(mark) if mark.waits.as_ref().is_some_and(Main::failed) => "failed",
        _ if open && group != "failed" && state != "overridden" && item.gate.awaits.holds() => {
            "issue"
        }
        Some(_) if state == "pass" || waits => "standing",
        _ => group,
    };
    (group, state)
}

/// One of a PR's checks in a word or two and where it leads: its log,
/// or what it waits on. No builder claims a check whose PR's checks were
/// overridden, or a result check before the submission check passed.
fn progress(check: &Check, checks: &Checks, ticket: &[u8; 32]) -> (&'static str, Lead) {
    let lead = Lead::check(check, Some(ticket));
    match check.state {
        "pass" => ("Passed", lead),
        "fail" => ("Failed", lead),
        "again" => (label("again"), lead),
        "running" => ("Running", lead),
        "canceled" if !check.asked => ("Canceled", lead),
        _ if checks.overridden => ("Not run", Lead::Pr(Id::Sha256(*ticket), "#decision")),
        _ if !std::ptr::eq(check, &checks.full) && checks.full.state != "pass" => {
            ("Not started", Lead::check(&checks.full, Some(ticket)))
        }
        _ => (label("unchecked"), Lead::Builders),
    }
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

/// The candidate whose PR page opens: it stands, nothing is in the way of the
/// push and no decision closed it.
fn opens(item: &queue::Item) -> Option<&queue::Prepared> {
    item.prepared.as_ref().filter(|p| {
        item.blocked.is_none()
            && !matches!(p.state, "stale" | "landed")
            && item.disposition == "pending"
    })
}

fn inbox(page: &mut Page<'_, impl Reservations>, path: &Path, paired: bool) -> Result<(), Failure> {
    let mut queue =
        queue::select(page.admission, path, queue::View::Blockers).map_err(|err| match err {
            Failure::Refs(refs::Error::Stale) => Failure::Io(invalid()),
            other => other,
        })?;
    page.text(r#"<div class="row"><h1>Review queue</h1><nav class="tools">"#)?;
    if paired {
        issues::link(page)?;
        page.text(r#"<a href="?devboxes">Devboxes</a><a href="?keys">Keys</a>"#)?;
    }
    landed::link(page, path)?;
    page.text(r#"<a href="?builders">Builders</a><a href="?mirrors=">Publication status</a><a href="?">Refresh</a></nav></div>"#)?;
    if let Some(waiting) = restart::waiting() {
        page.markup(format_args!(
            r#"<div class="overview" id="restart">{waiting}</div>"#
        ))?;
    }
    for wait in stalled::all(page.admission)? {
        page.markup(format_args!(r#"<div class="overview">{wait}</div>"#))?;
    }
    behind(page, path)?;
    capacity::full(page, path)?;
    pool::cleaned(path, |name, found| match found.verdict {
        ready::Verdict::Pass => Ok(()),
        _ => capacity::clean(page, name, found),
    })?;
    if queue.items.is_empty() {
        page.text("<p>No submissions.</p>")?;
    }
    let (pause, marks) = standing::marks(page.admission, path, &queue.items)?;
    let switch = automatic::Switch {
        pause: &pause,
        issues: paired,
        // Only a branch that is approved or can be waits for it.
        policy: if marks.is_empty()
            && !queue
                .items
                .iter()
                .any(|item| automatic::offered(item) || automatic::early(item))
        {
            standing::Policy::Valid
        } else {
            standing::policy(page.admission, path)?
        },
    };
    let landing = match switch.policy {
        standing::Policy::Valid if pause.paused => order::Landing::Paused,
        standing::Policy::Valid => order::Landing::On,
        _ => order::Landing::Off,
    };
    let plan = order::Plan::new(page.admission, path, &queue.items, &marks, landing)?;
    let mark = |item: &queue::Item| marks.iter().find(|m| m.consent.topic == item.name);
    // The line in its order, then the rest by name.
    let nth = |item: &queue::Item| match mark(item).map(|m| m.place) {
        Some(Place::Nth(n)) => n,
        _ => u64::MAX,
    };
    queue
        .items
        .sort_unstable_by(|a, b| (nth(a), &a.name).cmp(&(nth(b), &b.name)));
    automatic::switch(page, &switch)?;
    if paired && switch.policy == standing::Policy::Valid {
        several::offer(page, &queue.items, &marks)?;
    }
    page.text(r#"<nav class="groups" aria-label="Submissions by status">"#)?;
    for &(group, heading) in GROUPS {
        let count = queue
            .items
            .iter()
            .filter(|item| status_of(item, mark(item)).0 == group)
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
            let (section, state) = status_of(item, mark(item));
            if group != section {
                continue;
            }
            if !shown {
                page.markup(format_args!(r#"<h2 id="{group}">{heading}</h2>"#))?;
                shown = true;
            }
            let prepared = item.prepared.as_ref();
            page.markup(format_args!(
                r#"<article class="branch" id="{}"><div>"#,
                Spot::of(&item.name)
            ))?;
            // The PR's page while it opens, else the changes as pushed.
            let link = opens(item);
            let to = match link {
                Some(p) => diff::Of::Pr(Id::Sha256(p.ticket)),
                None => diff::Of::Push(item.revision),
            };
            page.markup(format_args!("<a href=\"?{to}\">"))?;
            branch(page, &item.name)?;
            page.text("</a>")?;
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
            if link.is_none() {
                page.markup(format_args!(
                    r#"<br><a href="?{to}">Review the changes</a>"#
                ))?;
                if let Some(p) = prepared {
                    page.markup(format_args!(
                        r#" &middot; <a href="?history={}">Decision history</a>"#,
                        Id::Sha256(p.ticket)
                    ))?;
                }
            }
            if let Some(below) = item.below() {
                page.text(if state == "clash" {
                    "<br>Conflicts with "
                } else {
                    "<br>Lands after "
                })?;
                branch(page, below)?;
            }
            // An approved branch's own line may say how its review stands.
            let news = |told: &order::Told| told.said.news(mark(item).is_some());
            let said = plan.tell(item.revision).filter(news);
            let mut told = false;
            let asks = match prepared.filter(|_| mark(item).is_none() && automatic::offered(item)) {
                Some(p) => standing::Waiting::read(page.admission, path, &p.ticket)?,
                None => None,
            };
            if let Some(asks) = &asks {
                page.text("<br>")?;
                automatic::waiting(page, asks)?;
            }
            if mark(item).is_none() && link.is_some() && item.gate.awaits.holds() {
                page.text("<br>")?;
                issues::awaited(page, &item.gate.awaits, paired)?;
            }
            if let Some(mark) = mark(item) {
                told = automatic::note(page, mark, &switch, state)?;
            } else if let Some(wants) = opinions::wants(item.gate).filter(|_| {
                link.is_some()
                    && !matches!(
                        said.map(|t| t.said),
                        Some(order::Said::Not(order::Why::Fix | order::Why::Held(_)))
                    )
            }) {
                page.markup(format_args!("<br>{wants}"))?;
                if let Some(lacks) = item.gate.lacks().filter(|_| !item.gate.asks_fix()) {
                    page.markup(format_args!("{lacks}"))?;
                }
            } else if switch.policy == standing::Policy::Valid && automatic::early(item) {
                page.text("<br>You can approve it once it is prepared.")?;
            }
            let stands = opinions::stands(item.review, item.gate);
            if let Some(stands) = stands.filter(|_| link.is_some() && !told) {
                page.markup(format_args!("<br>{stands}"))?;
            }
            if let Some(said) = said {
                page.markup(format_args!("<br>{said}"))?;
            }
            page.text("</small></div>")?;
            // The badge is the row's one status, leading to its step.
            landing_badge(
                page,
                state,
                matches!(queue.policy.scope, Scope::Candidate),
                prepared.map(|p| &p.ticket),
                prepared.map(|p| &p.checks),
                (mark(item), landing == order::Landing::On),
            )?;
            automatic::act(page, item, mark(item), &switch)?;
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
    (words, lead): (&str, Lead),
    key: &[u8; 32],
    token: &[u8; 32],
    source: Option<origin::Origin>,
) -> Render {
    page.markup(format_args!(
        r#"<article class="check"><div class="row"><strong>{heading}</strong>"#
    ))?;
    lead.open(page)?;
    page.markup(format_args!(">{words}"))?;
    page.text(lead.close())?;
    page.text("</div>")?;
    if check.attempt > 0 && !check.asked {
        origin::summary(page, token, source.as_ref(), check.state == "pass")?;
    }
    if let Some(first) = source.as_ref().and_then(origin::Origin::first) {
        again::tell(page, first, check.state)?;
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

/// Commits that another PR was the first to push, which may have been one of
/// the same branch, `me`.
fn foreign(page: &mut Page<'_, impl Reservations>, run: &stack::Taken, me: &str) -> Render {
    if run.count == 1 {
        page.text("commit ")?;
    } else {
        page.markup(format_args!("{} commits up to ", run.count))?;
    }
    short(page, run.upto)?;
    page.text(" of ")?;
    if run.from.as_str() == me {
        return page.text("an earlier PR of this branch");
    }
    branch(page, run.from.as_str())
}

/// The PR page's note on what the PR sits on: `lower` is the candidate this
/// one goes on and that one's branch.
fn sits(
    page: &mut Page<'_, impl Reservations>,
    stack: &stack::Stack,
    lower: Option<&([u8; 32], stack::Name)>,
    (taken, me): (&[stack::Taken], &str),
    own: bool,
) -> Render {
    if let Some((ticket, name)) = lower {
        page.markup(format_args!(
            r#"<p class="overview" id="below"><strong>Lands after <a href="?pr={}">"#,
            Id::Sha256(*ticket)
        ))?;
        branch(page, name.as_str())?;
        page.text("</a></strong>. This page shows only the commits on top of that PR.</p>")?;
    } else if let Some(name) = stack.below().filter(|_| !own) {
        // With its own commits only, main has all of the PR below already.
        page.text(r#"<p class="overview" id="below"><strong>Lands after "#)?;
        branch(page, name)?;
        page.text(
            "</strong>. This version was prepared before that and holds its commits too.</p>",
        )?;
    } else if let (Some(name), Some(floor)) = (stack.landed(), stack.floor) {
        page.text(r#"<p id="below">Its commits up to "#)?;
        short(page, floor)?;
        page.text(" landed with ")?;
        branch(page, name)?;
        page.text(" and are left out here.</p>")?;
    }
    for run in taken {
        page.text(r#"<p class="moved">It has "#)?;
        foreign(page, run, me)?;
        page.text(", which did not land.</p>")?;
    }
    Ok(())
}

/// The push that a candidate was prepared from.
fn pushed(path: &Path, token: &[u8; 32]) -> Result<u64, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        Ok(stack::lease(db, token)?.revision)
    })
}

fn detail(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    token: &[u8; 32],
    view: diff::View,
    paired: bool,
) -> Result<(), Failure> {
    let mut reviews = Vec::new();
    let mut gate = opinion::Gate::default();
    let mut progress = opinion::wanted::Progress::None;
    let mut talk = None;
    let mut notes = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    let mut drafts = None;
    let mut push = None;
    // What it sits on, and the candidate it goes on.
    let mut stack = None;
    let mut lower = None;
    let mut taken = Vec::new();
    let mut waived = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    let mut revision = 0;
    // The check on the current main, where the others passed on another.
    let mut main = None;
    let (ticket, selected, (context, checks, state, policy, full_origin, record_origin)) =
        Ticket::view(page.admission, path, token, |db, format, lease| {
            let context = lease.context;
            revision = lease.revision;
            let checks = lease.checks(db, token)?;
            let state = lease_state(db, token, lease, &checks)?;
            stack = stack::read(db, revision)?;
            taken = stack::taken_over(page.admission, db, token, None)?;
            if let Some(below) = lease.below().filter(|_| state == "stacked") {
                lower = Some((below, stack::lease(db, &below)?.topic));
            }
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
            if matches!(view, diff::View::File(..)) {
                return Ok((context, checks, state, policy, None, None));
            }

            history::related(db, &mut notes, token, true)?;
            gate = opinion::gate(db, token)?;
            reviews = opinion::read(page.admission, db, revision)?;
            opinion::trace(db, format, &mut reviews, token, gate)?;
            progress = opinion::wanted::progress(db, revision, gate)?;
            let topic = (format, lease.topic.as_str());
            let from = opinion::remarks::At::push(revision);
            let of = talk::Of::Pr { nth: push, gate };
            talk = Some(talk::Talk::load(page.admission, db, topic, from, of)?);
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
            // An approval under an override rests on no check.
            let unproven = checks.accepted() == Some(Pass::NONE);
            if matches!(state, "pass" | "approved") && !unproven {
                if let Some(m) = standing::on_main(db, token, &checks)? {
                    let (key, attempt) = (&m.key, m.check.attempt);
                    let origin =
                        origin::read(page.admission, db, format, m.revision, key, attempt)?;
                    main = Some((m, origin, false));
                } else if let Some((first, state)) = second::First::on_main(
                    page.admission,
                    db,
                    revision,
                    (token, &context),
                    &checks.full,
                )? {
                    notes.text("<p>The check on the current main:</p>")?;
                    again::tell(&mut notes, &first, state)?;
                }
            }
            Ok((context, checks, state, policy, full, record))
        })?;
    let key = Id::Sha256(*token);
    let part = Some(ticket.through) != Id::from_hex(ticket.format, &ticket.tip);
    // The required checks passed on another main only.
    let older = main.is_some();
    let mut named = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    let mut mark = None;
    let mut pause = standing::Pause::default();
    let mut rules = standing::Policy::Valid;
    let landing;
    let mut look = None;
    // What landing it by hand costs the others.
    let mut cost = automatic::Cost::default();
    if matches!(view, diff::View::Pr) {
        let by_hand = state != "stacked";
        connect(|db| {
            db.snapshot(|db| {
                if paired {
                    issues::waited(&mut named, db, token, &gate.awaits)?;
                    issues::named(&mut named, db, token)?;
                }
                mark = standing::mark(page.admission, db, &ticket.topic, token, gate)?;
                let told = group::tell(page.admission, db, mark.as_mut_slice())?;
                if let Some(mark) = &mut mark {
                    mark.part = part;
                    mark.see_room(&directory(path)?)?;
                }
                let next = mark.as_ref().and_then(|m| m.group.as_ref());
                let next = next.is_some_and(|g| g.next);
                if by_hand {
                    let with = told
                        .as_ref()
                        .filter(|_| next)
                        .map_or(0, |open| open.after());
                    cost.need = standing::others(db, &ticket.topic)?.saturating_sub(with);
                }
                cost.open = told.filter(|_| by_hand && !next);
                pause = standing::pause(db)?;
                Ok(())
            })
        })?;
        if mark.is_some() {
            rules = standing::policy(page.admission, path)?;
        }
        landing = !pause.paused && rules == standing::Policy::Valid;
        let on_main = main.as_ref().map(|(m, ..)| m.check.state);
        let due = on_main.or(Some(state).filter(|s| *s != "pass"));
        let waits = matches!(
            due,
            Some("unchecked" | "canceled" | "again" | "await-record")
        );
        if waits {
            let mut seen = order::Look::new(page.admission, path)?;
            seen.plan.short = pool::short_of_room(page.admission, path)?.first().copied();
            if let Some(mark) = &mut mark {
                let mut marks = seen.marks.iter();
                let own = marks.find(|m| m.consent.id == mark.consent.id);
                mark.place = own.map_or(mark.place, |m| m.place);
            }
            look = Some(seen);
        }
    } else {
        (mark, landing) =
            connect(|db| db.snapshot(|db| marked(page.admission, db, path, &ticket.topic, token)))?;
    }
    // Above one file's lines only the branch and its state.
    let whole = !matches!(view, diff::View::File(..));
    page.text(files::head(!whole))?;
    branch(page, &ticket.topic)?;
    page.text("</h1>")?;
    let candidate = matches!(policy.scope, Scope::Candidate);
    landing_badge(
        page,
        state,
        candidate,
        Some(token),
        Some(&checks),
        (mark.as_ref(), landing),
    )?;
    page.text("</div>")?;
    let selection = if !part {
        "Full submission"
    } else {
        "Prefix only"
    };
    if whole {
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
        if let Some(stack) = &stack {
            let own = Some(ticket.source) == stack.floor;
            sits(page, stack, lower.as_ref(), (&taken, &ticket.topic), own)?;
        }
    }
    // Whether landing is paused, where the PR offers to land when ready.
    let mut offered = None;
    if matches!(view, diff::View::Pr) {
        page.add(&named.body)?;
        match &mark {
            Some(mark) => {
                let switch = automatic::Switch {
                    pause: &pause,
                    issues: paired,
                    policy: rules,
                };
                automatic::panel(page, token, mark, &switch, state)?;
            }
            None => opinions::waits(page, state, gate)?,
        }
        let news = |told: &order::Told| told.said.news(mark.is_some());
        let told = look.as_ref().and_then(|look| look.plan.tell(revision));
        if let Some(told) = told.filter(news) {
            page.markup(format_args!(r#"<p id="turn">{told}."#))?;
            // Which steps a builder has passes for, only that one knows.
            let runs = !matches!(told.said, order::Said::Not(_));
            if runs && main.as_ref().is_some_and(|(m, ..)| m.check.attempt == 0) {
                page.text(" It can be shorter than the first check: a step whose inputs did not change may keep its result.")?;
            }
            page.text("</p>")?;
        }
        // Unless it ran, only an automatic landing makes it due.
        let due = mark.as_ref().is_some_and(|m| m.waits.is_some());
        main = main.filter(|(m, ..)| due || m.check.attempt > 0);
        if let Some((.., wanted)) = &mut main {
            *wanted = due;
        }
        // Only these states show the offer.
        let shown = state == "stacked"
            || actions::OVERRIDABLE.contains(&state)
            || (state == "pass" && (older || gate.holds()));
        if shown && mark.is_none() && !part {
            offered = Some(pause.paused);
        }
        if (shown || state == "pass") && mark.is_none() && !part {
            if let Some(asks) = standing::Waiting::read(page.admission, path, token)? {
                page.text(r#"<p id="asks">"#)?;
                automatic::waiting(page, &asks)?;
                page.text("</p>")?;
            }
        }
    }
    let (choice, view) = match view {
        diff::View::File(choice, view) => (choice, view),
        diff::View::Commit(step) => {
            return diff::commit(page, &ticket, selected, key, step);
        }
        diff::View::Pr => {
            let shown = [ticket.through, ticket.source];
            let leads = opinion::leading(&reviews, token, shown, gate);
            opinions::about(page, &selected.objects, leads)?;
            let mut said = Page {
                admission: page.admission,
                body: Vec::new(),
            };
            opinions::show(
                &mut said,
                &selected.objects,
                token,
                (&reviews, leads),
                gate,
                // A selected prefix takes no review.
                (!part).then_some(progress),
                talk.as_ref().ok_or_else(invalid)?,
                paired,
            )?;
            // The rules are main's, not those of the PR below.
            let unlanded = match state {
                "stacked" => Some(standing::policy(page.admission, path)?),
                _ => None,
            };
            return diff::pr(page, &ticket, selected, key, |tail, onto, merged| {
                let held = state == "pass" && gate.holds();
                let stacked = state == "stacked";
                let needed =
                    merged.is_some() || held || stacked || actions::OVERRIDABLE.contains(&state);
                let offer = match offered.filter(|_| needed) {
                    None => automatic::Offer::No,
                    Some(paused) => {
                        match unlanded.map_or_else(|| standing::policy_at(onto), Ok)? {
                            standing::Policy::Valid => automatic::Offer::Yes { paused },
                            other => automatic::Offer::Off(other),
                        }
                    }
                };
                decision(
                    tail,
                    &ticket,
                    token,
                    (&checks, &context, full_origin, record_origin, main),
                    state,
                    &policy,
                    selection,
                    (gate, &said.body),
                    &notes.body,
                    drafts,
                    &offer,
                    merged.as_deref().map(|files| (files, older)),
                    &cost,
                )
            });
        }
    };
    diff::file(page, &ticket, selected, key, choice, view, drafts)?;
    Ok(page.add(&notes.body)?)
}

/// The full check on the current main, who started it and whether an
/// automatic landing waits for it.
type OnMain = (Main, Option<origin::Origin>, bool);

/// The PR page after its changes: checks, agents' reviews, drafts
/// and the task, the decision, then the review's details.
#[allow(clippy::too_many_arguments)]
fn decision(
    page: &mut Page<'_, impl Reservations>,
    ticket: &Ticket,
    token: &[u8; 32],
    (checks, context, full_origin, record_origin, main): (
        &Checks,
        &[u8; 32],
        Option<origin::Origin>,
        Option<origin::Origin>,
        Option<OnMain>,
    ),
    state: &str,
    policy: &Policy,
    selection: &str,
    (gate, reviews): (opinion::Gate, &[u8]),
    notes: &[u8],
    drafts: Option<u64>,
    offer: &automatic::Offer,
    merged: Option<(&[u8], bool)>,
    cost: &automatic::Cost,
) -> Result<(), Failure> {
    page.text("<h2 id=\"checks\">Checks</h2>")?;
    let (name, passed) = if matches!(policy.scope, Scope::Candidate) {
        ("Result check", "result check")
    } else {
        ("Submission check", "submission check")
    };
    check_info(
        page,
        name,
        &checks.full,
        progress(&checks.full, checks, token),
        context,
        token,
        full_origin,
    )?;
    if let Some(record) = &checks.record {
        check_info(
            page,
            "Result check",
            record,
            progress(record, checks, token),
            token,
            token,
            record_origin,
        )?;
    }
    let failed = main
        .as_ref()
        .filter(|(m, ..)| m.failed())
        .map(|(m, ..)| m.check.given_up());
    if let Some((main, origin, due)) = main {
        let said = match progress(&main.check, checks, token) {
            // No builder takes it without the approval.
            (_, Lead::Builders) if !due => ("Not run", Lead::Pr(Id::Sha256(*token), "#decision")),
            said => said,
        };
        check_info(
            page,
            if matches!(policy.scope, Scope::Candidate) {
                "Result check on the current main"
            } else {
                "Submission check on the current main"
            },
            &main.check,
            said,
            &main.key,
            token,
            origin,
        )?;
    }
    if checks.full.attempt > 1 || checks.record.as_ref().is_some_and(|r| r.attempt > 1) {
        page.markup(format_args!(
            r#"<p><a href="?history={}#jobs">Check attempts and logs</a></p>"#,
            Id::Sha256(*token)
        ))?;
    }
    page.add(reviews)?;
    page.add(notes)?;
    page.markup(format_args!(
        r#"<section id="decision"><h2>Your decision</h2><p>{selection} &middot; "#
    ))?;
    branch(page, &ticket.topic)?;
    page.text(" → main</p>")?;
    if let Some(given_up) = failed {
        let but = if given_up {
            "ended twice without a result"
        } else {
            "failed"
        };
        page.markup(format_args!(
            r##"<p id="failed-on-main"><strong>The {passed} passed on an older main, but {but} on the current one.</strong> <a href="#checks">See the checks</a> before you land this.</p>"##
        ))?;
    }
    if let Some((files, _)) = merged {
        page.text(r#"<p id="merged">Main changed "#)?;
        page.add(files)?;
        page.text(" too. The forge combined both sides' edits, which touch different lines.</p>")?;
    }
    let unchecked = merged.is_some_and(|(_, older)| older);
    // Without a button to land it now, nothing is lost.
    if !unchecked {
        cost.show(page)?;
    }
    actions::buttons(
        page,
        token,
        ticket.result,
        state,
        checks,
        drafts,
        offer,
        unchecked,
        gate,
    )?;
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

/// What a mirror's state means, in words.
fn publication(state: &str, interrupted: bool) -> Result<&'static str, Failure> {
    Ok(match state {
        "pending" => "Behind main, waiting to send",
        "current" => "Up to date",
        "sending" => "Sending",
        "retry" if interrupted => "Last send interrupted, retry needed",
        "retry" => "Last send failed, retry needed",
        "diverged" => "Diverged, needs the owner",
        "refused" => "Refused, needs the owner",
        "restore" => "Restore reconciliation needed",
        _ => return Err(invalid().into()),
    })
}

/// The mirrors that do not have this main, since an update may build main
/// from one of them.
fn behind(page: &mut Page<'_, impl Reservations>, path: &Path) -> Result<(), Failure> {
    for mirror in mirror::lag(page.admission, path)? {
        if mirror.state == "current" {
            continue;
        }
        page.text(r#"<p class="overview">Mirror "#)?;
        page.escape(mirror.name.as_bytes(), false)?;
        let (landings, more) = mirror.landings();
        if landings == 0 {
            page.text(": ")?;
        } else {
            let or_more = if more { " or more" } else { "" };
            let plural = if landings == 1 { "" } else { "s" };
            page.markup(format_args!(
                " is {landings}{or_more} landing{plural} behind main"
            ))?;
            if mirror.since_ms > 0 {
                page.markup(format_args!(" since {}", overrides::Utc(mirror.since_ms)))?;
            }
            page.text(". ")?;
        }
        let words = publication(mirror.state, mirror.interrupted)?;
        page.markup(format_args!(
            "{words}. An update that builds main from there may miss landings. \
             <a href=\"?mirrors=\">Publication status</a></p>"
        ))?;
    }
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
        let state = mirror.state();
        let status = publication(state, mirror.interrupted())?;
        page.text("<h2>")?;
        page.escape(name.as_bytes(), false)?;
        page.markup(format_args!("</h2><p><strong>{status}</strong></p>"))?;
        let confirmed = mirror.expected.filter(|_| mirror.confirmed > 0);
        if mirror.confirmed > 0 && confirmed.is_none() {
            return Err(invalid().into());
        }
        match confirmed {
            Some(id) => {
                page.text("<p>main at ")?;
                short(page, id)?;
                page.markup(format_args!(
                    " &middot; confirmed {}</p>",
                    When(mirror.confirmed_ms)
                ))?;
            }
            None => page.text("<p>Nothing confirmed yet.</p>")?,
        }
        if let Some(last) = &mirror.last {
            last_attempt(page, last, state == "restore")?;
        }
        match mirror.next.as_ref().map(|next| (next, next.entry)) {
            Some((next, mirror::Entry::Landing)) => {
                page.markup(format_args!(
                    "<p>Next to send: <a href=\"?history={}\">landing</a> of ",
                    Id::Sha256(next.ticket)
                ))?;
                short(page, next.result)?;
                page.text("</p>")?;
            }
            Some((next, entry)) => {
                let kind = if entry == mirror::Entry::Rewrite {
                    "rewrite, published with a lease on the previous main"
                } else {
                    "fast-forward"
                };
                page.text("<p>Next to send: ")?;
                short(page, next.result)?;
                page.markup(format_args!(", main set by the owner ({kind})</p>"))?;
            }
            None => {}
        }
        // Full IDs stay available, collapsed, for the operator's CLI.
        let seen = mirror
            .last
            .as_ref()
            .filter(|last| last.outcome == "diverged")
            .and_then(|last| last.observed);
        if confirmed.is_some() || mirror.next.is_some() || seen.is_some() {
            page.text(r#"<details><summary>Commit IDs</summary><dl>"#)?;
            if let Some(id) = confirmed {
                page.markup(format_args!("<dt>Confirmed</dt><dd><code>{id}</code></dd>"))?;
            }
            if let Some(next) = &mirror.next {
                page.markup(format_args!(
                    "<dt>Next to send</dt><dd><code>{}</code></dd>",
                    next.result
                ))?;
            }
            if let Some(id) = seen {
                page.markup(format_args!(
                    "<dt>Destination's main</dt><dd><code>{id}</code></dd>"
                ))?;
            }
            page.text("</dl></details>")?;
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

/// A recorded time, or that it predates the forge recording one.
struct When(u64);

impl std::fmt::Display for When {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == 0 {
            f.write_str("before times were recorded")
        } else {
            overrides::Utc(self.0).fmt(f)
        }
    }
}

/// A mirror's latest attempt, unless it is the confirmation itself.
/// `restored`: the store was restored from a backup, which nothing in
/// flight survives until `resume-mirror` reconciles it.
fn last_attempt(
    page: &mut Page<'_, impl Reservations>,
    last: &mirror::Attempt,
    restored: bool,
) -> Result<(), Failure> {
    let at = When(if last.started_ms > 0 {
        last.started_ms
    } else {
        last.finished_ms
    });
    let outcome = match (last.outcome, last.cause) {
        ("sent" | "observed", _) => return Ok(()),
        ("sending", _) if restored => {
            return Ok(page.markup(format_args!(
                "<p>Sending when the backup was taken, started {at}</p>"
            ))?);
        }
        ("sending", _) if last.started_ms == 0 => {
            return Ok(page.text("<p>Sending, started before times were recorded</p>")?);
        }
        ("sending", _) => {
            return Ok(page.markup(format_args!("<p>Sending since {at}</p>"))?);
        }
        ("retry", "transport") => "failed: the destination did not confirm the update",
        ("retry", "declined") => "failed: the destination declined the update of main",
        ("retry", "local") => "failed: the forge could not send it",
        ("retry", _) => "failed",
        ("uncertain", _) => "outcome unknown: the send was interrupted",
        ("refused", _) => "refused: the destination would not accept the rewrite of main",
        ("diverged", _) => {
            page.markup(format_args!("<p>Last try {at}, stopped: "))?;
            match last.observed {
                Some(id) => {
                    page.text("the destination's main is at ")?;
                    short(page, id)?;
                }
                None => page.text("the destination has no main")?,
            }
            return Ok(page.text("</p>")?);
        }
        _ => return Err(invalid().into()),
    };
    Ok(page.markup(format_args!("<p>Last try {at}, {outcome}</p>"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The first check's job is all 1s, the result check's all 2s.
    fn check(state: &'static str, job: u8) -> Check {
        let claimed = state != "unchecked";
        Check {
            state,
            attempt: u64::from(claimed),
            finished_ms: 0,
            evidence: None,
            job: claimed.then_some([job; 32]),
            lost: 0,
            asked: false,
            second: false,
        }
    }

    #[test]
    fn a_status_names_only_the_step_that_matters_now() {
        let ticket = [9; 32];
        let shown = |state, candidate, full, record: Option<&'static str>| {
            let checks = Checks {
                full: check(full, 1),
                record: record.map(|r| check(r, 2)),
                approval: None,
                overridden: state == "overridden",
            };
            let (words, lead) = status(state, candidate, Some(&ticket), Some(&checks));
            let to = match lead {
                Lead::Log(Id::Sha256([1, ..])) => "full log",
                Lead::Log(Id::Sha256([2, ..])) => "result log",
                Lead::Log(_) => "other log",
                Lead::Builders => "builders",
                Lead::Pr(_, part) => part,
                Lead::History(_) => "history",
                Lead::Nowhere => "nowhere",
            };
            (words, to)
        };
        let waiting = Some("unchecked");
        for (state, candidate, full, record, want) in [
            (
                "unchecked",
                false,
                "unchecked",
                waiting,
                ("Waiting for a builder", "builders"),
            ),
            (
                "running",
                false,
                "running",
                waiting,
                ("Check running", "full log"),
            ),
            ("fail", false, "fail", waiting, ("Check failed", "full log")),
            (
                "canceled",
                false,
                "canceled",
                None,
                ("Check canceled", "full log"),
            ),
            (
                "await-record",
                false,
                "pass",
                waiting,
                ("Result check waiting", "builders"),
            ),
            (
                "await-record",
                false,
                "pass",
                Some("running"),
                ("Result check running", "result log"),
            ),
            (
                "await-record",
                false,
                "pass",
                Some("canceled"),
                ("Result check canceled", "result log"),
            ),
            (
                "fail",
                false,
                "pass",
                Some("fail"),
                ("Result check failed", "result log"),
            ),
            (
                "pass",
                false,
                "pass",
                Some("pass"),
                ("Checks passed", "result log"),
            ),
            (
                "unchecked",
                true,
                "unchecked",
                None,
                ("Result check waiting", "builders"),
            ),
            (
                "running",
                true,
                "running",
                None,
                ("Result check running", "full log"),
            ),
            (
                "fail",
                true,
                "fail",
                None,
                ("Result check failed", "full log"),
            ),
            (
                "canceled",
                true,
                "canceled",
                None,
                ("Result check canceled", "full log"),
            ),
            ("pass", true, "pass", None, ("Checks passed", "full log")),
            (
                "overridden",
                false,
                "unchecked",
                waiting,
                ("Checks overridden", "#decision"),
            ),
            ("approved", false, "pass", None, ("Approved", "#decision")),
            (
                "changes",
                false,
                "pass",
                None,
                ("Changes requested", "history"),
            ),
        ] {
            assert_eq!(shown(state, candidate, full, record), want, "{state}");
        }
        // An operator's retry waits for a builder like a new push.
        for (state, candidate, full, words) in [
            ("canceled", false, "canceled", "Waiting for a builder"),
            ("await-record", false, "pass", "Result check waiting"),
            ("canceled", true, "canceled", "Result check waiting"),
        ] {
            let asked = |state| Check {
                job: None,
                asked: state == "canceled",
                ..check(state, 1)
            };
            let checks = Checks {
                full: asked(full),
                record: (full == "pass").then(|| asked("canceled")),
                approval: None,
                overridden: false,
            };
            let (said, lead) = status(state, candidate, Some(&ticket), Some(&checks));
            assert!(said == words && matches!(lead, Lead::Builders), "{said}");
        }
    }

    #[test]
    fn each_check_on_the_pr_page_reads_in_a_word_or_two() {
        let ticket = [1; 32];
        // Any check other than the first is a later one.
        let record = check("unchecked", 2);
        let blocked = Checks {
            full: check("running", 1),
            record: None,
            approval: None,
            overridden: false,
        };
        let (words, lead) = progress(&record, &blocked, &ticket);
        assert_eq!(words, "Not started");
        assert!(matches!(lead, Lead::Log(Id::Sha256([1, ..]))));
        let overridden = Checks {
            overridden: true,
            ..blocked
        };
        let (words, lead) = progress(&record, &overridden, &ticket);
        assert_eq!(words, "Not run");
        assert!(matches!(lead, Lead::Pr(_, "#decision")));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_last_attempt_reads_as_its_time_and_outcome() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let seen = Id::Sha1([0xab; 20]);
        let render = |last: &mirror::Attempt, restored| {
            let mut page = Page {
                admission: &admission,
                body: Vec::new(),
            };
            last_attempt(&mut page, last, restored)
                .ok()
                .map(|()| page.body)
        };
        let attempt = |outcome, cause, started_ms, finished_ms, observed| mirror::Attempt {
            outcome,
            started_ms,
            finished_ms,
            observed,
            cause,
        };
        let shown = |outcome, cause, started_ms, observed| {
            let finished = if started_ms == 0 { 0 } else { started_ms + 1 };
            let last = attempt(outcome, cause, started_ms, finished, observed);
            String::from_utf8(render(&last, false).unwrap()).unwrap()
        };
        // 2026-12-21 14:02 UTC.
        let at = 1_797_861_720_000;
        let try_at = "<p>Last try 2026-12-21 14:02 UTC, ";
        assert_eq!(shown("sent", "", at, Some(seen)), "");
        assert_eq!(shown("observed", "", at, Some(seen)), "");
        assert_eq!(
            shown("sending", "", at, None),
            "<p>Sending since 2026-12-21 14:02 UTC</p>"
        );
        for (cause, words) in [
            (
                "transport",
                "failed: the destination did not confirm the update",
            ),
            (
                "declined",
                "failed: the destination declined the update of main",
            ),
            ("local", "failed: the forge could not send it"),
        ] {
            assert_eq!(
                shown("retry", cause, at, None),
                format!("{try_at}{words}</p>")
            );
        }
        assert_eq!(
            shown("uncertain", "", at, None),
            format!("{try_at}outcome unknown: the send was interrupted</p>")
        );
        assert_eq!(
            shown("refused", "", at, None),
            format!("{try_at}refused: the destination would not accept the rewrite of main</p>")
        );
        assert_eq!(
            shown("diverged", "", at, Some(seen)),
            format!("{try_at}stopped: the destination's main is at <code>abababababab</code></p>")
        );
        assert_eq!(
            shown("diverged", "", at, None),
            format!("{try_at}stopped: the destination has no main</p>")
        );
        // Without a start, the finish dates the try.
        let finished_only = attempt("retry", "transport", 0, at, None);
        assert!(String::from_utf8(render(&finished_only, false).unwrap())
            .unwrap()
            .starts_with(try_at));
        // A send in flight when the backup was taken is not running now.
        let restored = attempt("sending", "", at, 0, None);
        assert_eq!(
            String::from_utf8(render(&restored, true).unwrap()).unwrap(),
            "<p>Sending when the backup was taken, started 2026-12-21 14:02 UTC</p>"
        );
        // Rows from before times were recorded invent none.
        assert_eq!(
            shown("sending", "", 0, None),
            "<p>Sending, started before times were recorded</p>"
        );
        assert_eq!(
            shown("retry", "", 0, None),
            "<p>Last try before times were recorded, failed</p>"
        );
        assert!(render(&attempt("bogus", "", at, at, None), false).is_none());
    }
}
