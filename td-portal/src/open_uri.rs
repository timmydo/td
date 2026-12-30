//! org.freedesktop.portal.OpenURI: an `http` or `https` link goes to the
//! running browser the caller names, Firefox by default and td-web when
//! the request's `td.handler` option is `web`; a `td-mux://` link goes to the
//! card that asks the person whether to open that session, which starts its
//! terminal, whatever `td.handler` says; `file` and every other
//! scheme are refused. `OpenFile`'s descriptor is copied into its handler's
//! handoff directory (`handoff.rs`) and the handler is handed the copy: a
//! PDF goes to the open-with card at once, for the person to give it to
//! td-pdf-view or Firefox, and another file to Firefox; td-web opens no
//! file (applications/portals.md, OpenURI).
//!
//! The handler is found on the bus, not started: the portal lists the names
//! under the handler's grant, `org.mozilla.firefox.*` or `org.td.web.*`,
//! resolves each one's owner in turn, and calls the first owner the broker
//! places in the handler's jail at its assigned UID. A same-uid process
//! holding such a name outside the jail is not the browser: it is passed
//! over and never called.

use super::*;

pub(super) const INTERFACE: &str = "org.freedesktop.portal.OpenURI";
pub(super) const VERSION: u32 = 1;
pub(super) const UNSUPPORTED_FILE: &str =
    "td OpenURI does not open file URIs: pass the file's descriptor to OpenFile";

const LIMIT: usize = 16;
const PER_OWNER: usize = 4;
const MAX_URI_BYTES: usize = 8192;
const MAX_PARENT_BYTES: usize = 256;
const MAX_LISTED_NAMES: usize = 4096;
/// Names under the grant tried before failing: a same-uid process may hold
/// one first, and is passed over rather than allowed to block the browser.
const MAX_CANDIDATES: usize = 8;
/// Browser calls outstanding at once, counting expired ones the browser has
/// not answered: the broker keeps each in its pending-reply table until an
/// answer or a departure, so a hung browser must not exhaust the portal's.
const MAX_BROWSER_CALLS: usize = 8;
const FAILED: u32 = 2;
/// The person cancelled the open-with card.
const CANCELLED: u32 = 1;
/// How long an open-with request may take: its connection's 20-second
/// handshake and the 90 its worker waits for the compositor's answer.
const CHOOSER_TIMEOUT: Duration = Duration::from_secs(110);
/// How long a picked handler has to take its name and answer.
const CHOSEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a worker may take over a file too large for the loop, 4 GiB at
/// 7 MiB/s, and how long a request may wait for its turn before that.
const COPY_TIMEOUT: Duration = Duration::from_secs(600);
/// How long after a caller's card closed without a pick before it may
/// raise another.
const CHOOSER_COOLDOWN: Duration = Duration::from_secs(10);
/// A link to a session: its scheme, which the record shows.
const SESSION_SCHEME: &str = "td-mux";
/// The option naming the handler, a td extension the specification's rule
/// for unknown options lets another portal ignore.
const HANDLER_OPTION: &str = "td.handler";

/// The handler a link or a file is handed to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Handler {
    /// Firefox's remote control: `OpenURL(ay)` with its command line.
    Firefox,
    /// td-web's link intake (td-web/src/links.rs): `OpenURL(s)`.
    Web,
    /// td-pdf-view's document intake (td-pdf-view/src/intake.rs):
    /// `Open(ss)`, a copy's subdirectory and name in its handoff directory.
    Pdf,
}

impl Handler {
    /// The option's value naming a handler.
    fn named(value: &str) -> Option<Self> {
        match value {
            "firefox" => Some(Self::Firefox),
            "web" => Some(Self::Web),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }

    /// The application the broker must place the name's owner in.
    fn app_id(self) -> &'static str {
        match self {
            Self::Firefox => "firefox",
            Self::Web => "web",
            Self::Pdf => "pdf",
        }
    }

    /// The names under the handler's grant start so, a suffix following.
    fn prefix(self) -> &'static str {
        match self {
            Self::Firefox => "org.mozilla.firefox.",
            Self::Web => "org.td.web.",
            Self::Pdf => "org.td.pdf.",
        }
    }

    /// Whether it adds a document beside the ones it shows, as Firefox's
    /// tab does, rather than replacing the one shown: only such a handler,
    /// running alone in a file's set, is handed the file with no card, and
    /// only a pick of one is joined (td-pdf/DESIGN.md §8.5, "Open with").
    fn adds(self) -> bool {
        matches!(self, Self::Firefox | Self::Web)
    }
}

/// The handlers a file may go to, as the open-with card's request names
/// them (td-compositor's `open_with::HANDLERS` order): a PDF's two, or a
/// file's one.
const PDF_HANDLERS: &str = "pdf firefox";

/// Where a request is: each stage waits on one outstanding call.
#[derive(Debug, PartialEq)]
enum Stage {
    Caller,
    Names,
    Owner,
    Browser {
        unique: String,
    },
    /// The file, too large for the loop, waits for the worker's turn to be
    /// copied for the handler at `unique`; keyed by a serial never sent.
    Queued {
        unique: String,
    },
    /// The worker copies it, under the same key.
    Copying {
        unique: String,
    },
    Open {
        unique: String,
    },
    /// The open-with card is up for an `OpenFile`: one whose handlers the
    /// person chooses from, or one no handler on the bus could take; keyed
    /// by a serial never sent.
    Choosing,
    /// The person picked the handler; its name is awaited, by a name owner
    /// change or the owner audit.
    Waiting,
}

pub(super) struct Pending {
    pub owner: String,
    path: String,
    endian: Endian,
    uri: String,
    /// `http`, `https`, or `file` for an OpenFile copy: the record's only
    /// trace of what was opened.
    scheme: &'static str,
    handler: Handler,
    app: Option<String>,
    /// The caller is known to be none: a program of the person's own.
    unconfined: bool,
    stage: Stage,
    /// Names still to try, the next last.
    candidates: Vec<String>,
    /// Whether a holder was passed over for failing authentication.
    impostor: bool,
    /// An `OpenFile`'s descriptor and the name captured from it, held
    /// until the handler is known and the copy is made.
    file: Option<FileJob>,
    /// A copy's name in td-pdf-view's handoff, which its `Open` names
    /// beside the subdirectory in `uri`; empty otherwise.
    copy_name: String,
    /// Whether the person picked the handler on the open-with card.
    chosen: bool,
    /// Whether it joined another request's pick rather than its own card.
    joined: bool,
    /// The open-with request's connection; its shutdown withdraws the card.
    chooser: Option<UnixStream>,
    /// Stops the worker copying the file, when one is.
    copying: Option<Arc<AtomicBool>>,
    deadline: Instant,
}

/// The worker making a large copy, and the request it makes it for.
pub(super) struct CopyWorker {
    key: u32,
    thread: thread::JoinHandle<()>,
}

/// A file a request copies once its handler is known.
pub(super) struct FileJob {
    file: fs::File,
    /// The name the descriptor was opened by, captured once.
    name: String,
    /// Its first bytes, read once: the type the person is shown a card
    /// for, which the copy must still begin with.
    head: [u8; td_ui::viewer::HEAD],
    head_len: usize,
    /// The handlers it may go to: `PDF_HANDLERS` for a PDF, else one.
    handlers: &'static str,
}

impl FileJob {
    fn head(&self) -> &[u8] {
        self.head.get(..self.head_len).unwrap_or_default()
    }

    /// Whether the person must choose its handler on a card: a set of
    /// more than one, or one handler that replaces what it shows.
    fn chosen_on_a_card(&self, handler: Handler) -> bool {
        self.handlers.contains(' ') || !handler.adds()
    }
}

impl Pending {
    /// Whether the person is asked about a session rather than a handler.
    fn session(&self) -> bool {
        self.scheme == SESSION_SCHEME
    }

    /// Names the finished copy as the handler is told of it.
    fn hand(&mut self, copied: &handoff::Copied, name: String) {
        if self.handler == Handler::Pdf {
            self.uri = copied.directory.as_str().into();
            self.copy_name = name;
        } else {
            self.uri = copied.url(&name);
        }
    }
}

impl Drop for Pending {
    /// A request that ends while its card is up withdraws the card, and one
    /// that ends while its file is copied stops the copy.
    fn drop(&mut self) {
        if let Some(stop) = &self.copying {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(chooser) = &self.chooser {
            let _ = chooser.shutdown(std::net::Shutdown::Both);
        }
    }
}
pub(super) fn is_call(call: &Message<'_>) -> bool {
    call.kind == MessageType::MethodCall
        && call.fields.path == Some(PORTAL_PATH)
        && call.fields.interface == Some(INTERFACE)
        && call.fields.member == Some("OpenURI")
}

/// Whether `call` is the descriptor-taking member.
pub(super) fn is_open_file(call: &Message<'_>) -> bool {
    call.kind == MessageType::MethodCall
        && call.fields.path == Some(PORTAL_PATH)
        && call.fields.interface == Some(INTERFACE)
        && call.fields.member == Some("OpenFile")
}

#[derive(Debug, PartialEq)]
struct Parsed<'a> {
    uri: &'a str,
    scheme: &'static str,
    token: Option<&'a str>,
    handler: Handler,
}

/// The options a request's handling reads.
#[derive(Debug, PartialEq)]
struct Options<'a> {
    token: Option<&'a str>,
    /// The handler the caller named, if it named one.
    handler: Option<Handler>,
}

/// Why a URI is not one this portal opens, as `(error, text)`.
type Refusal = (&'static str, &'static str);

fn refusal(text: &'static str) -> Refusal {
    ("org.freedesktop.DBus.Error.InvalidArgs", text)
}

/// The scheme of the link `uri` names, when the portal opens it: one session's
/// in the grammar every program shares, or one the browser is handed, an `http` or
/// `https` scheme in any case, an authority after `//`, no whitespace or
/// control character, and a bounded length.
fn link(uri: &str) -> Result<&'static str, Refusal> {
    let (scheme, rest) = uri
        .split_once(':')
        .ok_or_else(|| refusal("the URI has no scheme"))?;
    let scheme = if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme.eq_ignore_ascii_case(SESSION_SCHEME) {
        return session_link::Target::parse(uri)
            .map(|_| SESSION_SCHEME)
            .ok_or_else(|| refusal("the URI is not td-mux://HOST or td-mux://HOST/SESSION"));
    } else if scheme.eq_ignore_ascii_case("file") {
        return Err((UNSUPPORTED_OPEN, UNSUPPORTED_FILE));
    } else {
        return Err((
            UNSUPPORTED_OPEN,
            "td OpenURI opens only http, https and td-mux",
        ));
    };
    if uri.len() > MAX_URI_BYTES {
        return Err(refusal("the URI is longer than the portal admits"));
    }
    let authority = rest
        .strip_prefix("//")
        .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or_default());
    if authority.is_none_or(str::is_empty)
        || uri.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(refusal("the URI is not one http or https link"));
    }
    Ok(scheme)
}

fn parse<'a>(call: &'a Message<'a>) -> Result<Parsed<'a>, Refusal> {
    if !exact_signature(call, "ssa{sv}") {
        return Err(refusal("OpenURI takes a parent, a URI and options"));
    }
    let [Value::Str(parent), Value::Str(uri), Value::Array(options)] = call.args() else {
        return Err(refusal("OpenURI takes a parent, a URI and options"));
    };
    if parent.len() > MAX_PARENT_BYTES {
        return Err(refusal("the parent window handle is too long"));
    }
    let scheme = link(uri)?;
    let Options { token, handler } = read_options(options, false)?;
    Ok(Parsed {
        uri,
        scheme,
        token,
        handler: handler.unwrap_or(Handler::Firefox),
    })
}

fn bus_call(
    serial: u32,
    member: &str,
    signature: &str,
    argument: Option<&str>,
) -> io::Result<Vec<u8>> {
    let builder = message::Builder::method_call(Endian::Little, BUS_PATH, Some(BUS_NAME), member)
        .destination(BUS_NAME)
        .serial(serial);
    match argument {
        Some(argument) => builder
            .body(signature, |writer| writer.string(argument))
            .map_err(wire_error)?,
        None => builder,
    }
    .encode()
    .map_err(message_error)
}

/// Firefox's remote command line: little-endian `argc`, one offset per
/// argument from the buffer's start, the working directory, then the
/// NUL-terminated arguments (toolkit/components/remote, `OpenURL(ay)`).
fn command_line(uri: &str) -> Option<Vec<u8>> {
    let directory = b"/\0";
    let arguments: [&[u8]; 2] = [b"firefox", uri.as_bytes()];
    let header = 4usize.checked_mul(arguments.len().checked_add(1)?)?;
    let mut buffer = Vec::with_capacity(
        header
            .checked_add(directory.len())?
            .checked_add(uri.len())?
            .checked_add(16)?,
    );
    buffer.extend_from_slice(&i32::try_from(arguments.len()).ok()?.to_le_bytes());
    let mut at = header.checked_add(directory.len())?;
    for argument in arguments {
        buffer.extend_from_slice(&i32::try_from(at).ok()?.to_le_bytes());
        at = at.checked_add(argument.len())?.checked_add(1)?;
    }
    buffer.extend_from_slice(directory);
    for argument in arguments {
        buffer.extend_from_slice(argument);
        buffer.push(0);
    }
    Some(buffer)
}

/// The call that hands `uri` to `handler`: a link or a file's URL, or for
/// td-pdf-view the copy's subdirectory, with its `name`.
fn open_call(
    serial: u32,
    unique: &str,
    handler: Handler,
    uri: &str,
    name: &str,
) -> io::Result<Vec<u8>> {
    let builder = match handler {
        Handler::Firefox => {
            let line = command_line(uri)
                .ok_or_else(|| io::Error::other("the browser command line overflowed"))?;
            message::Builder::method_call(
                Endian::Little,
                "/org/mozilla/firefox/Remote",
                Some("org.mozilla.firefox"),
                "OpenURL",
            )
            .body("ay", |writer| {
                writer.array("y", |writer| {
                    writer.append(&line);
                    Ok(())
                })
            })
        }
        Handler::Web => message::Builder::method_call(
            Endian::Little,
            "/org/td/web",
            Some("org.td.web"),
            "OpenURL",
        )
        .body("s", |writer| writer.string(uri)),
        Handler::Pdf => {
            message::Builder::method_call(Endian::Little, "/org/td/pdf", Some("org.td.pdf"), "Open")
                .body("ss", |writer| {
                    writer.string(uri)?;
                    writer.string(name)
                })
        }
    };
    builder
        .map_err(wire_error)?
        .destination(unique)
        .serial(serial)
        .encode()
        .map_err(message_error)
}

fn refuse(
    connection: &mut Connection,
    call: &Message<'_>,
    owner: &str,
    (name, text): Refusal,
) -> io::Result<()> {
    if call.flags & message::FLAG_NO_REPLY_EXPECTED != 0 {
        return Ok(());
    }
    let serial = connection.next_serial()?;
    connection.write_frame(&method_error(
        call.endian,
        serial,
        call.serial,
        owner,
        name,
        text,
    )?)
}

/// An `OpenFile` that arrived without the descriptor it names.
pub(super) fn refuse_open_file(connection: &mut Connection, call: &Message<'_>) -> io::Result<()> {
    let owner = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("OpenFile has no broker sender"))?;
    refuse(
        connection,
        call,
        owner,
        refusal("OpenFile takes a parent, one file descriptor and options"),
    )
}

/// The `handle_token` and `td.handler` of `options`, checking the types of
/// the options this interface defines and ignoring the rest, as the
/// specification asks. For a file `writable` must be false: Firefox is
/// handed a read-only copy. A link ignores it, as the specification does.
/// `td.handler` names `firefox`, the default, or `web`, once; a file is
/// Firefox's alone.
fn read_options<'a>(options: &'a wire::Seq<'a>, file: bool) -> Result<Options<'a>, Refusal> {
    let entries = options
        .values(MAX_PORTAL_OPTIONS)
        .map_err(|_| refusal("the request has too many options"))?;
    let mut token = None;
    let mut handler = None;
    for entry in &entries {
        let pair = entry
            .as_seq()
            .and_then(|pair| pair.values(2).ok())
            .ok_or_else(|| refusal("a request option is malformed"))?;
        let [Value::Str(key), Value::Variant(value)] = pair.as_slice() else {
            return Err(refusal("a request option has the wrong shape"));
        };
        let expected = match *key {
            "handle_token" | "activation_token" | HANDLER_OPTION => "s",
            "writable" | "ask" => "b",
            _ => continue,
        };
        if value.signature() != expected {
            return Err(refusal("a request option has the wrong type"));
        }
        if *key == HANDLER_OPTION {
            let values = value
                .values(1)
                .map_err(|_| refusal("td.handler has a malformed variant"))?;
            let (Some(Value::Str(text)), None) = (values.first(), handler) else {
                return Err(refusal("td.handler must appear once as a string"));
            };
            let named = Handler::named(text)
                .ok_or_else(|| refusal("td.handler names firefox, web or pdf"))?;
            if file && named == Handler::Web {
                return Err((UNSUPPORTED_OPEN, "td-web opens links, not files"));
            }
            if !file && named == Handler::Pdf {
                return Err((UNSUPPORTED_OPEN, "td-pdf-view opens files, not links"));
            }
            handler = Some(named);
            continue;
        }
        if *key == "writable" {
            if file && value.values(1).ok().as_deref() == Some(&[Value::Bool(true)][..]) {
                return Err((
                    UNSUPPORTED_OPEN,
                    "td hands the handler a read-only copy; writable is not supported",
                ));
            }
            continue;
        }
        if *key != "handle_token" {
            continue;
        }
        let values = value
            .values(1)
            .map_err(|_| refusal("handle_token has a malformed variant"))?;
        let (Some(Value::Str(text)), None) = (values.first(), token) else {
            return Err(refusal("handle_token must appear once as a string"));
        };
        if !handles::valid_token(text) {
            return Err(refusal("handle_token is not a valid object-path element"));
        }
        token = Some(*text);
    }
    Ok(Options { token, handler })
}

/// OpenFile: takes the one descriptor and what it is, so the handler it
/// goes to, chosen on the card for a PDF, is handed a copy in its own
/// handoff directory.
pub(super) fn begin_file(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
    mut files: Vec<fs::File>,
) -> io::Result<()> {
    let owner = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("OpenFile has no broker sender"))?;
    let (token, named) = match parse_file(call) {
        Ok(options) => (options.token, options.handler),
        Err(why) => return refuse(connection, call, owner, why),
    };
    let (Some(file), true) = (files.pop(), files.is_empty()) else {
        return refuse_open_file(connection, call);
    };
    if let Some(why) = full(state, owner) {
        return refuse(connection, call, owner, why);
    }
    // The handle is held before the file is looked at, so a refused token
    // costs nothing.
    let Some(path) = reserve(connection, state, call, owner, token)? else {
        return Ok(());
    };
    // What can be refused is refused before any handler is found or any
    // card is shown; the copy waits for the handler.
    let refused = |state: &mut ServiceState, connection: &mut Connection, text| {
        state.handles.retire(&path);
        eprintln!("TD-PORTAL-OPEN-URI app=- scheme=file handler=- response=- outcome=not-copied");
        refuse(connection, call, owner, (UNSUPPORTED_OPEN, text))
    };
    if let Err(text) = handoff::admissible(&file) {
        return refused(state, connection, text);
    }
    let name = handoff::descriptor_name(&file);
    let mut head = [0u8; td_ui::viewer::HEAD];
    let head_len = handoff::head(&file, &mut head);
    let first = head.get(..head_len).unwrap_or_default();
    // A PDF by its name and its signature, or by the caller's word that it
    // is one, the signature still required (td-ui's `viewer::is_pdf`).
    let named_pdf = td_ui::viewer::is_pdf("application/octet-stream", Some(&name), first);
    let signed = td_ui::viewer::is_pdf("application/pdf", None, first);
    let (handler, handlers) = match named {
        Some(Handler::Pdf) if !signed => {
            return refused(state, connection, "td-pdf-view opens PDF documents alone");
        }
        Some(handler) => (handler, handler.app_id()),
        // A PDF goes to either handler, the person's to choose; each is
        // offered only while its handoff view is there to copy into.
        None if named_pdf && state.pdf_handoff.0.available() => {
            if state.handoff.available() {
                (Handler::Firefox, PDF_HANDLERS)
            } else {
                (Handler::Pdf, Handler::Pdf.app_id())
            }
        }
        None => (Handler::Firefox, Handler::Firefox.app_id()),
    };
    let link = Link {
        uri: String::new(),
        scheme: "file",
        handler,
    };
    let job = FileJob {
        file,
        name,
        head,
        head_len,
        handlers,
    };
    start(connection, state, call, owner, path, link, Some(job))
}

/// OpenFile's arguments: an empty or bounded parent, exactly one received
/// descriptor at index 0, and options.
fn parse_file<'a>(call: &'a Message<'a>) -> Result<Options<'a>, Refusal> {
    if !exact_signature(call, "sha{sv}") {
        return Err(refusal(
            "OpenFile takes a parent, one file descriptor and options",
        ));
    }
    let [Value::Str(parent), Value::UnixFd(0), Value::Array(options)] = call.args() else {
        return Err(refusal(
            "OpenFile takes a parent, one file descriptor and options",
        ));
    };
    if parent.len() > MAX_PARENT_BYTES {
        return Err(refusal("the parent window handle is too long"));
    }
    read_options(options, true)
}

/// Whether the caller, now authenticated, already has `PER_OWNER`
/// requests besides this one across its bus connections: an application
/// by its name, and every caller without one, the session's own uid, as
/// one. The bound per bus connection is the caller's before it is known.
fn per_application_full(state: &ServiceState, app: Option<&str>) -> bool {
    state
        .open_uris
        .values()
        .filter(|other| other.stage != Stage::Caller && other.app.as_deref() == app)
        .count()
        >= PER_OWNER
}

/// Why a new request from `owner` is refused for the request bound, if it is.
fn full(state: &ServiceState, owner: &str) -> Option<Refusal> {
    (state.open_uris.len() >= LIMIT
        || state
            .open_uris
            .values()
            .filter(|pending| pending.owner == owner)
            .count()
            >= PER_OWNER)
        .then_some((
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "too many OpenURI requests are pending",
        ))
}

pub(super) fn begin(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
) -> io::Result<()> {
    let owner = call
        .fields
        .sender
        .ok_or_else(|| io::Error::other("OpenURI has no broker sender"))?;
    let parsed = match parse(call) {
        Ok(parsed) => parsed,
        Err(why) => return refuse(connection, call, owner, why),
    };
    if let Some(why) = full(state, owner) {
        return refuse(connection, call, owner, why);
    }
    let Some(path) = reserve(connection, state, call, owner, parsed.token)? else {
        return Ok(());
    };
    let link = Link {
        uri: parsed.uri.to_string(),
        scheme: parsed.scheme,
        handler: parsed.handler,
    };
    start(connection, state, call, owner, path, link, None)
}

/// Files `pending` under `key`, the serial of the call it waits on or, for
/// a card or a picked handler, a serial never sent. The map is bounded by
/// `full`'s limits at the request; a request moves between keys, never
/// adds to them.
fn keep(state: &mut ServiceState, key: u32, pending: Pending) {
    state.open_uris.insert(key, pending);
}
/// What a request hands a browser, and which browser.
struct Link {
    uri: String,
    scheme: &'static str,
    handler: Handler,
}

/// Reserves the caller's Request, or refuses the call and returns None.
fn reserve(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
    owner: &str,
    token: Option<&str>,
) -> io::Result<Option<String>> {
    let token = token.map_or_else(|| format!("td_{}", call.serial), str::to_string);
    let refused = match state.handles.reserve(HandleKind::Request, owner, &token) {
        Ok(path) => return Ok(Some(path)),
        Err(ReserveError::InvalidOwner) => {
            return Err(io::Error::other(
                "the broker assigned a sender outside td-busd's unique-name shape",
            ))
        }
        Err(ReserveError::InvalidToken) => {
            refusal("handle_token is not a valid object-path element")
        }
        Err(ReserveError::Duplicate) => (
            "org.freedesktop.portal.Error.Exists",
            "that request handle is already active",
        ),
        Err(ReserveError::OwnerFull | ReserveError::Full) => (
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "this portal has too many active handles",
        ),
    };
    refuse(connection, call, owner, refused).map(|()| None)
}

/// Answers the call with its reserved Request `path` and asks who the
/// caller is: the first stage of handing `link` to its browser.
fn start(
    connection: &mut Connection,
    state: &mut ServiceState,
    call: &Message<'_>,
    owner: &str,
    path: String,
    link: Link,
    file: Option<FileJob>,
) -> io::Result<()> {
    let Link {
        uri,
        scheme,
        handler,
    } = link;
    if call.flags & message::FLAG_NO_REPLY_EXPECTED == 0 {
        let serial = connection.next_serial()?;
        connection.write_frame(&method_return(
            call.endian,
            serial,
            call.serial,
            owner,
            "o",
            |writer| writer.object_path(&path),
        )?)?;
    }
    let serial = connection.next_serial()?;
    let query = credentials_query(serial, owner)?;
    keep(
        state,
        serial,
        Pending {
            owner: owner.to_string(),
            path,
            endian: call.endian,
            uri,
            scheme,
            handler,
            app: None,
            unconfined: false,
            stage: Stage::Caller,
            candidates: Vec::new(),
            impostor: false,
            file,
            chosen: false,
            copy_name: String::new(),
            joined: false,
            chooser: None,
            copying: None,
            deadline: Instant::now() + EXCHANGE_TIMEOUT,
        },
    );
    connection.write_frame(&query)
}

/// The held names under `handler`'s grant, in order, at most
/// `MAX_CANDIDATES` of them.
fn remote_names(reply: &Message<'_>, handler: Handler) -> Vec<String> {
    let [Value::Array(names)] = reply.args() else {
        return Vec::new();
    };
    let mut held = names
        .values(MAX_LISTED_NAMES)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| name.as_str())
        .filter(|name| {
            name.strip_prefix(handler.prefix())
                .is_some_and(|rest| !rest.is_empty())
                && name::valid_well_known_name(name)
        })
        .map(str::to_string)
        .collect::<Vec<_>>();
    held.sort_unstable();
    held.truncate(MAX_CANDIDATES);
    held
}

/// Whether `reply` answers `pending`'s outstanding call from the peer it
/// was sent to. At `OpenURL` the bus may answer for a browser that left.
fn answers(connection: &Connection, pending: &Pending, reply: &Message<'_>) -> bool {
    let from_bus = reply.fields.sender == Some(BUS_NAME);
    let from = match &pending.stage {
        Stage::Open { unique } => {
            reply.fields.sender == Some(unique.as_str())
                || (from_bus && reply.kind == MessageType::Error)
        }
        _ => from_bus,
    };
    from && matches!(reply.kind, MessageType::MethodReturn | MessageType::Error)
        && reply.fields.destination == connection.unique.as_deref()
}

/// Asks who holds the next candidate name. With none left, a link fails;
/// a file asks the person to choose its handler on the compositor's card,
/// or, once they have, waits for the handler's name to appear.
fn next_candidate(
    connection: &mut Connection,
    state: &mut ServiceState,
    mut pending: Pending,
) -> io::Result<bool> {
    let Some(name) = pending.candidates.pop() else {
        if pending.file.is_some() && pending.chosen {
            pending.stage = Stage::Waiting;
            let key = connection.next_serial()?;
            keep(state, key, pending);
            return Ok(true);
        }
        if pending.file.is_some() {
            return choose(connection, state, pending);
        }
        let outcome = if pending.impostor {
            "unauthenticated-browser"
        } else {
            "no-browser"
        };
        return finish(connection, state, pending, FAILED, outcome);
    };
    let serial = connection.next_serial()?;
    let call = bus_call(serial, "GetNameOwner", "s", Some(&name))?;
    pending.stage = Stage::Owner;
    keep(state, serial, pending);
    connection.write_frame(&call)?;
    Ok(true)
}

/// A key for a caller's cooldown: its application, or no application, and
/// apart for sessions, so that a page whose links are cancelled does not keep
/// its browser from asking about a document. No application's name has a NUL.
fn caller_key(app: Option<&str>, session: bool) -> u64 {
    app.unwrap_or("")
        .bytes()
        .chain(session.then_some(0))
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Asks the compositor for a session's card, or for the open-with card (td-pdf/DESIGN.md §8.5,
/// "Open with"): one card at a time, none for a caller whose last card
/// closed without a pick less than `CHOOSER_COOLDOWN` before, and none
/// where the copy could not be made. A file for a handler the person
/// already picked and that is still starting joins that wait instead. The
/// request waits keyed by a serial never sent, for the card's answer.
fn choose(
    connection: &mut Connection,
    state: &mut ServiceState,
    mut pending: Pending,
) -> io::Result<bool> {
    let now = Instant::now();
    let handler = pending.handler;
    // A request the person picked this handler for on a card, anywhere
    // between the pick and its handing on; a request that joined one is
    // never joined itself, and takes its deadline, so a pick that never
    // starts cannot be kept alive by joining.
    // Only a file whose one handler adds a document is joined to a pick:
    // a set the person chooses from has a card of its own.
    let joinable = pending
        .file
        .as_ref()
        .is_some_and(|job| !job.chosen_on_a_card(handler));
    let starting = state
        .open_uris
        .values()
        .filter(|other| {
            joinable
                && other.chosen
                && !other.joined
                && other.handler == handler
                && matches!(
                    other.stage,
                    Stage::Names | Stage::Owner | Stage::Browser { .. } | Stage::Waiting
                )
        })
        .map(|other| other.deadline)
        .min();
    if let Some(deadline) = starting {
        pending.chosen = true;
        pending.joined = true;
        pending.stage = Stage::Waiting;
        pending.deadline = deadline;
        let key = connection.next_serial()?;
        keep(state, key, pending);
        return Ok(true);
    }
    let busy = state
        .open_uris
        .values()
        .any(|other| other.stage == Stage::Choosing);
    let caller = caller_key(pending.app.as_deref(), pending.session());
    let cooling = state
        .chooser_unpicked
        .iter()
        .flatten()
        .any(|(key, closed)| {
            *key == caller && now.saturating_duration_since(*closed) < CHOOSER_COOLDOWN
        });
    if busy || cooling {
        return finish(connection, state, pending, FAILED, "chooser-busy");
    }
    if state.chooser_events.is_none() {
        return finish(connection, state, pending, FAILED, "chooser-unavailable");
    }
    let asks = if pending.session() {
        chooser::Asks::Session(std::mem::take(&mut pending.uri))
    } else {
        // A card whose pick could only end in a failed copy is not shown:
        // each handler offered has its handoff view.
        let handlers = pending.file.as_ref().map_or("", |job| job.handlers);
        let viewable = handlers.split(' ').all(|name| match name {
            "pdf" => state.pdf_handoff.0.available(),
            _ => state.handoff.available(),
        });
        let Some(job) = pending.file.as_mut().filter(|_| viewable) else {
            return finish(connection, state, pending, FAILED, "not-copied");
        };
        chooser::Asks::Handler {
            handlers,
            file: std::mem::take(&mut job.name),
        }
    };
    let key = connection.next_serial()?;
    // The caller stays on the request for its record and its cooldown; the
    // card gets its own copy of the name.
    let config = chooser::ChooserConfig {
        socket: FILE_CHOOSER_SOCKET,
        asks,
        caller: pending.app.clone().unwrap_or_default(),
        connector: Arc::clone(&state.chooser_connector),
    };
    let started = match state.chooser_events.as_ref() {
        Some(events) => (state.start_chooser.0)(config, key, events),
        None => Err("the portal service is not running".into()),
    };
    if let Err(why) = started {
        eprintln!("td-portal: open-with: {why}");
        return finish(connection, state, pending, FAILED, "chooser-failed");
    }
    pending.stage = Stage::Choosing;
    pending.deadline = now.checked_add(CHOOSER_TIMEOUT).unwrap_or(now);
    keep(state, key, pending);
    Ok(true)
}

/// The open-with request's progress, from its worker.
pub(super) fn chooser_notice(
    connection: &mut Connection,
    state: &mut ServiceState,
    key: u32,
    notice: chooser::Notice,
) -> io::Result<()> {
    let live = state
        .open_uris
        .get(&key)
        .is_some_and(|pending| pending.stage == Stage::Choosing);
    match notice {
        chooser::Notice::Connected(stream) => {
            match state.open_uris.get_mut(&key).filter(|_| live) {
                Some(pending) => pending.chooser = Some(stream),
                // A request that ended before its card connected withdraws
                // the card at once.
                None => {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            }
            Ok(())
        }
        chooser::Notice::Answered(answer, config) => {
            if !live {
                return Ok(());
            }
            let Some(mut pending) = state.open_uris.remove(&key) else {
                return Ok(());
            };
            pending.chooser = None;
            if let (Some(job), chooser::Asks::Handler { file, .. }) =
                (pending.file.as_mut(), config.asks)
            {
                job.name = file;
            }
            // The handler picked, one of those the card offered.
            let offered = pending.file.as_ref().map_or("", |job| job.handlers);
            let picked = |name: &str| {
                offered
                    .split(' ')
                    .any(|handler| handler == name)
                    .then(|| Handler::named(name))
                    .flatten()
            };
            match answer {
                // Its terminal says how it goes, to the person alone.
                Ok(chooser::Answer::Chosen(name))
                    if pending.session() && name == chooser::SESSION =>
                {
                    finish(connection, state, pending, 0, "opened").map(|_| ())
                }
                Ok(chooser::Answer::Chosen(name)) if picked(&name).is_some() => {
                    let now = Instant::now();
                    if let Some(handler) = picked(&name) {
                        pending.handler = handler;
                    }
                    pending.chosen = true;
                    pending.deadline = now.checked_add(CHOSEN_TIMEOUT).unwrap_or(now);
                    look_again(connection, state, pending)
                }
                Ok(chooser::Answer::Cancelled) => {
                    unpicked(state, &pending);
                    finish(connection, state, pending, CANCELLED, "cancelled").map(|_| ())
                }
                Ok(chooser::Answer::Chosen(_) | chooser::Answer::Refused) => {
                    finish(connection, state, pending, FAILED, "not-chosen").map(|_| ())
                }
                Err(why) => {
                    eprintln!("td-portal: open-with: {why}");
                    unpicked(state, &pending);
                    finish(connection, state, pending, FAILED, "chooser-failed").map(|_| ())
                }
            }
        }
    }
}

/// Records that `pending`'s card closed without a pick, for its caller's
/// cooldown: in its caller's slot, or the oldest.
fn unpicked(state: &mut ServiceState, pending: &Pending) {
    let caller = caller_key(pending.app.as_deref(), pending.session());
    let now = Instant::now();
    let slots = &mut state.chooser_unpicked;
    let at = slots
        .iter()
        .position(|slot| slot.is_some_and(|(key, _)| key == caller))
        .or_else(|| slots.iter().position(Option::is_none))
        .or_else(|| {
            slots
                .iter()
                .enumerate()
                .min_by_key(|(_, slot)| slot.map(|(_, closed)| closed))
                .map(|(at, _)| at)
        });
    if let Some(slot) = at.and_then(|at| slots.get_mut(at)) {
        *slot = Some((caller, now));
    }
}

/// Lists the bus names again for a request whose handler the person
/// picked, so a handler that has taken its name is found.
fn look_again(
    connection: &mut Connection,
    state: &mut ServiceState,
    mut pending: Pending,
) -> io::Result<()> {
    let serial = connection.next_serial()?;
    let call = bus_call(serial, "ListNames", "", None)?;
    pending.stage = Stage::Names;
    pending.impostor = false;
    keep(state, serial, pending);
    connection.write_frame(&call)
}

/// Looks again for every request waiting on a picked handler's name: on
/// the owner audit, and when a name changes owner.
pub(super) fn look_for_picked(
    connection: &mut Connection,
    state: &mut ServiceState,
) -> io::Result<()> {
    // Each found is put back under a sent serial in another stage, so the
    // next search finds the next one.
    while let Some(key) = state
        .open_uris
        .iter()
        .find_map(|(key, pending)| (pending.stage == Stage::Waiting).then_some(*key))
    {
        let Some(pending) = state.open_uris.remove(&key) else {
            break;
        };
        look_again(connection, state, pending)?;
    }
    Ok(())
}

pub(super) fn reply(
    connection: &mut Connection,
    state: &mut ServiceState,
    reply: &Message<'_>,
) -> io::Result<bool> {
    let Some(serial) = reply.fields.reply_serial else {
        return Ok(false);
    };
    if let Some(unique) = state.open_uri_stale.get(&serial) {
        let late = reply.fields.sender == Some(unique.as_str())
            || (reply.fields.sender == Some(BUS_NAME) && reply.kind == MessageType::Error);
        if late && reply.fields.destination == connection.unique.as_deref() {
            state.open_uri_stale.remove(&serial);
        }
        return Ok(true);
    }
    let Some(pending) = state.open_uris.get(&serial) else {
        return Ok(false);
    };
    if !answers(connection, pending, reply) {
        return Ok(true);
    }
    let mut pending = state
        .open_uris
        .remove(&serial)
        .ok_or_else(|| io::Error::other("an OpenURI request disappeared"))?;
    let failed = reply.kind == MessageType::Error;
    let (next, call) = match std::mem::replace(&mut pending.stage, Stage::Caller) {
        Stage::Caller => {
            // An error reply is no answer either way.
            let caller = credentials_app_id(reply, state.application_policy.as_ref());
            pending.unconfined = matches!(caller, Ok(None));
            pending.app = caller.ok().flatten();
            // The request bound, per application now that it is known, so
            // one application's many bus connections share one allowance.
            if per_application_full(state, pending.app.as_deref()) {
                return finish(connection, state, pending, FAILED, "too-many-requests");
            }
            // A session, and a file whose set the person must choose from, go to the
            // card at once: no running handler stands in for the choice.
            let card = pending
                .file
                .as_ref()
                .is_some_and(|job| job.chosen_on_a_card(pending.handler));
            if card || pending.session() {
                return choose(connection, state, pending);
            }
            let serial = connection.next_serial()?;
            (
                Stage::Names,
                (serial, bus_call(serial, "ListNames", "", None)?),
            )
        }
        Stage::Names => {
            pending.candidates = if failed {
                Vec::new()
            } else {
                remote_names(reply, pending.handler)
            };
            pending.candidates.reverse();
            return next_candidate(connection, state, pending);
        }
        Stage::Owner => {
            let unique = match reply.args() {
                [Value::Str(unique)] if !failed && name::valid_unique_name(unique) => {
                    (*unique).to_string()
                }
                // The holder left between the listing and the lookup.
                _ => return next_candidate(connection, state, pending),
            };
            let serial = connection.next_serial()?;
            let call = credentials_query(serial, &unique)?;
            (Stage::Browser { unique }, (serial, call))
        }
        Stage::Browser { unique } => {
            if failed {
                return next_candidate(connection, state, pending);
            }
            let browser = credentials_app_id(reply, state.application_policy.as_ref())
                .ok()
                .flatten()
                .as_deref()
                == Some(pending.handler.app_id());
            if !browser {
                pending.impostor = true;
                return next_candidate(connection, state, pending);
            }
            if browser_calls(state) >= MAX_BROWSER_CALLS {
                return finish(connection, state, pending, FAILED, "browser-unresponsive");
            }
            // A file is copied only now, its handler found: into the
            // handoff that handler reads, under the name captured at the
            // request, still beginning with the bytes read then.
            if let Some(job) = pending.file.take() {
                if !handoff::on_the_loop(&job.file) {
                    pending.file = Some(job);
                    return queue_copy(connection, state, pending, unique);
                }
                let view = view_of(state, pending.handler);
                match view.copy(&job.file, &job.name, job.head()) {
                    Ok(copied) => pending.hand(&copied, job.name),
                    Err(why) => return not_copied(connection, state, pending, why),
                }
            }
            return hand_on(connection, state, pending, unique);
        }
        // No call is sent under the key of a request in one of these.
        stage @ (Stage::Choosing
        | Stage::Waiting
        | Stage::Queued { .. }
        | Stage::Copying { .. }) => {
            pending.stage = stage;
            keep(state, serial, pending);
            return Ok(true);
        }
        Stage::Open { .. } => {
            return if failed {
                finish(connection, state, pending, FAILED, "browser-refused")
            } else {
                finish(connection, state, pending, 0, "opened")
            };
        }
    };
    pending.stage = next;
    let (serial, frame) = call;
    keep(state, serial, pending);
    connection.write_frame(&frame)?;
    Ok(true)
}

/// The handoff a file for `handler` is copied into.
fn view_of(state: &mut ServiceState, handler: Handler) -> &mut handoff::Handoff {
    match handler {
        Handler::Pdf => &mut state.pdf_handoff.0,
        Handler::Firefox | Handler::Web => &mut state.handoff,
    }
}

/// Sends the handler at `unique` what `pending` hands it.
fn hand_on(
    connection: &mut Connection,
    state: &mut ServiceState,
    mut pending: Pending,
    unique: String,
) -> io::Result<bool> {
    let serial = connection.next_serial()?;
    let call = open_call(
        serial,
        &unique,
        pending.handler,
        &pending.uri,
        &pending.copy_name,
    )?;
    pending.stage = Stage::Open { unique };
    keep(state, serial, pending);
    connection.write_frame(&call)?;
    Ok(true)
}

fn not_copied(
    connection: &mut Connection,
    state: &mut ServiceState,
    pending: Pending,
    why: &str,
) -> io::Result<bool> {
    eprintln!("td-portal: OpenFile: {why}");
    finish(connection, state, pending, FAILED, "not-copied")
}

/// Has a file too large for the loop copied by the worker, in its turn. The
/// request waits with its open file in the portal's own table, which the
/// request bounds hold and which a closed one leaves at once: there is one
/// worker and one copy being written, whatever callers open and close.
fn queue_copy(
    connection: &mut Connection,
    state: &mut ServiceState,
    mut pending: Pending,
    unique: String,
) -> io::Result<bool> {
    let key = connection.next_serial()?;
    let now = Instant::now();
    pending.deadline = now.checked_add(COPY_TIMEOUT).unwrap_or(now);
    pending.stage = Stage::Queued { unique };
    keep(state, key, pending);
    copy_next(connection, state).map(|()| true)
}

/// Starts the worker on the copy that has waited longest, unless it still
/// has one. The loop takes the result as `ServiceEvent::Copied`.
fn copy_next(connection: &mut Connection, state: &mut ServiceState) -> io::Result<()> {
    while state
        .copy_worker
        .as_ref()
        .is_none_or(|worker| worker.thread.is_finished())
    {
        let first = state
            .open_uris
            .iter()
            .find(|(_, pending)| matches!(pending.stage, Stage::Queued { .. }))
            .map(|(key, _)| *key);
        let Some((key, mut pending)) =
            first.and_then(|key| state.open_uris.remove(&key).map(|pending| (key, pending)))
        else {
            return Ok(());
        };
        match start_copy(state, key, &mut pending) {
            Ok(()) => keep(state, key, pending),
            Err(why) => {
                not_copied(connection, state, pending, why)?;
            }
        }
    }
    Ok(())
}

fn start_copy(
    state: &mut ServiceState,
    key: u32,
    pending: &mut Pending,
) -> Result<(), &'static str> {
    const NO_WORKER: &str = "no worker for the copy";
    let events = state
        .chooser_events
        .as_ref()
        .map(mpsc::SyncSender::clone)
        .ok_or(NO_WORKER)?;
    let job = pending.file.take().ok_or(NO_WORKER)?;
    let handler = pending.handler;
    let target = view_of(state, handler).target();
    let stop = Arc::new(AtomicBool::new(false));
    pending.copying = Some(Arc::clone(&stop));
    let thread = thread::Builder::new()
        .name("td-portal-copy".into())
        .spawn(move || {
            let most = handoff::MAX_FILE_BYTES;
            let result = target.fill(&job.file, &job.name, job.head(), most, &stop);
            // The service has ended when this fails, and clears the view
            // when it starts again.
            let _ = events.send(ServiceEvent::Copied {
                key,
                handler,
                name: job.name,
                result,
            });
        })
        .map_err(|_| NO_WORKER)?;
    state.copy_worker = Some(CopyWorker { key, thread });
    let now = Instant::now();
    pending.deadline = now.checked_add(COPY_TIMEOUT).unwrap_or(now);
    if let Stage::Queued { unique } = &mut pending.stage {
        pending.stage = Stage::Copying {
            unique: std::mem::take(unique),
        };
    }
    Ok(())
}

/// Takes the worker's result, and gives it the next copy.
pub(super) fn copied(
    connection: &mut Connection,
    state: &mut ServiceState,
    key: u32,
    handler: Handler,
    name: String,
    result: Result<handoff::Copied, &'static str>,
) -> io::Result<()> {
    let ended = |worker: &mut CopyWorker| worker.key == key;
    if let Some(worker) = state.copy_worker.take_if(ended) {
        // It has sent its last word, so this waits for no copy.
        let _ = thread::JoinHandle::join(worker.thread);
    }
    take_copy(connection, state, key, handler, name, result)?;
    copy_next(connection, state)
}

/// A worker's copy, handed on when its request still waits for it.
fn take_copy(
    connection: &mut Connection,
    state: &mut ServiceState,
    key: u32,
    handler: Handler,
    name: String,
    result: Result<handoff::Copied, &'static str>,
) -> io::Result<()> {
    let unique = match state
        .open_uris
        .get_mut(&key)
        .map(|pending| &mut pending.stage)
    {
        Some(Stage::Copying { unique }) => std::mem::take(unique),
        _ => {
            if let Ok(copied) = result {
                view_of(state, handler).discard(&copied);
            }
            return Ok(());
        }
    };
    let Some(mut pending) = state.open_uris.remove(&key) else {
        return Ok(());
    };
    pending.copying = None;
    let done = match result {
        Err(why) => not_copied(connection, state, pending, why),
        // Not kept, so it takes no older copy's place.
        Ok(copied) if browser_calls(state) >= MAX_BROWSER_CALLS => {
            view_of(state, handler).discard(&copied);
            finish(connection, state, pending, FAILED, "browser-unresponsive")
        }
        Ok(copied) => {
            view_of(state, handler).keep(&copied);
            pending.hand(&copied, name);
            pending.deadline = Instant::now() + EXCHANGE_TIMEOUT;
            hand_on(connection, state, pending, unique)
        }
    };
    done.map(|_| ())
}

/// Drops every request on `path`, which its caller closed, so none sends
/// its link after the close or answers a later request on the same path.
pub(super) fn close(state: &mut ServiceState, path: &str) {
    abandon(state, |pending| pending.path == path, 1, "closed");
}

/// Drops every request whose caller left the bus, and forgets expired
/// calls to a browser that left, which the broker no longer holds.
pub(super) fn depart(state: &mut ServiceState, owner: &str) {
    abandon(
        state,
        |pending| pending.owner == owner,
        FAILED,
        "caller-departed",
    );
    state.open_uri_stale.retain(|_, unique| unique != owner);
}

/// Drops the requests `abandoned` selects. A browser call already sent
/// stays counted as stale: the broker holds it until the browser answers.
fn abandon(
    state: &mut ServiceState,
    abandoned: impl Fn(&Pending) -> bool,
    response: u32,
    outcome: &str,
) {
    let serials = state
        .open_uris
        .iter()
        .filter_map(|(serial, pending)| abandoned(pending).then_some(*serial))
        .collect::<Vec<_>>();
    for serial in serials {
        if let Some(mut pending) = state.open_uris.remove(&serial) {
            eprintln!("{}", record(&pending, response, outcome));
            match std::mem::replace(&mut pending.stage, Stage::Caller) {
                Stage::Open { unique } => {
                    state.open_uri_stale.insert(serial, unique);
                }
                // A card withdrawn with its request counts for the
                // caller's cooldown, as a cancel does.
                Stage::Choosing => unpicked(state, &pending),
                _ => {}
            }
        }
    }
}

/// Answers `pending` with `response` unless its caller closed the request
/// or left, and records the outcome without the link itself.
fn finish(
    connection: &mut Connection,
    state: &mut ServiceState,
    pending: Pending,
    response: u32,
    outcome: &str,
) -> io::Result<bool> {
    eprintln!("{}", record(&pending, response, outcome));
    if state.handles.retire(&pending.path) {
        let serial = connection.next_serial()?;
        connection.write_frame(&response_signal(
            pending.endian,
            serial,
            &pending.path,
            &pending.owner,
            response,
            (response == FAILED && tells(&pending, outcome)).then_some(outcome),
        )?)?;
    }
    Ok(true)
}

/// Whether the caller learns why its link did not open. An application learns
/// nothing of which others run, but td-web of Firefox. A program of the
/// person's own can list the names on the bus itself, and with this can wait
/// for the browser it has just started.
fn tells(pending: &Pending, outcome: &str) -> bool {
    matches!(pending.scheme, "http" | "https")
        && match pending.app.as_deref() {
            Some("web") => {
                pending.handler == Handler::Firefox && matches!(outcome, "no-browser" | "timed-out")
            }
            Some(_) => false,
            None => pending.unconfined && outcome == "no-browser",
        }
}

fn record(pending: &Pending, response: u32, outcome: &str) -> String {
    // A file offered to several handlers has none until the person picks, and
    // a session has none.
    let handler = match &pending.file {
        Some(job) if job.handlers.contains(' ') && !pending.chosen => "-",
        _ if pending.session() => "-",
        _ => pending.handler.app_id(),
    };
    format!(
        "TD-PORTAL-OPEN-URI app={} scheme={} handler={handler} response={response} outcome={outcome}",
        pending.app.as_deref().unwrap_or("-"),
        pending.scheme,
    )
}

fn response_signal(
    endian: Endian,
    serial: u32,
    path: &str,
    destination: &str,
    response: u32,
    reason: Option<&str>,
) -> io::Result<Vec<u8>> {
    message::Builder::signal(endian, path, handles::REQUEST_INTERFACE, "Response")
        .destination(destination)
        .serial(serial)
        .body("ua{sv}", |writer| {
            writer.uint32(response);
            writer.array("{sv}", |writer| match reason {
                None => Ok(()),
                Some(reason) => writer.dict_entry(|writer| {
                    writer.string("td.failure")?;
                    writer.variant("s", |writer| writer.string(reason))
                }),
            })
        })
        .map_err(wire_error)?
        .encode()
        .map_err(message_error)
}

/// The browser calls the broker is holding for the portal: live ones and
/// expired ones still unanswered.
fn browser_calls(state: &ServiceState) -> usize {
    state
        .open_uris
        .values()
        .filter(|pending| matches!(pending.stage, Stage::Open { .. }))
        .count()
        .saturating_add(state.open_uri_stale.len())
}

/// Fails every request whose exchange outlived its deadline. An unanswered
/// browser call is remembered until the browser answers or leaves.
pub(super) fn expire(connection: &mut Connection, state: &mut ServiceState) -> io::Result<()> {
    let now = Instant::now();
    let expired = state
        .open_uris
        .iter()
        .filter_map(|(serial, pending)| (pending.deadline <= now).then_some(*serial))
        .collect::<Vec<_>>();
    for serial in expired {
        if let Some(pending) = state.open_uris.remove(&serial) {
            if let Stage::Open { unique } = &pending.stage {
                state.open_uri_stale.insert(serial, unique.clone());
            }
            if pending.stage == Stage::Choosing {
                unpicked(state, &pending);
            }
            finish(connection, state, pending, FAILED, "timed-out")?;
        }
    }
    copy_next(connection, state)
}

#[cfg(test)]
#[path = "../../td-mux-core/src/link_table.rs"]
mod session_table;

#[cfg(test)]
mod tests {
    use super::*;

    fn call(signature: &str, fill: impl FnOnce(&mut Writer) -> Result<(), WireError>) -> Vec<u8> {
        message::Builder::method_call(Endian::Little, PORTAL_PATH, Some(INTERFACE), "OpenURI")
            .destination(PORTAL_NAME)
            .sender(":1.7")
            .serial(9)
            .body(signature, fill)
            .unwrap()
            .encode()
            .unwrap()
    }

    fn open(uri: &str, token: Option<&str>) -> Vec<u8> {
        call("ssa{sv}", |writer| {
            writer.string("")?;
            writer.string(uri)?;
            writer.array("{sv}", |writer| {
                if let Some(token) = token {
                    writer.dict_entry(|writer| {
                        writer.string("handle_token")?;
                        writer.variant("s", |writer| writer.string(token))
                    })?;
                }
                writer.dict_entry(|writer| {
                    writer.string("unknown-future-option")?;
                    writer.variant("u", |writer| {
                        writer.uint32(1);
                        Ok(())
                    })
                })
            })
        })
    }

    fn parsed(frame: &[u8]) -> Result<(String, bool, Option<String>), Refusal> {
        let (message, _) = message::decode(frame, 0).unwrap();
        parse(&message).map(|parsed| {
            (
                parsed.uri.to_string(),
                parsed.scheme == "https",
                parsed.token.map(str::to_string),
            )
        })
    }

    #[test]
    fn only_one_http_or_https_link_is_handed_on() {
        assert_eq!(
            parsed(&open("https://example.org/a?b=c#d", Some("t1"))),
            Ok((
                "https://example.org/a?b=c#d".into(),
                true,
                Some("t1".into())
            ))
        );
        assert_eq!(
            parsed(&open("HTTP://example.org/", None)),
            Ok(("HTTP://example.org/".into(), false, None))
        );
        for (uri, error) in [
            ("file:///etc/passwd", UNSUPPORTED_OPEN),
            ("FILE:///tmp/x", UNSUPPORTED_OPEN),
            ("mailto:a@example.org", UNSUPPORTED_OPEN),
            ("javascript:alert(1)", UNSUPPORTED_OPEN),
            (
                "https:example.org",
                "org.freedesktop.DBus.Error.InvalidArgs",
            ),
            ("https://", "org.freedesktop.DBus.Error.InvalidArgs"),
            ("https://a b", "org.freedesktop.DBus.Error.InvalidArgs"),
            ("https://a\n", "org.freedesktop.DBus.Error.InvalidArgs"),
            ("-https://a", UNSUPPORTED_OPEN),
            ("no scheme", "org.freedesktop.DBus.Error.InvalidArgs"),
        ] {
            assert_eq!(parsed(&open(uri, None)).unwrap_err().0, error, "{uri:?}");
        }
        let long = format!("https://e.example/{}", "a".repeat(MAX_URI_BYTES));
        assert!(parsed(&open(&long, None)).is_err());
        assert_eq!(
            parsed(&open("file:///x", None)).unwrap_err().1,
            UNSUPPORTED_FILE
        );
    }

    #[test]
    fn options_are_typed_and_the_token_is_one_path_element() {
        for token in ["", "a/b", "a-b", &"t".repeat(65)] {
            assert!(parsed(&open("https://e.example/", Some(token))).is_err());
        }
        let mistyped = call("ssa{sv}", |writer| {
            writer.string("")?;
            writer.string("https://e.example/")?;
            writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string("ask")?;
                    writer.variant("s", |writer| writer.string("yes"))
                })
            })
        });
        assert!(parsed(&mistyped).is_err());
        let wrong = call("ss", |writer| {
            writer.string("")?;
            writer.string("https://e.example/")
        });
        assert!(parsed(&wrong).is_err());
    }

    /// The exact bytes Firefox's remote server decodes: argc, offsets from
    /// the buffer start, the working directory, then each argument.
    #[test]
    fn the_remote_command_line_is_firefoxs_layout() {
        let line = command_line("https://e.example/").unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(&2i32.to_le_bytes());
        expected.extend_from_slice(&14i32.to_le_bytes());
        expected.extend_from_slice(&22i32.to_le_bytes());
        expected.extend_from_slice(b"/\0firefox\0https://e.example/\0");
        assert_eq!(line, expected);
        let frame = open_call(5, ":1.9", Handler::Firefox, "https://e.example/", "").unwrap();
        let (message, _) = message::decode(&frame, 0).unwrap();
        assert_eq!(message.fields.destination, Some(":1.9"));
        assert_eq!(message.fields.path, Some("/org/mozilla/firefox/Remote"));
        assert_eq!(message.fields.interface, Some("org.mozilla.firefox"));
        assert_eq!(message.fields.member, Some("OpenURL"));
        assert_eq!(message.fields.signature, Some("ay"));
        let [Value::Array(bytes)] = message.args() else {
            panic!("OpenURL carries one byte array");
        };
        assert_eq!(bytes.bytes(), expected.as_slice());
    }

    #[test]
    fn the_browser_is_the_first_name_under_its_grant() {
        let names = |names: &[&str]| {
            message::Builder::method_return(Endian::Little, 3)
                .sender(BUS_NAME)
                .serial(4)
                .body("as", |writer| {
                    writer.array("s", |writer| {
                        for name in names {
                            writer.string(name)?;
                        }
                        Ok(())
                    })
                })
                .unwrap()
                .encode()
                .unwrap()
        };
        let pick = |list: &[&str]| {
            let frame = names(list);
            let (message, _) = message::decode(&frame, 0).unwrap();
            remote_names(&message, Handler::Firefox)
        };
        assert_eq!(
            pick(&[
                ":1.4",
                "org.mozilla.firefox",
                "org.mozilla.firefox.b",
                "org.mozilla.firefox.a",
                "org.freedesktop.portal.Desktop",
            ]),
            ["org.mozilla.firefox.a", "org.mozilla.firefox.b"]
        );
        assert!(pick(&["org.mozilla.firefox", "org.mozilla.firefoxx.a"]).is_empty());
        let many = (0..20)
            .map(|index| format!("org.mozilla.firefox.n{index:02}"))
            .collect::<Vec<_>>();
        let many = many.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(pick(&many).len(), MAX_CANDIDATES);
    }

    struct Broker {
        connection: Connection,
        broker: UnixStream,
        state: ServiceState,
    }

    impl Broker {
        fn new() -> Self {
            let (service, broker) = UnixStream::pair().unwrap();
            broker
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            Self {
                connection: Connection {
                    stream: service,
                    serial: 40,
                    unique: Some(":1.10".into()),
                    until: None,
                    setup_events: Vec::new(),
                },
                broker,
                state: crate::tests::service_state(),
            }
        }

        fn next(&mut self) -> Vec<u8> {
            let IncomingFrame::Message(frame) = read_frame(&mut self.broker).unwrap() else {
                panic!("the portal wrote no complete frame");
            };
            frame
        }

        /// Answers the portal's last call from `sender`, returning the
        /// portal's next frame when it wrote one.
        fn answer(
            &mut self,
            call: &[u8],
            sender: &str,
            error: bool,
            signature: &str,
            fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
        ) {
            let (call, _) = message::decode(call, 0).unwrap();
            let builder = if error {
                message::Builder::error(Endian::Little, "org.example.Error.Failed", call.serial)
            } else {
                message::Builder::method_return(Endian::Little, call.serial)
            };
            let frame = builder
                .sender(sender)
                .destination(":1.10")
                .serial(900)
                .body(signature, fill)
                .unwrap()
                .encode()
                .unwrap();
            let (reply_message, _) = message::decode(&frame, 0).unwrap();
            assert!(reply(&mut self.connection, &mut self.state, &reply_message).unwrap());
        }
    }

    impl Broker {
        /// Delivers an empty return the portal should take silently.
        fn answer_quietly_empty(&mut self, call: &[u8], sender: &str) {
            let (call, _) = message::decode(call, 0).unwrap();
            let frame = message::Builder::method_return(Endian::Little, call.serial)
                .sender(sender)
                .destination(":1.10")
                .serial(902)
                .encode()
                .unwrap();
            let (reply_message, _) = message::decode(&frame, 0).unwrap();
            assert!(reply(&mut self.connection, &mut self.state, &reply_message).unwrap());
        }

        /// Delivers a bus reply the portal should take and say nothing to.
        fn answer_quietly(
            &mut self,
            call: &[u8],
            sender: &str,
            fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
        ) {
            let (call, _) = message::decode(call, 0).unwrap();
            let frame = message::Builder::method_return(Endian::Little, call.serial)
                .sender(sender)
                .destination(":1.10")
                .serial(901)
                .body("a{sv}", fill)
                .unwrap()
                .encode()
                .unwrap();
            let (reply_message, _) = message::decode(&frame, 0).unwrap();
            assert!(!reply(&mut self.connection, &mut self.state, &reply_message).unwrap());
        }
    }

    fn credentials(
        uid: u32,
        app: Option<&str>,
    ) -> impl FnOnce(&mut Writer) -> Result<(), WireError> + '_ {
        move |writer| {
            writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string("UnixUserID")?;
                    writer.variant("u", |writer| {
                        writer.uint32(uid);
                        Ok(())
                    })
                })?;
                if let Some(app) = app {
                    writer.dict_entry(|writer| {
                        writer.string("td.AppId")?;
                        writer.variant("s", |writer| writer.string(app))
                    })?;
                }
                Ok(())
            })
        }
    }

    fn member(frame: &[u8]) -> (String, Option<String>) {
        let (message, _) = message::decode(frame, 0).unwrap();
        (
            message.fields.member.unwrap_or_default().to_string(),
            message.fields.destination.map(str::to_string),
        )
    }

    /// An OpenURI call naming `handler` in its `td.handler` option.
    fn open_for(uri: &str, handler: &str) -> Vec<u8> {
        call("ssa{sv}", |writer| {
            writer.string("")?;
            writer.string(uri)?;
            writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string("handle_token")?;
                    writer.variant("s", |writer| writer.string("t1"))
                })?;
                writer.dict_entry(|writer| {
                    writer.string(HANDLER_OPTION)?;
                    writer.variant("s", |writer| writer.string(handler))
                })
            })
        })
    }

    /// The handler a call's options name, or why they are refused.
    fn handler_of(frame: &[u8]) -> Result<Handler, Refusal> {
        let (message, _) = message::decode(frame, 0).unwrap();
        parse(&message).map(|parsed| parsed.handler)
    }

    /// `td.handler` names Firefox, the default, or td-web, once, as a
    /// string; anything else is refused before any handle is taken.
    #[test]
    fn the_handler_option_names_firefox_or_web() {
        assert_eq!(
            handler_of(&open("https://e.example/", None)),
            Ok(Handler::Firefox)
        );
        assert_eq!(
            handler_of(&open_for("https://e.example/", "firefox")),
            Ok(Handler::Firefox)
        );
        assert_eq!(
            handler_of(&open_for("https://e.example/", "web")),
            Ok(Handler::Web)
        );
        for named in ["Web", "chromium", ""] {
            assert!(
                handler_of(&open_for("https://e.example/", named)).is_err(),
                "{named}"
            );
        }
        let twice = call("ssa{sv}", |writer| {
            writer.string("")?;
            writer.string("https://e.example/")?;
            writer.array("{sv}", |writer| {
                for named in ["web", "web"] {
                    writer.dict_entry(|writer| {
                        writer.string(HANDLER_OPTION)?;
                        writer.variant("s", |writer| writer.string(named))
                    })?;
                }
                Ok(())
            })
        });
        assert!(handler_of(&twice).is_err());
        let typed = call("ssa{sv}", |writer| {
            writer.string("")?;
            writer.string("https://e.example/")?;
            writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string(HANDLER_OPTION)?;
                    writer.variant("b", |writer| {
                        writer.bool(true);
                        Ok(())
                    })
                })
            })
        });
        assert!(handler_of(&typed).is_err());
    }

    /// OpenFile is Firefox's alone: `td.handler=web` with a file is
    /// NotSupported, never opened in Firefox instead; `firefox` is admitted.
    #[test]
    fn a_file_for_td_web_is_refused() {
        let options = |handler: &str| {
            let frame = open_for("https://e.example/", handler);
            let (message, _) = message::decode(&frame, 0).unwrap();
            let [_, _, Value::Array(options)] = message.args() else {
                panic!("OpenURI carries a parent, the link and options");
            };
            read_options(options, true).map(|options| options.handler)
        };
        assert_eq!(
            options("web"),
            Err((UNSUPPORTED_OPEN, "td-web opens links, not files"))
        );
        assert_eq!(options("firefox"), Ok(Some(Handler::Firefox)));
        assert_eq!(options("pdf"), Ok(Some(Handler::Pdf)));
    }

    /// A link for td-web goes to the first name under td-web's grant whose
    /// owner the broker places in the `web` application, as `OpenURL(s)`;
    /// a Firefox owner holding such a name is passed over, and Firefox's
    /// own names are not td-web's.
    #[test]
    fn a_link_for_td_web_goes_to_td_webs_intake() {
        let mut broker = Broker::new();
        let frame = open_for("https://e.example/a", "web");
        let (call, _) = message::decode(&frame, 0).unwrap();
        begin(&mut broker.connection, &mut broker.state, &call).unwrap();
        broker.next();
        let query = broker.next();
        broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65537, Some("mail")),
        );
        let list = broker.next();
        assert_eq!(member(&list).0, "ListNames");
        broker.answer(&list, BUS_NAME, false, "as", |writer| {
            writer.array("s", |writer| {
                for name in [
                    "org.mozilla.firefox.p",
                    "org.td.web",
                    "org.td.web.a",
                    "org.td.web.p42",
                ] {
                    writer.string(name)?;
                }
                Ok(())
            })
        });
        // The first candidate, held by Firefox: passed over.
        let owner = broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.args(), vec![Value::Str("org.td.web.a")]);
        broker.answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.8"));
        let identity = broker.next();
        broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
        let owner = broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.args(), vec![Value::Str("org.td.web.p42")]);
        broker.answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = broker.next();
        broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65540, Some("web")),
        );
        let open = broker.next();
        let (open_call, _) = message::decode(&open, 0).unwrap();
        assert_eq!(open_call.fields.destination, Some(":1.9"));
        assert_eq!(open_call.fields.path, Some("/org/td/web"));
        assert_eq!(open_call.fields.interface, Some("org.td.web"));
        assert_eq!(open_call.fields.member, Some("OpenURL"));
        assert_eq!(open_call.args(), vec![Value::Str("https://e.example/a")]);
        broker.answer(&open, ":1.9", false, "", |_| Ok(()));
        assert_eq!(response(&broker.next()), 0);
    }

    /// With no td-web holding a name under its grant, a link for it fails;
    /// it does not fall back to Firefox.
    #[test]
    fn a_link_for_td_web_never_falls_back_to_firefox() {
        let mut broker = Broker::new();
        let frame = open_for("https://e.example/a", "web");
        let (call, _) = message::decode(&frame, 0).unwrap();
        begin(&mut broker.connection, &mut broker.state, &call).unwrap();
        broker.next();
        let query = broker.next();
        broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65537, Some("mail")),
        );
        let list = broker.next();
        broker.answer(&list, BUS_NAME, false, "as", |writer| {
            writer.array("s", |writer| writer.string("org.mozilla.firefox.p"))
        });
        assert_eq!(response(&broker.next()), FAILED);
    }

    /// Drives one request from the call to the browser's question.
    fn to_browser(broker: &mut Broker, browser_uid: u32, browser: Option<&str>) -> Vec<u8> {
        let frame = open("https://e.example/a", Some("t1"));
        let (call, _) = message::decode(&frame, 0).unwrap();
        begin(&mut broker.connection, &mut broker.state, &call).unwrap();
        let handle = broker.next();
        let (handle, _) = message::decode(&handle, 0).unwrap();
        assert_eq!(
            handle.args(),
            vec![Value::ObjectPath(
                "/org/freedesktop/portal/desktop/request/1_7/t1"
            )]
        );
        let query = broker.next();
        assert_eq!(member(&query).0, "GetConnectionCredentials");
        broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
        let list = broker.next();
        assert_eq!(member(&list).0, "ListNames");
        broker.answer(&list, BUS_NAME, false, "as", |writer| {
            writer.array("s", |writer| {
                for name in [":1.9", "org.mozilla.firefox", "org.mozilla.firefox.p"] {
                    writer.string(name)?;
                }
                Ok(())
            })
        });
        let owner = broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.fields.member, Some("GetNameOwner"));
        assert_eq!(owner_call.args(), vec![Value::Str("org.mozilla.firefox.p")]);
        broker.answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = broker.next();
        let (identity_call, _) = message::decode(&identity, 0).unwrap();
        assert_eq!(identity_call.args(), vec![Value::Str(":1.9")]);
        broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(browser_uid, browser),
        );
        broker.next()
    }

    /// A Response's code, to whichever connection it went.
    fn response_to(frame: &[u8]) -> u32 {
        let (signal, _) = message::decode(frame, 0).unwrap();
        assert_eq!(signal.fields.member, Some("Response"));
        let [Value::Uint32(code), Value::Array(_)] = signal.args() else {
            panic!("Response carries a code and results");
        };
        *code
    }

    fn response(frame: &[u8]) -> u32 {
        let (signal, _) = message::decode(frame, 0).unwrap();
        assert_eq!(signal.kind, MessageType::Signal);
        assert_eq!(signal.fields.member, Some("Response"));
        assert_eq!(signal.fields.destination, Some(":1.7"));
        assert_eq!(
            signal.fields.path,
            Some("/org/freedesktop/portal/desktop/request/1_7/t1")
        );
        let [Value::Uint32(code), Value::Array(_)] = signal.args() else {
            panic!("Response carries a code and results");
        };
        *code
    }

    #[test]
    fn a_link_reaches_the_authenticated_browser_and_answers_success() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        assert_eq!(
            member(&opened),
            ("OpenURL".to_string(), Some(":1.9".to_string()))
        );
        // A reply from anyone but the browser does not settle the request.
        broker.answer(&opened, BUS_NAME, false, "", |_| Ok(()));
        assert_eq!(broker.state.open_uris.len(), 1);
        broker.answer(&opened, ":1.9", false, "", |_| Ok(()));
        assert_eq!(response(&broker.next()), 0);
        assert!(broker.state.open_uris.is_empty());
    }

    #[test]
    fn a_name_holder_outside_the_firefox_jail_is_never_called() {
        for (uid, app) in [
            (1000, None),
            (65538, Some("news")),
            (65537, Some("firefox")),
        ] {
            let mut broker = Broker::new();
            assert_eq!(response(&to_browser(&mut broker, uid, app)), 2, "{uid}");
            assert!(broker.state.open_uris.is_empty());
        }
    }

    #[test]
    fn only_web_gets_a_reason_when_firefox_is_absent() {
        for (uid, app) in [(65540, "web"), (65538, "news")] {
            let mut broker = Broker::new();
            let frame = open_for("https://e.example/a", "firefox");
            let (call, _) = message::decode(&frame, 0).unwrap();
            begin(&mut broker.connection, &mut broker.state, &call).unwrap();
            broker.next();
            let query = broker.next();
            broker.answer(
                &query,
                BUS_NAME,
                false,
                "a{sv}",
                credentials(uid, Some(app)),
            );
            let list = broker.next();
            broker.answer(&list, BUS_NAME, false, "as", |w| w.array("s", |_| Ok(())));
            let frame = broker.next();
            assert_eq!(response(&frame), FAILED);
            let has = |s: &str| frame.windows(s.len()).any(|b| b == s.as_bytes());
            assert_eq!(has("td.failure"), app == "web");
            assert_eq!(has("no-browser"), app == "web");
            assert!(!has("example"));
        }
    }

    /// A caller the broker could not name is not taken for one without an
    /// application, and no other failure is told apart.
    #[test]
    fn a_program_of_the_person_s_own_learns_that_a_browser_is_not_running() {
        let absent = |handler: &str, credentials: Option<(u32, Option<&str>)>| {
            let mut broker = Broker::new();
            let frame = open_for("https://e.example/a", handler);
            let (call, _) = message::decode(&frame, 0).unwrap();
            begin(&mut broker.connection, &mut broker.state, &call).unwrap();
            broker.next();
            let query = broker.next();
            match credentials {
                Some((uid, app)) => broker.answer(
                    &query,
                    BUS_NAME,
                    false,
                    "a{sv}",
                    self::credentials(uid, app),
                ),
                None => broker.answer(&query, BUS_NAME, true, "", |_| Ok(())),
            }
            let list = broker.next();
            broker.answer(&list, BUS_NAME, false, "as", |w| w.array("s", |_| Ok(())));
            let frame = broker.next();
            assert_eq!(response(&frame), FAILED);
            let has = |s: &str| frame.windows(s.len()).any(|b| b == s.as_bytes());
            assert_eq!(has("td.failure"), has("no-browser"));
            has("no-browser")
        };
        for handler in ["firefox", "web"] {
            assert!(absent(handler, Some((1000, None))), "{handler}");
            assert!(!absent(handler, Some((65538, Some("news")))), "{handler}");
            // Not the uid of the application it names.
            assert!(!absent(handler, Some((1000, Some("news")))), "{handler}");
            assert!(!absent(handler, None), "{handler}");
        }
        let mut own = pending_of(None);
        (own.scheme, own.unconfined) = ("https", true);
        assert!(tells(&own, "no-browser"));
        for other in ["timed-out", "browser-refused", "unauthenticated-browser"] {
            assert!(!tells(&own, other), "{other}");
        }
        own.scheme = "file";
        assert!(!tells(&own, "no-browser"));
    }

    #[test]
    fn failure_details_are_only_for_web_handing_a_link_to_firefox() {
        for (handler, outcome, reported) in [
            ("firefox", "timed-out", true),
            ("firefox", "browser-refused", false),
            ("web", "no-browser", false),
            ("web", "timed-out", false),
        ] {
            let mut broker = Broker::new();
            let frame = open_for("https://e.example/a", handler);
            let (call, _) = message::decode(&frame, 0).unwrap();
            begin(&mut broker.connection, &mut broker.state, &call).unwrap();
            broker.next();
            let query = broker.next();
            broker.answer(
                &query,
                BUS_NAME,
                false,
                "a{sv}",
                credentials(65540, Some("web")),
            );
            let _list = broker.next();
            if outcome == "timed-out" {
                for pending in broker.state.open_uris.values_mut() {
                    pending.deadline = Instant::now();
                }
                expire(&mut broker.connection, &mut broker.state).unwrap();
            } else {
                let (_, pending) = broker.state.open_uris.pop_first().unwrap();
                finish(
                    &mut broker.connection,
                    &mut broker.state,
                    pending,
                    FAILED,
                    outcome,
                )
                .unwrap();
            }
            let frame = broker.next();
            assert_eq!(response(&frame), FAILED);
            let has = |s: &str| frame.windows(s.len()).any(|b| b == s.as_bytes());
            assert_eq!(has("td.failure"), reported);
            assert_eq!(has(outcome), reported);
            assert!(!has("example"));
        }
    }

    #[test]
    fn a_refusing_browser_or_an_absent_one_answers_failure() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        broker.answer(&opened, ":1.9", true, "", |_| Ok(()));
        assert_eq!(response(&broker.next()), 2);

        let mut broker = Broker::new();
        let frame = open("https://e.example/a", Some("t1"));
        let (call, _) = message::decode(&frame, 0).unwrap();
        begin(&mut broker.connection, &mut broker.state, &call).unwrap();
        let _handle = broker.next();
        let query = broker.next();
        broker.answer(&query, BUS_NAME, false, "a{sv}", credentials(1000, None));
        let list = broker.next();
        broker.answer(&list, BUS_NAME, false, "as", |writer| {
            writer.array("s", |writer| writer.string("org.mozilla.firefox"))
        });
        assert_eq!(response(&broker.next()), 2);
    }

    #[test]
    fn a_closed_request_is_not_answered_and_a_refused_scheme_reserves_nothing() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        assert!(broker
            .state
            .handles
            .retire("/org/freedesktop/portal/desktop/request/1_7/t1"));
        broker.answer(&opened, ":1.9", false, "", |_| Ok(()));
        broker
            .broker
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert!(read_frame(&mut broker.broker).is_err());

        let mut broker = Broker::new();
        let frame = open("file:///etc/passwd", Some("t2"));
        let (call, _) = message::decode(&frame, 0).unwrap();
        begin(&mut broker.connection, &mut broker.state, &call).unwrap();
        let refusal = broker.next();
        let (error, _) = message::decode(&refusal, 0).unwrap();
        assert_eq!(error.fields.error_name, Some(UNSUPPORTED_OPEN));
        assert!(broker.state.open_uris.is_empty());
        assert!(!broker
            .state
            .handles
            .retire("/org/freedesktop/portal/desktop/request/1_7/t2"));
    }

    /// Starts a request and answers up to the name listing with `names`.
    fn listed(broker: &mut Broker, token: &str, names: &[&str]) {
        let frame = open("https://e.example/a", Some(token));
        let (call, _) = message::decode(&frame, 0).unwrap();
        begin(&mut broker.connection, &mut broker.state, &call).unwrap();
        let _handle = broker.next();
        let query = broker.next();
        broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
        let list = broker.next();
        broker.answer(&list, BUS_NAME, false, "as", |writer| {
            writer.array("s", |writer| {
                for name in names {
                    writer.string(name)?;
                }
                Ok(())
            })
        });
    }

    #[test]
    fn a_same_uid_holder_of_an_earlier_name_is_passed_over() {
        let mut broker = Broker::new();
        listed(
            &mut broker,
            "t1",
            &["org.mozilla.firefox.A", "org.mozilla.firefox.p"],
        );
        let owner = broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.args(), vec![Value::Str("org.mozilla.firefox.A")]);
        broker.answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.8"));
        let identity = broker.next();
        broker.answer(&identity, BUS_NAME, false, "a{sv}", credentials(1000, None));
        let owner = broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.args(), vec![Value::Str("org.mozilla.firefox.p")]);
        broker.answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = broker.next();
        broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
        assert_eq!(
            member(&broker.next()),
            ("OpenURL".to_string(), Some(":1.9".to_string()))
        );
    }

    #[test]
    fn a_browser_that_leaves_mid_call_fails_at_once_through_the_bus() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        // A return from the bus is not the browser's answer; its error is.
        broker.answer(&opened, BUS_NAME, false, "", |_| Ok(()));
        assert_eq!(broker.state.open_uris.len(), 1);
        broker.answer(&opened, BUS_NAME, true, "", |_| Ok(()));
        assert_eq!(response(&broker.next()), 2);
    }

    #[test]
    fn a_late_success_is_still_the_answer() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        for pending in broker.state.open_uris.values_mut() {
            pending.deadline = Instant::now() - Duration::from_secs(1);
        }
        broker.answer(&opened, ":1.9", false, "", |_| Ok(()));
        assert_eq!(response(&broker.next()), 0);
    }

    #[test]
    fn an_expired_browser_call_counts_until_the_browser_answers_or_leaves() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        for pending in broker.state.open_uris.values_mut() {
            pending.deadline = Instant::now() - Duration::from_secs(1);
        }
        expire(&mut broker.connection, &mut broker.state).unwrap();
        assert_eq!(response(&broker.next()), 2);
        assert_eq!(broker.state.open_uri_stale.len(), 1);
        // The browser's eventual answer releases its slot.
        broker.answer(&opened, ":1.9", false, "", |_| Ok(()));
        assert!(broker.state.open_uri_stale.is_empty());
        // At the ceiling a request fails without calling the browser.
        for serial in 0..MAX_BROWSER_CALLS as u32 {
            broker
                .state
                .open_uri_stale
                .insert(1000 + serial, ":1.9".into());
        }
        let refused = to_browser(&mut broker, 65536, Some("firefox"));
        assert_eq!(response(&refused), 2);
        depart(&mut broker.state, ":1.9");
        assert!(broker.state.open_uri_stale.is_empty());
    }

    fn service_frame(broker: &mut Broker, frame: IncomingFrame) {
        let settings = Settings::parse(settings::DEFAULT_CONFIG).unwrap();
        let (events, _receiver) = mpsc::sync_channel(4);
        consume_bus_frame(
            &mut broker.connection,
            &settings,
            &mut broker.state,
            &events,
            frame,
        )
        .unwrap();
    }

    #[test]
    fn a_browser_call_abandoned_by_its_caller_stays_counted() {
        let mut broker = Broker::new();
        let opened = to_browser(&mut broker, 65536, Some("firefox"));
        close(
            &mut broker.state,
            "/org/freedesktop/portal/desktop/request/1_7/t1",
        );
        assert!(broker.state.open_uris.is_empty());
        assert_eq!(broker.state.open_uri_stale.len(), 1);
        broker.answer_quietly_empty(&opened, ":1.9");
        assert!(broker.state.open_uri_stale.is_empty());

        let mut broker = Broker::new();
        let _opened = to_browser(&mut broker, 65536, Some("firefox"));
        depart(&mut broker.state, ":1.7");
        assert!(broker.state.open_uris.is_empty());
        assert_eq!(broker.state.open_uri_stale.len(), 1);
        // The browser leaving releases the call too.
        depart(&mut broker.state, ":1.9");
        assert!(broker.state.open_uri_stale.is_empty());
    }

    #[test]
    fn a_closed_request_stops_and_its_token_can_be_used_again() {
        let mut broker = Broker::new();
        let frame = open("https://e.example/a", Some("t1"));
        service_frame(&mut broker, IncomingFrame::Message(frame.clone()));
        let _handle = broker.next();
        let query = broker.next();
        let close = message::Builder::method_call(
            Endian::Little,
            "/org/freedesktop/portal/desktop/request/1_7/t1",
            Some(handles::REQUEST_INTERFACE),
            "Close",
        )
        .destination(PORTAL_NAME)
        .sender(":1.7")
        .serial(31)
        .encode()
        .unwrap();
        service_frame(&mut broker, IncomingFrame::Message(close));
        let _closed = broker.next();
        assert!(broker.state.open_uris.is_empty());
        // The old exchange's answer reaches nothing.
        broker.answer_quietly(&query, BUS_NAME, credentials(65538, Some("news")));
        // The same token starts a fresh request.
        service_frame(&mut broker, IncomingFrame::Message(frame));
        let handle = broker.next();
        let (handle, _) = message::decode(&handle, 0).unwrap();
        assert_eq!(handle.kind, MessageType::MethodReturn);
        assert_eq!(broker.state.open_uris.len(), 1);
    }

    #[test]
    fn a_departed_caller_leaves_no_request_behind() {
        let mut broker = Broker::new();
        listed(&mut broker, "t1", &["org.mozilla.firefox.p"]);
        let _owner = broker.next();
        let signal =
            message::Builder::signal(Endian::Little, BUS_PATH, BUS_NAME, "NameOwnerChanged")
                .sender(BUS_NAME)
                .serial(50)
                .body("sss", |writer| {
                    writer.string(":1.7")?;
                    writer.string(":1.7")?;
                    writer.string("")
                })
                .unwrap()
                .encode()
                .unwrap();
        service_frame(&mut broker, IncomingFrame::Message(signal));
        assert!(broker.state.open_uris.is_empty());
    }

    /// An OpenFile call carrying one descriptor and `options`.
    fn open_file(writable: Option<bool>) -> Vec<u8> {
        message::Builder::method_call(Endian::Little, PORTAL_PATH, Some(INTERFACE), "OpenFile")
            .destination(PORTAL_NAME)
            .sender(":1.7")
            .serial(32)
            .unix_fds(1)
            .body("sha{sv}", |writer| {
                writer.string("")?;
                writer.unix_fd(0);
                writer.array("{sv}", |writer| {
                    writer.dict_entry(|writer| {
                        writer.string("handle_token")?;
                        writer.variant("s", |writer| writer.string("t1"))
                    })?;
                    if let Some(writable) = writable {
                        writer.dict_entry(|writer| {
                            writer.string("writable")?;
                            writer.variant("b", |writer| {
                                writer.bool(writable);
                                Ok(())
                            })
                        })?;
                    }
                    Ok(())
                })
            })
            .unwrap()
            .encode()
            .unwrap()
    }

    /// A private directory standing in for the portal's handoff view.
    fn handoff_view(name: &str) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        let root =
            std::env::temp_dir().join(format!("td-portal-openfile-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        root
    }

    fn error_name(broker: &mut Broker) -> Option<String> {
        let error = broker.next();
        let (error, _) = message::decode(&error, 0).unwrap();
        error.fields.error_name.map(str::to_string)
    }

    #[test]
    fn open_file_without_its_descriptor_is_invalid() {
        let mut broker = Broker::new();
        let bytes =
            message::Builder::method_call(Endian::Little, PORTAL_PATH, Some(INTERFACE), "OpenFile")
                .destination(PORTAL_NAME)
                .sender(":1.7")
                .serial(32)
                .body("sa{sv}", |writer| {
                    writer.string("")?;
                    writer.array("{sv}", |_| Ok(()))
                })
                .unwrap()
                .encode()
                .unwrap();
        service_frame(&mut broker, IncomingFrame::Message(bytes));
        assert_eq!(
            error_name(&mut broker).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
        assert!(broker.state.open_uris.is_empty());
    }

    #[test]
    fn a_file_is_copied_and_its_copy_handed_to_the_browser() {
        let mut c = choosing();
        send_file(&mut c, &[":1.9", "org.mozilla.firefox.p"]);
        // Nothing is copied until the browser is found and authenticated.
        assert_eq!(fs::read_dir(&c.view).unwrap().count(), 0);
        let owner = c.broker.next();
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
        let opened = c.broker.next();
        assert_eq!(
            member(&opened),
            ("OpenURL".to_string(), Some(":1.9".to_string()))
        );
        let copies = fs::read_dir(&c.view).unwrap().collect::<Vec<_>>();
        assert_eq!(copies.len(), 1);
        let directory = copies[0].as_ref().unwrap().file_name();
        let directory = directory.to_str().unwrap();
        assert_eq!(
            fs::read(c.view.join(directory).join("report.pdf")).unwrap(),
            b"%PDF-1.7 attachment"
        );
        let pending = c.broker.state.open_uris.values().next().unwrap();
        assert_eq!(
            pending.uri,
            format!("file:///home/td/Opened/{directory}/report.pdf")
        );
        assert_eq!(pending.scheme, "file");
        assert!(
            c.events.try_recv().is_err(),
            "a running browser needs no card"
        );
    }

    #[test]
    fn a_file_that_cannot_be_opened_or_written_is_refused() {
        let mut c = choosing();
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: open_file(Some(true)),
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            },
        );
        assert_eq!(error_name(&mut c.broker).as_deref(), Some(UNSUPPORTED_OPEN));
        // A directory is not a file to open: refused before any handler is
        // looked for or any card shown.
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: open_file(None),
                count: 1,
                files: vec![fs::File::open(&c.view).unwrap()],
            },
        );
        assert_eq!(error_name(&mut c.broker).as_deref(), Some(UNSUPPORTED_OPEN));
        assert!(c.broker.state.open_uris.is_empty());
        assert!(c.events.try_recv().is_err());
        assert!(c
            .broker
            .state
            .handles
            .lookup("/org/freedesktop/portal/desktop/request/1_7/t1", ":1.7")
            .is_err());
    }

    #[test]
    fn a_refused_handle_copies_nothing() {
        let view = handoff_view("held");
        let source = view.join("..").join(format!(
            "td-portal-openfile-{}-held.pdf",
            std::process::id()
        ));
        fs::write(&source, b"x").unwrap();
        let mut broker = Broker::new();
        broker.state.handoff = handoff::Handoff::at(view.clone());
        broker
            .state
            .handles
            .reserve(HandleKind::Request, ":1.7", "t1")
            .unwrap();
        service_frame(
            &mut broker,
            IncomingFrame::Descriptors {
                bytes: open_file(None),
                count: 1,
                files: vec![fs::File::open(&source).unwrap()],
            },
        );
        assert_eq!(
            error_name(&mut broker).as_deref(),
            Some("org.freedesktop.portal.Error.Exists")
        );
        assert_eq!(fs::read_dir(&view).unwrap().count(), 0);
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&view);
    }

    #[test]
    fn a_descriptor_count_other_than_one_is_invalid() {
        let view = handoff_view("count");
        let mut broker = Broker::new();
        broker.state.handoff = handoff::Handoff::at(view.clone());
        service_frame(
            &mut broker,
            IncomingFrame::Descriptors {
                bytes: open_file(None),
                count: 1,
                files: Vec::new(),
            },
        );
        assert_eq!(
            error_name(&mut broker).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
        assert_eq!(fs::read_dir(&view).unwrap().count(), 0);
        assert_eq!(broker.state.handles.len(), 0);
        let _ = fs::remove_dir_all(&view);
    }

    #[test]
    fn the_interface_publishes_version_one() {
        assert_eq!(interface_version(INTERFACE), Some(VERSION));
        assert_eq!(VERSION, 1);
        assert!(known_property_interface(INTERFACE));
        assert!(INTROSPECTION_XML.contains("<interface name=\"org.freedesktop.portal.OpenURI\">"));
    }

    #[test]
    fn an_empty_authority_is_refused() {
        for uri in ["http:///path", "https://?q", "https://#f", "https:///"] {
            assert!(parsed(&open(uri, None)).is_err(), "{uri}");
        }
        assert!(parsed(&open("https://e.example?q", None)).is_ok());
    }

    #[test]
    fn the_record_names_the_caller_and_scheme_but_never_the_link() {
        let pending = Pending {
            owner: ":1.7".into(),
            path: "/org/freedesktop/portal/desktop/request/1_7/t".into(),
            endian: Endian::Little,
            uri: "https://secret.example/token".into(),
            scheme: "https",
            handler: Handler::Firefox,
            app: Some("news".into()),
            unconfined: false,
            stage: Stage::Open {
                unique: ":1.9".into(),
            },
            candidates: Vec::new(),
            impostor: false,
            file: None,
            chosen: false,
            copy_name: String::new(),
            joined: false,
            chooser: None,
            copying: None,
            deadline: Instant::now(),
        };
        let line = record(&pending, 0, "opened");
        assert_eq!(
            line,
            "TD-PORTAL-OPEN-URI app=news scheme=https handler=firefox response=0 outcome=opened"
        );
        assert!(!line.contains("secret"));
        let mut for_web = pending;
        for_web.handler = Handler::Web;
        for_web.app = None;
        assert_eq!(
            record(&for_web, 0, "opened"),
            "TD-PORTAL-OPEN-URI app=- scheme=https handler=web response=0 outcome=opened"
        );
        // A file offered to both handlers has none until the person picks.
        let mut offered = for_web;
        offered.scheme = "file";
        offered.handler = Handler::Firefox;
        offered.file = Some(FileJob {
            file: fs::File::open("/dev/null").unwrap(),
            name: "a.pdf".into(),
            head: [0; td_ui::viewer::HEAD],
            head_len: 0,
            handlers: PDF_HANDLERS,
        });
        assert_eq!(
            record(&offered, 2, "cancelled"),
            "TD-PORTAL-OPEN-URI app=- scheme=file handler=- response=2 outcome=cancelled"
        );
        offered.handler = Handler::Pdf;
        offered.chosen = true;
        assert_eq!(
            record(&offered, 0, "opened"),
            "TD-PORTAL-OPEN-URI app=- scheme=file handler=pdf response=0 outcome=opened"
        );
    }

    /// A stand-in for the open-with worker: it hands its request straight
    /// back on the service channel, for the test to answer as the
    /// compositor would.
    fn fake_chooser(
        config: chooser::ChooserConfig,
        key: u32,
        events: &mpsc::SyncSender<ServiceEvent>,
    ) -> Result<(), String> {
        let notice = chooser::Notice::Answered(Ok(chooser::Answer::Refused), config);
        events
            .send(ServiceEvent::Chooser { key, notice })
            .map_err(|_| "the test stopped".into())
    }

    /// A file request with a private handoff view and the open-with
    /// worker played by the test.
    struct Choosing {
        broker: Broker,
        events: mpsc::Receiver<ServiceEvent>,
        view: PathBuf,
        source: PathBuf,
        _dir: crate::temp_dir::TempDir,
    }

    fn choosing() -> Choosing {
        use std::os::unix::fs::DirBuilderExt;
        let dir = crate::temp_dir::TempDir::new("td-portal-open-with").unwrap();
        let view = dir.path().join("view");
        fs::DirBuilder::new().mode(0o700).create(&view).unwrap();
        let source = dir.path().join("report.pdf");
        fs::write(&source, b"%PDF-1.7 attachment").unwrap();
        let mut broker = Broker::new();
        broker.state.handoff = handoff::Handoff::at(view.clone());
        let (sender, events) = mpsc::sync_channel(4);
        broker.state.chooser_events = Some(sender);
        broker.state.start_chooser = ChooserStart(fake_chooser);
        Choosing {
            broker,
            events,
            view,
            source,
            _dir: dir,
        }
    }

    /// Sends the file and answers the caller's credentials as news's and
    /// the listing with `names`.
    fn send_file(c: &mut Choosing, names: &[&str]) {
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: open_file(None),
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            },
        );
        let _handle = c.broker.next();
        let query = c.broker.next();
        assert_eq!(member(&query).0, "GetConnectionCredentials");
        c.broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
        list(c, names);
    }

    /// Answers the next listing with `names`.
    fn list(c: &mut Choosing, names: &[&str]) {
        let list = c.broker.next();
        assert_eq!(member(&list).0, "ListNames");
        c.broker.answer(&list, BUS_NAME, false, "as", |writer| {
            writer.array("s", |writer| {
                for name in names {
                    writer.string(name)?;
                }
                Ok(())
            })
        });
    }

    /// The card the request asked for: its key and request.
    fn card(c: &mut Choosing) -> (u32, chooser::ChooserConfig) {
        match c.events.try_recv().unwrap() {
            ServiceEvent::Chooser {
                key,
                notice: chooser::Notice::Answered(_, config),
            } => (key, config),
            _ => panic!("the request asked for no card"),
        }
    }

    /// The handlers and the file name a document's card was asked for with.
    fn offered(config: &chooser::ChooserConfig) -> (&str, &str) {
        match &config.asks {
            chooser::Asks::Handler { handlers, file } => (handlers, file),
            chooser::Asks::Session(_) => panic!("the card asks about a session"),
        }
    }

    fn answer_card(
        c: &mut Choosing,
        key: u32,
        answer: chooser::Answer,
        config: chooser::ChooserConfig,
    ) {
        let notice = chooser::Notice::Answered(Ok(answer), config);
        chooser_notice(&mut c.broker.connection, &mut c.broker.state, key, notice).unwrap();
    }

    /// With no browser on the bus, a file asks for the card, copying
    /// nothing; once the person picks Firefox and it takes its name, the
    /// file is copied under the name captured at the request and handed on.
    #[test]
    fn a_file_with_no_browser_asks_the_person_and_opens_once_picked() {
        let mut c = choosing();
        send_file(&mut c, &[":1.9"]);
        let (key, config) = card(&mut c);
        assert_eq!(offered(&config).0, "firefox");
        assert_eq!(config.caller, "news");
        assert_eq!(offered(&config).1, "report.pdf");
        assert_eq!(
            fs::read_dir(&c.view).unwrap().count(),
            0,
            "copied before a pick"
        );
        // The caller changing its file's name now changes nothing.
        fs::rename(&c.source, c.source.with_file_name("report.html")).unwrap();
        answer_card(
            &mut c,
            key,
            chooser::Answer::Chosen("firefox".into()),
            config,
        );
        // Firefox has not taken its name yet: the request waits for it.
        list(&mut c, &[":1.9"]);
        assert!(c
            .broker
            .state
            .open_uris
            .values()
            .any(|pending| pending.stage == Stage::Waiting));
        look_for_picked(&mut c.broker.connection, &mut c.broker.state).unwrap();
        list(&mut c, &[":1.9", "org.mozilla.firefox.p"]);
        let owner = c.broker.next();
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
        let opened = c.broker.next();
        assert_eq!(
            member(&opened),
            ("OpenURL".to_string(), Some(":1.9".to_string()))
        );
        let copies = fs::read_dir(&c.view).unwrap().collect::<Vec<_>>();
        assert_eq!(copies.len(), 1);
        let directory = copies[0].as_ref().unwrap().path();
        assert_eq!(
            fs::read(directory.join("report.pdf")).unwrap(),
            b"%PDF-1.7 attachment"
        );
    }

    /// A cancel answers the Request 1 and keeps that caller from raising
    /// another card for a while; a refusal answers 2.
    #[test]
    fn a_cancelled_card_answers_one_and_cools_its_caller() {
        let mut c = choosing();
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        answer_card(&mut c, key, chooser::Answer::Cancelled, config);
        assert_eq!(response(&c.broker.next()), 1);
        assert!(c.broker.state.open_uris.is_empty());
        send_file(&mut c, &[]);
        assert_eq!(response(&c.broker.next()), FAILED);
        assert!(c.events.try_recv().is_err(), "a card within the cooldown");
        c.broker.state.chooser_unpicked = Default::default();
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        answer_card(&mut c, key, chooser::Answer::Refused, config);
        assert_eq!(response(&c.broker.next()), FAILED);
    }

    /// Asks for `link` as news and answers its credentials.
    fn send_link(c: &mut Choosing, link: &str, handler: &str) {
        service_frame(
            &mut c.broker,
            IncomingFrame::Message(open_for(link, handler)),
        );
        let _handle = c.broker.next();
        let query = c.broker.next();
        assert_eq!(member(&query).0, "GetConnectionCredentials");
        c.broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
    }

    /// A session's link goes to the card and to no browser, whichever the
    /// caller names. The caller hears that it was opened, cancelled or not
    /// shown, and the record holds the scheme and not the link.
    #[test]
    fn a_session_link_asks_the_person_and_no_browser() {
        const LINK: &str = "td-mux://tdbox2/codex";
        for (answer, response_code) in [
            (chooser::Answer::Chosen("session".into()), 0),
            (chooser::Answer::Chosen("firefox".into()), FAILED),
            (chooser::Answer::Cancelled, CANCELLED),
            (chooser::Answer::Refused, FAILED),
        ] {
            let mut c = choosing();
            send_link(&mut c, LINK, "web");
            let (key, config) = card(&mut c);
            assert_eq!(config.caller, "news");
            assert!(matches!(&config.asks, chooser::Asks::Session(link) if link == LINK));
            let pending = c.broker.state.open_uris.values().next().unwrap();
            assert_eq!(
                record(pending, 1, "cancelled"),
                "TD-PORTAL-OPEN-URI app=news scheme=td-mux handler=- response=1 outcome=cancelled"
            );
            answer_card(&mut c, key, answer, config);
            assert_eq!(response(&c.broker.next()), response_code);
            assert!(c.broker.state.open_uris.is_empty());
        }
    }

    /// The portal opens the links every program opens and refuses the rest
    /// before it answers with a request.
    #[test]
    fn only_a_session_link_in_the_shared_grammar_is_admitted() {
        for (uri, ..) in session_table::ADMITTED {
            assert_eq!(link(uri), Ok("td-mux"), "{uri}");
        }
        for uri in session_table::REFUSED
            .iter()
            .filter(|uri| !uri.starts_with("http"))
        {
            assert!(link(uri).is_err(), "{uri:?}");
        }
    }

    /// Cancelled links keep the caller from another link's card for a while,
    /// and not from a document's.
    #[test]
    fn a_cancelled_session_cools_its_callers_links_alone() {
        let mut c = choosing();
        send_link(&mut c, "td-mux://tdbox2/codex", "firefox");
        let (key, config) = card(&mut c);
        answer_card(&mut c, key, chooser::Answer::Cancelled, config);
        assert_eq!(response(&c.broker.next()), CANCELLED);
        send_link(&mut c, "td-mux://tdbox2/codex", "firefox");
        assert_eq!(response(&c.broker.next()), FAILED);
        assert!(c.events.try_recv().is_err(), "a card within the cooldown");
        send_file(&mut c, &[]);
        let (_, config) = card(&mut c);
        assert_eq!(offered(&config), ("firefox", "report.pdf"));
    }

    /// One card at a time: a second file while one is up fails.
    #[test]
    fn a_second_card_while_one_is_up_is_refused() {
        let mut c = choosing();
        send_file(&mut c, &[]);
        let _first = card(&mut c);
        let mut token = open_file(None);
        // Another handle for the same caller.
        let at = token.windows(2).position(|w| w == b"t1").unwrap();
        token[at + 1] = b'2';
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: token,
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            },
        );
        let _handle = c.broker.next();
        let query = c.broker.next();
        c.broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
        list(&mut c, &[]);
        let refusal = c.broker.next();
        let (signal, _) = message::decode(&refusal, 0).unwrap();
        assert_eq!(signal.fields.member, Some("Response"));
        assert!(c.events.try_recv().is_err());
    }

    /// A request closed while its card is up withdraws the card: the
    /// connection the worker reported is shut down.
    #[test]
    fn closing_the_request_withdraws_its_card() {
        let mut c = choosing();
        send_file(&mut c, &[]);
        let (key, _config) = card(&mut c);
        let (ours, theirs) = UnixStream::pair().unwrap();
        let notice = chooser::Notice::Connected(ours);
        chooser_notice(&mut c.broker.connection, &mut c.broker.state, key, notice).unwrap();
        close(
            &mut c.broker.state,
            "/org/freedesktop/portal/desktop/request/1_7/t1",
        );
        let mut byte = [0u8; 1];
        theirs
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(std::io::Read::read(&mut &theirs, &mut byte).unwrap(), 0);
        // The withdrawn card cools its caller, news, by name: its next file
        // asks for no card.
        let news = caller_key(Some("news"), false);
        assert!(c
            .broker
            .state
            .chooser_unpicked
            .iter()
            .flatten()
            .any(|(key, _)| *key == news));
        // The service retires a closed request's handle, as dispatch does.
        c.broker
            .state
            .handles
            .retire("/org/freedesktop/portal/desktop/request/1_7/t1");
        send_file(&mut c, &[]);
        assert_eq!(response(&c.broker.next()), FAILED);
        assert!(c.events.try_recv().is_err());
    }

    /// A copy that fails once the browser is found fails the request: the
    /// copy is made only then.
    #[test]
    fn a_copy_that_fails_once_the_browser_is_found_fails_the_request() {
        let mut c = choosing();
        c.broker.state.handoff = handoff::Handoff::at(c.view.join("absent"));
        send_file(&mut c, &[":1.9", "org.mozilla.firefox.p"]);
        let owner = c.broker.next();
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
        assert_eq!(response(&c.broker.next()), FAILED);
        assert!(
            c.events.try_recv().is_err(),
            "a running browser needs no card"
        );
    }

    /// Sends a file one byte too large for the loop to a running Firefox.
    fn ask_large(c: &mut Choosing) {
        let file = fs::OpenOptions::new().write(true).open(&c.source).unwrap();
        file.set_len(handoff::LOOP_BYTES + 1).unwrap();
        send_file(c, &[":1.9", "org.mozilla.firefox.p"]);
        let owner = c.broker.next();
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
    }

    /// The same, and the worker's result, for the test to deliver.
    fn send_large(c: &mut Choosing) -> ServiceEvent {
        ask_large(c);
        c.events.recv_timeout(Duration::from_secs(120)).unwrap()
    }

    fn deliver(c: &mut Choosing, event: ServiceEvent) {
        let ServiceEvent::Copied {
            key,
            handler,
            name,
            result,
        } = event
        else {
            panic!("the worker sent no copy");
        };
        let (connection, state) = (&mut c.broker.connection, &mut c.broker.state);
        copied(connection, state, key, handler, name, result).unwrap();
    }

    /// A file past the loop's bound is copied by a worker and handed on when
    /// it is whole; one whose caller closed the request leaves no copy.
    #[test]
    fn a_large_file_is_copied_off_the_loop_and_then_handed_on() {
        let mut c = choosing();
        let event = send_large(&mut c);
        assert!(c
            .broker
            .state
            .open_uris
            .values()
            .all(|pending| matches!(pending.stage, Stage::Copying { .. })));
        deliver(&mut c, event);
        let call = c.broker.next();
        assert_eq!(member(&call).0, "OpenURL");
        let copy = fs::read_dir(&c.view).unwrap().next().unwrap().unwrap();
        let copy = copy.path().join("report.pdf");
        assert_eq!(fs::metadata(copy).unwrap().len(), handoff::LOOP_BYTES + 1);

        let mut c = choosing();
        let event = send_large(&mut c);
        let path = "/org/freedesktop/portal/desktop/request/1_7/t1";
        close(&mut c.broker.state, path);
        deliver(&mut c, event);
        assert_eq!(fs::read_dir(&c.view).unwrap().count(), 0);
        assert!(c.broker.state.open_uris.is_empty());
    }

    /// While one copy is being made, a caller that asks for more and closes
    /// each leaves nothing behind it, no open file and no worker; one still
    /// waiting is copied when the worker is free.
    #[test]
    fn a_closed_request_leaves_the_copies_waiting_at_once() {
        const PATH: &str = "/org/freedesktop/portal/desktop/request/1_7/t1";
        let mut c = choosing();
        let (release, held) = mpsc::channel::<()>();
        let thread = thread::spawn(move || held.recv().unwrap());
        c.broker.state.copy_worker = Some(CopyWorker { key: 0, thread });
        let source = fs::canonicalize(&c.source).unwrap();
        let open = || {
            fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| fs::read_link(entry.unwrap().path()).ok())
                .filter(|path| *path == source)
                .count()
        };
        for _ in 0..3 * LIMIT {
            ask_large(&mut c);
            assert_eq!(open(), 1);
            assert!(c.broker.state.handles.retire(PATH));
            close(&mut c.broker.state, PATH);
            assert_eq!(open(), 0);
        }
        ask_large(&mut c);
        assert!(c.events.try_recv().is_err(), "one copy at a time");
        release.send(()).unwrap();
        let ended = Err("nobody waits for the copy any more");
        let (connection, state) = (&mut c.broker.connection, &mut c.broker.state);
        copied(connection, state, 0, Handler::Firefox, "f".into(), ended).unwrap();
        let event = c.events.recv_timeout(Duration::from_secs(120)).unwrap();
        deliver(&mut c, event);
        assert_eq!(member(&c.broker.next()).0, "OpenURL");
        assert!(c.broker.state.copy_worker.is_none());
    }

    /// A copy finished while the browser takes no more calls is given up,
    /// and no older copy goes for it.
    #[test]
    fn a_copy_no_browser_can_be_told_of_is_not_kept() {
        let mut c = choosing();
        let source = fs::File::open(&c.source).unwrap();
        for _ in 0..16 {
            c.broker.state.handoff.copy(&source, "f", b"").unwrap();
        }
        let names = |view: &Path| {
            let mut names: Vec<_> = fs::read_dir(view)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before = names(&c.view);
        let event = send_large(&mut c);
        for serial in 0..MAX_BROWSER_CALLS as u32 {
            let stale = &mut c.broker.state.open_uri_stale;
            stale.insert(1_000_000 + serial, ":1.9".into());
        }
        deliver(&mut c, event);
        assert_eq!(response(&c.broker.next()), FAILED);
        assert_eq!(names(&c.view), before);
    }

    /// A request from `app`, for the cooldown's bookkeeping.
    fn pending_of(app: Option<&str>) -> Pending {
        Pending {
            owner: ":1.7".into(),
            path: "/org/freedesktop/portal/desktop/request/1_7/t".into(),
            endian: Endian::Little,
            uri: String::new(),
            scheme: "file",
            handler: Handler::Firefox,
            app: app.map(Into::into),
            unconfined: false,
            stage: Stage::Choosing,
            candidates: Vec::new(),
            impostor: false,
            file: None,
            chosen: false,
            copy_name: String::new(),
            joined: false,
            chooser: None,
            copying: None,
            deadline: Instant::now(),
        }
    }

    /// A card's request that expires, or whose caller leaves, ends; each
    /// cools its caller as a cancel does.
    #[test]
    fn an_expired_or_departed_card_ends_and_cools_its_caller() {
        let mut c = choosing();
        send_file(&mut c, &[]);
        let _card = card(&mut c);
        for pending in c.broker.state.open_uris.values_mut() {
            pending.deadline = Instant::now();
        }
        expire(&mut c.broker.connection, &mut c.broker.state).unwrap();
        assert_eq!(response(&c.broker.next()), FAILED);
        assert!(c.broker.state.open_uris.is_empty());
        let news = caller_key(Some("news"), false);
        let cooled = |c: &Choosing| {
            c.broker
                .state
                .chooser_unpicked
                .iter()
                .flatten()
                .any(|(key, _)| *key == news)
        };
        assert!(cooled(&c));
        c.broker.state.chooser_unpicked = Default::default();
        send_file(&mut c, &[]);
        let _card = card(&mut c);
        depart(&mut c.broker.state, ":1.7");
        assert!(c.broker.state.open_uris.is_empty());
        assert!(cooled(&c));
    }

    /// A worker that fails, or a pick of another handler than the one the
    /// request named, fails the request; a worker's connection reported
    /// after its request ended is shut at once.
    #[test]
    fn a_failed_or_foreign_answer_fails_and_a_late_connection_is_shut() {
        let mut c = choosing();
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        let notice = chooser::Notice::Answered(Err("stalled".into()), config);
        chooser_notice(&mut c.broker.connection, &mut c.broker.state, key, notice).unwrap();
        assert_eq!(response(&c.broker.next()), FAILED);
        let (ours, theirs) = UnixStream::pair().unwrap();
        let late = chooser::Notice::Connected(ours);
        chooser_notice(&mut c.broker.connection, &mut c.broker.state, key, late).unwrap();
        let mut byte = [0u8; 1];
        theirs
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(std::io::Read::read(&mut &theirs, &mut byte).unwrap(), 0);
        c.broker.state.chooser_unpicked = Default::default();
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        answer_card(&mut c, key, chooser::Answer::Chosen("web".into()), config);
        assert_eq!(response(&c.broker.next()), FAILED);
    }

    /// Two callers each cancelling a card are each cooled: the cooldown
    /// remembers callers, not only the last.
    #[test]
    fn each_caller_keeps_its_own_cooldown() {
        let mut c = choosing();
        unpicked(&mut c.broker.state, &pending_of(Some("mail")));
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        answer_card(&mut c, key, chooser::Answer::Cancelled, config);
        assert_eq!(response(&c.broker.next()), CANCELLED);
        let state = &c.broker.state;
        for app in ["mail", "news"] {
            let key = caller_key(Some(app), false);
            assert!(state
                .chooser_unpicked
                .iter()
                .flatten()
                .any(|(k, _)| *k == key));
        }
    }

    /// A second file for a handler the person already picked joins that
    /// wait rather than raising a card, even in the moment after the pick,
    /// and takes the pick's deadline rather than extending it.
    #[test]
    fn a_file_for_a_handler_already_starting_joins_its_wait() {
        let mut c = choosing();
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        answer_card(
            &mut c,
            key,
            chooser::Answer::Chosen("firefox".into()),
            config,
        );
        // The first request's look for Firefox is still out.
        let first_look = c.broker.next();
        assert_eq!(member(&first_look).0, "ListNames");
        let picked = c
            .broker
            .state
            .open_uris
            .values()
            .find(|pending| pending.chosen)
            .map(|pending| pending.deadline)
            .unwrap();
        let mut second = open_file(None);
        let at = second.windows(2).position(|w| w == b"t1").unwrap();
        second[at + 1] = b'2';
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: second,
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            },
        );
        let _handle = c.broker.next();
        let query = c.broker.next();
        c.broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
        list(&mut c, &[]);
        assert!(c.events.try_recv().is_err(), "a second card");
        let joined = c
            .broker
            .state
            .open_uris
            .values()
            .find(|pending| pending.joined)
            .unwrap();
        assert_eq!(joined.stage, Stage::Waiting);
        assert_eq!(joined.deadline, picked);
    }

    /// No card is asked for while the handoff view is missing: its pick
    /// could only start a handler the copy then fails.
    #[test]
    fn no_card_while_the_handoff_view_is_unavailable() {
        let mut c = choosing();
        c.broker.state.handoff = handoff::Handoff::at(c.view.join("absent"));
        send_file(&mut c, &[]);
        assert_eq!(response(&c.broker.next()), FAILED);
        assert!(c.events.try_recv().is_err());
    }

    /// A file request whose td-pdf-view handoff view is there too: the
    /// fixture's view for it, beside Firefox's.
    fn choosing_pdf() -> (Choosing, PathBuf) {
        use std::os::unix::fs::DirBuilderExt;
        let mut c = choosing();
        let pdf_view = c.view.with_file_name("pdf-view");
        fs::DirBuilder::new().mode(0o700).create(&pdf_view).unwrap();
        c.broker.state.pdf_handoff = handoff::PdfHandoff(handoff::Handoff::at(pdf_view.clone()));
        (c, pdf_view)
    }

    /// Sends `frame` with the fixture's file and answers the caller's
    /// credentials as news's, expecting no listing: the card comes first.
    fn send_to_card(c: &mut Choosing, frame: Vec<u8>) {
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: frame,
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            },
        );
        let _handle = c.broker.next();
        let query = c.broker.next();
        assert_eq!(member(&query).0, "GetConnectionCredentials");
        c.broker.answer(
            &query,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65538, Some("news")),
        );
    }

    /// An OpenFile naming `handler` in `td.handler`.
    fn open_file_for(handler: &str) -> Vec<u8> {
        message::Builder::method_call(Endian::Little, PORTAL_PATH, Some(INTERFACE), "OpenFile")
            .destination(PORTAL_NAME)
            .sender(":1.7")
            .serial(32)
            .unix_fds(1)
            .body("sha{sv}", |writer| {
                writer.string("")?;
                writer.unix_fd(0);
                writer.array("{sv}", |writer| {
                    writer.dict_entry(|writer| {
                        writer.string("handle_token")?;
                        writer.variant("s", |writer| writer.string("t1"))
                    })?;
                    writer.dict_entry(|writer| {
                        writer.string(HANDLER_OPTION)?;
                        writer.variant("s", |writer| writer.string(handler))
                    })
                })
            })
            .unwrap()
            .encode()
            .unwrap()
    }

    /// A PDF goes to the card at once, offering both handlers, whatever is
    /// running; picked, td-pdf-view is found under its grant, the copy is
    /// made in its own view, not Firefox's, and its intake is called with
    /// the copy's subdirectory and name.
    #[test]
    fn a_pdf_is_offered_both_handlers_and_goes_to_the_viewer_picked() {
        let (mut c, pdf_view) = choosing_pdf();
        send_to_card(&mut c, open_file(None));
        let (key, config) = card(&mut c);
        assert_eq!(offered(&config).0, PDF_HANDLERS);
        answer_card(&mut c, key, chooser::Answer::Chosen("pdf".into()), config);
        list(&mut c, &[":1.9", "org.mozilla.firefox.p", "org.td.pdf.p42"]);
        let owner = c.broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.args(), vec![Value::Str("org.td.pdf.p42")]);
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65541, Some("pdf")),
        );
        let open = c.broker.next();
        let (open_call, _) = message::decode(&open, 0).unwrap();
        assert_eq!(open_call.fields.path, Some("/org/td/pdf"));
        assert_eq!(open_call.fields.member, Some("Open"));
        let [Value::Str(directory), Value::Str(name)] = open_call.args()[..] else {
            panic!("Open carries a subdirectory and a name");
        };
        assert_eq!(name, "report.pdf");
        assert_eq!(
            fs::read(pdf_view.join(directory).join(name)).unwrap(),
            b"%PDF-1.7 attachment"
        );
        assert_eq!(
            fs::read_dir(&c.view).unwrap().count(),
            0,
            "a copy in Firefox's view"
        );
        c.broker.answer(&open, ":1.9", false, "", |_| Ok(()));
        assert_eq!(response(&c.broker.next()), 0);
    }

    /// A file no longer beginning as it did when it came is refused at the
    /// copy, after the pick: the type the person was shown is the one
    /// handed on.
    #[test]
    fn a_pdf_changed_while_the_person_chose_is_refused() {
        let (mut c, pdf_view) = choosing_pdf();
        send_to_card(&mut c, open_file(None));
        let (key, config) = card(&mut c);
        fs::write(&c.source, b"<html>no longer a PDF</html>").unwrap();
        answer_card(&mut c, key, chooser::Answer::Chosen("pdf".into()), config);
        list(&mut c, &[":1.9", "org.td.pdf.p42"]);
        let owner = c.broker.next();
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65541, Some("pdf")),
        );
        assert_eq!(response(&c.broker.next()), FAILED);
        assert_eq!(fs::read_dir(&pdf_view).unwrap().count(), 0);
    }

    /// `td.handler=pdf` stands for a declared type: a file with the
    /// signature but no `.pdf` name goes to a card offering td-pdf-view
    /// alone, and one without the signature is refused before any card.
    #[test]
    fn naming_the_pdf_handler_declares_the_type_but_needs_the_signature() {
        let (mut c, _pdf_view) = choosing_pdf();
        let renamed = c.source.with_file_name("attachment");
        fs::rename(&c.source, &renamed).unwrap();
        c.source = renamed;
        send_to_card(&mut c, open_file_for("pdf"));
        let (_, config) = card(&mut c);
        assert_eq!(offered(&config).0, "pdf");
        let (mut c, _pdf_view) = choosing_pdf();
        fs::write(&c.source, b"plain text").unwrap();
        service_frame(
            &mut c.broker,
            IncomingFrame::Descriptors {
                bytes: open_file_for("pdf"),
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            },
        );
        assert_eq!(error_name(&mut c.broker).as_deref(), Some(UNSUPPORTED_OPEN));
        assert!(c.events.try_recv().is_err());
    }

    /// A file that is no PDF keeps Firefox alone, as before: a running
    /// Firefox is handed it with no card.
    #[test]
    fn a_file_that_is_no_pdf_goes_to_firefox_alone() {
        let (mut c, _pdf_view) = choosing_pdf();
        fs::write(&c.source, b"<html>page</html>").unwrap();
        send_file(&mut c, &[":1.9", "org.mozilla.firefox.p"]);
        let owner = c.broker.next();
        assert_eq!(member(&owner).0, "GetNameOwner");
        assert!(
            c.events.try_recv().is_err(),
            "a card for one adding handler"
        );
    }

    /// A request from the bus connection `sender`: an OpenFile, or a link.
    fn request_from(sender: &str, link: bool) -> Vec<u8> {
        let (member, signature) = if link {
            ("OpenURI", "ssa{sv}")
        } else {
            ("OpenFile", "sha{sv}")
        };
        let builder =
            message::Builder::method_call(Endian::Little, PORTAL_PATH, Some(INTERFACE), member)
                .destination(PORTAL_NAME)
                .sender(sender)
                .serial(32);
        let builder = if link { builder } else { builder.unix_fds(1) };
        builder
            .body(signature, |writer| {
                writer.string("")?;
                if link {
                    writer.string("https://e.example/")?;
                } else {
                    writer.unix_fd(0);
                }
                writer.array("{sv}", |_| Ok(()))
            })
            .unwrap()
            .encode()
            .unwrap()
    }

    /// Sends a request from `sender`, answers its caller's credentials and
    /// gives back what the portal does next.
    fn ask_from(
        c: &mut Choosing,
        sender: &str,
        link: bool,
        uid: u32,
        app: Option<&str>,
    ) -> Vec<u8> {
        let frame = request_from(sender, link);
        let incoming = if link {
            IncomingFrame::Message(frame)
        } else {
            IncomingFrame::Descriptors {
                bytes: frame,
                count: 1,
                files: vec![fs::File::open(&c.source).unwrap()],
            }
        };
        service_frame(&mut c.broker, incoming);
        let _handle = c.broker.next();
        let query = c.broker.next();
        assert_eq!(member(&query).0, "GetConnectionCredentials");
        c.broker
            .answer(&query, BUS_NAME, false, "a{sv}", credentials(uid, app));
        c.broker.next()
    }

    /// A caller's requests are bounded together once it is known, whatever
    /// bus connection each came on, links and files alike: an application
    /// by its name, and the callers with none as one. Another application
    /// keeps its own allowance.
    #[test]
    fn a_callers_requests_are_bounded_across_its_connections() {
        let mut c = choosing();
        fs::write(&c.source, b"<html>page</html>").unwrap();
        for sender in [":1.20", ":1.21", ":1.22", ":1.23"] {
            let next = ask_from(&mut c, sender, false, 65538, Some("news"));
            assert_eq!(member(&next).0, "ListNames", "{sender}");
        }
        let refused = ask_from(&mut c, ":1.24", true, 65538, Some("news"));
        assert_eq!(response_to(&refused), FAILED);
        let next = ask_from(&mut c, ":1.25", false, 65537, Some("mail"));
        assert_eq!(member(&next).0, "ListNames");
        for sender in [":1.30", ":1.31", ":1.32", ":1.33"] {
            let next = ask_from(&mut c, sender, true, 1000, None);
            assert_eq!(member(&next).0, "ListNames", "{sender}");
        }
        let refused = ask_from(&mut c, ":1.34", false, 1000, None);
        assert_eq!(response_to(&refused), FAILED);
        assert_eq!(c.broker.state.open_uris.len(), 9);
    }

    /// Firefox picked on a PDF's card is handed the copy in its own view,
    /// as a file URL, and td-pdf-view's view stays empty.
    #[test]
    fn a_pdf_given_to_firefox_goes_into_firefoxs_view() {
        let (mut c, pdf_view) = choosing_pdf();
        send_to_card(&mut c, open_file(None));
        let (key, config) = card(&mut c);
        answer_card(
            &mut c,
            key,
            chooser::Answer::Chosen("firefox".into()),
            config,
        );
        list(&mut c, &[":1.9", "org.td.pdf.p42", "org.mozilla.firefox.p"]);
        let owner = c.broker.next();
        let (owner_call, _) = message::decode(&owner, 0).unwrap();
        assert_eq!(owner_call.args(), vec![Value::Str("org.mozilla.firefox.p")]);
        c.broker
            .answer(&owner, BUS_NAME, false, "s", |writer| writer.string(":1.9"));
        let identity = c.broker.next();
        c.broker.answer(
            &identity,
            BUS_NAME,
            false,
            "a{sv}",
            credentials(65536, Some("firefox")),
        );
        let opened = c.broker.next();
        assert_eq!(member(&opened).0, "OpenURL");
        let url = b"file:///home/td/Opened/";
        assert!(opened.windows(url.len()).any(|w| w == url));
        assert_eq!(fs::read_dir(&c.view).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&pdf_view).unwrap().count(), 0);
    }

    /// A pick must be one the card offered: anything else ends the request
    /// with nothing copied and no handler looked for.
    #[test]
    fn a_pick_the_pdf_card_did_not_offer_fails() {
        for (frame, names) in [
            (open_file(None), PDF_HANDLERS),
            (open_file_for("pdf"), "pdf"),
        ] {
            let (mut c, pdf_view) = choosing_pdf();
            send_to_card(&mut c, frame);
            let (key, config) = card(&mut c);
            assert_eq!(offered(&config).0, names);
            let wrong = if names == "pdf" { "firefox" } else { "web" };
            answer_card(&mut c, key, chooser::Answer::Chosen(wrong.into()), config);
            assert_eq!(response(&c.broker.next()), FAILED, "{wrong}");
            assert!(c.broker.state.open_uris.is_empty());
            assert_eq!(fs::read_dir(&c.view).unwrap().count(), 0);
            assert_eq!(fs::read_dir(&pdf_view).unwrap().count(), 0);
        }
    }

    /// Each handler is offered a PDF only while its view is there: without
    /// td-pdf-view's, a running Firefox is handed it with no card; without
    /// Firefox's, the card offers td-pdf-view alone. `td.handler=firefox`
    /// keeps a PDF from the card.
    #[test]
    fn a_pdf_is_offered_the_handlers_whose_views_are_there() {
        let mut c = choosing();
        send_file(&mut c, &[":1.9", "org.mozilla.firefox.p"]);
        assert_eq!(member(&c.broker.next()).0, "GetNameOwner");
        assert!(c.events.try_recv().is_err(), "a card without the viewer");
        let (mut c, _pdf_view) = choosing_pdf();
        c.broker.state.handoff = handoff::Handoff::at(c.view.join("absent"));
        send_to_card(&mut c, open_file(None));
        assert_eq!(offered(&card(&mut c).1).0, "pdf");
        let (mut c, _pdf_view) = choosing_pdf();
        send_to_card(&mut c, open_file_for("firefox"));
        list(&mut c, &[":1.9", "org.mozilla.firefox.p"]);
        assert_eq!(member(&c.broker.next()).0, "GetNameOwner");
        assert!(c.events.try_recv().is_err(), "a card for a named Firefox");
    }

    /// A PDF never joins another request's pick: with Firefox picked for a
    /// page and still starting, a PDF raises its own card for both.
    #[test]
    fn a_pdf_never_joins_another_requests_pick() {
        let (mut c, _pdf_view) = choosing_pdf();
        let page = c.source.with_file_name("page.html");
        fs::write(&page, b"<html>page</html>").unwrap();
        let pdf = std::mem::replace(&mut c.source, page);
        send_file(&mut c, &[]);
        let (key, config) = card(&mut c);
        assert_eq!(offered(&config).0, "firefox");
        answer_card(
            &mut c,
            key,
            chooser::Answer::Chosen("firefox".into()),
            config,
        );
        assert_eq!(member(&c.broker.next()).0, "ListNames");
        c.source = pdf;
        let mut second = open_file(None);
        let at = second.windows(2).position(|w| w == b"t1").unwrap();
        second[at + 1] = b'2';
        send_to_card(&mut c, second);
        assert_eq!(offered(&card(&mut c).1).0, PDF_HANDLERS);
        assert!(!c
            .broker
            .state
            .open_uris
            .values()
            .any(|pending| pending.joined));
    }
}
