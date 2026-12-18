//! Pair a browser with the fixed integrator via a separate owner-only socket.
use super::*;
use crate::scgi::{self, Runtime, REVIEW_COOKIE as COOKIE};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PENDING: Duration = Duration::from_secs(300);
const LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
type Digest32 = [u8; 32];

#[derive(Clone, Copy)]
struct Link {
    hash: Digest32,
    expires: Instant,
    code: u64,
    approved: bool,
}

struct Sessions {
    pending: [Option<Link>; 64],
    active: [Option<Link>; 16],
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    td_primitives::random::fill(&mut bytes).map_err(|_| invalid())?;
    Ok(bytes)
}

fn cookie(header: &str) -> Option<Digest32> {
    let mut value = None;
    for pair in header.split(';') {
        let Some((name, raw)) = pair.trim().split_once('=') else {
            continue;
        };
        if name == COOKIE {
            if value.is_some() {
                return None;
            }
            value = Some(Sha256::digest(&checks::digest(raw).ok()?));
        }
    }
    value
}

fn free(entries: &mut [Option<Link>], now: Instant) -> io::Result<&mut Option<Link>> {
    entries
        .iter_mut()
        .find(|e| e.is_none_or(|l| l.expires <= now))
        .ok_or_else(|| io::ErrorKind::WouldBlock.into())
}

impl Sessions {
    fn new() -> Self {
        Self {
            pending: [None; 64],
            active: [None; 16],
        }
    }
    fn begin(&mut self, now: Instant) -> io::Result<(u64, Id)> {
        free(&mut self.pending, now)?;
        let code = u64::from_be_bytes(random()?);
        if self
            .pending
            .iter()
            .flatten()
            .any(|l| now < l.expires && l.code == code)
        {
            return Err(invalid());
        }
        let key = random()?;
        *free(&mut self.pending, now)? = Some(Link {
            hash: Sha256::digest(&key),
            code,
            expires: now + PENDING,
            approved: false,
        });
        Ok((code, Id::Sha256(key)))
    }
    fn approve(&mut self, code: u64, now: Instant) -> bool {
        let Some(link) = self
            .pending
            .iter_mut()
            .flatten()
            .find(|l| l.code == code && !l.approved && now < l.expires)
        else {
            return false;
        };
        link.approved = true;
        true
    }
    fn claim(&mut self, hash: Option<Digest32>, now: Instant) -> io::Result<Option<Id>> {
        let Some(slot) = self.pending.iter_mut().find(|e| {
            e.is_some_and(|l| {
                l.approved
                    && hash.is_some_and(|h| td_primitives::ct::eq(&l.hash, &h))
                    && now < l.expires
            })
        }) else {
            return Ok(None);
        };
        let active = free(&mut self.active, now)?;
        let key = random()?;
        *active = Some(Link {
            hash: Sha256::digest(&key),
            expires: now + LIFETIME,
            code: 0,
            approved: true,
        });
        *slot = None;
        Ok(Some(Id::Sha256(key)))
    }
    fn authorized(&self, hash: Option<Digest32>, now: Instant) -> bool {
        self.active
            .iter()
            .flatten()
            .any(|l| hash.is_some_and(|h| td_primitives::ct::eq(&l.hash, &h)) && now < l.expires)
    }
    fn remove(&mut self, hash: Option<Digest32>) {
        for slot in self.pending.iter_mut().chain(&mut self.active) {
            if slot.is_some_and(|l| hash.is_some_and(|h| td_primitives::ct::eq(&l.hash, &h))) {
                *slot = None;
            }
        }
    }
}

fn code(s: &str) -> Option<u64> {
    (s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(s, 16).ok())
        .flatten()
}

pub(in super::super) fn control(
    run: &Path,
    request: Option<&str>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if request.is_some_and(|s| code(s).is_none()) {
        return Err(Failure::Usage);
    }
    let mut stream = Runtime::connect(run)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(request.unwrap_or("revoke").as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = [0; 1];
    stream.read_exact(&mut reply)?;
    if reply != *b"+" {
        return Err(invalid().into());
    }
    writeln!(
        out,
        "{}",
        if request.is_some() {
            "Approved browser pairing. Continue in the same browser."
        } else {
            "Revoked all browser sessions and pending pairings."
        }
    )?;
    Ok(out.flush()?)
}

fn authorize(mut stream: UnixStream, sessions: &Mutex<Sessions>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut bytes = [0; 17];
    let n = io::copy(&mut stream, &mut &mut bytes[..])? as usize;
    let request =
        std::str::from_utf8(bytes.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let ok = {
        let mut table = sessions.lock().map_err(|_| invalid())?;
        if request == "revoke" {
            *table = Sessions::new();
            true
        } else {
            table.approve(code(request).ok_or_else(invalid)?, Instant::now())
        }
    };
    stream.write_all(if ok { b"+" } else { b"-" })
}

fn reply(
    mut out: impl Write,
    status: &str,
    body: &str,
    set: Option<(Option<Id>, Duration)>,
) -> Result<(), Failure> {
    let mut buf = [0; 4096];
    let html=format_into(&mut buf,format_args!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Pair browser · td-forge</title><style>body{{font:1rem/1.55 system-ui;max-width:32rem;margin:10vh auto;padding:1.5rem;color:#192e38}}small{{color:#056052;font-weight:650}}code{{display:block;background:#eff5f5;padding:1rem;overflow-wrap:anywhere}}button{{padding:.85rem 1rem;font:inherit;font-weight:600;background:#056052;color:white;border:none;border-radius:.4rem;cursor:pointer}}</style><small>td-forge / Private review</small>{body}</html>"#)).map_err(|_|invalid())?;
    headers(&mut out, status)?;
    if let Some((id, age)) = set {
        write!(out, "Set-Cookie: {COOKIE}=")?;
        if let Some(id) = id {
            write!(out, "{id}")?;
        }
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
                r.length = value
                    .parse()
                    .ok()
                    .filter(|n| *n <= 1024)
                    .ok_or_else(invalid)?;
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
    if seen & 127 != 127 {
        return Err(invalid());
    }
    Ok(r)
}

fn request(
    mut stream: UnixStream,
    path: &Path,
    host: &str,
    actor: &str,
    sessions: &Mutex<Sessions>,
) -> Result<(), Failure> {
    let mut buf = [0; 32768];
    let r = parse(scgi::frame(&mut stream, &mut buf)?)?;
    let mut data = [0; 1024];
    let data = data.get_mut(..r.length).ok_or_else(invalid)?;
    stream.read_exact(data)?;
    if r.host != host || r.path != "/" {
        return respond(stream, "403 Forbidden", b"Access denied.");
    }
    let form = match r.method {
        "GET" if r.length == 0 => None,
        "POST"
            if r.origin.strip_prefix("https://") != Some(host)
                || r.site.is_some_and(|site| site != "same-origin") =>
        {
            return respond(stream, "403 Forbidden", b"Access denied.")
        }
        "POST"
            if r.query.is_empty()
                && r.content
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                && !data.is_empty() =>
        {
            let Ok(text) = std::str::from_utf8(data) else {
                return respond(stream, "400 Bad Request", b"Invalid review request.");
            };
            Some(text)
        }
        "GET" | "POST" => return respond(stream, "400 Bad Request", b"Invalid review request."),
        _ => return respond(stream, "405 Method Not Allowed", b"Unknown method."),
    };
    let hash = cookie(r.cookies);
    let lock = || sessions.lock().map_err(|_| invalid());
    let expired = Some((None, Duration::ZERO));
    match form {
        Some("pair=logout") => {
            lock()?.remove(hash);
            reply(stream, "200 OK", START, expired)
        }
        Some("pair=start") => {
            let result = {
                let mut table = lock()?;
                let result = table.begin(Instant::now());
                if result.is_ok() {
                    table.remove(hash);
                }
                result
            };
            let Ok((code, key)) = result else {
                return respond(
                    stream,
                    "503 Service Unavailable",
                    b"Pairing unavailable. Try again later.",
                );
            };
            let mut html = [0; 1024];
            let body=format_into(&mut html,format_args!("<h1>Approve this device</h1><p>Check the address is <strong>https://{host}/</strong>. Run this command on your own SSH client within five minutes. Never approve a code sent by someone else.</p><code>ssh operator pair-review {code:016x}</code>{CLAIM}")).map_err(|_|invalid())?;
            reply(stream, "200 OK", body, Some((Some(key), PENDING)))
        }
        Some("pair=claim") => {
            let claimed = lock()?.claim(hash, Instant::now());
            match claimed {
                Ok(Some(key)) => reply(
                    stream,
                    "200 OK",
                    r#"<h1>Browser paired</h1><p>Access expires in 24 hours. Sign out when you finish.</p><a href="/">Open review queue</a>"#,
                    Some((Some(key), LIFETIME)),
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
                return reply(stream, "401 Unauthorized", START, None);
            }
            let admission = td_alloc::Alloc::UNLIMITED;
            dispatch(&admission, path, actor, Some(r.query), form, true, stream)
        }
    }
}

pub(in super::super) fn listen(
    path: &Path,
    host: &str,
    actor: &str,
    run: &Path,
) -> Result<(), Failure> {
    if !valid_host(host) || !valid_actor(actor) {
        return Err(Failure::Usage);
    }
    let runtime = Runtime::lock(path, run)?;
    let control = runtime.control()?;
    let web = runtime.bind("review.sock")?;
    let sessions = Mutex::new(Sessions::new());
    std::thread::scope(|scope| {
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
                let _ = request(stream, path, host, actor, &sessions);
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
    #[test]
    fn expiry_rotation_and_capacity() {
        let mut sessions = Sessions::new();
        let now = Instant::now();
        let (code, key) = sessions.begin(now).unwrap();
        assert!(!sessions.approve(code, now + PENDING));
        assert!(sessions.approve(code, now));
        assert!(!sessions.approve(code, now));
        assert!(sessions
            .claim(Some(hash(key)), now + PENDING)
            .unwrap()
            .is_none());
        let actual = sessions.claim(Some(hash(key)), now).unwrap().unwrap();
        assert_ne!(hash(key), hash(actual));
        assert!(!sessions.authorized(Some(hash(key)), now));
        assert!(sessions.authorized(Some(hash(actual)), now));
        let deadline = now + Duration::from_secs(86_400);
        assert!(sessions.authorized(Some(hash(actual)), deadline - Duration::from_secs(1)));
        assert!(!sessions.authorized(Some(hash(actual)), deadline));
        assert!(sessions.claim(Some(hash(key)), now).unwrap().is_none());
        assert!(cookie(&format!("{COOKIE}={actual}; {COOKIE}={actual}")).is_none());
        for _ in 0..sessions.pending.len() {
            sessions.begin(now).unwrap();
        }
        assert!(sessions.begin(now).is_err());
        assert!(sessions.authorized(Some(hash(actual)), now));
        assert!(sessions.begin(now + PENDING).is_ok());
        sessions.remove(Some(hash(actual)));
        assert!(!sessions.authorized(Some(hash(actual)), now));
    }

    #[test]
    fn full_sessions_preserve_approved_pairing() {
        let now = Instant::now();
        let mut s = Sessions::new();
        let mut last = None;
        for _ in 0..s.active.len() {
            let (c, k) = s.begin(now).unwrap();
            assert!(s.approve(c, now));
            last = s.claim(Some(hash(k)), now).unwrap().map(hash);
        }
        let (c, k) = s.begin(now).unwrap();
        assert!(s.approve(c, now));
        assert!(s.claim(Some(hash(k)), now).is_err());
        s.remove(last);
        let key = s.claim(Some(hash(k)), now).unwrap().unwrap();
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
    }
}
