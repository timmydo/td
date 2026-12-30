//! Authenticate one fixed integrator. SSH alone approves pairings and new passkeys.
use super::*;
mod console;
mod credentials;
mod keys;
pub(super) use keys::inventory;
mod machines;
mod waiting;
mod webauthn;
use crate::scgi::{self, Runtime, REVIEW_COOKIE as COOKIE};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use waiting::{Purpose, Ticket, Waiting};
use webauthn::{Challenge, Response};

const PENDING: Duration = Duration::from_secs(300);
const LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
type Digest32 = [u8; 32];

#[derive(Clone, Copy)]
struct Link {
    hash: Digest32,
    expires: Instant,
}

pub(super) struct Sessions {
    appliance: bool,
    passkeys: Option<credentials::Store>,
    waiting: Waiting,
    active: [Option<Link>; 16],
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    td_primitives::random::fill(&mut bytes).map_err(|_| invalid())?;
    Ok(bytes)
}

/// The one value the browser presents: a session or a waiting sign-in.
fn presented(header: &str) -> Option<&str> {
    let mut value = None;
    for pair in header.split(';') {
        let Some((name, raw)) = pair.trim().split_once('=') else {
            continue;
        };
        if name == COOKIE {
            if value.is_some() {
                return None;
            }
            value = Some(raw);
        }
    }
    value
}

fn cookie(header: &str) -> Option<Digest32> {
    Some(Sha256::digest(&checks::digest(presented(header)?).ok()?))
}

fn free(entries: &mut [Option<Link>], now: Instant) -> io::Result<&mut Option<Link>> {
    entries
        .iter_mut()
        .find(|e| e.is_none_or(|l| l.expires <= now))
        .ok_or_else(|| io::ErrorKind::WouldBlock.into())
}

impl Sessions {
    fn new() -> io::Result<Self> {
        Ok(Self {
            appliance: false,
            passkeys: None,
            waiting: Waiting::new()?,
            active: [None; 16],
        })
    }
    fn claim(&mut self, ticket: Option<Ticket>, now: Instant) -> io::Result<Option<Id>> {
        let Some(place) = ticket.and_then(|t| self.waiting.paired(&t, now)) else {
            return Ok(None);
        };
        let key = Self::activate(&mut self.active, now)?;
        place.spend();
        Ok(Some(key))
    }
    fn activate(active: &mut [Option<Link>], now: Instant) -> io::Result<Id> {
        let active = free(active, now)?;
        let key = random()?;
        *active = Some(Link {
            hash: Sha256::digest(&key),
            expires: now + LIFETIME,
        });
        Ok(Id::Sha256(key))
    }
    fn authorized(&self, hash: Option<Digest32>, now: Instant) -> bool {
        self.active
            .iter()
            .flatten()
            .any(|l| hash.is_some_and(|h| td_primitives::ct::eq(&l.hash, &h)) && now < l.expires)
    }
    fn remove(&mut self, hash: Option<Digest32>) {
        for slot in &mut self.active {
            if slot.is_some_and(|l| hash.is_some_and(|h| td_primitives::ct::eq(&l.hash, &h))) {
                *slot = None;
            }
        }
    }
    /// Ends the presented session, or the approval its pairing waits on.
    fn sign_out(&mut self, hash: Option<Digest32>, ticket: Option<Ticket>, now: Instant) {
        self.remove(hash);
        if let Some(place) = ticket.and_then(|t| self.waiting.paired(&t, now)) {
            place.spend();
        }
    }
    /// Sessions end first: a failure to draw a new key must not keep them.
    fn revoke(&mut self) -> io::Result<()> {
        self.active.fill(None);
        self.waiting.revoke()
    }
}

fn code(s: &str) -> Option<u64> {
    (s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(s, 16).ok())
        .flatten()
}

pub(in super::super) fn control(
    run: &Path,
    command: &str,
    request: Option<&str>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut buffer = [0; 64];
    let (wire, done) = match (command, request) {
        ("pair-review", Some(s)) if code(s).is_some() => (
            s,
            "Approved this pairing code for five minutes. Continue in the browser that shows it.",
        ),
        ("revoke-review", None) => (
            "revoke",
            "Revoked all browser sessions and pending requests.",
        ),
        ("register-passkey", Some(s)) if enrollment(s).is_some() => (
            format_into(&mut buffer, format_args!("register {s}")).map_err(|_| invalid())?,
            "Approved this passkey code for five minutes. Continue in the browser that shows it.",
        ),
        ("revoke-passkeys", None) => (
            "reset",
            "Revoked all passkeys, browser sessions and pending requests.",
        ),
        _ => return Err(Failure::Usage),
    };
    let mut stream = Runtime::connect(run)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(wire.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = [0; 1];
    stream.read_exact(&mut reply)?;
    if reply != *b"+" {
        return Err(invalid().into());
    }
    writeln!(out, "{done}")?;
    Ok(out.flush()?)
}

fn enrollment(s: &str) -> Option<u128> {
    (s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u128::from_str_radix(s, 16).ok())
        .flatten()
}

fn authorize(mut stream: UnixStream, sessions: &Mutex<Sessions>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut bytes = [0; 64];
    let n = io::copy(&mut stream, &mut &mut bytes[..])? as usize;
    let request =
        std::str::from_utf8(bytes.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let ok = {
        let mut table = sessions.lock().map_err(|_| invalid())?;
        if request == "reset" && table.passkeys.is_none() {
            return Err(invalid());
        }
        if matches!(request, "revoke" | "reset") {
            let revoked = table.revoke();
            if let Some(store) = table.passkeys.as_ref().filter(|_| request == "reset") {
                store.reset()?;
            }
            revoked.is_ok()
        } else if let Some(code) = request.strip_prefix("register ").and_then(enrollment) {
            table.passkeys.is_some()
                && table
                    .waiting
                    .approve(Purpose::Register, code, Instant::now())
        } else {
            let code = code(request).ok_or_else(invalid)?.into();
            table.waiting.approve(Purpose::Pair, code, Instant::now())
        }
    };
    stream.write_all(if ok { b"+" } else { b"-" })
}

/// What a response makes of the browser's cookie.
enum Grant {
    Session(Id),
    Waiting(Ticket),
    Nothing,
}

fn reply(out: impl Write, status: &str, body: &str, set: Option<Grant>) -> Result<(), Failure> {
    screen(out, status, body, set, None)
}

fn screen(
    mut out: impl Write,
    status: &str,
    body: &str,
    set: Option<Grant>,
    script: Option<&str>,
) -> Result<(), Failure> {
    let mut buf = [0; 8192];
    let html=format_into(&mut buf,format_args!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Sign in · td-forge</title><style>body{{font:1rem/1.55 system-ui;max-width:32rem;margin:10vh auto;padding:1.5rem;color:#192e38}}small{{color:#056052;font-weight:650}}code{{display:block;background:#eff5f5;padding:1rem;overflow-wrap:anywhere}}button{{padding:.85rem 1rem;font:inherit;font-weight:600;background:#056052;color:white;border:none;border-radius:.4rem;cursor:pointer}}</style><small>td-forge / Private review</small>{body}</html>"#)).map_err(|_|invalid())?;
    page_headers(&mut out, status, script.map(Script::Passkey))?;
    if let Some(grant) = set {
        write!(out, "Set-Cookie: {COOKIE}=")?;
        let age = match grant {
            Grant::Session(id) => {
                write!(out, "{id}")?;
                LIFETIME
            }
            Grant::Waiting(ticket) => {
                write!(out, "{ticket}")?;
                PENDING
            }
            Grant::Nothing => Duration::ZERO,
        };
        write!(
            out,
            "; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={}\r\n",
            age.as_secs()
        )?;
    }
    finish(out, html.as_bytes())
}

const START: &str = r#"<h1>Pair this browser</h1><p>Pair only a trusted browser. Operator SSH approval lets you review, approve and land changes here for 24 hours.</p><form method="post" action="/"><button name="pair" value="start">Get pairing code</button></form>"#;
const CLAIM: &str = r#"<form method="post" action="/"><button name="pair" value="claim">Continue to reviews</button></form>"#;

const LOGIN: &str = r#"<h1>Sign in to review</h1><p>Use a trusted browser. You can review, approve and land changes and control configured devbox terminals for 24 hours.</p><form method="post" action="/"><button name="passkey" value="signin">Use a passkey</button><h2>Operator SSH</h2><p>Pair this browser once or set up a passkey for future sign-ins.</p><button name="pair" value="start">Get pairing code</button> <button name="passkey" value="register">Set up a passkey</button></form>"#;
const SCRIPT: &str = include_str!("sessions/passkey.js");

fn approval<'a>(
    buf: &'a mut [u8],
    host: &str,
    appliance: bool,
    operation: &str,
    code: std::fmt::Arguments<'_>,
) -> io::Result<&'a str> {
    // listen validates the configured DNS name before serving requests.
    if appliance {
        format_into(buf, format_args!(
            "<p>Run this command from your own SSH client. If SSH uses a different address, substitute your configured operator destination.</p><code>ssh td-git@{host} {operation} {code}</code><p>To select an operator key, add <code>-o IdentitiesOnly=yes -i PATH_TO_KEY</code> immediately after <code>ssh</code>.</p>"
        ))
    } else {
        format_into(buf, format_args!(
            "<p>Run as the review handler user on the server. Replace RUN with the private review runtime directory.</p><code>td-forge {operation} RUN {code}</code>"
        ))
    }
    .map_err(|_| invalid())
}

fn passkey(
    out: impl Write,
    host: &str,
    form: &str,
    cookies: &str,
    sessions: &Mutex<Sessions>,
) -> Result<(), Failure> {
    let ticket = presented(cookies).and_then(Ticket::parse);
    let (result, appliance) = {
        let mut table = sessions.lock().map_err(|_| invalid())?;
        let result = table.passkey(host, form, ticket, Instant::now());
        if matches!(result, Ok(Response::Prompt(_, _))) {
            table.remove(cookie(cookies));
        }
        (result, table.appliance)
    };
    let mut html = [0; 4096];
    match result {
        Ok(Response::Prompt(ticket, challenge)) => {
            let (title, detail) = if challenge.handle.is_some() {
                ("Create passkey","After creating a passkey, approve it with your operator SSH key. This will allow future sign-ins without SSH.")
            } else {
                (
                    "Sign in with passkey",
                    "Verify your identity on your device. Access expires in 24 hours.",
                )
            };
            let mut nonce = [0; 44];
            let nonce = webauthn::base64(&challenge.nonce, &mut nonce).ok_or_else(invalid)?;
            let mut handle = [0; 44];
            let handle = match challenge.handle {
                Some(id) => webauthn::base64(&id, &mut handle).ok_or_else(invalid)?,
                None => "",
            };
            let body=format_into(&mut html,format_args!(r#"<h1>{title}</h1><p>{detail}</p><form id="passkey" method="post" action="/" data-challenge="{nonce}" data-handle="{handle}"><input type="hidden" name="passkey"><button type="button">{title}</button></form><p id="status" role="status"></p><noscript>Passkeys require JavaScript.</noscript><a href="/">Back to sign-in</a><script>{SCRIPT}</script>"#)).map_err(|_|invalid())?;
            screen(
                out,
                "200 OK",
                body,
                Some(Grant::Waiting(ticket)),
                Some(SCRIPT),
            )
        }
        Ok(Response::Approval(code)) => {
            let mut buf = [0; 768];
            let command = approval(
                &mut buf,
                host,
                appliance,
                "register-passkey",
                format_args!("{code:032x}"),
            )?;
            // The proposal waits in the page: verify admitted only
            // base64url and dots, so `form` needs no escaping.
            let body=format_into(&mut html,format_args!(r#"<h1>Approve this passkey</h1><p>Check the address is <strong>https://{host}/</strong>. Finish within five minutes of starting setup. Never approve a code from someone else.</p>{command}<p>After approval, register the passkey here. This page returns while the code is not approved.</p><form method="post" action="/"><button name="passkey" value="{form}">Register passkey</button> <button name="pair" value="logout">Cancel</button></form>"#)).map_err(|_|invalid())?;
            reply(out, "200 OK", body, None)
        }
        Ok(Response::Enrolled) => reply(
            out,
            "200 OK",
            r#"<h1>Passkey registered</h1><p>Sign in to verify the passkey.</p><form method="post" action="/"><button name="passkey" value="signin">Use a passkey</button></form>"#,
            Some(Grant::Nothing),
        ),
        Ok(Response::SignedIn(key)) => reply(
            out,
            "200 OK",
            r#"<h1>Signed in</h1><p>Access expires in 24 hours. Sign out when you finish.</p><a href="/">Open review queue</a>"#,
            Some(Grant::Session(key)),
        ),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => respond(
            out,
            "503 Service Unavailable",
            b"Session limit reached. Try again later.",
        ),
        Err(_) => reply(
            out,
            "403 Forbidden",
            r#"<h1>Passkey unavailable</h1><p>Verify your enrollment or use SSH pairing.</p><a href="/">Back to sign-in</a>"#,
            None,
        ),
    }
}

#[derive(Default)]
struct Request<'a> {
    length: usize,
    method: &'a str,
    path: &'a str,
    host: &'a str,
    query: &'a str,
    content: &'a str,
    origin: &'a str,
    site: Option<&'a str>,
    cookies: &'a str,
}

fn parse(raw: &str) -> io::Result<Request<'_>> {
    let mut fields = raw.split('\0');
    let mut r = Request::default();
    let mut seen = 0u16;
    while let Some(name) = fields.next() {
        let value = fields.next().ok_or_else(invalid)?;
        let bit = match name {
            "CONTENT_LENGTH" if seen == 0 && value.bytes().all(|b| b.is_ascii_digit()) => {
                r.length = value.parse().map_err(|_| invalid())?;
                1
            }
            "SCGI" if value == "1" => 2,
            "REQUEST_METHOD" => {
                r.method = value;
                4
            }
            "PATH_INFO" => {
                r.path = value;
                8
            }
            "QUERY_STRING" => {
                r.query = value;
                16
            }
            "HTTPS" if value == "on" => 32,
            "HTTP_HOST" => {
                r.host = value;
                64
            }
            "HTTP_COOKIE" => {
                r.cookies = value;
                128
            }
            "CONTENT_TYPE" => {
                r.content = value;
                256
            }
            "HTTP_ORIGIN" => {
                r.origin = value;
                512
            }
            "HTTP_SEC_FETCH_SITE" => {
                r.site = Some(value);
                1024
            }
            _ => return Err(invalid()),
        };
        if seen & bit != 0 {
            return Err(invalid());
        }
        seen |= bit;
    }
    let long = r.path == FORM_PATH && r.method == "POST";
    let limit = if long { talk::FORM_MAX } else { 1024 };
    if seen & 127 != 127 || r.length > limit {
        return Err(invalid());
    }
    Ok(r)
}

/// Where a form goes that the 1024 bytes of `/` cannot hold.
pub(super) const FORM_PATH: &str = "/issue";
/// The longest one but for a comment's and a fix's.
pub(super) const FORM_MAX: usize = 32 << 10;

/// What the fields alone refuse a request with. Both paths share it.
fn refusal(r: &Request<'_>, host: &str) -> Option<(&'static str, &'static [u8])> {
    if r.host != host || !matches!(r.path, "/" | FORM_PATH) {
        return Some(("403 Forbidden", b"Access denied."));
    }
    match r.method {
        "GET" if r.length == 0 && r.path == "/" => None,
        "POST"
            if r.origin.strip_prefix("https://") != Some(host)
                || r.site.is_some_and(|site| site != "same-origin") =>
        {
            Some(("403 Forbidden", b"Access denied."))
        }
        "POST"
            if r.query.is_empty()
                && r.content
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                && r.length != 0 =>
        {
            None
        }
        "GET" | "POST" => Some(("400 Bad Request", b"Invalid review request.")),
        _ => Some(("405 Method Not Allowed", b"Unknown method.")),
    }
}

/// The whole body is read before any answer, since closing early would
/// reach the browser as a gateway error. Without a session it is discarded
/// uninterpreted.
fn long_form(
    mut stream: UnixStream,
    path: &Path,
    r: &Request<'_>,
    host: &str,
    actor: &str,
    sessions: &Mutex<Sessions>,
) -> Result<(), Failure> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut body =
        td_alloc::filled_vec(&admission, r.length, 0u8).map_err(|_| refs::Error::Allocation)?;
    stream.read_exact(&mut body)?;
    if let Some((status, body)) = refusal(r, host) {
        return respond(stream, status, body);
    }
    let (allowed, start) = {
        let table = sessions.lock().map_err(|_| invalid())?;
        let start = if table.passkeys.is_some() {
            LOGIN
        } else {
            START
        };
        (table.authorized(cookie(r.cookies), Instant::now()), start)
    };
    if !allowed {
        return reply(stream, "401 Unauthorized", start, None);
    }
    let Ok(body) = std::str::from_utf8(&body) else {
        return respond(stream, "400 Bad Request", b"Invalid review request.");
    };
    if talk::takes(body) {
        return talk::submit(stream, path, actor, body);
    }
    if let Some(body) = body.strip_prefix(landed::forward::NAME) {
        return landed::forward::submit(stream, path, actor, body);
    }
    if body.len() > FORM_MAX {
        return respond(stream, "400 Bad Request", b"Invalid review request.");
    }
    let several = body
        .strip_prefix(several::NAME)
        .and_then(|rest| rest.strip_prefix('='));
    match several {
        Some(prs) => several::submit(stream, path, actor, prs),
        None => issues::submit(stream, actor, body),
    }
}

fn request(
    mut stream: UnixStream,
    path: &Path,
    host: &str,
    actor: &str,
    sessions: &Mutex<Sessions>,
    consoles: &console::Hub,
) -> Result<(), Failure> {
    let mut buf = [0; 32768];
    let r = parse(scgi::frame(&mut stream, &mut buf)?)?;
    if r.path == FORM_PATH {
        return long_form(stream, path, &r, host, actor, sessions);
    }
    let mut data = [0; 1024];
    let data = data.get_mut(..r.length).ok_or_else(invalid)?;
    stream.read_exact(data)?;
    if let Some((status, body)) = refusal(&r, host) {
        return respond(stream, status, body);
    }
    let form = if r.method == "POST" {
        let Ok(text) = std::str::from_utf8(data) else {
            return respond(stream, "400 Bad Request", b"Invalid review request.");
        };
        Some(text)
    } else {
        None
    };
    let hash = cookie(r.cookies);
    let lock = || sessions.lock().map_err(|_| invalid());
    let ticket = || presented(r.cookies).and_then(Ticket::parse);
    let start = if lock()?.passkeys.is_some() {
        LOGIN
    } else {
        START
    };
    match form {
        Some(form) if form.starts_with("passkey=") => passkey(
            stream,
            host,
            form.strip_prefix("passkey=").ok_or_else(invalid)?,
            r.cookies,
            sessions,
        ),
        Some("pair=logout") => {
            lock()?.sign_out(hash, ticket(), Instant::now());
            reply(stream, "200 OK", start, Some(Grant::Nothing))
        }
        Some("pair=start") => {
            let (result, appliance) = {
                let mut table = lock()?;
                let result = table
                    .waiting
                    .issue(Purpose::Pair, Instant::now())
                    .map(|t| (table.waiting.pairing(&t), t));
                if result.is_ok() {
                    table.remove(hash);
                }
                (result, table.appliance)
            };
            let Ok((code, ticket)) = result else {
                return respond(
                    stream,
                    "503 Service Unavailable",
                    b"Pairing unavailable. Try again later.",
                );
            };
            let mut buf = [0; 768];
            let command = approval(
                &mut buf,
                host,
                appliance,
                "pair-review",
                format_args!("{code:016x}"),
            )?;
            let mut html = [0; 2048];
            let body=format_into(&mut html,format_args!("<h1>Approve this device</h1><p>Check the address is <strong>https://{host}/</strong>. Pair this browser within five minutes. Never approve a code sent by someone else.</p>{command}{CLAIM}")).map_err(|_|invalid())?;
            reply(stream, "200 OK", body, Some(Grant::Waiting(ticket)))
        }
        Some("pair=claim") => {
            let claimed = lock()?.claim(ticket(), Instant::now());
            match claimed {
                Ok(Some(key)) => reply(
                    stream,
                    "200 OK",
                    r#"<h1>Browser paired</h1><p>Access expires in 24 hours. Sign out when you finish.</p><a href="/">Open review queue</a>"#,
                    Some(Grant::Session(key)),
                ),
                Ok(None) => reply(
                    stream,
                    "403 Forbidden",
                    r#"<h1>Pairing incomplete</h1><p>Approve the code using SSH, then try again. If the code expired, start over.</p><form method="post" action="/"><button name="pair" value="claim">Try again</button></form><a href="/">Start over</a>"#,
                    None,
                ),
                Err(_) => respond(stream, "503 Service Unavailable", b"Session limit reached."),
            }
        }
        _ => {
            if !lock()?.authorized(hash, Instant::now()) {
                return reply(stream, "401 Unauthorized", start, None);
            }
            if form.is_none() && r.query == "console" {
                return console::page(stream, consoles, host);
            }
            if form.is_none() && r.query == "devboxes" {
                return machines::page(stream, path, actor, consoles, host);
            }
            if let Some(event) = form.and_then(|f| f.strip_prefix("console=")) {
                return console::event(
                    stream,
                    consoles,
                    sessions,
                    host,
                    hash.ok_or_else(invalid)?,
                    event,
                );
            }
            let admission = td_alloc::Alloc::UNLIMITED;
            dispatch(
                &admission,
                path,
                actor,
                Some(r.query),
                form,
                Some(sessions),
                stream,
            )
        }
    }
}

pub(in super::super) fn listen(
    path: &Path,
    host: &str,
    actor: &str,
    run: &Path,
    keys: Option<&Path>,
    appliance: bool,
) -> Result<(), Failure> {
    if !valid_host(host) || !valid_actor(actor) {
        return Err(Failure::Usage);
    }
    let runtime = Runtime::lock(path, run)?;
    // td-https waits 30 seconds for a response's head, less than a
    // complete verification of a long history takes.
    objects::defer_rebuilds();
    let mut table = Sessions::new()?;
    table.appliance = appliance;
    if let Some(dir) = keys {
        table.passkeys = Some(credentials::Store::open(path, dir, host, actor)?);
    }
    let control = runtime.control()?;
    let web = runtime.bind("review.sock")?;
    let consoles = console::Hub::new(&table)?;
    let sessions = Mutex::new(table);
    std::thread::scope(|scope| {
        std::thread::Builder::new().spawn_scoped(scope, || loop {
            std::thread::sleep(Duration::from_secs(2));
            consoles.sweep(&sessions);
        })?;
        std::thread::Builder::new().spawn_scoped(scope, || {
            scgi::serve(
                &control,
                |stream| {
                    let _ = authorize(stream, &sessions);
                },
                1,
            )
        })?;
        scgi::serve(
            &web,
            |stream| {
                let started = Instant::now();
                let answer = || request(stream, path, host, actor, &sessions, &consoles);
                if let Err(e) = crate::repository::page(answer) {
                    let mut err = io::stderr().lock();
                    let ms = started.elapsed().as_millis();
                    let _ = write!(err, "td-forge: review request failed after {ms} ms: ");
                    let _ = crate::report(&e, &mut err);
                }
                crate::meter::report();
            },
            4,
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    fn hash(id: Id) -> Digest32 {
        cookie(&format!("{COOKIE}={id}")).unwrap()
    }
    fn start(sessions: &Sessions, now: Instant) -> (u128, Option<Ticket>) {
        let ticket = sessions.waiting.issue(Purpose::Pair, now).unwrap();
        let header = format!("other; {COOKIE}={ticket};");
        assert!(cookie(&header).is_none());
        let ticket = Ticket::parse(presented(&header).unwrap()).unwrap();
        (sessions.waiting.pairing(&ticket).into(), Some(ticket))
    }
    fn approve(sessions: &mut Sessions, code: u128, now: Instant) -> bool {
        sessions.waiting.approve(Purpose::Pair, code, now)
    }
    #[test]
    fn expiry_rotation_and_capacity() {
        let mut sessions = Sessions::new().unwrap();
        let now = Instant::now();
        let (code, ticket) = start(&sessions, now);
        assert!(sessions.claim(ticket, now).unwrap().is_none());
        assert!(approve(&mut sessions, code, now));
        assert!(!approve(&mut sessions, code, now));
        assert!(sessions.claim(ticket, now + PENDING).unwrap().is_none());
        let actual = sessions.claim(ticket, now).unwrap().unwrap();
        assert!(sessions.authorized(Some(hash(actual)), now));
        // Used once, and the same code cannot be approved again.
        assert!(!approve(&mut sessions, code, now));
        assert!(sessions.claim(ticket, now).unwrap().is_none());
        let deadline = now + Duration::from_secs(86_400);
        assert!(sessions.authorized(Some(hash(actual)), deadline - Duration::from_secs(1)));
        assert!(!sessions.authorized(Some(hash(actual)), deadline));
        assert!(cookie(&format!("{COOKIE}={actual}; {COOKIE}={actual}")).is_none());
        sessions.remove(Some(hash(actual)));
        assert!(!sessions.authorized(Some(hash(actual)), now));
    }

    #[test]
    fn signing_out_and_revoking_end_an_approved_pairing() {
        let now = Instant::now();
        let mut s = Sessions::new().unwrap();
        let (code, ticket) = start(&s, now);
        assert!(approve(&mut s, code, now));
        s.sign_out(None, ticket, now);
        assert!(s.claim(ticket, now).unwrap().is_none());
        let (code, ticket) = start(&s, now);
        assert!(approve(&mut s, code, now));
        s.revoke().unwrap();
        assert!(approve(&mut s, code, now));
        assert!(s.claim(ticket, now).unwrap().is_none());
    }

    #[test]
    fn full_sessions_preserve_approved_pairing() {
        let now = Instant::now();
        let mut s = Sessions::new().unwrap();
        let mut last = None;
        for _ in 0..s.active.len() {
            let (c, k) = start(&s, now);
            assert!(approve(&mut s, c, now));
            last = s.claim(k, now).unwrap().map(hash);
        }
        let (c, k) = start(&s, now);
        assert!(approve(&mut s, c, now));
        assert!(s.claim(k, now).is_err());
        s.remove(last);
        let key = s.claim(k, now).unwrap().unwrap();
        assert_eq!(cookie(&format!("other; {COOKIE}={key};")), Some(hash(key)));
    }

    #[test]
    fn private_frames_only() {
        let base="CONTENT_LENGTH\x000\0SCGI\x001\0REQUEST_METHOD\0GET\0PATH_INFO\0/\0QUERY_STRING\0\0HTTPS\0on\0HTTP_HOST\0review.test";
        assert!(parse(base).is_ok());
        for raw in [
            base.replace("HTTPS\0on", "HTTPS\0off"),
            base.replace("HTTPS\0on\0", ""),
            base.replace("\x000", "\x001025"),
            format!("{base}\0REMOTE_USER\0alex"),
            format!("{base}\0HTTP_ORIGIN\0\0HTTP_ORIGIN\0"),
            format!("{base}\0HTTP_COOKIE\0a\0HTTP_COOKIE\0b"),
        ] {
            assert!(parse(&raw).is_err(), "{raw:?}");
        }
        let long = base
            .replace("PATH_INFO\0/\0", "PATH_INFO\0/issue\0")
            .replace("\0GET\0", "\0POST\0");
        let longest = format!("\x00{}", talk::FORM_MAX);
        let over = format!("\x00{}", talk::FORM_MAX + 1);
        assert!(parse(&long.replace("\x000", &longest)).is_ok());
        assert!(parse(&long.replace("\x000", &over)).is_err());
        for (from, to) in [("\0POST\0", "\0GET\0"), ("/issue", "/")] {
            let short = long.replace(from, to);
            assert!(parse(&short.replace("\x000", "\x0032768")).is_err());
        }
    }
}
