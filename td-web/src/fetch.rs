//! The network, as td-web uses it (DESIGN.md §4): one hop at a time
//! through the fetch service, which follows no redirect, and the
//! redirects td-web follows itself, so it knows the URL a document came
//! from and keeps a navigation's reach to the local network only on its
//! own host. A subresource (DESIGN.md §10, "Subresources") is always
//! sent `public` and refused at any hop that would take an `https`
//! page's subresource over `http`.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use td_alloc::{Budget, BudgetShared};
use td_js_web::script::{Resource, Resources};
use td_js_web::FetchMethod;
use td_url::{Reference, Url};

use crate::blocking::{self, Screen};
use crate::cookies::{self, Context, Cookies, Site};

pub(crate) mod cache;
mod headers;
pub(crate) use headers::response as response_headers;
use headers::{Fields, Head};

/// Fetch §4.5 counts redirects followed, excluding the initial request.
pub const MAX_REDIRECTS: usize = 20;
/// The cells of the redirecting address a refusal names: it is said in
/// one line of the window.
const NAMED: usize = 60;
/// Ordinary navigation bodies fit in the fetch worker's allowance.
pub const MAX_DOCUMENT: u64 = 16 << 20;
/// The most to keep for viewing a PDF, plus one frame to detect overflow.
pub const MAX_HELD: u64 = 64 << 20;
/// How far ahead a prospective PDF grows.
const HELD_STEP: usize = 4 << 20;
/// A navigation cannot reserve its prefix, or a counted fixture supplies
/// more than the in-memory transport can hold.
pub const LARGE: &str = "it is too large to open here";
/// The browser's hop deadline or the service's idle limit expired.
pub const SLOW: &str = "the fetch timed out";
/// What a navigation asks for: a page, else text, else a picture td-web
/// shows, else whatever there is.
pub const ACCEPT: &str = "text/html, application/xhtml+xml, text/plain;q=0.9, \
image/png;q=0.8, image/jpeg;q=0.8, image/gif;q=0.8, image/webp;q=0.8, */*;q=0.1";
pub const USER_AGENT: &str = concat!("td-web/", env!("CARGO_PKG_VERSION"));
/// The statuses that redirect; any other is the document, a 304 or a 300
/// with a `location` included.
const REDIRECTS: &[u16] = &[301, 302, 303, 307, 308];

/// What the origin answered.
#[derive(Default)]
pub struct Reply {
    pub status: u16,
    /// Names in lower case, in the order the origin sent them.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub(crate) location_room: Option<td_alloc::Charge>,
    pub(crate) header_room: Option<td_alloc::BudgetVec<td_alloc::Charge>>,
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reply")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body", &self.body)
            .finish()
    }
}

impl PartialEq for Reply {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status && self.headers == other.headers && self.body == other.body
    }
}

impl Eq for Reply {}

impl td_fetch_client::ReplySink for Reply {
    fn header(&mut self, name: &str, value: &str) -> Option<()> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let name = td_alloc::string_in(&admission, name).ok()?;
        let value = td_alloc::string_in(&admission, value).ok()?;
        td_alloc::push_in(&admission, &mut self.headers, (name, value)).ok()
    }
    fn body(&mut self, len: usize) -> Option<&mut [u8]> {
        let admission = td_alloc::Alloc::UNLIMITED;
        td_alloc::resize_in(&admission, &mut self.body, len, 0).ok()?;
        Some(&mut self.body)
    }
}

impl Reply {
    fn redirect_room(
        &self,
        budget: &Budget,
        size: usize,
    ) -> Result<Option<td_alloc::Charge>, td_alloc::BudgetError> {
        self.location_room
            .is_none()
            .then(|| budget.charge(size))
            .transpose()
    }

    /// An earlier inline header cannot mask an attachment.
    pub fn attachment(&self) -> Option<usize> {
        self.headers.iter().position(|(name, value)| {
            name == "content-disposition"
                && value
                    .split(';')
                    .next()
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"))
        })
    }

    /// The first value of `name` (lower case), if any.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// What a request asks: `public` asks the service to refuse a host on the
/// local network as well as the ones it always refuses; `accept` is sent
/// as the `accept` header; at most `limit` bytes of the body; and, with a
/// `deadline`, the service given until then for the exchange with the
/// origin, a subresource worth nothing after it (DESIGN.md §10, "Slots").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ask {
    pub public: bool,
    pub accept: &'static str,
    pub limit: u64,
    pub deadline: Option<Instant>,
}

impl Ask {
    /// A navigation's hop.
    pub const fn navigation(public: bool) -> Self {
        Self {
            public,
            accept: ACCEPT,
            limit: MAX_DOCUMENT,
            deadline: None,
        }
    }
}

/// A form's POST as a navigation sends it: its body and the content type
/// its encoding names (`submit::Body`), whether its first hop is asked
/// `public`, as a hop to another host was when it was first sent, and
/// the serialized origin of the document whose form sent it, which each
/// hop names in its `origin` header (DESIGN.md §4, "Origin"), unless a
/// redirect tainted it.
#[derive(Clone, Copy, Debug)]
pub struct Post<'a> {
    pub body: &'a [u8],
    /// The body itself when it carries files, `body` then only part of it.
    pub files: Option<&'a crate::submit::Body>,
    /// The person authorized this origin for file names or bytes.
    pub chosen: bool,
    pub media: &'a str,
    pub public: bool,
    pub origin: &'a str,
    /// Whether a redirect had tainted it when first sent, so that it
    /// names `null` sent again.
    pub tainted: bool,
}

/// The `origin` header a navigation's POST sends to `url`: the form's
/// document's origin, or `null` once a redirect has tainted the request
/// or when it would go from `https` to plain `http` (Fetch, "serializing
/// a request origin", under the default referrer policy).
fn request_origin<'a>(origin: &'a str, tainted: bool, url: &Url) -> &'a str {
    if tainted || (origin.starts_with("https:") && !url.https) {
        "null"
    } else {
        origin
    }
}

/// A POST's body as one hop sends it: its bytes and its content type.
#[derive(Clone, Copy, Debug)]
pub struct Body<'a> {
    pub bytes: &'a [u8],
    pub files: Option<&'a crate::submit::Body>,
    pub media: &'a str,
}

/// What the policies of a form's page say of where it may go, kept in the
/// window's budget past that page.
pub struct Forms(Option<BudgetShared<Resources>>);

impl Forms {
    /// None where the policies say nothing. Without the memory to keep
    /// them, every redirect is refused.
    pub fn of(budget: &Budget, rules: &Resources) -> Option<Self> {
        match rules.forms(budget) {
            Ok(None) => None,
            Ok(Some(rules)) => Some(Self(BudgetShared::new(budget, rules).ok())),
            Err(_) => Some(Self(None)),
        }
    }

    /// The same rules, not copied. Past the count of shares every redirect
    /// is refused.
    fn share(&self) -> Self {
        Self(self.0.as_ref().and_then(|rules| rules.try_clone().ok()))
    }

    /// Where a form's hop to `url` goes; none where it may not.
    fn hop(&self, url: Url) -> Option<Url> {
        let rules = self.0.as_ref()?;
        let url = rules.upgraded(url);
        rules.admits(Resource::Form, &url, true).then_some(url)
    }
}

impl PartialEq for Forms {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(one), Some(other)) => BudgetShared::ptr_eq(one, other),
            (one, other) => one.is_none() && other.is_none(),
        }
    }
}

impl Eq for Forms {}

impl std::fmt::Debug for Forms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Forms")
    }
}

/// The cookie context and network reach of a navigation. Replaying a
/// POST or restoring a GET from a saved session preserves both.
#[derive(Debug, PartialEq, Eq)]
pub struct Resent {
    /// Keep the form's redirect restriction across retries and parking.
    pub forms: Option<Forms>,
    pub context: Context,
    pub public: bool,
    /// A POST a redirect tainted, which names `null` sent again.
    pub tainted: bool,
}

impl Resent {
    pub fn share(&self) -> Self {
        Self {
            forms: self.forms(),
            ..*self
        }
    }

    pub fn forms(&self) -> Option<Forms> {
        self.forms.as_ref().map(Forms::share)
    }
}

impl From<Context> for Resent {
    fn from(context: Context) -> Self {
        Self {
            context,
            forms: None,
            public: false,
            tainted: false,
        }
    }
}

/// Method and body for one origin-bearing hop. Preflight has neither
/// credentials nor an upload. The requested method is a field value.
#[derive(Clone, Copy)]
pub enum ScriptHop<'a> {
    Preflight {
        method: FetchMethod,
        names: &'a str,
    },
    Request {
        method: FetchMethod,
        body: Option<Body<'a>>,
        fields: &'a [(&'a str, &'a str)],
    },
}

fn verb(method: FetchMethod) -> &'static str {
    match method {
        FetchMethod::Get => "GET",
        FetchMethod::Head => "HEAD",
        FetchMethod::Post => "POST",
        FetchMethod::Put => "PUT",
        FetchMethod::Delete => "DELETE",
        FetchMethod::Patch => "PATCH",
        FetchMethod::Options => "OPTIONS",
    }
}

fn preflight_headers<'a>(
    origin: &'a str,
    method: FetchMethod,
    names: &'a str,
) -> [(&'a str, &'a str); 5] {
    [
        ("accept", "*/*"),
        ("user-agent", USER_AGENT),
        ("origin", origin),
        ("access-control-request-method", verb(method)),
        ("access-control-request-headers", names),
    ]
}

/// A navigation can exceed the worker's fixed allowance only
/// for an answer charged to the page root before reading its bytes, which
/// is kept for a save and not shown.
pub struct Navigation<'a> {
    /// Count the inherited fragment without ever putting it on the wire.
    pub fragment_bytes: usize,
    budget: &'a td_alloc::Budget,
    pub charge: Option<td_alloc::Charge>,
    pub tail: Option<Tail>,
}

/// A successful navigation paused once it exceeded the rendering limit.
/// The body already read stays with the document until a save starts.
pub struct Tail {
    pub expires: Instant,
    pub length: Option<usize>,
    pub stream: td_fetch_client::Download,
}

impl<'a> Navigation<'a> {
    pub fn new(budget: &'a td_alloc::Budget) -> Self {
        Self {
            budget,
            fragment_bytes: 0,
            charge: None,
            tail: None,
        }
    }

    /// `read` onto `body`, whose room, and not its length, is what is
    /// charged: a size no one named is grown to within `MAX_DOCUMENT`
    /// first, then a frame, or a `HELD_STEP` at a time for PDFs.
    fn hold(&mut self, body: &mut Vec<u8>, read: &[u8]) -> Result<(), &'static str> {
        let len = body.len().saturating_add(read.len());
        if len > body.capacity() {
            let small = MAX_DOCUMENT as usize;
            let room = if len <= small {
                body.capacity().saturating_mul(2).clamp(len, small)
            } else {
                if body.len() <= small || len as u64 > MAX_HELD {
                    len
                } else {
                    len.saturating_add(HELD_STEP).min(MAX_HELD as usize)
                }
            };
            self.admit(
                room,
                MAX_HELD + td_fetch_client::Download::FRAME_CAPACITY as u64,
            )?;
            td_alloc::reserve_vec_exact(self.budget, body, room - body.len())
                .map_err(|_| "no room for the response body")?;
        }
        td_alloc::extend_from_slice_in(self.budget, body, read)
            .map_err(|_| "no room for the response body")
    }

    // Leave the prefix and its charge intact if growing a possible PDF
    // fails. Once the next frame has been pulled we cannot put it back.
    fn pdf_room(&mut self, body: &mut Vec<u8>) -> bool {
        let frame = td_fetch_client::Download::FRAME_CAPACITY;
        if body.capacity().saturating_sub(body.len()) >= frame {
            return true;
        }
        let room = body
            .len()
            .saturating_add(frame + HELD_STEP)
            .min(MAX_HELD as usize + frame);
        let Ok(next) = self.budget.charge(room) else {
            return false;
        };
        if td_alloc::reserve_vec_exact(self.budget, body, room - body.len()).is_err() {
            return false;
        }
        self.charge = Some(next);
        true
    }

    fn admit(&mut self, len: usize, limit: u64) -> Result<(), &'static str> {
        self.charge = None;
        if len as u64 > limit {
            return Err(LARGE);
        }
        if len as u64 > MAX_DOCUMENT {
            self.charge = Some(self.budget.charge(len).map_err(|_| LARGE)?);
        }
        Ok(())
    }
}

impl Navigation<'_> {
    fn read(
        &mut self,
        mut reply: Reply,
        mut stream: td_fetch_client::Download,
        step: &mut [u8],
        stopped: &dyn Fn() -> bool,
    ) -> Result<Reply, String> {
        if REDIRECTS.contains(&reply.status) && reply.header("location").is_some() {
            return Ok(reply);
        }
        let length: Option<usize> = reply
            .header("content-length")
            .and_then(|s| s.trim().parse().ok());
        // The first frame(s) can rule out every viewable format.
        let mut check_prefix = crate::save::complete(reply.status)
            && length.is_some_and(|len| len as u64 > MAX_DOCUMENT);
        loop {
            let read = stream.pull(step, stopped).map_err(|why| match why {
                td_fetch_client::PullError::Service(error) => service_error(self.budget, error),
                td_fetch_client::PullError::Read(error)
                    if error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    td_alloc::string_in(self.budget, SLOW).unwrap_or_default()
                }
                _ => td_alloc::format_in(self.budget, format_args!("{why}")).unwrap_or_default(),
            })?;
            if read == 0 {
                return Ok(reply);
            }
            let part = step.get(..read).ok_or_else(String::new)?;
            self.hold(&mut reply.body, part)
                .map_err(|why| td_alloc::string_in(self.budget, why).unwrap_or_default())?;
            let large = reply.body.len() as u64 > MAX_DOCUMENT;
            if large || (check_prefix && reply.body.len() >= td_ui::viewer::HEAD) {
                check_prefix = false;
                if !crate::save::complete(reply.status) {
                    return Ok(reply);
                }
                // Decide the actual filename at delivery. Keep candidates
                // with a PDF declaration or generic binary type and signature.
                if reply.body.len() as u64 <= MAX_HELD
                    && length.is_none_or(|len| len as u64 <= MAX_HELD)
                    && td_ui::viewer::is_pdf(
                        reply.header("content-type").unwrap_or(""),
                        Some("candidate.pdf"),
                        &reply.body,
                    )
                    && (!large || self.pdf_room(&mut reply.body))
                {
                    continue;
                }
                // A background tab now releases its worker allowance.
                if self.charge.is_none() {
                    self.charge =
                        Some(self.budget.charge(reply.body.capacity()).map_err(|_| {
                            td_alloc::string_in(self.budget, LARGE).unwrap_or_default()
                        })?);
                }
                self.tail = Some(Tail {
                    // Leave headroom before fetchd's 60s client write limit.
                    expires: Instant::now() + std::time::Duration::from_secs(50),
                    length,
                    stream,
                });
                return Ok(reply);
            }
        }
    }
}

/// One GET, following no redirect, `cookie` sent as its `cookie` header
/// unless it is empty; and one POST of a form's body (DESIGN.md §11,
/// "Forms"), which a fetcher that sends none refuses.
pub trait Fetcher: Send + Sync {
    /// Address scratch for downloads and subresources without a navigation.
    #[cfg(not(test))]
    fn address_budget(&self) -> Result<Budget, td_alloc::BudgetError>;

    #[cfg(test)]
    fn address_budget(&self) -> Result<Budget, td_alloc::BudgetError> {
        Budget::new(1 << 20)
    }

    fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String>;

    /// The resource path preserves typed refusals until the window sees them.
    #[cfg(not(test))]
    fn resource_get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, Failure>;

    #[cfg(test)]
    fn resource_get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, Failure> {
        self.get(url, ask, cookie).map_err(fixture_failure)
    }

    /// Counted fixture transports already hold the body.
    fn document(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        post: Option<(&str, Body<'_>)>,
        _stopped: &dyn Fn() -> bool,
        navigation: &mut Navigation<'_>,
    ) -> Result<Reply, String> {
        let ask = Ask {
            limit: MAX_HELD,
            ..ask
        };
        let reply = match post {
            Some((origin, body)) => self.post(url, ask, cookie, origin, body)?,
            None => self.get(url, ask, cookie)?,
        };
        navigation
            .admit(reply.body.len(), MAX_HELD)
            .map_err(|why| td_alloc::string_in(navigation.budget, why).unwrap_or_default())?;
        Ok(reply)
    }

    /// A form's body with its files POSTed, read as it is sent, its answer
    /// held as `document` holds one. Fixtures take it whole.
    fn upload(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        (origin, form): (&str, &crate::submit::Body),
        _stopped: &dyn Fn() -> bool,
        navigation: &mut Navigation<'_>,
    ) -> Result<Reply, String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut whole = Vec::new();
        let mut step = [0u8; 4096];
        let mut reader = form.reader();
        loop {
            let read = std::io::Read::read(&mut reader, &mut step).map_err(|why| {
                td_alloc::format_in(&admission, format_args!("{why}")).unwrap_or_default()
            })?;
            let Some(read) = step.get(..read).filter(|read| !read.is_empty()) else {
                break;
            };
            td_alloc::extend_from_slice_in(&admission, &mut whole, read)
                .map_err(|_| "no memory")?;
        }
        let body = Body {
            bytes: &whole,
            files: None,
            media: form.content_type(),
        };
        self.document(url, ask, cookie, Some((origin, body)), _stopped, navigation)
    }

    /// A user-initiated download. Only fixtures return counted bodies.
    fn download(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        _stopped: &dyn Fn() -> bool,
        reply: &mut Reply,
    ) -> Result<Option<td_fetch_client::Download>, String> {
        *reply = self.get(url, ask, cookie)?;
        Ok(None)
    }

    /// Script GETs may hand back a live body in addition to the head.
    /// Fixture transports may return a counted response instead.
    fn live_get(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        fields: &[(&str, &str)],
        _stopped: &dyn Fn() -> bool,
        reply: &mut Reply,
    ) -> Result<Option<td_fetch_client::Download>, Failure> {
        if fields.is_empty() {
            *reply = self.resource_get(url, ask, cookie)?;
        } else {
            self.script(
                url,
                ask,
                cookie,
                "",
                ScriptHop::Request {
                    method: FetchMethod::Get,
                    body: None,
                    fields,
                },
                reply,
            )?;
        }
        Ok(None)
    }

    fn socket(&self, _link: &crate::subresource::socket::Connection, _origin: &str) {}

    /// An origin-bearing script hop. Never fall back to an ordinary
    /// GET or form POST that would omit the Origin header.
    fn script(
        &self,
        _url: &str,
        _ask: Ask,
        _cookie: &str,
        _origin: &str,
        _hop: ScriptHop<'_>,
        _storage: &mut Reply,
    ) -> Result<(), Failure> {
        Err(Failure::Fetch)
    }

    /// `body` POSTed as `media`, its content type, `origin` its `origin`
    /// header, following no redirect, as `get` asks.
    fn post(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        origin: &str,
        body: Body<'_>,
    ) -> Result<Reply, String> {
        let _ = (url, ask, cookie, origin, body);
        Err("td-web's fetcher here sends no POST".into())
    }
}

/// A fetcher the window, its navigations and their subresources share.
pub type Shared = Arc<dyn Fetcher>;

/// The fetch service at `$XDG_RUNTIME_DIR/td-fetch/socket`.
pub struct Service(pub Budget);

/// Long response fields need charged scratch beyond the client's
/// ordinary stack buffer, beside the retained header.
struct BrowserSink<'a, S> {
    inner: &'a mut S,
    budget: &'a Budget,
    head_bytes: usize,
}

impl<'a, S> BrowserSink<'a, S> {
    fn new(inner: &'a mut S, budget: &'a Budget) -> Self {
        Self {
            inner,
            budget,
            head_bytes: 0,
        }
    }
}

impl AsMut<Reply> for Reply {
    fn as_mut(&mut self) -> &mut Reply {
        self
    }
}

impl<S: td_fetch_client::ReplySink + AsMut<Reply>> td_fetch_client::ReplySink
    for BrowserSink<'_, S>
{
    fn address_limit(&self) -> usize {
        crate::address::MAX_URL
    }

    fn header_buffer(
        &mut self,
        bytes: usize,
    ) -> Option<impl std::ops::DerefMut<Target = [u8]> + 'static> {
        td_alloc::BudgetVec::filled(self.budget, bytes, 0).ok()
    }

    fn header(&mut self, name: &str, value: &str) -> Option<()> {
        // The fixed worker allowance covers one ordinary response head.
        let bytes = name.len().checked_add(value.len())?;
        self.head_bytes = self.head_bytes.checked_add(bytes)?;
        if name.eq_ignore_ascii_case("location") && value.len() > td_url::MAX_URL {
            if self.inner.as_mut().location_room.is_some() {
                return None;
            }
            let room = self.budget.charge(value.len()).ok()?;
            self.inner.header(name, value)?;
            self.inner.as_mut().location_room = Some(room);
        } else if self.head_bytes > 64 << 10
            || bytes > td_fetch_client::MAX_LINE - td_fetch_client::HEADER_FRAMING
            || self.inner.as_mut().headers.len() >= td_fetch_client::MAX_HEADERS
        {
            let rooms = &mut self.inner.as_mut().header_room;
            if rooms.is_none() {
                *rooms = Some(td_alloc::BudgetVec::new(self.budget).ok()?);
            }
            let bytes = bytes.checked_add(std::mem::size_of::<(String, String)>())?;
            let room = self.budget.charge(bytes).ok()?;
            rooms.as_mut()?.try_push(room).ok()?;
            self.inner.header(name, value)?;
        } else {
            self.inner.header(name, value)?;
        }
        Some(())
    }

    fn body(&mut self, len: usize) -> Option<&mut [u8]> {
        self.inner.body(len)
    }
}

/// A form POST's head fields, the `cookie` last so that an empty one can
/// be left off.
fn form_headers<'a>(
    accept: &'a str,
    origin: &'a str,
    media: &'a str,
    cookie: &'a str,
) -> [(&'a str, &'a str); 5] {
    [
        ("accept", accept),
        ("user-agent", USER_AGENT),
        ("origin", origin),
        ("content-type", media),
        ("cookie", cookie),
    ]
}

/// Whether the service ended an answer for its size or its time, which a
/// save is not held to.
fn outgrown(why: &td_fetch_client::Error) -> Option<&'static str> {
    match why {
        td_fetch_client::Error::Refused(reason) if td_fetch_client::over_limit(reason) => {
            Some(LARGE)
        }
        // Reading the head, whose line names the address first, or the body.
        td_fetch_client::Error::Transport(reason)
            if reason.starts_with("timed out: reading")
                || reason.contains(": timed out: reading")
                || reason.starts_with("the origin sent nothing for ") =>
        {
            Some(SLOW)
        }
        _ => None,
    }
}

fn service_error(budget: &td_alloc::Budget, why: td_fetch_client::Error) -> String {
    if matches!(&why, td_fetch_client::Error::Io(reason) if reason.is_empty()) {
        return td_alloc::string_in(budget, "incomplete response from the fetch service")
            .unwrap_or_default();
    }
    match outgrown(&why) {
        Some(reason) => td_alloc::string_in(budget, reason).unwrap_or_default(),
        None => td_alloc::format_in(budget, format_args!("{why}")).unwrap_or_default(),
    }
}

static GET_CONNECTORS: td_fs::UnixConnectGroup =
    td_fs::UnixConnectGroup::new(crate::subresource::SCRIPT_SLOTS);

fn stream(
    fields: &[(&str, &str)],
    scope: td_fetch_client::StreamRequest,
    url: &str,
    ask: Ask,
    cookie: &str,
    stopped: &dyn Fn() -> bool,
    (reply, budget): (&mut Reply, &Budget),
) -> Result<Option<td_fetch_client::Download>, td_fetch_client::Error> {
    let head = Head::request(ask.accept, "", cookie, fields)
        .map_err(|_| td_fetch_client::Error::Io(String::new()))?;
    let headers = head
        .get()
        .map_err(|_| td_fetch_client::Error::Io(String::new()))?;
    let (status, download) = td_fetch_client::stream_within(
        scope,
        url,
        headers,
        ask.deadline
            .ok_or_else(|| td_fetch_client::Error::Io(String::new()))?,
        &mut BrowserSink::new(reply, budget),
        stopped,
        &|path, end| GET_CONNECTORS.connect_until(td_fs::SocketPath::new(path)?, end),
    )?;
    reply.status = status;
    Ok(Some(download))
}

impl Navigation<'_> {
    pub(crate) fn request(
        &mut self,
        url: &str,
        ask: Ask,
        cookie: &str,
        post: Option<(&str, Body<'_>)>,
        stopped: &dyn Fn() -> bool,
        dial: td_fetch_client::Dial<'_>,
    ) -> Result<Reply, String> {
        let end = Instant::now() + std::time::Duration::from_secs(300);
        let until = || stopped() || Instant::now() >= end;
        let result = self.fetch_hop(url, ask, cookie, post, &until, &|path, deadline| {
            dial(path, deadline.min(end))
        });
        if result.is_err() && !stopped() && Instant::now() >= end {
            return Err(td_alloc::string_in(self.budget, SLOW).unwrap_or_default());
        }
        result
    }

    fn fetch_hop(
        &mut self,
        url: &str,
        ask: Ask,
        cookie: &str,
        post: Option<(&str, Body<'_>)>,
        stopped: &dyn Fn() -> bool,
        dial: td_fetch_client::Dial<'_>,
    ) -> Result<Reply, String> {
        let budget = self.budget;
        let mut reply = Reply::default();
        let mut step = td_alloc::filled_vec(budget, td_fetch_client::Download::FRAME_CAPACITY, 0u8)
            .map_err(|_| td_alloc::string_in(budget, "no memory").unwrap_or_default())?;
        let (status, stream) = match post {
            Some((origin, body)) => {
                let form = form_headers(ask.accept, origin, body.media, cookie);
                let headers = match form.split_last() {
                    Some((_, without)) if cookie.is_empty() => without,
                    _ => form.as_slice(),
                };
                let mut bytes = body.bytes;
                let len = bytes.len() as u64;
                td_fetch_client::navigation_within(
                    url,
                    headers,
                    Some(td_fetch_client::Upload {
                        body: &mut bytes,
                        len,
                        scratch: &mut step,
                    }),
                    u64::MAX,
                    ask.public,
                    &mut BrowserSink::new(&mut reply, budget),
                    stopped,
                    dial,
                )
            }
            None => {
                let get = [
                    ("accept", ask.accept),
                    ("user-agent", USER_AGENT),
                    ("cookie", cookie),
                ];
                let headers = match get.split_last() {
                    Some((_, without)) if cookie.is_empty() => without,
                    _ => get.as_slice(),
                };
                td_fetch_client::navigation_within(
                    url,
                    headers,
                    None,
                    u64::MAX,
                    ask.public,
                    &mut BrowserSink::new(&mut reply, budget),
                    stopped,
                    dial,
                )
            }
        }
        .map_err(|why| service_error(budget, why))?;
        reply.status = status;
        self.read(reply, stream, &mut step, stopped)
    }
}
impl Fetcher for Service {
    fn address_budget(&self) -> Result<Budget, td_alloc::BudgetError> {
        self.0.try_clone()
    }

    fn document(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        post: Option<(&str, Body<'_>)>,
        stopped: &dyn Fn() -> bool,
        navigation: &mut Navigation<'_>,
    ) -> Result<Reply, String> {
        navigation.request(url, ask, cookie, post, stopped, &|path, end| {
            GET_CONNECTORS.connect_until(td_fs::SocketPath::new(path)?, end)
        })
    }
    fn upload(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        (origin, form): (&str, &crate::submit::Body),
        stopped: &dyn Fn() -> bool,
        navigation: &mut Navigation<'_>,
    ) -> Result<Reply, String> {
        let all = form_headers(ask.accept, origin, form.content_type(), cookie);
        let headers = match all.split_last() {
            Some((_, without)) if cookie.is_empty() => without,
            _ => all.as_slice(),
        };
        let budget = navigation.budget;
        let said = |text: &str| td_alloc::string_in(budget, text).unwrap_or_default();
        const STEP: usize = td_fetch_client::Download::FRAME_CAPACITY;
        let mut step = td_alloc::filled_vec(budget, STEP, 0u8).map_err(|_| said("no memory"))?;
        let mut body = form.reader();
        let mut reply = Reply::default();
        let (status, answer) = td_fetch_client::navigation_within(
            url,
            headers,
            Some(td_fetch_client::Upload {
                body: &mut body,
                len: form.len(),
                scratch: &mut step,
            }),
            u64::MAX,
            ask.public,
            &mut BrowserSink::new(&mut reply, budget),
            stopped,
            &|path, end| GET_CONNECTORS.connect_until(td_fs::SocketPath::new(path)?, end),
        )
        .map_err(|why| service_error(budget, why))?;
        reply.status = status;
        navigation.read(reply, answer, &mut step, stopped)
    }

    fn download(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        stopped: &dyn Fn() -> bool,
        reply: &mut Reply,
    ) -> Result<Option<td_fetch_client::Download>, String> {
        stream(
            &[],
            td_fetch_client::StreamRequest::Download {
                limit: ask.limit,
                public: ask.public,
            },
            url,
            ask,
            cookie,
            stopped,
            (reply, &self.0),
        )
        .map_err(|why| {
            let admission = td_alloc::Alloc::UNLIMITED;
            td_alloc::format_in(&admission, format_args!("{why}")).unwrap_or_default()
        })
    }

    fn live_get(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        fields: &[(&str, &str)],
        stopped: &dyn Fn() -> bool,
        reply: &mut Reply,
    ) -> Result<Option<td_fetch_client::Download>, Failure> {
        ask.deadline.ok_or(Failure::Stopped)?;
        stream(
            fields,
            td_fetch_client::StreamRequest::Script { limit: ask.limit },
            url,
            ask,
            cookie,
            stopped,
            (reply, &self.0),
        )
        .map_err(script_failure)
    }

    fn socket(&self, link: &crate::subresource::socket::Connection, origin: &str) {
        link.connect(origin);
    }

    fn script(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        origin: &str,
        hop: ScriptHop<'_>,
        storage: &mut Reply,
    ) -> Result<(), Failure> {
        let preflight;
        let head;
        let (method, bytes, headers) = match hop {
            ScriptHop::Preflight { method, names } => {
                preflight = preflight_headers(origin, method, names);
                let n = 4 + usize::from(!names.is_empty());
                (
                    "OPTIONS",
                    &[][..],
                    preflight.get(..n).ok_or(Failure::Fetch)?,
                )
            }
            ScriptHop::Request {
                method,
                body,
                fields,
            } => {
                head = Head::request(ask.accept, origin, cookie, fields)?;
                (verb(method), body.map_or(&[][..], |b| b.bytes), head.get()?)
            }
        };
        let Some(left) = ask
            .deadline
            .and_then(|d| d.checked_duration_since(Instant::now()))
            .filter(|t| !t.is_zero())
        else {
            return Err(Failure::Stopped);
        };
        storage.status = td_fetch_client::request_public_within(
            method,
            url,
            headers,
            bytes,
            ask.limit,
            left,
            &mut BrowserSink::new(storage, &self.0),
        )
        .map_err(script_failure)?;
        Ok(())
    }

    fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
        self.counted_get(url, ask, cookie)
            .map_err(|why| self.describe(why))
    }

    fn resource_get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, Failure> {
        self.counted_get(url, ask, cookie).map_err(script_failure)
    }

    /// A form's POST: the service follows none of its redirects, and a
    /// `public` one is refused a host on the local network.
    fn post(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
        origin: &str,
        body: Body<'_>,
    ) -> Result<Reply, String> {
        let all = form_headers(ask.accept, origin, body.media, cookie);
        let headers = match all.split_last() {
            Some((_, without)) if cookie.is_empty() => without,
            _ => &all,
        };
        self.exchange("POST", url, headers, body.bytes, ask, None)
            .map_err(|why| self.describe(why))
    }
}

impl Service {
    fn counted_get(
        &self,
        url: &str,
        ask: Ask,
        cookie: &str,
    ) -> Result<Reply, td_fetch_client::Error> {
        let all = [
            ("accept", ask.accept),
            ("user-agent", USER_AGENT),
            ("cookie", cookie),
        ];
        let headers = match all.split_last() {
            Some((_, without)) if cookie.is_empty() => without,
            _ => &all,
        };
        let within = match ask.deadline {
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => Some(left),
                // Past it, nothing is asked.
                _ => {
                    return Err(td_fetch_client::Error::Transport(
                        td_alloc::string_in(&self.0, LATE).unwrap_or_default(),
                    ))
                }
            },
            None => None,
        };
        self.exchange("GET", url, headers, &[], ask, within)
    }

    fn describe(&self, why: td_fetch_client::Error) -> String {
        match outgrown(&why) {
            Some(LARGE) => LARGE.into(),
            _ => td_alloc::format_in(&self.0, format_args!("{why}")).unwrap_or_default(),
        }
    }

    fn exchange(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        bytes: &[u8],
        ask: Ask,
        within: Option<std::time::Duration>,
    ) -> Result<Reply, td_fetch_client::Error> {
        let mut reply = Reply::default();
        reply.status = td_fetch_client::browser_into(
            method,
            url,
            headers,
            bytes,
            ask.limit,
            ask.public,
            within,
            &mut BrowserSink::new(&mut reply, &self.0),
        )?;
        Ok(reply)
    }
}

/// A document as it arrived: the URL that answered, after redirects, and
/// the fragment the last redirect named, which wins over the one the
/// navigation named unless a cross-origin hop has since dropped it.
#[derive(Debug, Eq, PartialEq)]
pub struct Loaded {
    pub url: crate::address::Held<Url>,
    pub fragment: Option<String>,
    /// Whether the initial fragment can be kept if no hop named one.
    pub inherit_fragment: bool,
    pub reply: Reply,
    /// A subresource asked as foreign, or with a hop off its page's site:
    /// what it imports is foreign too. Never a navigation.
    pub off_site: bool,
    /// The request that answered was a form's POST, and how it went: a
    /// navigation's,
    /// which no redirect turned into a GET.
    pub posted: Option<Resent>,
    /// Only a GET navigation that answered can be saved for startup.
    pub resume: Option<Resent>,
}

/// Fetches `url`, a navigation, following at most `MAX_REDIRECTS`
/// redirects: a hop to another host is asked `public`, and every hop
/// after it too. Each hop sends `cookies`' cookies for it and keeps its
/// `set-cookie`s (DESIGN.md §6, "Cookies"): the first as `context`
/// stands it to the site that led to it, and a hop to another site than
/// the one before it, and every hop after, as a cross-site navigation.
/// Once `stopped` says so, no hop is asked and no answer's cookies kept:
/// it is `STOPPED`. With `post`, the first hop sends that form body
/// (DESIGN.md §11, "Forms"): a `303`, `301` or `302` answering it is
/// followed as a GET with no body, a `307` or `308` sends it again; a
/// cross-site hop that POSTs sends only `SameSite=None` cookies; one
/// `https` would send again to plain `http` is refused. A `Post`'s
/// `public` asks its first hop so; `Loaded::posted` says how the POST
/// that answered went, to be sent the same way again. A hop `screen`
/// blocks is not asked: the navigation ends with td-web's notice of it
/// (DESIGN.md, "Blocking").
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub fn navigate(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    url: Url,
    first: impl Into<Resent>,
    stopped: &dyn Fn() -> bool,
    post: Option<Post<'_>>,
) -> Result<Loaded, String> {
    navigate_with_cache(
        screen,
        fetcher,
        cookies,
        (url, first.into()),
        stopped,
        post,
        (
            None,
            &mut Navigation::new(&td_alloc::Budget::new(128 << 20).unwrap()),
        ),
    )
}

pub(crate) fn navigate_with_cache(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    target: (Url, Resent),
    stopped: &dyn Fn() -> bool,
    post: Option<Post<'_>>,
    (cache, navigation): (Option<&cache::Access>, &mut Navigation<'_>),
) -> Result<Loaded, String> {
    follow(
        screen,
        fetcher,
        cookies,
        target.0,
        target.1,
        stopped,
        Journey::Navigation(post, cache, navigation),
    )
    .map(|(loaded, _)| loaded)
}

/// Repeat this GET once, without following a new destination.
pub(crate) fn refresh(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    url: Url,
    first: Resent,
    stopped: &dyn Fn() -> bool,
    navigation: &mut Navigation<'_>,
) -> Result<Loaded, String> {
    follow(
        screen,
        fetcher,
        cookies,
        url,
        first,
        stopped,
        Journey::Refresh(navigation),
    )
    .map(|(loaded, _)| loaded)
}

pub fn download(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    url: Url,
    first: Resent,
    stopped: &dyn Fn() -> bool,
) -> Result<(Loaded, Option<td_fetch_client::Download>), String> {
    follow(
        screen,
        fetcher,
        cookies,
        url,
        first,
        stopped,
        Journey::Download,
    )
}

enum Journey<'a, 'b> {
    Refresh(&'a mut Navigation<'b>),
    Navigation(
        Option<Post<'a>>,
        Option<&'a cache::Access>,
        &'a mut Navigation<'b>,
    ),
    Download,
}

/// Policy upgrades and inherited fragments can lengthen an already
/// checked address. Check the actual destination before following it.
pub(crate) fn check_address(url: &Url, fragment: Option<&str>) -> Result<(), td_url::AddressError> {
    check_length(url, fragment.map_or(0, |s| s.len() + 1))
}

fn check_length(url: &Url, fragment_bytes: usize) -> Result<(), td_url::AddressError> {
    let bytes = url.origin().len() + url.path_and_query().len() + fragment_bytes;
    let max = crate::address::MAX_URL;
    if bytes > max {
        return Err(td_url::AddressError::Length { bytes, max });
    }
    Ok(())
}

fn follow(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    url: Url,
    first: Resent,
    stopped: &dyn Fn() -> bool,
    mut journey: Journey<'_, '_>,
) -> Result<(Loaded, Option<td_fetch_client::Download>), String> {
    let refresh = matches!(journey, Journey::Refresh(_));
    let budget = match &journey {
        Journey::Refresh(nav) | Journey::Navigation(_, _, nav) => nav.budget.try_clone(),
        Journey::Download => fetcher.address_budget(),
    }
    .map_err(|_| "no memory for the address")?;
    let mut url =
        crate::address::Held::url(&budget, url, None).map_err(|_| "no memory for the address")?;
    let (post, cache) = match &journey {
        Journey::Navigation(post, cache, _) => (*post, *cache),
        _ => (None, None),
    };
    let initial_fragment = match &journey {
        Journey::Refresh(nav) | Journey::Navigation(_, _, nav) => nav.fragment_bytes,
        Journey::Download => 0,
    };
    let mut fragment: Option<String> = None;
    let mut inherit_fragment = true;
    let mut public = first.public || post.is_some_and(|p| p.public);
    let mut context = first.context;
    let initiator = post.map_or("", |p| p.origin);
    let mut tainted = post.is_some_and(|p| p.tainted);
    let chosen = post.is_some_and(|p| p.chosen);
    let mut post = post.map(|p| Body {
        bytes: p.body,
        files: p.files,
        media: p.media,
    });
    let mut hops = 0;
    // Refused past `cookies::FETCHES` at once: no cookie is sent.
    let mut header = cookies.header_buffer().ok();
    loop {
        if stopped() {
            return Err(STOPPED.into());
        }
        let inherited = if inherit_fragment {
            initial_fragment
        } else {
            0
        };
        check_length(&url, fragment.as_deref().map_or(inherited, |s| s.len() + 1)).map_err(
            |why| td_alloc::format_in(&budget, format_args!("{why}")).unwrap_or_default(),
        )?;
        if let Some(hit) = screen.blocks(&url) {
            let notice = blocking::notice(&url, hit, screen.site());
            let admission = td_alloc::Alloc::UNLIMITED;
            return Err(td_alloc::format_in(&admission, format_args!("{notice}"))
                .unwrap_or_else(|_| BLOCKED.into()));
        }
        // A cross-site POST: `SameSite=None` cookies alone.
        let hop = match (post, context) {
            (Some(_), Context::CrossSiteNavigation) => Context::CrossSitePost,
            // A GET, a POST's redirect made one, is a navigation.
            (None, Context::CrossSitePost) => Context::CrossSiteNavigation,
            _ => context,
        };
        let available = header.is_some();
        let cookie = match header.as_mut() {
            Some(out) => {
                cookies.header(&url, hop, out);
                out.as_str()
            }
            None => "",
        };
        if stopped() {
            return Err(STOPPED.into());
        }
        let ask = Ask::navigation(public);
        let text = blocking::page_text(&url, &budget).map_err(|_| "no memory for the address")?;
        let (reply, stream) = match &mut journey {
            // Each hop's head, then each frame, has the wait; the whole has none.
            Journey::Download => {
                let ask = Ask {
                    limit: u64::MAX,
                    deadline: Some(Instant::now() + td_fetch_client::BULK_WAIT),
                    ..ask
                };
                let mut reply = Reply::default();
                let stream = fetcher.download(&text, ask, cookie, stopped, &mut reply)?;
                (reply, stream)
            }
            Journey::Navigation(_, _, nav) | Journey::Refresh(nav) => {
                nav.charge = None;
                nav.tail = None;
                let reply = match post {
                    Some(body) => {
                        let origin = request_origin(initiator, tainted, &url);
                        let result = match body.files {
                            Some(form) => {
                                fetcher.upload(&text, ask, cookie, (origin, form), stopped, nav)
                            }
                            None => fetcher.document(
                                &text,
                                ask,
                                cookie,
                                Some((origin, body)),
                                stopped,
                                nav,
                            ),
                        };
                        cookies.invalidate_documents();
                        result?
                    }
                    None => {
                        let mut load = || fetcher.document(&text, ask, cookie, None, stopped, nav);
                        if let Some(access) = cache.filter(|_| hops == 0) {
                            access.get(
                                &text,
                                (first.share(), cookies.cache_epoch()),
                                cookie.is_empty() && available,
                                stopped,
                                load,
                            )?
                        } else {
                            let reply = load()?;
                            if hops != 0 {
                                cookies.invalidate_documents();
                            }
                            reply
                        }
                    }
                };
                (reply, None)
            }
        };
        if stopped() {
            return Err(STOPPED.into());
        }
        cookies.keep_unless(&url, &reply.headers, stopped);
        let location = match reply.header("location") {
            Some(location) if REDIRECTS.contains(&reply.status) => location,
            _ => {
                return Ok((
                    Loaded {
                        url,
                        fragment,
                        inherit_fragment,
                        reply,
                        off_site: false,
                        posted: post.map(|_| Resent {
                            forms: first.forms(),
                            context,
                            public,
                            tainted,
                        }),
                        resume: post.is_none().then_some(Resent {
                            forms: None,
                            context: hop,
                            public,
                            tainted: false,
                        }),
                    },
                    stream,
                ))
            }
        };
        if refresh {
            return Err("automatic refresh redirected".into());
        }
        // A POST redirected by a 303, 301 or 302 goes on as a GET with
        // no body (WHATWG's fetch, "HTTP-redirect fetch"); by a 307 or
        // 308 it is sent again.
        if !matches!(reply.status, 307 | 308) {
            post = None;
        }
        hops += 1;
        if hops > MAX_REDIRECTS {
            return Err(format!(
                "{} redirected more than {MAX_REDIRECTS} times",
                crate::shown::address(&text, NAMED)
            ));
        }
        let _location = reply
            .redirect_room(&budget, location.len())
            .map_err(|_| "no memory for the redirect")?;
        let (next, redirect_room) = match crate::address::resolve(&budget, &url, location)
            .map(crate::address::Held::into_charged)
        {
            Ok((
                Reference::Fetch {
                    url: next,
                    fragment: named,
                },
                room,
            )) => {
                let next = match &first.forms {
                    Some(forms) => forms
                        .hop(next)
                        .ok_or("redirect blocked by content security policy")?,
                    None => next,
                };
                // A later reload may expose this address to a script even
                // when scripting is disabled on the first visit.
                if next.origin() != url.origin() {
                    inherit_fragment = false;
                    fragment = None;
                }
                if named.is_some() {
                    fragment = named;
                }
                (next, room)
            }
            Ok((Reference::Other { scheme }, _room)) => {
                return Err(format!(
                    "{} redirected to a {scheme} address, which td-web does not open",
                    crate::shown::address(&text, NAMED)
                ))
            }
            Err(why) => {
                return Err(format!(
                    "{} redirected to an address td-web does not take: {why}",
                    crate::shown::address(&text, NAMED)
                ))
            }
        };
        // A form's body, a password's perhaps, is never sent again from
        // `https` to plain `http`.
        if post.is_some() && url.https && !next.https {
            return Err(UNENCRYPTED.into());
        }
        if chosen && post.is_some() && next.origin() != url.origin() {
            return Err("the form's files cannot be redirected to another site".into());
        }
        public = public || !next.same_host(&url);
        // Fetch's redirect-taint: a hop between two origins from one not
        // the form's.
        tainted |= next.origin() != url.origin() && initiator != url.origin();
        if !cookies::same_site(&next, &url) {
            context = Context::CrossSiteNavigation;
        }
        url = crate::address::Held::redirect(&budget, next, fragment.as_ref(), redirect_room)
            .map_err(|_| "no memory for the redirect")?;
    }
}

/// What the service is not asked once a request's deadline has passed.
const LATE: &str = "past the deadline";
/// What a navigation stopped before it was had is.
const STOPPED: &str = "stopped";
/// A blocked hop's notice when there is no memory to name it.
const BLOCKED: &str = "td-web blocked the page by a filter list's rule. Ctrl+Shift+B turns \
blocking off for its site for this session and loads it again.";
/// Why a form a redirect would send from `https` to plain `http` is not.
const UNENCRYPTED: &str =
    "the form was redirected from https to plain http, unencrypted: it is not sent again";

/// Why a subresource was not had.
#[derive(Debug, Eq, PartialEq)]
pub enum Failure {
    /// Its body is past what was asked for.
    Large,
    /// The service refused it, or the fetch failed.
    Fetch,
    /// A hop over `http` for an `https` page: mixed content.
    Mixed,
    /// Past `MAX_REDIRECTS`, or to a `location` td-web does not take.
    Redirect,
    TooLong(crate::address::TooLong),
    /// A hop to this one of another origin, where only the page's own is
    /// taken.
    Away(crate::address::Held<Url>),
    /// Its page stopped, or its deadline passed, before a hop: no more
    /// is asked.
    Stopped,
    /// A hop the page's own policy does not allow, not asked.
    Policy,
    /// A hop a filter list blocks, not asked.
    Blocked,
}

impl From<td_fetch_client::LocationLength> for Failure {
    fn from(length: td_fetch_client::LocationLength) -> Self {
        Self::TooLong(crate::address::TooLong {
            length: td_js_web::address::Length::Bytes(length.bytes),
            limit: length.limit,
            partial: length.partial,
        })
    }
}

pub(super) fn redirect_failure(why: td_url::AddressError) -> Failure {
    match why {
        td_url::AddressError::Length { bytes, max } => td_fetch_client::LocationLength {
            bytes,
            limit: max,
            partial: false,
        }
        .into(),
        _ => Failure::Redirect,
    }
}

fn script_failure(why: td_fetch_client::Error) -> Failure {
    if let td_fetch_client::Error::Refused(reason) = &why {
        if let Some(length) = td_fetch_client::LocationLength::parse(reason) {
            return length.into();
        }
    }
    match outgrown(&why) {
        Some(LARGE) => Failure::Large,
        _ => Failure::Fetch,
    }
}

#[cfg(test)]
fn fixture_failure(why: String) -> Failure {
    match why.as_str() {
        LARGE => Failure::Large,
        _ => Failure::Fetch,
    }
}

/// Fetches `url`, a subresource of a page of `site`, as `ask` says but
/// always `public`, following at most `MAX_REDIRECTS` redirects, any hop
/// to `http` under an `https` page refused before it is asked, and no
/// hop asked once `stopped` is set or `ask`'s deadline has passed
/// (DESIGN.md §10, "Subresources" and "Slots"). While its hops stay on
/// the page's site, each sends `cookies`' cookies for it, `Strict` ones
/// too, and keeps its `set-cookie`s; from the first hop off it, none is
/// sent or kept (DESIGN.md §6, "Cookies"), nor by one `foreign` (a
/// sheet another site's sheet imports, or a picture a foreign sheet
/// names), nor once `stopped` says so. A hop `screen` blocks is not
/// asked (DESIGN.md, "Blocking").
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn subresource(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    site: &Site,
    foreign: bool,
    url: Url,
    ask: Ask,
    stopped: &dyn Fn() -> bool,
) -> Result<Loaded, Failure> {
    subresource_bound(
        screen,
        fetcher,
        cookies,
        site,
        foreign,
        (url, None),
        ask,
        stopped,
        None,
    )
}

/// An origin restriction applies before credentials or network on every hop.
#[allow(clippy::too_many_arguments)]
pub fn subresource_bound(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    site: &Site,
    foreign: bool,
    url: (Url, Option<td_alloc::Charge>),
    ask: Ask,
    stopped: &dyn Fn() -> bool,
    policy: Option<RequestPolicy<'_>>,
) -> Result<Loaded, Failure> {
    subresource_request(
        screen, fetcher, cookies, site, foreign, url, ask, stopped, policy,
    )
    .map(|(reply, _)| reply)
}

/// What a request bound to an origin does at another one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Others {
    /// Asks nothing of it.
    Refused,
    /// Takes its answer without its leave, for what no script can read: a
    /// picture, a style sheet. It is told nothing of the page.
    Taking,
    /// Names the page's origin and takes an answer only as CORS grants it.
    Granting,
}

/// A page's own say on a hop, told whether a redirect led there.
type Judge<'a> = &'a dyn Fn(&Url, bool) -> bool;

#[derive(Clone, Copy)]
pub struct RequestPolicy<'a> {
    origin: &'a str,
    others: Others,
    admits: Option<Judge<'a>>,
    /// An `http` hop is asked over `https`.
    upgrades: bool,
    reject_redirects: bool,
    stream: Option<&'a Cell<Option<td_fetch_client::Download>>>,
    fields: Option<Fields<'a>>,
    crossed: Option<&'a Cell<bool>>,
    opaque: Option<&'a AtomicBool>,
    method: FetchMethod,
    body: Option<Body<'a>>,
}

impl<'a> RequestPolicy<'a> {
    pub fn local(origin: &'a str, reject_redirects: bool) -> Self {
        Self {
            origin,
            others: Others::Refused,
            admits: None,
            upgrades: false,
            reject_redirects,
            stream: None,
            fields: None,
            crossed: None,
            opaque: None,
            method: FetchMethod::Get,
            body: None,
        }
    }

    /// The same request, asked only where `admits` allows.
    pub fn judged(self, admits: Judge<'a>) -> Self {
        Self {
            admits: Some(admits),
            ..self
        }
    }

    /// The same request, each `http` hop asked over `https` if `upgrades`.
    pub fn upgrading(self, upgrades: bool) -> Self {
        Self { upgrades, ..self }
    }

    /// A picture or style sheet of a page with script, from any origin
    /// `admits` allows.
    pub fn passive(origin: &'a str, admits: Judge<'a>) -> Self {
        Self {
            others: Others::Taking,
            ..Self::local(origin, false).judged(admits)
        }
    }

    /// Record even refused redirects. A retry or return to the
    /// original site cannot make this picture observable again.
    pub fn tracking(self, opaque: &'a AtomicBool) -> Self {
        Self {
            opaque: Some(opaque),
            ..self
        }
    }

    fn observe(&self, target: &Url) {
        if let Some(flag) = self.opaque {
            if target.origin() != self.origin {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    /// As `passive`, but another origin must grant the page's: a font, or
    /// a sheet whose link asks for CORS or names a digest.
    pub fn granted(origin: &'a str, admits: Judge<'a>) -> Self {
        Self {
            others: Others::Granting,
            ..Self::passive(origin, admits)
        }
    }

    pub fn pinned_classic(origin: &'a str) -> Self {
        Self {
            others: Others::Granting,
            ..Self::local(origin, true)
        }
    }

    pub fn script(
        origin: &'a str,
        request: &'a td_js_web::FetchRequest,
        stream: &'a Cell<Option<td_fetch_client::Download>>,
        crossed: &'a Cell<bool>,
    ) -> Option<Self> {
        let body = match &request.body {
            Some(_) if matches!(request.method, FetchMethod::Get | FetchMethod::Head) => {
                return None
            }
            Some(body) => {
                let bytes = body.as_bytes();
                let media = body.content_type().unwrap_or("");
                if bytes.len() > crate::submit::MAX_FORM_BODY
                    || media.len() > 2048
                    || !media.bytes().all(|b| (0x20..=0x7e).contains(&b))
                    || media.trim_matches(' ') != media
                {
                    return None;
                }
                Some(Body {
                    bytes,
                    files: None,
                    media,
                })
            }
            None => None,
        };
        Some(Self {
            origin,
            others: if request.same_origin_only {
                Others::Refused
            } else {
                Others::Granting
            },
            admits: None,
            upgrades: request.upgrades,
            reject_redirects: request.reject_redirects,
            stream: (request.allow_stream && request.method == FetchMethod::Get).then_some(stream),
            fields: Some(Fields::new(&request.headers)?),
            crossed: Some(crossed),
            opaque: None,
            method: request.method,
            body,
        })
    }

    fn simple_method(&self) -> bool {
        matches!(
            self.method,
            FetchMethod::Get | FetchMethod::Head | FetchMethod::Post
        )
    }

    fn redirect(&mut self, status: u16, changed_origin: bool) {
        let dropped_body = (matches!(status, 301 | 302) && self.method == FetchMethod::Post)
            || (status == 303 && !matches!(self.method, FetchMethod::Get | FetchMethod::Head));
        if let Some(f) = &mut self.fields {
            f.redirect(changed_origin, dropped_body);
        }
        if dropped_body {
            self.method = FetchMethod::Get;
            self.body = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight(
        &self,
        fields: &[(&str, &str)],
        fetcher: &dyn Fetcher,
        url: &str,
        ask: Ask,
        origin: &str,
        stopped: &dyn Fn() -> bool,
        reply: &mut Reply,
    ) -> Result<(), Failure> {
        let names = self
            .fields
            .map(|custom| custom.requested(fields))
            .transpose()?;
        let names = names.as_deref().unwrap_or("");
        if self.simple_method() && names.is_empty() {
            return Ok(());
        }
        fetcher
            .script(
                url,
                Ask {
                    limit: ask.limit.min(64 << 10),
                    ..ask
                },
                "",
                origin,
                ScriptHop::Preflight {
                    method: self.method,
                    names,
                },
                reply,
            )
            // What is too large is the preflight's answer, not what is asked for.
            .map_err(|why| match why {
                Failure::Large => Failure::Fetch,
                why => why,
            })?;
        if stopped() || ask.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(Failure::Stopped);
        }
        if !(200..=299).contains(&reply.status)
            || !grants_origin(reply, origin)
            || !grant_list(
                reply,
                "access-control-allow-methods",
                !self.simple_method(),
                |s| s == "*" || s == verb(self.method),
            )
            || !headers::allowed(reply, names)
        {
            return Err(Failure::Fetch);
        }
        reply.headers.clear();
        reply.location_room = None;
        reply.header_room = None;
        reply.body.clear();
        reply.status = 0;
        Ok(())
    }
}

// Parse every occurrence, including list members after a match. The
// browser caps credentials at same-origin, so wildcard grants apply.
fn grant_list(reply: &Reply, name: &str, required: bool, matches: impl Fn(&str) -> bool) -> bool {
    let mut found = !required;
    for (_, value) in reply
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        for token in value.split(',') {
            let token = token.trim_matches([' ', '\t']);
            if !headers::token(token) {
                return false;
            }
            found |= matches(token);
        }
    }
    found
}

/// Whether `cross-origin-resource-policy` keeps `reply` from a page of
/// another origin (Fetch §3.7). A redirect is held to it too (§4.4). A
/// value that does not read keeps nothing, nor do two fields.
fn withheld(reply: &Reply, same_origin: bool, same_site: bool) -> bool {
    let mut fields = reply
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cross-origin-resource-policy"))
        .map(|(_, value)| value.as_str());
    match (fields.next(), fields.next()) {
        (Some("same-origin"), None) => !same_origin,
        (Some("same-site"), None) => !same_origin && !same_site,
        _ => false,
    }
}

fn grants_origin(reply: &Reply, origin: &str) -> bool {
    let mut fields = reply
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("access-control-allow-origin"));
    let Some((_, value)) = fields.next() else {
        return false;
    };
    let value = value.trim_matches([' ', '\t']);
    fields.next().is_none() && (value == "*" || value == origin)
}

/// `url` as a request under `bound` asks it.
fn asked(bound: &Option<RequestPolicy<'_>>, url: Url) -> Url {
    if bound.is_some_and(|b| b.upgrades) {
        url.upgraded()
    } else {
        url
    }
}

/// A subresource and whether reaching it followed any redirect.
#[allow(clippy::too_many_arguments)]
pub fn subresource_request(
    screen: &Screen<'_>,
    fetcher: &dyn Fetcher,
    cookies: &Cookies,
    site: &Site,
    foreign: bool,
    (url, room): (Url, Option<td_alloc::Charge>),
    ask: Ask,
    stopped: &dyn Fn() -> bool,
    mut bound: Option<RequestPolicy<'_>>,
) -> Result<(Loaded, bool), Failure> {
    let ask = Ask {
        public: true,
        ..ask
    };
    let budget = fetcher.address_budget().map_err(|_| Failure::Fetch)?;
    let mut url = crate::address::Held::redirect(&budget, asked(&bound, url), None, room)
        .map_err(|_| Failure::Fetch)?;
    if let Some(b) = &bound {
        b.observe(&url);
    }
    let mut on_site =
        !foreign && site.holds(&url) && bound.is_none_or(|b| url.origin() == b.origin);
    let mut crossed = false;
    // Taken only for a request of the page's site; refused past
    // `cookies::FETCHES` at once, no cookie is sent.
    let mut header = on_site.then(|| cookies.header_buffer().ok()).flatten();
    for hops in 0..=MAX_REDIRECTS {
        let late = ask
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if late || stopped() {
            return Err(Failure::Stopped);
        }
        check_address(&url, None).map_err(redirect_failure)?;
        let cross = crossed || bound.is_some_and(|b| url.origin() != b.origin);
        let granted = cross && bound.is_some_and(|b| b.others == Others::Granting);
        if cross && bound.is_none_or(|b| b.others == Others::Refused) {
            return Err(Failure::Away(url));
        }
        if site.https() && !url.https {
            return Err(Failure::Mixed);
        }
        if let Some(admits) = bound.and_then(|b| b.admits) {
            if !admits(&url, hops > 0) {
                return Err(Failure::Policy);
            }
        }
        if screen.blocks(&url).is_some() {
            return Err(Failure::Blocked);
        }
        on_site = on_site && !cross && site.holds(&url);
        let cookie = match header.as_mut().filter(|_| on_site) {
            Some(out) => {
                cookies.header(&url, Context::SameSite, out);
                out.as_str()
            }
            None => "",
        };
        if bound.is_some() && stopped() {
            return Err(Failure::Stopped);
        }
        let origin = if crossed {
            "null"
        } else {
            bound.map_or("", |b| b.origin)
        };
        let target = blocking::page_text(&url, &budget).map_err(|_| Failure::Fetch)?;
        let mut download = None;
        let head = match bound.and_then(|b| b.fields) {
            Some(fields) => fields.prepare(bound.and_then(|b| b.body).map_or("", |b| b.media))?,
            None => Head::default(),
        };
        let fields = head.get()?;
        let reply = if let Some(b) = bound.filter(|b| {
            granted || b.method != FetchMethod::Get || (!fields.is_empty() && b.stream.is_none())
        }) {
            let mut reply = Reply::default();
            if granted {
                b.preflight(fields, fetcher, &target, ask, origin, stopped, &mut reply)?;
            }
            let result = fetcher.script(
                &target,
                ask,
                cookie,
                if !granted && b.method == FetchMethod::Get {
                    ""
                } else {
                    origin
                },
                ScriptHop::Request {
                    fields,
                    method: b.method,
                    body: b.body,
                },
                &mut reply,
            );
            if !matches!(b.method, FetchMethod::Get | FetchMethod::Head) {
                cookies.invalidate_documents();
            }
            result?;
            reply
        } else if bound.is_some_and(|b| b.stream.is_some()) {
            let mut reply = Reply::default();
            download = fetcher.live_get(&target, ask, cookie, fields, stopped, &mut reply)?;
            reply
        } else {
            fetcher.resource_get(&target, ask, cookie)?
        };
        if bound.is_some_and(|b| b.method == FetchMethod::Head) && !reply.body.is_empty() {
            return Err(Failure::Fetch);
        }
        if bound.is_some() && (stopped() || ask.deadline.is_some_and(|end| Instant::now() >= end)) {
            return Err(Failure::Stopped);
        }
        if granted && !grants_origin(&reply, origin) {
            return Err(Failure::Fetch);
        }
        if cross
            && !granted
            && bound.is_some_and(|b| withheld(&reply, url.origin() == b.origin, site.holds(&url)))
        {
            return Err(Failure::Fetch);
        }
        if bound.is_some()
            && REDIRECTS.contains(&reply.status)
            && reply
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("location"))
                .nth(1)
                .is_some()
        {
            return Err(Failure::Redirect);
        }
        if on_site && !stopped() {
            cookies.keep(&url, &reply.headers);
        }
        // Fetch §4.4 checks error mode by status. Only follow mode
        // reaches the missing-Location rule of HTTP-redirect fetch.
        if bound.is_some_and(|b| b.reject_redirects) && REDIRECTS.contains(&reply.status) {
            return Err(Failure::Redirect);
        }
        let location = match reply.header("location") {
            Some(location) if REDIRECTS.contains(&reply.status) => location,
            _ => {
                if let Some(flag) = bound.and_then(|b| b.crossed) {
                    flag.set(cross);
                }
                if let Some(stream) = bound.and_then(|b| b.stream) {
                    stream.set(download);
                }
                return Ok((
                    Loaded {
                        url,
                        fragment: None,
                        inherit_fragment: false,
                        reply,
                        off_site: !on_site,
                        posted: None,
                        resume: None,
                    },
                    hops > 0,
                ));
            }
        };
        crossed = cross;
        let _location = reply
            .redirect_room(&budget, location.len())
            .map_err(|_| Failure::Fetch)?;
        let (Reference::Fetch { url: next, .. }, redirect_room) =
            crate::address::resolve(&budget, &url, location)
                .map_err(redirect_failure)?
                .into_charged()
        else {
            return Err(Failure::Redirect);
        };
        let next = asked(&bound, next);
        if let Some(b) = &mut bound {
            b.observe(&next);
            b.redirect(reply.status, url.origin() != next.origin());
        }
        url = crate::address::Held::redirect(&budget, next, None, redirect_room)
            .map_err(|_| Failure::Fetch)?;
    }
    Err(Failure::Redirect)
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    #[test]
    fn script_redirect_refusals_keep_only_the_counts() {
        for qualifier in ["", "at least "] {
            let reason = format!("redirect address is {qualifier}9000 bytes, limit 8192 bytes");
            let notice = crate::address::TooLong {
                length: td_js_web::address::Length::Bytes(9000),
                limit: 8192,
                partial: !qualifier.is_empty(),
            };
            assert_eq!(
                script_failure(td_fetch_client::Error::Refused(reason)),
                Failure::TooLong(notice)
            );
            let scripts = crate::left_out::Scripts::default();
            scripts.long_address(notice);
            let status = scripts.status().unwrap().to_string();
            assert!(
                status.contains(&format!("{qualifier}9000 bytes, limit 8192 bytes")),
                "{status}"
            );
        }
        assert_eq!(
            script_failure(td_fetch_client::Error::Refused(
                "redirect address is 9000 bytes, limit 8192 bytes?private".into()
            )),
            Failure::Fetch
        );
    }

    impl Clone for Reply {
        fn clone(&self) -> Self {
            assert!(self.location_room.is_none());
            assert!(self.header_room.is_none());
            Self {
                status: self.status,
                headers: self.headers.clone(),
                body: self.body.clone(),
                location_room: None,
                header_room: None,
            }
        }
    }

    #[test]
    fn navigation_recognises_service_deadlines_and_missing_replies() {
        use td_fetch_client::Error;
        let budget = td_alloc::Budget::new(4096).unwrap();
        for why in [
            "timed out: connecting",
            "example.org: timed out: the name lookup",
            "example.org: timed out: the TLS handshake",
        ] {
            assert_eq!(service_error(&budget, Error::Transport(why.into())), why);
        }
        for why in [
            "timed out: reading the body",
            "example.org: timed out: reading",
            "the origin sent nothing for 120s",
        ] {
            assert_eq!(service_error(&budget, Error::Transport(why.into())), SLOW);
        }
        assert_eq!(
            service_error(&budget, Error::Refused("response over 8192 bytes".into())),
            LARGE
        );
        assert_eq!(
            service_error(&budget, Error::Io(String::new())),
            "incomplete response from the fetch service"
        );
    }

    /// Answers from a table, recording each request and what it asked.
    #[derive(Default)]
    pub struct Table {
        pub answers: Vec<(String, Reply)>,
        pub refused_redirect: Option<&'static str>,
        /// Replies as long as this in place of their bytes' own length.
        pub claimed: Vec<(String, u64)>,
        pub asked: Mutex<Vec<(String, Ask)>>,
        /// Each request's URL and the `cookie` header it sent, empty for
        /// none.
        pub cookies: Mutex<Vec<(String, String)>>,
        /// Each POST's URL and body, in order.
        pub posts: Mutex<Vec<(String, Vec<u8>)>>,
        /// Each POST's content type, in order.
        pub posted_types: Mutex<Vec<String>>,
        pub origins: Mutex<Vec<String>>,
        /// Each POST's `origin` header, in order.
        pub post_origins: Mutex<Vec<String>>,
        pub preflights: Mutex<Vec<(String, FetchMethod, bool)>>,
        pub requested: Mutex<Vec<String>>,
        pub sent_fields: Mutex<Vec<(String, String, String)>>,
        pub methods: Mutex<Vec<FetchMethod>>,
    }

    /// A form's POST puts its document's origin on the wire, the cookie
    /// last so that an empty one is left off.
    #[test]
    fn a_form_post_sends_its_origin() {
        let all = form_headers(
            "text/html",
            "https://example.org",
            "application/x-www-form-urlencoded",
            "a=1",
        );
        assert_eq!(
            all,
            [
                ("accept", "text/html"),
                ("user-agent", USER_AGENT),
                ("origin", "https://example.org"),
                ("content-type", "application/x-www-form-urlencoded"),
                ("cookie", "a=1"),
            ]
        );
    }

    #[test]
    fn origin_bearing_get_and_post_send_only_present_fields() {
        for media in ["", "text/plain"] {
            for cookie in ["", "x=y"] {
                let fields = [("content-type", media)];
                let all = Head::request(
                    "*/*",
                    "https://example.org",
                    cookie,
                    if media.is_empty() { &[] } else { &fields },
                )
                .ok()
                .unwrap();
                let headers = all.get().ok().unwrap();
                assert_eq!(
                    &headers[..3],
                    &[
                        ("accept", "*/*"),
                        ("user-agent", USER_AGENT),
                        ("origin", "https://example.org")
                    ]
                );
                assert_eq!(
                    headers.contains(&("content-type", media)),
                    !media.is_empty()
                );
                assert_eq!(headers.contains(&("cookie", cookie)), !cookie.is_empty());
                assert!(headers.iter().all(|(_, v)| !v.is_empty()));
            }
        }
    }
    /// Runs one fetch and observes its thread. The last sender drops when
    /// the detached worker releases the fetcher after posting its answer.
    pub fn observe_worker(status: u16, launch: impl FnOnce(&Shared)) -> std::thread::Thread {
        use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
        use std::thread::{self, Thread};
        use std::time::Duration;

        struct Probe(u16, Sender<Thread>);
        impl Fetcher for Probe {
            fn get(&self, _: &str, _: Ask, _: &str) -> Result<Reply, String> {
                self.1.send(thread::current()).unwrap();
                Ok(Reply {
                    status: self.0,
                    ..Reply::default()
                })
            }
        }
        let (sender, calls) = channel();
        let fetcher: Shared = Arc::new(Probe(status, sender));
        launch(&fetcher);
        drop(fetcher);
        let wait = Duration::from_secs(20);
        let worker = calls.recv_timeout(wait).unwrap();
        assert!(matches!(
            calls.recv_timeout(wait),
            Err(RecvTimeoutError::Disconnected)
        ));
        worker
    }

    /// A navigation never stopped.
    pub fn going() -> bool {
        false
    }

    /// An empty jar.
    pub fn jar() -> cookies::Shared {
        Cookies::for_window(usize::MAX, usize::MAX).unwrap()
    }

    impl Table {
        /// The `cookie` header each request sent, in order.
        pub fn sent(&self) -> Vec<(String, String)> {
            self.cookies.lock().unwrap().clone()
        }

        pub fn reply(
            mut self,
            url: &str,
            status: u16,
            headers: &[(&str, &str)],
            body: &[u8],
        ) -> Self {
            self.answers.push((
                url.into(),
                Reply {
                    status,
                    headers: headers
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.to_string()))
                        .collect(),
                    body: body.to_vec(),
                    ..Reply::default()
                },
            ));
            self
        }

        pub fn claiming(mut self, url: &str, len: u64) -> Self {
            self.claimed.push((url.into(), len));
            self
        }

        pub fn page(self, url: &str, content_type: &str, body: &str) -> Self {
            self.reply(url, 200, &[("content-type", content_type)], body.as_bytes())
        }

        pub fn redirect(self, url: &str, location: &str) -> Self {
            self.reply(url, 302, &[("location", location)], b"")
        }

        pub fn picture(self, url: &str, body: &[u8]) -> Self {
            self.reply(url, 200, &[("content-type", "image/png")], body)
        }

        pub fn sheet(self, url: &str, body: &str) -> Self {
            self.page(url, "text/css", body)
        }

        pub fn reach(&self) -> Vec<(String, bool)> {
            let asked = self.asked.lock().unwrap();
            asked
                .iter()
                .map(|(url, ask)| (url.clone(), ask.public))
                .collect()
        }

        /// The URLs asked, in order.
        pub fn urls(&self) -> Vec<String> {
            self.reach().into_iter().map(|(url, _)| url).collect()
        }
    }

    /// A corpus captured to scratch for the host measurements (DESIGN.md,
    /// "Measuring and checking"), never committed: `pages.tsv` names each page and
    /// its URL; `sub.tsv` each answer captured, a URL, its status, type,
    /// location, file under `sub/` and the seconds it took.
    pub struct Corpus {
        pub pages: Vec<(String, String)>,
        pub table: Table,
        /// Each answer's seconds, which a replay sleeps.
        pub seconds: Vec<(String, f64)>,
        pub replay: bool,
    }

    impl Corpus {
        pub fn read(dir: &std::path::Path) -> Option<Self> {
            let pages = std::fs::read_to_string(dir.join("pages.tsv")).ok()?;
            let pages = pages
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(name, url)| (name.to_string(), url.to_string()))
                .collect();
            let mut table = Table::default();
            let mut seconds = Vec::new();
            let index = std::fs::read_to_string(dir.join("sub.tsv")).unwrap_or_default();
            for line in index.lines() {
                let fields: Vec<&str> = line.split('\t').collect();
                let [url, status, kind, location, file, took] = fields[..] else {
                    continue;
                };
                let status: u16 = status.parse().unwrap_or(0);
                if status == 0 {
                    continue;
                }
                let body = std::fs::read(dir.join("sub").join(file)).unwrap_or_default();
                let mut headers = vec![("content-type", kind)];
                if !location.is_empty() {
                    headers.push(("location", location));
                }
                table = table.reply(url, status, &headers, &body);
                seconds.push((url.to_string(), took.parse().unwrap_or(0.0)));
            }
            Some(Self {
                pages,
                table,
                seconds,
                replay: std::env::var_os("TD_WEB_REPLAY").is_some(),
            })
        }

        /// Writes the URLs asked for and not captured to `missing.txt`,
        /// for the capture to fetch.
        pub fn missing(&self, dir: &std::path::Path) -> usize {
            let mut missing: Vec<String> = self
                .table
                .urls()
                .into_iter()
                .filter(|url| !self.table.answers.iter().any(|(known, _)| known == url))
                .collect();
            missing.sort();
            missing.dedup();
            std::fs::write(dir.join("missing.txt"), missing.join("\n")).unwrap();
            missing.len()
        }
    }

    impl Fetcher for Corpus {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            if self.replay {
                if let Some((_, took)) = self.seconds.iter().find(|(known, _)| known == url) {
                    std::thread::sleep(std::time::Duration::from_secs_f64(*took));
                }
            }
            self.table.get(url, ask, cookie)
        }
    }

    impl Fetcher for Table {
        fn script(
            &self,
            url: &str,
            ask: Ask,
            cookie: &str,
            origin: &str,
            hop: ScriptHop<'_>,
            storage: &mut Reply,
        ) -> Result<(), Failure> {
            if self.refused_redirect == Some(url) {
                return self.resource_get(url, ask, cookie).map(|_| ());
            }
            self.origins.lock().unwrap().push(origin.into());
            *storage = match hop {
                ScriptHop::Preflight { method, names } => {
                    self.requested.lock().unwrap().push(names.into());
                    let media = names.split(',').any(|k| k == "content-type");
                    assert!(cookie.is_empty());
                    assert!(ask.public && ask.deadline.is_some() && ask.limit <= 64 << 10);
                    self.preflights
                        .lock()
                        .unwrap()
                        .push((url.into(), method, media));
                    self.asked.lock().unwrap().push((url.into(), ask));
                    self.cookies
                        .lock()
                        .unwrap()
                        .push((url.into(), cookie.into()));
                    let key = format!("OPTIONS {url}");
                    self.answers
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, r)| r.clone())
                        .ok_or_else(|| format!("no preflight for {url}"))
                }
                ScriptHop::Request {
                    method,
                    body,
                    fields,
                } => {
                    for &(k, v) in fields {
                        self.sent_fields
                            .lock()
                            .unwrap()
                            .push((url.into(), k.into(), v.into()));
                    }
                    self.methods.lock().unwrap().push(method);
                    match body {
                        Some(body) => self.post(url, ask, cookie, origin, body),
                        None => self.get(url, ask, cookie),
                    }
                }
            }
            .map_err(fixture_failure)?;
            Ok(())
        }
        fn resource_get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, Failure> {
            if self.refused_redirect == Some(url) {
                self.asked.lock().unwrap().push((url.into(), ask));
                let length = td_fetch_client::LocationLength {
                    bytes: 65537,
                    limit: 65536,
                    partial: false,
                };
                return Err(script_failure(td_fetch_client::Error::Refused(
                    length.to_string(),
                )));
            }
            self.get(url, ask, cookie).map_err(fixture_failure)
        }
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            self.asked.lock().unwrap().push((url.into(), ask));
            self.cookies
                .lock()
                .unwrap()
                .push((url.into(), cookie.into()));
            let reply = self
                .answers
                .iter()
                .find(|(known, _)| known == url)
                .map(|(_, reply)| reply.clone())
                .ok_or_else(|| format!("no route to {url}"))?;
            // The service refuses a body past the request's limit.
            let claimed = self.claimed.iter().find(|(known, _)| known == url);
            if claimed.map_or(reply.body.len() as u64, |(_, len)| *len) > ask.limit {
                return Err(LARGE.into());
            }
            Ok(reply)
        }

        /// A POST: kept with its body, answered by the reply for
        /// `POST url` where one is given, else as a GET of `url` is.
        fn post(
            &self,
            url: &str,
            ask: Ask,
            cookie: &str,
            origin: &str,
            body: Body<'_>,
        ) -> Result<Reply, String> {
            self.post_origins.lock().unwrap().push(origin.into());
            self.posts
                .lock()
                .unwrap()
                .push((url.into(), body.bytes.into()));
            self.posted_types.lock().unwrap().push(body.media.into());
            let posted = format!("POST {url}");
            match self.answers.iter().find(|(known, _)| *known == posted) {
                Some((_, reply)) => {
                    self.asked.lock().unwrap().push((url.into(), ask));
                    self.cookies
                        .lock()
                        .unwrap()
                        .push((url.into(), cookie.into()));
                    Ok(reply.clone())
                }
                None => self.get(url, ask, cookie),
            }
        }
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    /// A body past the workers' allowance is charged, marked as a download
    /// or not; past what is held, or without room, it is refused as large.
    #[test]
    fn a_large_body_is_charged_up_to_what_is_held() {
        let max = MAX_HELD as usize;
        let budget = td_alloc::Budget::new(max + td_alloc::Budget::metadata_bytes()).unwrap();
        let mut nav = Navigation::new(&budget);
        assert_eq!(nav.admit(max + 1, MAX_HELD), Err(LARGE));
        let other = budget.charge(1).unwrap();
        assert_eq!(nav.admit(max, MAX_HELD), Err(LARGE));
        drop(other);
        nav.admit(max, MAX_HELD).unwrap();
        assert_eq!(budget.used(), budget.limit());
        drop(nav);
        assert_eq!(budget.used(), td_alloc::Budget::metadata_bytes());
    }

    /// An upload's answer comes in frames of any size, its length unsaid:
    /// its room never passes the uncharged allowance without a charge, and
    /// one a little past it needs a little more.
    #[test]
    fn an_answer_in_frames_is_charged_for_the_room_it_takes() {
        let small = MAX_DOCUMENT as usize;
        for frame in [10_000, 65_536] {
            let most = small + HELD_STEP + 2 * frame;
            let budget = td_alloc::Budget::new(most + td_alloc::Budget::metadata_bytes()).unwrap();
            let mut nav = Navigation::new(&budget);
            let mut body = Vec::new();
            let read = vec![b'x'; frame];
            while body.len() <= small {
                nav.hold(&mut body, &read).unwrap();
                let charged = nav.charge.as_ref().map_or(0, td_alloc::Charge::bytes);
                assert!(
                    body.capacity() <= small.max(charged),
                    "{} held, {charged} charged",
                    body.capacity()
                );
            }
            let prefix = body.len();
            let bytes = nav.charge.as_ref().unwrap().bytes();
            assert!(!nav.pdf_room(&mut body));
            assert_eq!(body.len(), prefix);
            assert_eq!(nav.charge.as_ref().unwrap().bytes(), bytes);
            let refused = loop {
                if let Err(why) = nav.hold(&mut body, &read) {
                    break why;
                }
            };
            assert_eq!(refused, LARGE);
            assert!(body.len() > small && body.capacity() <= most);
        }
    }

    #[test]
    fn automatic_refresh_keeps_public_reach_and_refuses_redirects() {
        let at = "https://example.org/log";
        let table = Table::default().redirect(at, "/next");
        let first = Resent {
            forms: None,
            context: Context::CrossSiteNavigation,
            public: true,
            tainted: false,
        };
        assert!(refresh(
            &Screen::NONE,
            &table,
            &jar(),
            url(at),
            first,
            &going,
            &mut Navigation::new(&td_alloc::Budget::new(1 << 20).unwrap())
        )
        .is_err());
        assert_eq!(table.reach(), [(at.to_owned(), true)]);
    }

    #[test]
    fn a_redirect_is_followed_and_the_document_keeps_the_url_that_answered() {
        let table = Table::default()
            .redirect("http://192.0.2.1/", "https://192.0.2.1/setup/#top")
            .redirect("https://192.0.2.1/setup/", "index.html")
            .page("https://192.0.2.1/setup/index.html", "text/html", "<p>hi");
        let loaded = navigate(
            &Screen::NONE,
            &table,
            &jar(),
            url("http://192.0.2.1/"),
            Context::SameSite,
            &going,
            None,
        )
        .unwrap();
        assert_eq!(loaded.url.text(), "https://192.0.2.1/setup/index.html");
        assert_eq!(loaded.reply.body, b"<p>hi");
        assert_eq!(
            loaded.fragment.as_deref(),
            Some("top"),
            "kept past a hop naming none"
        );
        // The same host keeps its reach, whatever the scheme.
        assert!(table.reach().iter().all(|(_, public)| !public));
    }

    #[test]
    fn a_hop_to_another_host_and_every_one_after_it_is_public() {
        let table = Table::default()
            .redirect("https://example.org/", "https://other.example/a")
            .redirect("https://other.example/a", "https://example.org/b")
            .page("https://example.org/b", "text/plain", "x");
        navigate(
            &Screen::NONE,
            &table,
            &jar(),
            url("https://example.org/"),
            Context::SameSite,
            &going,
            None,
        )
        .unwrap();
        let reach: Vec<bool> = table.reach().iter().map(|(_, public)| *public).collect();
        assert_eq!(reach, [false, true, true]);
    }

    #[test]
    fn navigation_follows_twenty_redirects_and_never_requests_the_next_target() {
        for (start, follows) in [(1, true), (0, false)] {
            let mut table = Table::default().page("https://example.org/21", "text/plain", "done");
            for n in start..21 {
                table = table.redirect(&format!("https://example.org/{n}"), &format!("/{}", n + 1));
            }
            let result = navigate(
                &Screen::NONE,
                &table,
                &jar(),
                url(&format!("https://example.org/{start}")),
                Context::SameSite,
                &going,
                None,
            );
            if follows {
                assert_eq!(result.unwrap().url.text(), "https://example.org/21");
            } else {
                let err = result.unwrap_err();
                assert!(err.contains("more than 20"), "{err}");
            }
            assert_eq!(table.urls().len(), 21);
        }
    }

    #[test]
    fn a_redirect_to_a_foreign_scheme_is_an_error() {
        let table = Table::default().redirect("https://example.org/", "mailto:a@example.org");
        let err = navigate(
            &Screen::NONE,
            &table,
            &jar(),
            url("https://example.org/"),
            Context::SameSite,
            &going,
            None,
        )
        .unwrap_err();
        assert!(err.contains("mailto"), "{err}");
    }

    #[test]
    fn only_a_redirect_status_is_followed() {
        for status in [300, 304, 399] {
            let table = Table::default().reply(
                "https://example.org/",
                status,
                &[("location", "/elsewhere")],
                b"",
            );
            let loaded = navigate(
                &Screen::NONE,
                &table,
                &jar(),
                url("https://example.org/"),
                Context::SameSite,
                &going,
                None,
            )
            .unwrap();
            assert_eq!(loaded.reply.status, status);
            assert_eq!(table.reach().len(), 1);
        }
    }

    /// `lines` kept in `jar` as `at`'s answer set them.
    fn keep(jar: &Cookies, at: &str, lines: &[&str]) {
        let headers: Vec<(String, String)> = lines
            .iter()
            .map(|line| ("set-cookie".to_string(), line.to_string()))
            .collect();
        jar.keep(&url(at), &headers);
    }

    #[test]
    fn superseded_post_still_invalidates_documents_on_return() {
        struct Late<'a>(&'a Cookies, u64, AtomicBool);
        impl Fetcher for Late<'_> {
            fn get(&self, _: &str, _: Ask, _: &str) -> Result<Reply, String> {
                Err("unexpected GET".into())
            }
            fn post(
                &self,
                _: &str,
                _: Ask,
                _: &str,
                _: &str,
                _: Body<'_>,
            ) -> Result<Reply, String> {
                assert_eq!(self.0.cache_epoch(), self.1);
                self.2.store(true, Ordering::SeqCst);
                Ok(Reply::default())
            }
        }
        let jar = jar();
        let before = jar.cache_epoch();
        let table = Late(&jar, before, AtomicBool::new(false));
        let loaded = navigate(
            &Screen::NONE,
            &table,
            &jar,
            url("https://a.example/change"),
            Context::SameSite,
            &|| table.2.load(Ordering::SeqCst),
            Some(Post {
                chosen: false,
                body: b"x",
                files: None,
                media: "text/plain",
                public: false,
                origin: "https://a.example",
                tainted: false,
            }),
        );
        assert_eq!(loaded.err().as_deref(), Some(STOPPED));
        assert_ne!(jar.cache_epoch(), before);
    }

    /// A form's POST names its document's origin at every hop until a
    /// redirect between two origins, from one not the document's, taints
    /// it, and to plain `http` from an `https` document: `null` then, as
    /// Fetch serializes a request's origin.
    #[test]
    fn a_post_names_its_documents_origin_until_tainted() {
        let table = Table::default()
            .reply(
                "POST https://a.example/out",
                307,
                &[("location", "https://b.example/hop")],
                b"",
            )
            .reply(
                "POST https://b.example/hop",
                307,
                &[("location", "https://c.example/end")],
                b"",
            )
            .reply(
                "POST https://c.example/end",
                200,
                &[("content-type", "text/html")],
                b"<p>end",
            )
            .reply(
                "POST http://d.example/plain",
                200,
                &[("content-type", "text/html")],
                b"<p>plain",
            );
        let jar = jar();
        for (at, origin) in [
            ("https://a.example/out", "https://a.example"),
            ("https://b.example/hop", "https://a.example"),
            ("http://d.example/plain", "https://a.example"),
            ("http://d.example/plain", "http://a.example:8080"),
        ] {
            navigate(
                &Screen::NONE,
                &table,
                &jar,
                url(at),
                Context::SameSite,
                &going,
                Some(Post {
                    chosen: false,
                    body: b"q=1",
                    files: None,
                    media: "application/x-www-form-urlencoded",
                    public: false,
                    origin,
                    tainted: false,
                }),
            )
            .unwrap();
        }
        assert_eq!(
            table.post_origins.lock().unwrap().as_slice(),
            [
                // From its own origin to b untainted; from b, not the
                // document's, to c tainted.
                "https://a.example",
                "https://a.example",
                "null",
                // A cross-origin form names its document; b to c taints.
                "https://a.example",
                "null",
                // To plain http from https; from http, its own.
                "null",
                "http://a.example:8080",
            ]
        );
        // How the answer went keeps the taint, and sent again with it the
        // POST names `null` though its own hop is untainted.
        let post = |tainted| {
            Some(Post {
                chosen: false,
                body: b"q=1",
                files: None,
                media: "application/x-www-form-urlencoded",
                public: false,
                origin: "https://a.example",
                tainted,
            })
        };
        let go = |at: &str, tainted| {
            navigate(
                &Screen::NONE,
                &table,
                &jar,
                url(at),
                Context::SameSite,
                &going,
                post(tainted),
            )
            .unwrap()
        };
        let loaded = go("https://b.example/hop", false);
        assert_eq!(loaded.url.text(), "https://c.example/end");
        assert!(loaded.posted.is_some_and(|p| p.tainted));
        go("https://c.example/end", true);
        assert_eq!(
            table.post_origins.lock().unwrap()[7..],
            ["https://a.example", "null", "null"]
        );
    }

    /// A form's POST: its body sent; a `303`, `301` or `302` answering it
    /// followed as a GET with no body, the answer no POST's; a `307` or
    /// `308` sending the body again, to another host asked `public`, the
    /// answer a POST's with how it went; a cross-site POST, and one a
    /// `307` takes to another site, sending only `SameSite=None` cookies,
    /// the GET a `303` makes of it as a cross-site navigation does; and
    /// a `307` from `https` to plain `http` refused.
    #[test]
    fn a_post_is_sent_and_its_redirects_followed_as_fetch_says() {
        let post = |body: &'static [u8]| {
            Some(Post {
                chosen: false,
                body,
                files: None,
                media: "application/x-www-form-urlencoded",
                public: false,
                origin: "https://a.example",
                tainted: false,
            })
        };
        let mut table = Table::default()
            .page("https://a.example/done", "text/html", "<p>done")
            .reply(
                "POST https://a.example/keep",
                307,
                &[("location", "https://b.example/keep")],
                b"",
            )
            .reply(
                "POST https://b.example/keep",
                200,
                &[("content-type", "text/html")],
                b"<p>kept",
            )
            .reply(
                "POST https://a.example/same",
                308,
                &[("location", "/kept")],
                b"",
            )
            .reply(
                "POST https://a.example/kept",
                200,
                &[("content-type", "text/html")],
                b"<p>kept",
            )
            .reply(
                "POST https://b.example/away",
                303,
                &[("location", "/after")],
                b"",
            )
            .page("https://b.example/after", "text/html", "<p>after")
            .reply(
                "POST https://a.example/down",
                307,
                &[("location", "http://a.example/plain")],
                b"",
            );
        for status in [301u16, 302, 303] {
            let at = format!("POST https://a.example/in{status}");
            table = table.reply(&at, status, &[("location", "/done")], b"");
        }
        let jar = jar();
        let go = |at: &str, context, body| {
            navigate(
                &Screen::NONE,
                &table,
                &jar,
                url(at),
                context,
                &going,
                post(body),
            )
        };
        for status in [301u16, 302, 303] {
            let loaded = go(
                &format!("https://a.example/in{status}"),
                Context::SameSite,
                b"q=1",
            )
            .unwrap();
            assert_eq!(loaded.url.text(), "https://a.example/done", "{status}");
            assert_eq!(loaded.posted, None, "{status} made it a GET");
        }
        assert_eq!(
            table.posts.lock().unwrap().len(),
            3,
            "the GETs sent no body"
        );
        let before = jar.cache_epoch();
        let loaded = go("https://a.example/keep", Context::SameSite, b"q=2").unwrap();
        assert_eq!(jar.cache_epoch(), before + 2, "both POST completions");
        assert_eq!(loaded.url.text(), "https://b.example/keep");
        assert_eq!(
            loaded.posted,
            Some(Resent {
                forms: None,
                context: Context::CrossSiteNavigation,
                public: true,
                tainted: false,
            }),
            "a 307 sent it again, to another site and host"
        );
        assert_eq!(
            table.posts.lock().unwrap()[3..],
            [
                ("https://a.example/keep".to_string(), b"q=2".to_vec()),
                ("https://b.example/keep".to_string(), b"q=2".to_vec()),
            ]
        );
        assert_eq!(
            table.reach().last(),
            Some(&("https://b.example/keep".into(), true))
        );
        let loaded = go("https://a.example/same", Context::SameSite, b"q=3").unwrap();
        assert_eq!(
            loaded.posted,
            Some(Resent {
                forms: None,
                context: Context::SameSite,
                public: false,
                tainted: false,
            }),
            "a 308 on its host"
        );
        // Cookies: on the POST a 307 takes to another site, the `None`
        // one alone; a cross-site POST, the same; the GET a 303 makes of
        // it, as a navigation, all but the `Strict` one.
        keep(
            &jar,
            "https://b.example/",
            &[
                "l=1; SameSite=Lax",
                "n=1; SameSite=None; Secure",
                "s=1; SameSite=Strict",
                "d=1",
            ],
        );
        go("https://a.example/keep", Context::SameSite, b"q=4").unwrap();
        let sent = table.sent();
        assert_eq!(sent.last().map(|(_, c)| c.as_str()), Some("n=1"));
        go(
            "https://b.example/away",
            Context::CrossSiteNavigation,
            b"q=5",
        )
        .unwrap();
        let sent = table.sent();
        let tail: Vec<&str> = sent[sent.len() - 2..]
            .iter()
            .map(|(_, c)| c.as_str())
            .collect();
        assert_eq!(tail, ["n=1", "l=1; n=1; d=1"]);
        // Sent again as it went: a `public` POST's first hop asked so.
        let again = Some(Post {
            chosen: false,
            body: b"q=6",
            files: None,
            media: "application/x-www-form-urlencoded",
            public: true,
            origin: "https://a.example",
            tainted: false,
        });
        navigate(
            &Screen::NONE,
            &table,
            &jar,
            url("https://b.example/keep"),
            Context::CrossSiteNavigation,
            &going,
            again,
        )
        .unwrap();
        assert_eq!(
            table.reach().last(),
            Some(&("https://b.example/keep".into(), true))
        );
        // `https` to plain `http`: refused, nothing sent there.
        let posts = table.posts.lock().unwrap().len();
        let err = go("https://a.example/down", Context::SameSite, b"p=pw").unwrap_err();
        assert!(err.contains("unencrypted"), "{err}");
        assert_eq!(
            table.posts.lock().unwrap().len(),
            posts + 1,
            "only the first"
        );
    }

    #[test]
    fn long_headers_keep_their_charges_beside_a_location() {
        use td_fetch_client::ReplySink;
        let budget = Budget::new(256 << 10).unwrap();
        let before = budget.used();
        let mut reply = Reply::default();
        let field = "x".repeat(20_124);
        let mut sink = BrowserSink::new(&mut reply, &budget);
        for name in ["content-security-policy", "location", "link"] {
            let _line = sink.header_buffer(64 << 10).unwrap();
            sink.header(name, &field).unwrap();
        }
        assert_eq!(reply.headers.len(), 3);
        assert!(budget.used() >= before + 3 * field.len());
        drop(reply);
        assert_eq!(budget.used(), before);

        let tight = Budget::new(72 << 10).unwrap();
        let mut reply = Reply::default();
        let mut sink = BrowserSink::new(&mut reply, &tight);
        let _line = sink.header_buffer(64 << 10).unwrap();
        assert!(sink.header("link", &field).is_none());
        assert!(reply.headers.is_empty());
    }

    #[test]
    fn long_location_is_charged_until_the_reply_drops() {
        use td_fetch_client::ReplySink;
        let budget = Budget::new(256 << 10).unwrap();
        let before = budget.used();
        let mut reply = Reply::default();
        let field = "x".repeat(crate::address::MAX_URL);
        BrowserSink::new(&mut reply, &budget)
            .header("location", &field)
            .unwrap();
        reply.status = 200;
        assert_eq!(reply.header("location"), Some(field.as_str()));
        assert!(budget.used() >= before + field.len());
        drop(reply);
        assert_eq!(budget.used(), before);
    }

    #[test]
    fn long_location_cannot_spend_the_extra_room_twice() {
        use td_fetch_client::ReplySink;
        let budget = Budget::new(256 << 10).unwrap();
        let mut reply = Reply::default();
        let mut sink = BrowserSink::new(&mut reply, &budget);
        let field = "x".repeat(crate::address::MAX_URL);
        sink.header("location", &field).unwrap();
        assert!(sink.header("location", &field).is_none());
        assert_eq!(reply.headers.len(), 1);
    }

    #[test]
    fn long_redirects_send_cookies_and_come_back() {
        let start = "https://example.org/login";
        let end = "https://example.org/end";
        for n in [6000, crate::address::MAX_URL] {
            let hop = format!("{start}{}", "x".repeat(n - start.len()));
            let table = Table::default()
                .redirect(start, &hop)
                .reply(
                    &hop,
                    302,
                    &[("location", end), ("set-cookie", "id=1; Path=/")],
                    b"",
                )
                .page(end, "text/html", "<p>done</p>");
            let loaded = navigate(
                &Screen::NONE,
                &table,
                &jar(),
                url(start),
                Context::SameSite,
                &going,
                None,
            )
            .unwrap();
            assert_eq!(loaded.url.text(), end);
            assert_eq!(table.sent().last(), Some(&(end.into(), "id=1".into())));
        }
    }

    fn worker_address_charges(saving: bool) {
        struct Probe {
            memory: Budget,
            table: Table,
            samples: Mutex<Vec<usize>>,
        }

        impl Fetcher for Probe {
            fn address_budget(&self) -> Result<Budget, td_alloc::BudgetError> {
                self.memory.try_clone()
            }

            fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
                // Sample inside the blocking call, after parsing scratch is gone.
                self.samples.lock().unwrap().push(self.memory.used());
                self.table.get(url, ask, cookie)
            }
        }

        let start = format!("https://example.org/?{}", "a".repeat(8192));
        let end = format!("https://example.org/?{}", "b".repeat(60 << 10));
        let probe = Probe {
            memory: Budget::new(1 << 20).unwrap(),
            table: Table::default()
                .redirect(&start, &end)
                .page(&end, "text/plain", ""),
            samples: Mutex::default(),
        };
        let memory = &probe.memory;
        let before = memory.used();
        let initial = td_js_web::address::parse(memory, &start).unwrap();
        let first = initial.retained_bytes();
        let loaded = if saving {
            download(
                &Screen::NONE,
                &probe,
                &jar(),
                initial,
                Context::SameSite.into(),
                &going,
            )
            .unwrap()
            .0
        } else {
            subresource_request(
                &Screen::NONE,
                &probe,
                &jar(),
                &site_of("https://example.org/"),
                false,
                (initial, None),
                Ask::navigation(true),
                &going,
                Some(RequestPolicy::local("https://example.org", false)),
            )
            .unwrap()
            .0
        };
        let last = loaded.url.retained_bytes();
        drop(loaded);
        assert_eq!(memory.used(), before);
        // Both the request text and the parsed destination live across I/O.
        let minimum = [before + start.len() + first, before + end.len() + last];
        let seen = probe.samples.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[0] >= minimum[0] && seen[1] >= minimum[1],
            "initial and redirected charges {seen:?}, expected at least {minimum:?}"
        );
    }

    #[test]
    fn worker_address_subresource_charges_each_hop() {
        worker_address_charges(false);
    }

    #[test]
    fn worker_address_download_charges_each_hop() {
        worker_address_charges(true);
    }

    #[test]
    fn long_redirects_keep_the_worker_address_charged() {
        let start = "https://example.org/login";
        let end = format!("{start}{}", "x".repeat(6000));
        let table = Table::default()
            .redirect(start, &end)
            .page(&end, "text/plain", "");
        let memory = Budget::new(1 << 20).unwrap();
        let before = memory.used();
        let mut navigation = Navigation::new(&memory);
        let loaded = navigate_with_cache(
            &Screen::NONE,
            &table,
            &jar(),
            (url(start), Context::SameSite.into()),
            &going,
            None,
            (None, &mut navigation),
        )
        .unwrap();
        assert!(memory.used() >= before + loaded.url.retained_bytes());
        drop(loaded);
        drop(navigation);
        assert_eq!(memory.used(), before);
    }

    #[test]
    fn long_redirects_count_an_inherited_fragment() {
        let start = "https://example.org/login";
        let hop = format!(
            "{start}{}",
            "x".repeat(crate::address::MAX_URL - start.len())
        );
        let table = Table::default()
            .redirect(start, "/next#x")
            .redirect("https://example.org/next", &hop)
            .page(&hop, "text/plain", "outside");
        let result = navigate(
            &Screen::NONE,
            &table,
            &jar(),
            url(start),
            Context::SameSite,
            &going,
            None,
        );
        assert!(result.err().is_some_and(|why| why.contains("65538")));
        assert_eq!(table.urls().len(), 2);
    }

    #[test]
    fn each_hop_sends_its_cookies_and_keeps_its_set_cookies() {
        let table = Table::default()
            .reply(
                "https://example.org/login",
                302,
                &[
                    ("set-cookie", "id=1"),
                    ("location", "/home"),
                    ("set-cookie", "s=2; SameSite=Strict"),
                    ("x-set-cookie", "no=1"),
                ],
                b"",
            )
            .reply(
                "https://example.org/home",
                200,
                &[("content-type", "text/plain"), ("set-cookie", "seen=1")],
                b"in",
            );
        let jar = jar();
        let login = url("https://example.org/login");
        navigate(
            &Screen::NONE,
            &table,
            &jar,
            login,
            Context::SameSite,
            &going,
            None,
        )
        .unwrap();
        let home = url("https://example.org/home");
        navigate(
            &Screen::NONE,
            &table,
            &jar,
            home,
            Context::SameSite,
            &going,
            None,
        )
        .unwrap();
        assert_eq!(
            table.sent(),
            [
                ("https://example.org/login".into(), "".into()),
                ("https://example.org/home".into(), "id=1; s=2".into()),
                (
                    "https://example.org/home".into(),
                    "id=1; s=2; seen=1".into()
                ),
            ]
        );
    }

    #[test]
    fn strict_cookies_go_only_while_a_navigation_stays_on_its_site() {
        let jar = jar();
        let all = [
            "s=1; SameSite=Strict",
            "l=1; SameSite=Lax",
            "n=1; SameSite=None; Secure",
            "d=1",
        ];
        keep(&jar, "https://example.org/", &all);
        let table = Table::default()
            .page("https://example.org/", "text/plain", "x")
            .redirect("https://other.example/", "https://example.org/")
            .redirect("https://example.org/x", "https://other.example/y")
            .redirect("https://other.example/y", "https://example.org/")
            .redirect("http://example.org/", "https://example.org/")
            .redirect("https://example.org/a", "https://example.org/")
            .redirect("https://other.example/z", "https://example.org/a");
        let go = |at: &str, context| {
            table.cookies.lock().unwrap().clear();
            navigate(&Screen::NONE, &table, &jar, url(at), context, &going, None).unwrap();
            table.sent()
        };
        let to = |cookies: &str| ("https://example.org/".to_string(), cookies.to_string());
        let (every, lax) = (to("s=1; l=1; n=1; d=1"), to("l=1; n=1; d=1"));
        // Chosen by the person, or led from its own site: every one.
        assert_eq!(
            go("https://example.org/", Context::SameSite),
            std::slice::from_ref(&every)
        );
        // Led from another site: not the Strict.
        let led = go("https://example.org/", Context::CrossSiteNavigation);
        assert_eq!(led, std::slice::from_ref(&lax));
        // Redirected from another site, the person's choice though it is.
        let redirected = go("https://other.example/", Context::SameSite);
        assert_eq!(redirected.last(), Some(&lax));
        // A hop within the site keeps the navigation as it stood: led
        // from another site, or redirected from one, its next hop on the
        // site sends no Strict either.
        let a = |cookies: &str| ("https://example.org/a".to_string(), cookies.to_string());
        let led_on = go("https://example.org/a", Context::CrossSiteNavigation);
        assert_eq!(led_on, [a("l=1; n=1; d=1"), lax.clone()]);
        let redirected_on = go("https://other.example/z", Context::SameSite);
        assert_eq!(
            redirected_on.get(1..),
            Some(&[a("l=1; n=1; d=1"), lax.clone()][..])
        );
        // Once a hop leaves the site, no hop after sends them, back on it
        // though it is.
        let away = go("https://example.org/x", Context::SameSite);
        assert_eq!(away.first().map(|(_, sent)| sent), Some(&every.1));
        assert_eq!(away.last(), Some(&lax));
        // A site is its scheme as well as its host.
        let upgraded = go("http://example.org/", Context::SameSite);
        assert_eq!(
            upgraded,
            [("http://example.org/".into(), "s=1; l=1; d=1".into()), lax]
        );
    }

    /// A navigation stopped while a hop was out keeps none of that hop's
    /// cookies and asks no hop after it; one stopped before it began
    /// asks none.
    #[test]
    fn a_stopped_navigation_keeps_no_cookie_and_asks_no_further_hop() {
        let jar = jar();
        let stop = AtomicBool::new(false);
        let stopping = Stopping {
            table: Table::default()
                .reply(
                    "https://example.org/out",
                    302,
                    &[("set-cookie", "sid=stale"), ("location", "/confirm")],
                    b"",
                )
                .page("https://example.org/confirm", "text/plain", "x"),
            at: "https://example.org/out",
            stop: &stop,
        };
        let stopped = || stop.load(Ordering::SeqCst);
        let out = url("https://example.org/out");
        let got = navigate(
            &Screen::NONE,
            &stopping,
            &jar,
            out,
            Context::SameSite,
            &stopped,
            None,
        );
        assert_eq!(got.err().as_deref(), Some(STOPPED));
        assert_eq!(stopping.table.urls(), ["https://example.org/out"]);
        let home = url("https://example.org/");
        let mut header = jar.header_buffer().unwrap();
        jar.header(&home, Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "", "sid=stale not kept");
        let got = navigate(
            &Screen::NONE,
            &stopping,
            &jar,
            home,
            Context::SameSite,
            &stopped,
            None,
        );
        assert_eq!(got.err().as_deref(), Some(STOPPED));
        assert_eq!(stopping.table.urls().len(), 1, "nothing asked once stopped");
    }

    #[test]
    fn window_cookie_budgets_follow_the_fetch_worker() {
        use td_alloc::Budget;

        let metadata = Budget::metadata_bytes();
        // Three reservations at startup leave one for the redirect's cookie.
        let term = Budget::with_reservation_limit(cookies::TERM, 4).unwrap();
        let headers = Budget::with_reservation_limit(metadata + cookies::MAX_HEADER, 1).unwrap();
        let cookies = Cookies::shared(&term, &headers).unwrap();
        let empty = term.used();
        let home = "https://example.org/";
        let next = "https://example.org/next";
        let watching = Watching {
            table: Table::default()
                .reply(
                    home,
                    302,
                    &[("location", "/next"), ("set-cookie", "sid=active")],
                    b"",
                )
                .reply(next, 200, &[("set-cookie", "other=refused")], b""),
            headers: &headers,
            used: Mutex::default(),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                navigate(
                    &Screen::NONE,
                    &watching,
                    &cookies,
                    url(home),
                    Context::SameSite,
                    &going,
                    None,
                )
                .unwrap();
            });
        });
        assert_eq!(
            watching.table.sent(),
            [(home.into(), "".into()), (next.into(), "sid=active".into())]
        );
        assert_eq!(*watching.used.lock().unwrap(), [headers.limit(); 2]);
        assert_eq!(headers.used(), metadata);
        assert_eq!(
            term.used(),
            empty + "sid".len() + "active".len() + "example.org".len() + "/".len()
        );
        assert_eq!(cookies.forget().cookies, 1);
        assert_eq!(term.used(), empty);
        drop(cookies);
        assert_eq!(term.used(), metadata);
    }

    #[test]
    fn refusing_a_workers_header_still_keeps_its_response_cookie() {
        let cookies = Cookies::for_window(usize::MAX, 1).unwrap();
        let at = "https://example.org/";
        keep(&cookies, at, &["a=1"]);
        let mut first = cookies.header_buffer().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let table = Table::default().reply(at, 200, &[("set-cookie", "b=2")], b"ok");
                navigate(
                    &Screen::NONE,
                    &table,
                    &cookies,
                    url(at),
                    Context::SameSite,
                    &going,
                    None,
                )
                .unwrap();
                assert_eq!(table.sent(), [(at.into(), "".into())]);
            });
        });
        cookies.header(&url(at), Context::SameSite, &mut first);
        assert_eq!(first.as_str(), "a=1; b=2");
    }

    #[test]
    fn a_worker_with_no_jar_reservations_can_still_send_stored_cookies() {
        let at = "https://example.org/";
        // Startup reserves the cookie slots, as many hashes and the shared jar.
        for attempts in 0..3 {
            assert!(matches!(
                Cookies::for_window(attempts, usize::MAX),
                Err(td_alloc::BudgetError::Allocation)
            ));
        }
        for (attempts, sent, kept) in [(3, "", ""), (4, "a=1", "a=1"), (5, "a=1", "a=1; b=2")] {
            let cookies = Cookies::for_window(attempts, usize::MAX).unwrap();
            keep(&cookies, at, &["a=1"]);
            let table = Table::default().reply(at, 200, &[("set-cookie", "b=2")], b"ok");
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    navigate(
                        &Screen::NONE,
                        &table,
                        &cookies,
                        url(at),
                        Context::SameSite,
                        &going,
                        None,
                    )
                    .unwrap();
                });
            });
            assert_eq!(table.sent(), [(at.into(), sent.into())]);
            let mut header = cookies.header_buffer().unwrap();
            cookies.header(&url(at), Context::SameSite, &mut header);
            assert_eq!(header.as_str(), kept);
        }
    }

    #[test]
    fn past_the_fetches_a_header_is_had_for_none_is_sent_but_each_is_kept() {
        let jar = jar();
        keep(&jar, "https://example.org/", &["a=1"]);
        let held: Vec<_> = (0..cookies::FETCHES)
            .map(|_| jar.header_buffer().unwrap())
            .collect();
        let table =
            Table::default().reply("https://example.org/", 200, &[("set-cookie", "b=2")], b"");
        navigate(
            &Screen::NONE,
            &table,
            &jar,
            url("https://example.org/"),
            Context::SameSite,
            &going,
            None,
        )
        .unwrap();
        assert_eq!(table.sent(), [("https://example.org/".into(), "".into())]);
        drop(held);
        table.cookies.lock().unwrap().clear();
        navigate(
            &Screen::NONE,
            &table,
            &jar,
            url("https://example.org/"),
            Context::SameSite,
            &going,
            None,
        )
        .unwrap();
        assert_eq!(
            table.sent(),
            [("https://example.org/".into(), "a=1; b=2".into())]
        );
    }

    /// `subresource` for a page on another host than any asked, `https`
    /// or not, with an empty jar.
    fn subresource_of(
        fetcher: &dyn Fetcher,
        url: Url,
        https: bool,
        ask: Ask,
        stopped: &AtomicBool,
    ) -> Result<Loaded, Failure> {
        let page = if https {
            "https://page.example/"
        } else {
            "http://page.example/"
        };
        let site = site_of(page);
        subresource(
            &Screen::NONE,
            fetcher,
            &jar(),
            &site,
            false,
            url,
            ask,
            &|| stopped.load(Ordering::SeqCst),
        )
    }

    fn site_of(page: &str) -> Site {
        Site::of(&url(page), &td_alloc::Budget::new(1 << 10).unwrap()).unwrap()
    }

    /// A subresource of the page's own site sends its cookies, Strict
    /// ones too, and keeps its `set-cookie`s; another site's sends and
    /// keeps none; and once a hop leaves the site, none after it does,
    /// back on it though it is.
    #[test]
    fn a_subresource_has_cookies_only_on_its_pages_site() {
        let jar = jar();
        keep(
            &jar,
            "https://example.org/",
            &["s=1; SameSite=Strict", "l=1"],
        );
        keep(&jar, "https://other.example/", &["o=1"]);
        let mut table = Table::default();
        for (at, cookie) in [
            ("https://example.org/a.css", "a=1"),
            ("https://other.example/b.css", "b=1"),
            ("https://example.org/c.css", "c=1"),
            ("http://example.org/d.css", "d=1"),
        ] {
            table = table.reply(at, 200, &[("set-cookie", cookie)], b"p{}");
        }
        let table = table
            .reply(
                "https://example.org/away.css",
                302,
                &[
                    ("location", "https://other.example/to.css"),
                    ("set-cookie", "w=1"),
                ],
                b"",
            )
            .reply(
                "https://other.example/to.css",
                302,
                &[("location", "https://example.org/c.css")],
                b"",
            );
        let site = site_of("https://example.org/page");
        let ask = |at: &str| {
            table.cookies.lock().unwrap().clear();
            subresource(
                &Screen::NONE,
                &table,
                &jar,
                &site,
                false,
                url(at),
                SHEET,
                &going,
            )
            .unwrap();
            table.sent()
        };
        let one = |at: &str, cookie: &str| vec![(at.to_string(), cookie.to_string())];
        // The page's own: every cookie, and its own kept.
        assert_eq!(
            ask("https://example.org/a.css"),
            one("https://example.org/a.css", "s=1; l=1")
        );
        // Another site's: none, and none of its own kept.
        assert_eq!(
            ask("https://other.example/b.css"),
            one("https://other.example/b.css", "")
        );
        // Away and back: none from the hop that left.
        let away = ask("https://example.org/away.css");
        let sent: Vec<&str> = away.iter().map(|(_, cookie)| cookie.as_str()).collect();
        assert_eq!(sent, ["s=1; l=1; a=1", "", ""]);
        // A site is its scheme too: an `https` page's own host over
        // `http` is refused as mixed content, never asked.
        let mixed = subresource(
            &Screen::NONE,
            &table,
            &jar,
            &site,
            false,
            url("http://example.org/d.css"),
            SHEET,
            &going,
        );
        assert_eq!(mixed.err(), Some(Failure::Mixed));
        // What was kept: a's and w's, from hops on the site; not b's, nor
        // c's, asked only after a hop left it.
        let mut header = jar.header_buffer().unwrap();
        jar.header(&url("https://example.org/"), Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "s=1; l=1; a=1; w=1");
        jar.header(
            &url("https://other.example/"),
            Context::SameSite,
            &mut header,
        );
        assert_eq!(header.as_str(), "o=1");
    }

    /// An `http` page's subresource of its own host over `https` is
    /// another site's: it sends and keeps none.
    #[test]
    fn a_subresource_of_another_scheme_is_another_sites() {
        let jar = jar();
        keep(&jar, "https://example.org/", &["s=1"]);
        let table = Table::default().reply(
            "https://example.org/a.css",
            200,
            &[("set-cookie", "a=1")],
            b"p{}",
        );
        let site = site_of("http://example.org/page");
        let at = url("https://example.org/a.css");
        subresource(&Screen::NONE, &table, &jar, &site, false, at, SHEET, &going).unwrap();
        assert_eq!(
            table.sent(),
            [("https://example.org/a.css".into(), "".into())]
        );
        let mut header = jar.header_buffer().unwrap();
        jar.header(&url("https://example.org/"), Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "s=1");
    }

    /// A sheet another site's sheet imports is foreign: of the page's
    /// own site though it is, it sends and keeps none, and says it was
    /// off the site, as one with a hop off it does; one wholly on it
    /// does not.
    #[test]
    fn a_foreign_subresource_has_no_cookies_and_says_so() {
        let jar = jar();
        keep(&jar, "https://example.org/", &["s=1; SameSite=Strict"]);
        let table = Table::default()
            .reply(
                "https://example.org/me.css",
                200,
                &[("set-cookie", "me=1")],
                b"p{}",
            )
            .redirect("https://example.org/away.css", "https://cdn.example/a.css")
            .sheet("https://cdn.example/a.css", "p{}");
        let site = site_of("https://example.org/");
        let me = || url("https://example.org/me.css");
        let foreign = subresource(
            &Screen::NONE,
            &table,
            &jar,
            &site,
            true,
            me(),
            SHEET,
            &going,
        )
        .unwrap();
        assert!(foreign.off_site);
        assert_eq!(
            table.sent(),
            [("https://example.org/me.css".into(), "".into())]
        );
        let mut header = jar.header_buffer().unwrap();
        jar.header(&url("https://example.org/"), Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "s=1", "me=1 not kept");
        drop(header);
        let own = subresource(
            &Screen::NONE,
            &table,
            &jar,
            &site,
            false,
            me(),
            SHEET,
            &going,
        )
        .unwrap();
        assert!(!own.off_site);
        let away = url("https://example.org/away.css");
        let left = subresource(
            &Screen::NONE,
            &table,
            &jar,
            &site,
            false,
            away,
            SHEET,
            &going,
        )
        .unwrap();
        assert!(left.off_site);
    }

    /// Answers from a table, noting the headers' term each request sees.
    struct Watching<'a> {
        table: Table,
        headers: &'a td_alloc::Budget,
        used: Mutex<Vec<usize>>,
    }

    impl Fetcher for Watching<'_> {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            self.used.lock().unwrap().push(self.headers.used());
            self.table.get(url, ask, cookie)
        }
    }

    /// Only a request of the page's site takes a header from the term:
    /// another site's, or a foreign one, leaves it as it was.
    #[test]
    fn only_a_request_of_the_pages_site_takes_a_header() {
        let term = td_alloc::Budget::with_reservation_limit(cookies::TERM, 3).unwrap();
        let headers = td_alloc::Budget::with_reservation_limit(cookies::HEADERS, 1).unwrap();
        let jar = Cookies::shared(&term, &headers).unwrap();
        let idle = jar.headers_used();
        let watching = Watching {
            table: Table::default()
                .sheet("https://example.org/a.css", "p{}")
                .sheet("https://cdn.example/b.css", "p{}"),
            headers: &headers,
            used: Mutex::default(),
        };
        let site = site_of("https://example.org/");
        let ask = |at: &str, foreign| {
            subresource(
                &Screen::NONE,
                &watching,
                &jar,
                &site,
                foreign,
                url(at),
                SHEET,
                &going,
            )
            .unwrap();
        };
        ask("https://cdn.example/b.css", false);
        ask("https://example.org/a.css", true);
        ask("https://example.org/a.css", false);
        let used = watching.used.lock().unwrap().clone();
        assert_eq!(used, [idle, idle, idle + cookies::MAX_HEADER]);
        assert_eq!(jar.headers_used(), idle, "given back");
    }

    /// A subresource stopped while its hop was out keeps none of its
    /// cookies.
    #[test]
    fn a_stopped_subresource_keeps_no_cookie() {
        let jar = jar();
        let stop = AtomicBool::new(false);
        let stopping = Stopping {
            table: Table::default().reply(
                "https://example.org/a.css",
                200,
                &[("set-cookie", "a=1")],
                b"p{}",
            ),
            at: "https://example.org/a.css",
            stop: &stop,
        };
        let site = site_of("https://example.org/");
        let at = url("https://example.org/a.css");
        let _ = subresource(
            &Screen::NONE,
            &stopping,
            &jar,
            &site,
            false,
            at,
            SHEET,
            &|| stop.load(Ordering::SeqCst),
        );
        let mut header = jar.header_buffer().unwrap();
        jar.header(&url("https://example.org/"), Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "");
    }

    const SHEET: Ask = Ask {
        public: false,
        accept: "text/css,*/*;q=0.1",
        limit: 1 << 20,
        deadline: None,
    };
    static GO: AtomicBool = AtomicBool::new(false);

    /// Answers from a table, setting `stop` once `at` is asked.
    struct Stopping<'a> {
        table: Table,
        at: &'a str,
        stop: &'a AtomicBool,
    }

    impl Fetcher for Stopping<'_> {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            if url == self.at {
                self.stop.store(true, Ordering::SeqCst);
            }
            self.table.get(url, ask, cookie)
        }
    }
    #[test]
    fn script_pictures_remember_even_a_refused_foreign_redirect() {
        let endpoint = "https://example.org/img";
        let opaque = AtomicBool::new(false);
        let run = |table: &Table| {
            let policy =
                RequestPolicy::passive("https://example.org", &|_, _| true).tracking(&opaque);
            subresource_request(
                &Screen::NONE,
                table,
                &jar(),
                &site_of("https://example.org/"),
                false,
                (url(endpoint), None),
                SHEET,
                &|| false,
                Some(policy),
            )
        };
        assert_eq!(
            run(&Table::default().redirect(endpoint, "http://other.org/mixed")),
            Err(Failure::Mixed)
        );
        assert!(opaque.load(Ordering::SeqCst));
        assert!(run(&Table::default().sheet(endpoint, "OK")).is_ok());
        assert!(opaque.load(Ordering::SeqCst));
    }

    #[test]
    fn abort_after_options_prevents_even_a_granted_upload() {
        let origin = "https://example.org";
        let endpoint = "https://other.org/path";
        let table = Table::default().reply(
            &format!("OPTIONS {endpoint}"),
            204,
            &[
                ("access-control-allow-origin", "*"),
                ("access-control-allow-methods", "PUT"),
            ],
            b"",
        );
        let policy = RequestPolicy {
            method: FetchMethod::Put,
            body: Some(Body {
                bytes: b"x",
                files: None,
                media: "text/plain",
            }),
            others: Others::Granting,
            ..RequestPolicy::local(origin, false)
        };
        let stopped = || !table.preflights.lock().unwrap().is_empty();
        let ask = Ask {
            deadline: Some(Instant::now() + std::time::Duration::from_secs(1)),
            public: true,
            ..SHEET
        };
        assert_eq!(
            subresource_request(
                &Screen::NONE,
                &table,
                &jar(),
                &site_of("https://example.org/"),
                false,
                (url(endpoint), None),
                ask,
                &stopped,
                Some(policy)
            ),
            Err(Failure::Stopped)
        );
        assert_eq!(table.urls(), [endpoint]);
    }

    #[test]
    fn a_subresource_asks_no_hop_once_stopped_or_past_its_deadline() {
        let table = || {
            Table::default()
                .redirect("https://example.org/a.css", "/b.css")
                .redirect("https://example.org/b.css", "/c.css")
                .sheet("https://example.org/c.css", "p{}")
        };
        // Stopped while b is asked: c is never asked.
        let stop = AtomicBool::new(false);
        let stopping = Stopping {
            table: table(),
            at: "https://example.org/b.css",
            stop: &stop,
        };
        let got = subresource_of(
            &stopping,
            url("https://example.org/a.css"),
            true,
            SHEET,
            &stop,
        );
        assert_eq!(got.err(), Some(Failure::Stopped));
        assert_eq!(
            stopping.table.urls(),
            ["https://example.org/a.css", "https://example.org/b.css"]
        );
        // Past its deadline, nothing is asked; before it, each hop asks
        // with it.
        let table = table();
        let past = Ask {
            deadline: Some(Instant::now()),
            ..SHEET
        };
        let got = subresource_of(&table, url("https://example.org/a.css"), true, past, &GO);
        assert_eq!(got.err(), Some(Failure::Stopped));
        assert!(table.urls().is_empty());
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let within = Ask {
            deadline: Some(deadline),
            ..SHEET
        };
        subresource_of(&table, url("https://example.org/a.css"), true, within, &GO).unwrap();
        let asked = table.asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        assert!(asked.iter().all(|(_, ask)| ask.deadline == Some(deadline)));
    }

    #[test]
    fn a_subresource_is_public_and_asks_what_it_says() {
        let table = Table::default()
            .redirect("https://192.0.2.1/a.css", "/b.css")
            .sheet("https://192.0.2.1/b.css", "p{}");
        let loaded =
            subresource_of(&table, url("https://192.0.2.1/a.css"), true, SHEET, &GO).unwrap();
        assert_eq!(loaded.url.text(), "https://192.0.2.1/b.css");
        let asked = table.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        // Public at every hop, even on its own host, as the sheet asks.
        assert!(asked.iter().all(|(_, ask)| *ask
            == Ask {
                public: true,
                ..SHEET
            }));
    }

    #[test]
    fn mixed_content_is_refused_at_whichever_hop_it_appears() {
        let table = Table::default()
            .redirect("https://example.org/a.css", "http://example.org/b.css")
            .sheet("http://example.org/b.css", "p{}");
        assert_eq!(
            subresource_of(&table, url("https://example.org/a.css"), true, SHEET, &GO).err(),
            Some(Failure::Mixed)
        );
        assert_eq!(table.urls(), ["https://example.org/a.css"], "b never asked");
        assert_eq!(
            subresource_of(&table, url("http://example.org/b.css"), true, SHEET, &GO).err(),
            Some(Failure::Mixed)
        );
        // An http page's http subresource is no mixed content.
        assert!(
            subresource_of(&table, url("https://example.org/a.css"), false, SHEET, &GO).is_ok()
        );
        let mut table = Table::default();
        for n in 0..=MAX_REDIRECTS {
            table = table.redirect(&format!("https://example.org/{n}"), &format!("/{}", n + 1));
        }
        assert_eq!(
            subresource_of(&table, url("https://example.org/0"), true, SHEET, &GO).err(),
            Some(Failure::Redirect)
        );
        assert_eq!(
            subresource_of(&table, url("https://example.org/none"), true, SHEET, &GO).err(),
            Some(Failure::Fetch)
        );
    }

    /// A navigation's hop a list blocks is not asked, at its first hop or
    /// a redirect's: the navigation ends with the notice naming the list
    /// and the rule, counted. Turned off for the navigation's first site,
    /// every hop is asked.
    #[test]
    fn a_blocked_hop_is_never_asked() {
        use crate::blocking::{tests::given, Blocking, Tally};
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let blocking = Blocking::new(given("||track.example^$document\n"), &budget).unwrap();
        let tally = Tally::new(&budget).unwrap();
        let table = Table::default()
            .page("https://track.example/", "text/html", "<p>x")
            .redirect("https://example.org/out", "https://track.example/")
            .page("https://example.org/", "text/html", "<p>home");
        let go = |site: &str, at: &str| {
            let screen = Screen::navigation(&blocking, &tally, site);
            navigate(
                &screen,
                &table,
                &jar(),
                url(at),
                Context::SameSite,
                &going,
                None,
            )
        };
        let why = go("track.example", "https://track.example/").unwrap_err();
        assert!(why.starts_with("td-web blocked https://track.example/: Test's rule ||track.example^$document matches it."), "{why}");
        assert!(table.urls().is_empty(), "never asked");
        let why = go("example.org", "https://example.org/out").unwrap_err();
        assert!(why.contains("turns blocking off for example.org"), "{why}");
        assert_eq!(table.urls(), ["https://example.org/out"]);
        assert_eq!(tally.count(), 2);
        assert!(go("example.org", "https://example.org/").is_ok());
        blocking.toggle("example.org", &budget).unwrap();
        assert!(go("example.org", "https://example.org/out").is_ok());
        assert_eq!(
            table.urls(),
            [
                "https://example.org/out",
                "https://example.org/",
                "https://example.org/out",
                "https://track.example/"
            ]
        );
        assert_eq!(tally.count(), 2);
    }

    /// A subresource's hop a list blocks is not asked, first or after a
    /// redirect, and is counted.
    #[test]
    fn a_blocked_subresource_is_never_asked() {
        use crate::blocking::{tests::given, Blocking, Tally};
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let blocking = Blocking::new(given("||ads.example^\n"), &budget).unwrap();
        let tally = Tally::new(&budget).unwrap();
        let table = Table::default()
            .sheet("https://ads.example/a.css", "p{}")
            .redirect("https://example.org/b.css", "https://ads.example/a.css")
            .sheet("https://example.org/c.css", "p{}");
        let page = "https://example.org/page";
        let site = site_of(page);
        let screen = Screen::subresource(
            &blocking,
            Some(&tally),
            td_adblock::Kind::Stylesheet,
            page,
            "example.org",
        );
        let ask = |at: &str| {
            subresource(
                &screen,
                &table,
                &jar(),
                &site,
                false,
                url(at),
                SHEET,
                &going,
            )
        };
        assert_eq!(
            ask("https://ads.example/a.css").err(),
            Some(Failure::Blocked)
        );
        assert!(table.urls().is_empty());
        assert_eq!(
            ask("https://example.org/b.css").err(),
            Some(Failure::Blocked)
        );
        assert_eq!(table.urls(), ["https://example.org/b.css"]);
        assert!(ask("https://example.org/c.css").is_ok());
        assert_eq!(tally.count(), 2);
    }
}
