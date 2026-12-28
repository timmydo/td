//! A response as td-web shows it (DESIGN.md §5 and §10): markup parsed,
//! styled and laid out, text laid as a text page, a PNG, JPEG, GIF, WebP
//! or AVIF decoded, anything else named on a page of td-web's own, all of
//! it on the render thread, which also lays a shown page out again and
//! drops what the window lets go.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

pub mod script;

use crate::worker::{Process, SubmitError, Worker};

use crate::memory;
use crate::subresource::Arrivals;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString};
use td_js_web::script::Resources;
use td_page::fonts::Measure;
use td_page::gather::{Refused, Scripted, Sheets};
use td_page::memory::Resident;
use td_page::page::Want;
use td_page::pipeline::{self, Again, Page, Parsed, Refusal};
use td_ui::picture::Picture;

use crate::picture::{self, Format};
use td_charset::Encoding;
use td_page::charset::{self, Rules};
#[cfg(test)]
use td_ui::picture::{MAX_PICTURE_AXIS, MAX_PICTURE_PIXELS};
use td_ui::prose::FontData;
use td_ui::raster::Scale;
use td_url::Url;

/// The most bytes of markup parsed; the rest is not shown.
pub const MAX_MARKUP: usize = 2 << 20;
/// The most bytes of a text page, its prefix among them.
pub const MAX_TEXT: usize = pipeline::MAX_TEXT;
/// The resource header sniffing reads (MIME Sniffing).
const SNIFF_HEADER: usize = 1445;

/// `text` with its controls and line separators percent-encoded, as the
/// status row and the address show a URL's text.
pub fn visible(text: &str) -> impl std::fmt::Display + '_ {
    std::fmt::from_fn(move |f| visible_parts(text).try_for_each(|part| f.write_str(part)))
}

/// Borrowed pieces so the clipboard can measure the escaped text before copying it.
pub fn visible_parts(text: &str) -> impl Iterator<Item = &str> + Clone {
    fn escaped(c: char) -> bool {
        c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
    }
    fn digit(nibble: u8) -> &'static str {
        let n = usize::from(nibble);
        "0123456789ABCDEF".get(n..=n).unwrap_or_default()
    }
    text.split_inclusive(escaped).flat_map(|part| {
        let (plain, control) = part
            .char_indices()
            .next_back()
            .filter(|(_, c)| escaped(*c))
            .and_then(|(at, _)| part.split_at_checked(at))
            .unwrap_or((part, ""));
        std::iter::once(plain).chain(
            control
                .bytes()
                .flat_map(|byte| ["%", digit(byte >> 4), digit(byte & 15)]),
        )
    })
}

/// What a document is shown as.
pub enum Body {
    /// The start page: nothing yet.
    Blank,
    Page(Page),
    Picture(Resident<Picture>),
    /// Rung 4: a static notice, for want of memory or a page refused at
    /// every rung.
    Resources,
}

pub struct Document {
    /// Readable text while this same navigation waits for scripts.
    pub preview: bool,
    /// The URL that answered; none for an address td-web did not take.
    pub url: Option<Url>,
    pub status: u16,
    pub title: Option<String>,
    /// What the status row says once it has nothing better to say: the
    /// encoding, how much of the reply was read.
    pub note: Option<String>,
    /// The safe, bounded filename of a held reply, when known.
    pub save_name: Option<String>,
    /// The answer to a form's POST (DESIGN.md §11, "Forms"): not fetched
    /// again unasked, as a save or a reload would.
    pub posted: Option<crate::fetch::Resent>,
    /// GET context and redirect restrictions. Failed local POSTs keep
    /// the latter for retries but are never saved for session restore.
    pub resume: Option<crate::fetch::Resent>,
    /// A GET whose answer was too large or too slow to open: `Ctrl+S` asks
    /// for it again and writes it as it arrives.
    pub refetch: Option<crate::fetch::Resent>,
    pub body: Body,
    /// A reply td-web does not show, kept as it arrived for a save or for
    /// td-pdf-view
    /// (DESIGN.md §5, "Saving"), shared: each takes a handle, and the body
    /// goes when the last lets go. At most `fetch::MAX_HELD` and one frame beside a page of
    /// a few lines.
    held: Option<Held>,
    /// Keep a lost offer distinct from an address to reload automatically.
    pub(crate) offer_page: bool,
    pub(crate) offer_worker: Option<crate::app::Worker>,
    offer_end: Option<std::time::Instant>,
    /// Whether the kept reply is a PDF (td-ui's `viewer::is_pdf`), which
    /// Ctrl+O opens in td-pdf-view where one is beside td-web
    /// (td-pdf/DESIGN.md §8.5).
    pub pdf: bool,
    /// Whether it is a list td-web wrote from its profile (DESIGN.md §6,
    /// "Pages of td-web's own"): its links are absolute addresses the
    /// person chooses, as one typed is.
    pub own_list: bool,
    /// A page's source shown as text, not the page (DESIGN.md,
    /// "Source").
    pub source: bool,
    pub script: Option<script::Script>,
    /// Told the thread the document is dropped on, in tests.
    #[cfg(test)]
    pub recorder: Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
}

#[cfg(test)]
impl Drop for Document {
    fn drop(&mut self) {
        if let Some(recorder) = &self.recorder {
            let _ = recorder.send(std::thread::current().id());
        }
    }
}

/// What the source of a reply that is neither markup nor text shows.
pub const NO_SOURCE: &str =
    "td-web shows the source of HTML and text alone, and this reply is neither.";

/// What a reply is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Html,
    Text,
    Picture(Format),
    Other,
}

/// A page's own measure on the render thread: the window's font data at the
/// page's scale and face, its caches charged to the page.
fn measure_for(fonts: Option<&FontData>, want: Want, memory: &Budget) -> Measure {
    let scale = Scale::new(want.scale).unwrap_or_default();
    Measure::from_data(fonts, scale, want.body, memory)
}

impl Document {
    /// Whether `note` says that the page is not shown whole.
    pub fn cut(&self) -> bool {
        self.note.as_deref().is_some_and(|note| note.ends_with(CUT))
    }
}

impl Document {
    fn with_body(url: Option<Url>, status: u16, body: Body) -> Self {
        Self {
            preview: false,
            url,
            status,
            title: None,
            note: None,
            save_name: None,
            posted: None,
            resume: None,
            refetch: None,
            body,
            held: None,
            offer_page: false,
            offer_worker: None,
            offer_end: None,
            pdf: false,
            own_list: false,
            source: false,
            script: None,
            #[cfg(test)]
            recorder: None,
        }
    }

    fn resources(url: Option<Url>, status: u16) -> Self {
        Self::with_body(url, status, Body::Resources)
    }

    pub fn blank() -> Self {
        Self::with_body(None, 0, Body::Blank)
    }

    /// A page td-web writes from `why`, laid for `want` on this thread,
    /// or rung 4's notice.
    pub fn own(
        url: Option<Url>,
        status: u16,
        why: &str,
        want: Want,
        fonts: Option<&FontData>,
        root: &Budget,
    ) -> Self {
        let made = (|| {
            let memory = root.child(root.limit()).map_err(Refusal::from)?;
            let mut measure = measure_for(fonts, want, &memory);
            let never = AtomicBool::new(false);
            pipeline::own_page(why, want, &mut measure, &never, &memory)
        })();
        match made {
            Ok(page) => Self::with_body(url, status, Body::Page(page)),
            Err(_) => Self::resources(url, status),
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn from_reply_in(
        url: Url,
        status: u16,
        content_type: Option<&str>,
        body: Vec<u8>,
        want: Want,
        fonts: Option<&FontData>,
        stopped: &AtomicBool,
        root: &Budget,
    ) -> Option<Self> {
        // Sheets to be fetched are late: none come.
        match Self::from_reply(
            url,
            status,
            (content_type, None, false, None),
            body,
            want,
            fonts,
            stopped,
            root,
            &mut Delivery::default(),
            None,
        )? {
            Ok(doc) => Some(doc),
            Err(gathered) => gathered.styled(fonts, stopped),
        }
    }

    /// A page made, titled and noted; none once stopped, rung 4's notice
    /// when it was refused at every rung.
    fn of_page(
        made: Result<Page, Refusal>,
        url: Url,
        status: u16,
        note: Option<String>,
    ) -> Option<Self> {
        match made {
            Ok(page) => {
                let title = page.tree.title();
                let title = (!title.is_empty()).then(|| title.to_string());
                let mut doc = Self::with_body(Some(url), status, Body::Page(page));
                doc.title = title;
                doc.note = note;
                Some(doc)
            }
            Err(Refusal::Cancelled) => None,
            Err(Refusal::Limit(_)) => Some(Self::resources(Some(url), status)),
        }
    }

    /// `body`, answered with `status` from `url` as `content_type`, made
    /// into a document for `want`, or a page parsed whose sheets are to
    /// be fetched first; none once `stopped` is seen. With
    /// `room`, a picture the root has no room for hands its body back
    /// there, and none, so the window can let the page shown go and the
    /// picture be tried once more (DESIGN.md §10, "Memory"). Read as a
    /// `source`, whatever it is made into is marked a source, a notice
    /// and an error page among it, so its entry stays one.
    #[allow(clippy::too_many_arguments)]
    fn from_reply(
        url: Url,
        status: u16,
        reading: (Option<&str>, Option<Encoding>, bool, Option<&script::Grant>),
        body: Vec<u8>,
        want: Want,
        fonts: Option<&FontData>,
        stopped: &AtomicBool,
        root: &Budget,
        delivery: &mut Delivery,
        room: Option<&mut Option<(Url, Vec<u8>)>>,
    ) -> Option<Result<Self, Gathered>> {
        let source = reading.2;
        let made = Self::read_reply(
            url, status, reading, body, want, fonts, stopped, root, delivery, room,
        )?;
        match made {
            Ok(mut doc) => {
                doc.source = source;
                Some(Ok(doc))
            }
            gathered => Some(gathered),
        }
    }

    /// `from_reply`, its source unmarked.
    #[allow(clippy::too_many_arguments)]
    fn read_reply(
        url: Url,
        status: u16,
        (content_type, chosen, source, script): (
            Option<&str>,
            Option<Encoding>,
            bool,
            Option<&script::Grant>,
        ),
        body: Vec<u8>,
        want: Want,
        fonts: Option<&FontData>,
        stopped: &AtomicBool,
        root: &Budget,
        delivery: &mut Delivery,
        room: Option<&mut Option<(Url, Vec<u8>)>>,
    ) -> Option<Result<Self, Gathered>> {
        if body.is_empty() && !(200..300).contains(&status) {
            let mut message = [0; 320];
            let why = td_alloc::format_into(&mut message, format_args!(
                "The server answered {status} and sent nothing to show.\n\nCheck the address with Ctrl+L or go back with Alt+Left.\nIf you sent a form, check whether it arrived before sending it again."
            )).unwrap_or("The server sent nothing to show.");
            return Some(Ok(Self::own(Some(url), status, why, want, fonts, root)));
        }
        let media = content_type
            .and_then(|value| value.split(';').next())
            .map(|media| media.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let kind = match media.as_str() {
            _ if delivery.attachment || delivery.large => Kind::Other,
            "text/html" | "application/xhtml+xml" => Kind::Html,
            "" | "application/octet-stream" => sniff(&body),
            _ if media.starts_with("text/") => Kind::Text,
            // An SVG is shown as an `img`'s picture, not yet navigated to.
            _ => match Format::from_mime(&media) {
                Some(Format::Svg) | None => Kind::Other,
                Some(format) => Kind::Picture(format),
            },
        };
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        let Ok(memory) = root.child(root.limit()) else {
            return Some(Ok(Self::resources(Some(url), status)));
        };
        let size = body.len();
        // A picture or a reply td-web does not show has no source it reads.
        if source
            && !delivery.attachment
            && !delivery.large
            && !matches!(kind, Kind::Html | Kind::Text)
        {
            return Some(Ok(Self::own(
                Some(url),
                status,
                NO_SOURCE,
                want,
                fonts,
                &memory,
            )));
        }
        match kind {
            Kind::Html | Kind::Text => {
                // XML, as markup or shown as text, takes XML's rules.
                let xml = media == "text/xml" || media.ends_with("+xml");
                let (rules, most) = match kind {
                    Kind::Html if xml => (Rules::Xml, MAX_MARKUP),
                    Kind::Html => (Rules::Html, MAX_MARKUP),
                    // A text page's markup is its prefix and its text.
                    _ if xml => (Rules::Xml, MAX_TEXT - td_page::tree::TEXT_PREFIX.len()),
                    _ => (Rules::Text, MAX_TEXT - td_page::tree::TEXT_PREFIX.len()),
                };
                let declared = content_type.and_then(charset::label);
                let declared = declared.as_ref().map(charset::Label::as_bytes);
                let Ok(decoded) = charset::decode(&memory, body, (declared, chosen), rules, most)
                else {
                    return Some(Ok(Self::resources(Some(url), status)));
                };
                let note = noted(&memory, decoded.encoding, decoded.read, size);
                let encoding = decoded.encoding;
                let mut measure = measure_for(fonts, want, &memory);
                // A source is its decoded markup, laid as a text page is.
                let made = if kind == Kind::Text || source {
                    pipeline::text_page(&decoded.text, want, &mut measure, stopped, &memory)
                } else {
                    let markup = BudgetString::copy(&memory, &decoded.text)
                        .and_then(|markup| BudgetShared::new(&memory, markup));
                    let run = status == 200
                        && media == "text/html"
                        && chosen.is_none()
                        && decoded.read == size;
                    drop(decoded);
                    let parsed = match markup {
                        Ok(markup) => {
                            if let Some((prepared, grant)) =
                                script.filter(|_| run).and_then(|grant| {
                                    script::prepare(&markup, &memory, stopped, &url, grant)
                                })
                            {
                                let wait = prepared.has_external();
                                let gathered = Gathered {
                                    #[cfg(test)]
                                    recorder: tests::named(&url),
                                    url,
                                    status,
                                    note,
                                    want,
                                    draft: Draft::Scripts(prepared, encoding, grant),
                                    markup,
                                    sheets: None,
                                    budget: memory,
                                };
                                drop(measure);
                                if wait {
                                    return Some(Err(gathered));
                                }
                                return gathered.advance(fonts, stopped, false);
                            }
                            if stopped.load(Ordering::SeqCst) {
                                return None;
                            }
                            pipeline::parse(markup, want, &mut measure, stopped, &memory)
                        }
                        Err(_) => Err(Refusal::Limit("memory")),
                    };
                    if let (Some(grant), Ok(parsed)) = (script.filter(|_| run), &parsed) {
                        grant.unread(match parsed {
                            Parsed::Page(page) => page.tree.document(),
                            Parsed::Tree { tree, .. } => tree.document(),
                        });
                    }
                    match parsed {
                        Ok(Parsed::Page(page)) => Ok(page),
                        Ok(Parsed::Tree { tree, markup }) => {
                            let sheets = Sheets::needed(&tree)
                                .then(|| Sheets::new(&tree, &url, encoding, &memory));
                            let gathered = Gathered {
                                #[cfg(test)]
                                recorder: tests::named(&url),
                                url,
                                status,
                                note,
                                want,
                                draft: Draft::Tree(tree, None),
                                markup,
                                sheets,
                                budget: memory,
                            };
                            drop(measure);
                            return gathered.advance(fonts, stopped, false);
                        }
                        Err(refusal) => Err(refusal),
                    }
                };
                drop(measure);
                Self::of_page(made, url, status, note).map(Ok)
            }
            Kind::Picture(format) => match picture::decode_with_budget(format, &body, &memory) {
                Ok(picture) => Some(Ok(Self::with_body(
                    Some(url),
                    status,
                    Body::Picture(picture),
                ))),
                Err(picture::Error::Room) if room.is_some() => {
                    if let Some(room) = room {
                        *room = Some((url, body));
                    }
                    None
                }
                Err(why) if why.resources() => Some(Ok(Self::resources(Some(url), status))),
                Err(why) => {
                    let why = format!("{why}");
                    Some(Ok(Self::own(Some(url), status, &why, want, fonts, root)))
                }
            },
            Kind::Other => {
                let named = visible(if media.is_empty() {
                    "of no stated type"
                } else {
                    media.get(..media.floor_char_boundary(4096)).unwrap_or("")
                });
                // Only what the server answered with success is offered
                // for saving, and kept for it.
                let held = (crate::save::complete(status)
                    && (delivery.attachment || !body.is_empty()))
                .then_some(body);
                // A PDF, by its declared type, the name it would be saved
                // under and its first bytes (td-ui's `viewer`), is offered
                // to td-pdf-view where one is beside td-web.
                let pdf = delivery.tail.is_none()
                    && held.as_ref().is_some_and(|body| {
                        td_ui::viewer::is_pdf(
                            content_type.unwrap_or(""),
                            delivery.name.as_deref(),
                            body,
                        )
                    });
                let viewer = pdf && td_ui::viewer::find().is_some();
                let offer = match (viewer, held.is_some()) {
                    (true, _) => {
                        "Ctrl+O opens it in td-pdf-view; Ctrl+S saves it in Downloads.\n\n"
                    }
                    (false, true) => "Ctrl+S saves it in Downloads.\n\n",
                    (false, false) => "",
                };
                let summary = if delivery.attachment {
                    "This is an attachment"
                } else if delivery.large {
                    "This is too large to show:"
                } else {
                    "This is"
                };
                let said = if delivery.tail.is_some() {
                    td_alloc::format_in(
                        &memory,
                        format_args!(
                            "{summary} {named}.\n\nCtrl+S saves the original response only \
                             while the offer is open. It ends after one save, at most 50 \
                             seconds, or on leaving the page or switching tabs. After that, \
                             Ctrl+S requests a link again and cannot save a form reply."
                        ),
                    )
                } else if delivery.large && !crate::save::complete(status) {
                    td_alloc::format_in(
                        &memory,
                        format_args!(
                            "{summary} {named}. The server did not return a complete \
                             successful response."
                        ),
                    )
                } else {
                    td_alloc::format_in(
                        &memory,
                        format_args!(
                            "{summary} {named}, {size} bytes.\n\n{offer}td-web shows HTML, \
                             text, PNG, JPEG, GIF, WebP and AVIF. To try this address in a running \
                             Firefox, press F10 and choose Open in Firefox."
                        ),
                    )
                };
                let Ok(said) = said else {
                    return Some(Ok(Self::resources(Some(url), status)));
                };
                let offer_end = delivery.tail.as_ref().map(|tail| tail.expires);
                let held = match held {
                    Some(body) => {
                        let bytes = body.capacity();
                        let owned = delivery
                            .charge
                            .take()
                            .map_or_else(|| memory.charge(bytes), Ok)
                            .and_then(|charge| Resident::new(body, charge, bytes))
                            .and_then(|body| {
                                let (length, tail) = match delivery.tail.take() {
                                    Some(tail) => (
                                        tail.length,
                                        Some(std::sync::Mutex::new(Some(tail.stream))),
                                    ),
                                    None => (Some(body.len()), None),
                                };
                                BudgetShared::new(
                                    &memory,
                                    Kept {
                                        bytes: body,
                                        length,
                                        tail,
                                    },
                                )
                            });
                        match owned {
                            Ok(body) => Some(body),
                            Err(_) => return Some(Ok(Self::resources(Some(url), status))),
                        }
                    }
                    None => None,
                };
                let mut doc = Self::own(Some(url), status, &said, want, fonts, &memory);
                if matches!(doc.body, Body::Resources) {
                    return Some(Ok(doc));
                }
                if held.is_some() {
                    doc.save_name = delivery.name.take();
                }
                doc.held = held;
                doc.offer_page = offer_end.is_some();
                doc.offer_end = offer_end;
                doc.pdf = pdf;
                Some(Ok(doc))
            }
        }
    }

    /// A picture's fitted copy at a size, charged to its budget; none
    /// when refused.
    pub fn fit_picture(
        &self,
        width: usize,
        height: usize,
    ) -> Option<Resident<td_ui::picture::Fitted>> {
        let Body::Picture(picture) = &self.body else {
            return None;
        };
        let charge = picture
            .budget()
            .charge(td_ui::picture::MAX_PICTURE_PIXELS * 4)
            .ok()?;
        let fitted = picture.fit(picture.budget(), width, height)?;
        let bytes = fitted.bgra.capacity();
        Resident::new(fitted, charge, bytes).ok()
    }

    /// Whether a reply is kept as it arrived for a save.
    pub fn holds(&self) -> bool {
        self.held.is_some()
    }

    /// A handle of the body of a reply td-web does not show, for a save
    /// or td-pdf-view: the body stays kept for the next; none when none
    /// is kept, or no handle has room.
    pub fn held(&self) -> Option<Held> {
        self.held.as_ref()?.try_clone().ok()
    }

    pub fn has_offer(&self) -> bool {
        self.offer_end.is_some()
    }

    /// Return true only for an expired offer. A worker that took
    /// the stream keeps its own handle until the save ends.
    pub fn reap_stream(&mut self, now: std::time::Instant) -> bool {
        let Some(end) = self.offer_end else {
            return false;
        };
        let spent = self.held.as_ref().is_some_and(|body| body.spent());
        if spent || now >= end {
            self.release_stream();
        }
        !spent && now >= end
    }

    pub fn release_stream(&mut self) {
        if self.offer_end.take().is_some() {
            self.held = None;
            self.offer_worker = None;
        }
    }

    pub fn page(&self) -> Option<&Page> {
        match &self.body {
            Body::Page(page) => Some(page),
            _ => None,
        }
    }

    pub fn page_mut(&mut self) -> Option<&mut Page> {
        match &mut self.body {
            Body::Page(page) => Some(page),
            _ => None,
        }
    }
}

/// Common media types fit inside the charged request slot. Longer headers
/// retain exact UTF-8 bytes in a separately charged owner.
enum ContentType {
    Inline(td_alloc::SmallText<128>),
    Long(td_alloc::BudgetString),
}
impl ContentType {
    fn copy(memory: &Budget, text: &str) -> Result<Self, BudgetError> {
        match td_alloc::SmallText::copy(text) {
            Some(text) => Ok(Self::Inline(text)),
            None => td_alloc::BudgetString::copy(memory, text).map(Self::Long),
        }
    }
    fn as_str(&self) -> &str {
        match self {
            Self::Inline(text) => text.as_str(),
            Self::Long(text) => text,
        }
    }
}

/// Whether to offer a save directly and its safe name for saving and PDF detection.
#[derive(Default)]
pub struct Delivery {
    pub attachment: bool,
    /// Past what a page is made of: kept for a save, as an attachment is.
    pub large: bool,
    pub charge: Option<td_alloc::Charge>,
    pub tail: Option<crate::fetch::Tail>,
    pub name: Option<String>,
}

/// A typed render request; its input body and URL retain their existing
/// fetch/metadata limits. The content type is a budget-owned handoff copy.
struct Reply {
    url: Url,
    status: u16,
    kind: Option<ContentType>,
    /// The encoding the person chose for the page, if any.
    chosen: Option<Encoding>,
    /// Its source shown, not its page.
    source: bool,
    script: Option<script::Grant>,
    body: Vec<u8>,
    want: Want,
    fonts: SharedFonts,
    stopped: Arc<AtomicBool>,
    delivery: Delivery,
    /// A picture refused for room hands its reply back, once.
    ask: bool,
}

/// A kept reply's body, shared by the document and whatever reads it (a
/// save, td-pdf-view's writer), its charge let go with the last handle.
pub type Held = BudgetShared<Kept>;

pub struct Kept {
    bytes: Resident<Vec<u8>>,
    pub length: Option<usize>,
    pub tail: Option<std::sync::Mutex<Option<td_fetch_client::Download>>>,
}

impl Kept {
    fn spent(&self) -> bool {
        self.tail.as_ref().is_some_and(|tail| {
            tail.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// A navigated picture the root had no room for, handed back so the
/// window can let the page shown go first and try it once more.
pub struct Retry {
    reply: Reply,
    /// The URL an error page names, as `navigated` kept it.
    shown: crate::address::Held<Url>,
}

impl Retry {
    /// The picture is not tried again: §5's static notice.
    pub fn refused(self) -> Document {
        Document::resources(Some(self.reply.url), self.reply.status)
    }
}

// The worker mailboxes carry the document by value.
#[allow(clippy::large_enum_variant)]
enum Draft {
    Tree(BudgetShared<td_page::tree::Tree>, Option<script::Script>),
    Scripts(td_js_web::Prepared, Encoding, script::Grant),
}

/// A markup page parsed whose sheets or scripts are to be fetched (DESIGN.md §10,
/// "Waiting"): its tree and markup, its sheets as they come, and what its
/// document will say, all in the page's budget.
pub struct Gathered {
    url: Url,
    status: u16,
    note: Option<String>,
    want: Want,
    draft: Draft,
    markup: BudgetShared<BudgetString>,
    /// None for a page that names none to gather; refused for want of
    /// memory, the page is laid on rung 2.
    sheets: Option<Result<Sheets, BudgetError>>,
    budget: Budget,
    /// Tells the thread it is dropped on, in tests.
    #[cfg(test)]
    #[allow(dead_code)]
    recorder: Option<tests::Named>,
}

impl Gathered {
    // An inert first display. A second live tree could submit forms,
    // request subresources or start script before admission finishes.
    fn preview(&self, fonts: Option<&FontData>, stopped: &AtomicBool) -> Option<Document> {
        let Draft::Scripts(prepared, ..) = &self.draft else {
            return None;
        };
        let budget = self.budget.child(8 << 20).ok()?;
        let want = Want {
            pictures: 0,
            ..self.want
        };
        let mut text = BudgetString::new(&budget).ok()?;
        prepared.preview_text(&mut text, 64 << 10).ok()?;
        if text.is_empty() {
            return None;
        }
        let mut measure = measure_for(fonts, want, &budget);
        let page = pipeline::text_page(&text, want, &mut measure, stopped, &budget).ok()?;
        let url = crate::app::copy_url(&budget, &self.url)?;
        let mut doc = Document::with_body(Some(url), self.status, Body::Page(page));
        if let Some(title) = prepared.preview_title() {
            let mut normalized = BudgetString::new(&budget).ok()?;
            for ch in title
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(td_page::tree::MAX_TITLE)
            {
                normalized.try_push(ch).ok()?;
            }
            if !normalized.is_empty() {
                doc.title = td_alloc::string_in(&budget, &normalized).ok();
            }
        }
        doc.preview = true;
        Some(doc)
    }

    /// Start script exactly once. Gather styles from the first
    /// publication before the window may run further tasks.
    fn advance(
        mut self,
        fonts: Option<&FontData>,
        stopped: &AtomicBool,
        finish: bool,
    ) -> Option<Result<Document, Self>> {
        if let Draft::Scripts(prepared, encoding, grant) = self.draft {
            if stopped.load(Ordering::SeqCst) {
                return None;
            }
            let allowed = self.url.https && prepared.resources().is_some();
            let scripted = Scripted {
                inline_imports: prepared.inline_style_imports(),
                upgrades: prepared.rules().is_some_and(|rules| rules.upgrades()),
            };
            let layout = script::Layout::startup(&self.budget, self.markup.len(), fonts, self.want);
            let Some((script, tree)) =
                script::start(prepared, layout, stopped, grant, &self.url, encoding)
            else {
                if stopped.load(Ordering::SeqCst) {
                    return None;
                }
                let mut measure = measure_for(fonts, self.want, &self.budget);
                let made = pipeline::markup_page(
                    self.markup,
                    self.want,
                    &mut measure,
                    stopped,
                    &self.budget,
                );
                return Document::of_page(made, self.url, self.status, self.note).map(Ok);
            };
            if allowed && Sheets::needed(&tree) {
                self.sheets = Some(Sheets::for_script(
                    &tree,
                    &self.url,
                    encoding,
                    &self.budget,
                    scripted,
                ));
            }
            self.draft = Draft::Tree(tree, Some(script));
        }
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        if !finish && self.sheets().is_some_and(Sheets::unsettled) {
            return Some(Err(self));
        }
        self.styled(fonts, stopped).map(Ok)
    }

    /// The page styled with the sheets that came, the rest late, laid
    /// for its `want` on this thread; none once `stopped` is seen.
    fn styled(self, fonts: Option<&FontData>, stopped: &AtomicBool) -> Option<Document> {
        let Self {
            url,
            status,
            note,
            want,
            draft,
            markup,
            sheets,
            budget,
            #[cfg(test)]
                recorder: _recorder,
        } = self;
        let mut measure = measure_for(fonts, want, &budget);
        let Draft::Tree(tree, script) = draft else {
            return None;
        };
        let sheets = sheets
            .map(|sheets| {
                sheets.and_then(|mut sheets| {
                    sheets.finish();
                    BudgetShared::new(&budget, sheets)
                })
            })
            .transpose();
        let made = match sheets {
            Ok(sheets) => pipeline::styled_page(
                tree,
                Some(markup),
                sheets,
                want,
                &mut measure,
                stopped,
                &budget,
            ),
            Err(_) => {
                let notes = pipeline::Notes {
                    styles: Some("memory"),
                    ..pipeline::Notes::default()
                };
                pipeline::user_agent(
                    tree,
                    Some(markup),
                    notes,
                    want,
                    &mut measure,
                    stopped,
                    &budget,
                    None,
                )
            }
        };
        drop(measure);
        let mut doc = Document::of_page(made, url, status, note)?;
        if doc
            .page()
            .is_some_and(|p| p.tree.source() == td_page::tree::Source::Markup && p.markup.is_some())
        {
            if let Some(script) = &script {
                script.begun();
            }
            doc.script = script;
        }
        Some(doc)
    }

    fn sheets_mut(&mut self) -> Option<&mut Sheets> {
        self.sheets.as_mut()?.as_mut().ok()
    }

    fn sheets(&self) -> Option<&Sheets> {
        self.sheets.as_ref()?.as_ref().ok()
    }
}

/// A page whose sheets are being fetched, between its render thread's
/// jobs: what it was parsed into and what it is laid with.
pub struct Styling {
    pub preview: Option<Document>,
    gathered: Gathered,
    fonts: SharedFonts,
    stopped: Arc<AtomicBool>,
}

impl Styling {
    pub fn scripts(&mut self) -> Option<(&Url, &mut td_js_web::Prepared, Encoding)> {
        match &mut self.gathered.draft {
            Draft::Tree(..) => None,
            Draft::Scripts(prepared, encoding, _) => {
                Some((&self.gathered.url, prepared, *encoding))
            }
        }
    }

    /// What a scripted page's sheets are asked under, each hop. None of
    /// a page without script.
    pub fn sheet_policy(&self) -> Option<&BudgetShared<Resources>> {
        match &self.gathered.draft {
            Draft::Tree(_, Some(script)) => script.resources.as_ref(),
            _ => None,
        }
    }

    /// The attribute `name` of the `link` sheet `at` is.
    pub fn sheet_attribute(&self, at: usize, name: &str) -> Option<&str> {
        let Draft::Tree(tree, _) = &self.gathered.draft else {
            return None;
        };
        tree.attribute(self.gathered.sheets()?.link(at)?, name)
    }

    /// The first sheet still to be fetched, and its URL's text.
    pub fn wanted(&self) -> Option<(usize, &str)> {
        self.gathered.sheets()?.wanted()
    }

    /// Sheet `at` is being fetched.
    pub fn asked(&mut self, at: usize) {
        if let Some(sheets) = self.gathered.sheets_mut() {
            sheets.asked(at);
        }
    }

    /// Sheet `at` was not had.
    pub fn refused(&mut self, at: usize, why: Refused) {
        if let Some(sheets) = self.gathered.sheets_mut() {
            sheets.refused(at, why);
        }
    }

    /// Whether a sheet is still to be fetched or being fetched.
    pub fn unsettled(&self) -> bool {
        self.gathered.sheets().is_some_and(Sheets::unsettled)
    }

    /// The page's URL: its subresources are refused over `http` under
    /// `https`, and have cookies only on its site.
    pub fn url(&self) -> &Url {
        &self.gathered.url
    }

    /// Sheet `at` was had from another site than the page's, so it and
    /// its imports have no cookies. Said before it is handed on.
    pub fn foreign(&mut self, at: usize) {
        if let Some(sheets) = self.gathered.sheets_mut() {
            sheets.foreign(at);
        }
    }

    /// Whether sheet `at` is foreign, another site's or imported by one.
    pub fn is_foreign(&self, at: usize) -> bool {
        self.gathered
            .sheets()
            .is_some_and(|sheets| sheets.is_foreign(at))
    }

    /// The navigation's stop flag, which its sheets' fetches watch.
    pub fn stop(&self) -> Stop {
        Stop(Arc::clone(&self.stopped))
    }
}

/// A navigation's stop flag, shared with the fetches of its sheets: set
/// on the window's thread the moment the navigation is stopped or
/// overtaken.
pub struct Stop(pub(crate) Arc<AtomicBool>);

impl Stop {
    /// Whether the navigation has been stopped or overtaken.
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// What the render thread makes of a reply: a document, or a page whose
/// sheets are to be fetched first.
#[allow(clippy::large_enum_variant)]
pub enum Made {
    Document(Document),
    Styles(Styling),
}

/// A job for the render thread: a reply, or a page's sheets as they came
/// (`finish`: styled now, those not come late).
#[allow(clippy::large_enum_variant)]
enum Job {
    Reply(Reply),
    /// A page's font fetched, to be decoded into its page's inbox.
    Font(crate::fonts::Decode),
    /// An inline picture fetched, to be decoded into its page's inbox.
    Picture(crate::pictures::Decode),
    Styles {
        styling: Styling,
        arrived: Arrivals,
        finish: bool,
    },
}

type Rendered = Option<Result<Made, Reply>>;

/// What became of a job handed to the render thread.
enum Ran {
    /// Its answer: none when the job panicked.
    Done(Option<Rendered>),
    /// Refused for memory, handed back.
    Memory(Job),
    /// The render thread lost and not started again, handed back.
    Lost(Job),
}

fn render(job: Job, memory: &Budget) -> Rendered {
    let _reap = crate::realms::Reap;
    match job {
        Job::Reply(reply) => render_reply(reply, memory),
        Job::Font(decode) => {
            crate::fonts::decode(decode);
            None
        }
        Job::Picture(decode) => {
            crate::pictures::decode(decode);
            None
        }
        Job::Styles {
            styling,
            arrived,
            finish,
        } => render_styles(styling, arrived, finish).map(Ok),
    }
}

/// Sheets that came decoded into their page, their bodies and slots then
/// let go; the page styled once its sheets settle or `finish` says.
fn render_styles(mut styling: Styling, arrived: Arrivals, finish: bool) -> Option<Made> {
    for arrived in arrived.into_iter().flatten() {
        let Some(sheets) = styling.gathered.sheets_mut() else {
            break;
        };
        let reply = &arrived.loaded.reply;
        let content_type = reply
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        if sheets
            .arrived(arrived.at, &arrived.loaded.url, content_type, &reply.body)
            .is_err()
        {
            sheets.refused(arrived.at, Refused::Skipped);
        }
    }
    if styling.stopped.load(Ordering::SeqCst) {
        return None;
    }
    let Styling {
        preview: _,
        gathered,
        fonts,
        stopped,
    } = styling;
    let made = gathered.advance(fonts.as_ref().as_ref(), &stopped, finish)?;
    if stopped.load(Ordering::SeqCst) {
        return None;
    }
    Some(match made {
        Ok(doc) => Made::Document(doc),
        Err(gathered) => Made::Styles(Styling {
            preview: None,
            gathered,
            fonts,
            stopped,
        }),
    })
}

fn render_reply(reply: Reply, memory: &Budget) -> Rendered {
    let Reply {
        url,
        status,
        kind,
        chosen,
        source,
        script,
        body,
        want,
        fonts,
        stopped,
        mut delivery,
        ask,
    } = reply;
    let mut script = script;
    if let Some(grant) = &mut script {
        grant.navigation = Some(Arc::clone(&stopped));
    }
    let mut room = None;
    let made = Document::from_reply(
        url,
        status,
        (
            kind.as_ref().map(ContentType::as_str),
            chosen,
            source,
            script.as_ref(),
        ),
        body,
        want,
        fonts.as_ref().as_ref(),
        &stopped,
        memory,
        &mut delivery,
        ask.then_some(&mut room),
    );
    if stopped.load(Ordering::SeqCst) {
        return None;
    }
    match (made, room) {
        (Some(Ok(document)), _) => Some(Ok(Made::Document(document))),
        (Some(Err(gathered)), _) => Some(Ok(Made::Styles(Styling {
            preview: gathered.preview(fonts.as_ref().as_ref(), &stopped),
            gathered,
            fonts,
            stopped,
        }))),
        (None, Some((url, body))) => Some(Err(Reply {
            url,
            status,
            kind,
            chosen,
            source,
            script,
            body,
            want,
            fonts,
            stopped,
            delivery,
            ask: false,
        })),
        (None, None) => None,
    }
}

/// A relayout's answer, which the window takes on a later poll.
pub type Answer = BudgetShared<Mutex<Option<Result<Page, Refusal>>>>;
/// A relayout's cancel flag, the window's and the render thread's.
pub type Cancel = BudgetShared<AtomicBool>;
/// The validated font data both threads measure with.
pub type SharedFonts = BudgetShared<Option<FontData>>;

/// What the window hands the render thread without waiting; the lane
/// holds `LANE` of them by value.
#[allow(clippy::large_enum_variant)]
pub enum Lane {
    /// A page or layout let go, dropped here so its last drop is the
    /// render thread's.
    Drop(Dropped),
    Script(script::Task),
    /// A page laid out again, answered through `answer`.
    Again {
        again: Again,
        fonts: SharedFonts,
        /// The page's own fonts it is measured with (DESIGN.md, "Web fonts").
        page_fonts: Option<BudgetShared<td_page::faces::PageFonts>>,
        cancel: Cancel,
        answer: Answer,
    },
    /// A `data:` picture of a page, decoded with no request.
    Picture(crate::pictures::Data),
    /// A page's inline drawings, each written out and painted.
    Drawings(crate::pictures::Drawings),
    /// An SVG picture of a page painted again at its laid box.
    Repaint(crate::pictures::Repaint),
}

/// Whatever the window lets go, held by value as `Lane` is.
#[allow(clippy::large_enum_variant)]
pub enum Dropped {
    Document(Document),
    Session(script::Live),
    Exchange(BudgetShared<crate::subresource::request::Exchange>),
    Storage(BudgetShared<script::storage::Backend>),
    Sites(crate::sites::Pool),
    Page(Page),
    /// A navigation's answer, with whatever it holds or is yet sent it.
    Arrival(Receiver<Option<crate::app::Arrival>>),
    /// A page stopped while its sheets were fetched.
    Styling(Styling),
    /// The fonts of a page let go, decoded ones among them.
    Fonts(crate::fonts::Fonts),
    /// The pictures of a page let go, decoded ones among them.
    Pictures(crate::pictures::Pictures),
    /// A decoded picture another candidate's replaced.
    Inline(td_alloc::BudgetShared<td_page::inline::Inline>),
    /// The decoded pictures one settle's replacements replaced.
    Inlines(td_alloc::BudgetVec<td_alloc::BudgetShared<td_page::inline::Inline>>),
}

/// Answers a relayout that ends without answering, as one whose job
/// panicked does, so the window is not left waiting for it.
struct Unanswered<'a>(&'a Answer);

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(Err(Refusal::Limit("the render thread failed")));
        }
    }
}

fn lane(item: Lane, _: &Budget) {
    let _reap = crate::realms::Reap;
    match item {
        Lane::Script(task) => task.run(),
        Lane::Drop(Dropped::Session(session)) => drop(session),
        Lane::Drop(Dropped::Exchange(exchange)) => drop(exchange),
        Lane::Drop(Dropped::Storage(backend)) => backend.sweep(),
        Lane::Drop(Dropped::Sites(pool)) => pool.reap(),
        Lane::Drop(Dropped::Document(document)) => drop(document),
        Lane::Drop(Dropped::Page(page)) => drop(page),
        Lane::Drop(Dropped::Arrival(answer)) => drop(answer),
        Lane::Drop(Dropped::Styling(styling)) => drop(styling),
        Lane::Drop(Dropped::Pictures(pictures)) => drop(pictures),
        Lane::Drop(Dropped::Fonts(fonts)) => drop(fonts),
        Lane::Drop(Dropped::Inline(inline)) => drop(inline),
        Lane::Drop(Dropped::Inlines(inlines)) => drop(inlines),
        Lane::Picture(data) => crate::pictures::decode_data(data),
        Lane::Drawings(job) => crate::pictures::decode_drawings(job),
        Lane::Repaint(job) => crate::pictures::repaint(job),
        Lane::Again {
            again,
            page_fonts,
            fonts,
            cancel,
            answer,
        } => {
            let _unanswered = Unanswered(&answer);
            #[cfg(test)]
            let width = again.want.width;
            #[cfg(test)]
            tests::hook(width);
            let made = if cancel.load(Ordering::SeqCst) {
                drop(again);
                Err(Refusal::Cancelled)
            } else {
                let mut measure = measure_for(fonts.as_ref().as_ref(), again.want, &again.budget);
                measure.set_fonts(page_fonts);
                pipeline::again(again, &mut measure, &cancel)
            };
            #[cfg(test)]
            tests::made(width, &cancel);
            // Under the slot's lock, as the window cancels and takes: a
            // page made for a relayout the window has let go is dropped
            // here, never left in a slot whose last handle is the window's.
            let mut slot = answer.lock().unwrap_or_else(PoisonError::into_inner);
            *slot = Some(if cancel.load(Ordering::SeqCst) {
                Err(Refusal::Cancelled)
            } else {
                made
            });
        }
    }
}

type Thread = Worker<Job, Rendered, Lane>;

/// One worker serializes rendering, with a fixed queue for fetch workers
/// and a lane the window posts to without waiting. The reusable slots are
/// admitted on its page root at startup.
pub struct Renderer(BudgetShared<RenderState>);
struct RenderState {
    thread: Mutex<Thread>,
    memory: Budget,
    fonts: SharedFonts,
    /// What `let_go` could not post yet, `release` posts.
    pending: Mutex<[Option<Dropped>; PENDING]>,
}

// `run` holds the thread's lock across `submit`, which waits for a free
// slot: with no more fetch threads than slots, navigations' and
// pictures' (each holding a subresource slot), one is always free, so the
// window's `post` never waits behind it.
const _: () = assert!(
    crate::app::MAX_WORKERS + crate::subresource::MAX_SUBRESOURCES <= crate::worker::QUEUED
);

/// How many let-goes are held while the lane is full.
const PENDING: usize = 8;
#[cfg(test)]
impl Clone for Renderer {
    #[allow(clippy::unwrap_used)]
    fn clone(&self) -> Self {
        self.try_clone().unwrap()
    }
}

fn render_thread(memory: &Budget) -> Result<Thread, ()> {
    Worker::start(
        memory,
        Process {
            request: render,
            lane,
        },
    )
}

impl Renderer {
    /// A renderer and its thread measuring with `fonts`, or why the
    /// thread could not start.
    pub fn start(fonts: Option<FontData>) -> Result<Self, String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let memory = memory::root(usize::MAX).map_err(|_| {
            td_alloc::string_in(&admission, "no memory for page budgets").unwrap_or_default()
        })?;
        Self::with_budget(&memory, fonts)
    }
    pub fn with_budget(memory: &Budget, fonts: Option<FontData>) -> Result<Self, String> {
        let copied = memory.try_clone().map_err(|_| {
            td_alloc::string_in(memory, "no page budget handle").unwrap_or_default()
        })?;
        let thread = render_thread(memory).map_err(|_| {
            td_alloc::string_in(memory, "the render thread could not start").unwrap_or_default()
        })?;
        let fonts = BudgetShared::new(memory, fonts).map_err(|_| {
            td_alloc::string_in(memory, "no memory for the font data handle").unwrap_or_default()
        })?;
        let state = RenderState {
            thread: Mutex::new(thread),
            memory: copied,
            fonts,
            pending: Mutex::new(std::array::from_fn(|_| None)),
        };
        BudgetShared::new(memory, state).map(Self).map_err(|_| {
            td_alloc::string_in(memory, "no memory for renderer ownership").unwrap_or_default()
        })
    }
    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        Ok(Self(self.0.try_clone()?))
    }
    pub fn budget(&self) -> &Budget {
        &self.0.memory
    }
    pub fn fonts(&self) -> Option<&FontData> {
        self.0.fonts.as_ref().as_ref()
    }
    /// Share the renderer's fonts and allocate the cancel flag and answer
    /// slot from the caller's handoff budget.
    pub fn relayout_parts(
        &self,
        handoff: &Budget,
    ) -> Result<(SharedFonts, Cancel, Answer), BudgetError> {
        Ok((
            self.0.fonts.try_clone()?,
            BudgetShared::new(handoff, AtomicBool::new(false))?,
            BudgetShared::new(handoff, Mutex::new(None))?,
        ))
    }
    /// A page td-web writes, laid on the calling thread.
    pub fn error(&self, url: Option<Url>, why: &str, want: Want) -> Document {
        Document::own(url, 0, why, want, self.fonts(), self.budget())
    }

    /// A list td-web writes as markup of its own (DESIGN.md §6, "Pages
    /// of td-web's own"), titled `title`, laid on the calling thread; it
    /// has no URL, or rung 4's notice.
    pub fn own_markup(&self, title: &str, markup: &str, want: Want) -> Document {
        let made = (|| {
            let memory = self
                .budget()
                .child(self.budget().limit())
                .map_err(Refusal::from)?;
            let mut measure = measure_for(self.fonts(), want, &memory);
            let never = AtomicBool::new(false);
            pipeline::own_markup_page(markup, want, &mut measure, &never, &memory)
        })();
        let mut doc = match made {
            Ok(page) => Document::with_body(None, 0, Body::Page(page)),
            Err(_) => Document::resources(None, 0),
        };
        doc.title = Some(title.into());
        doc.own_list = true;
        doc
    }

    /// Claim a reusable slot, restarting a lost worker before retrying.
    /// Waiting for its answer does not hold the submission lock. A job
    /// refused is handed back, outside that lock, to be let go.
    fn run(&self, job: Job) -> Ran {
        let ticket = {
            let mut thread = self.0.thread.lock().unwrap_or_else(PoisonError::into_inner);
            match thread.submit(job) {
                Ok(ticket) => ticket,
                Err(SubmitError::Memory(job)) => return Ran::Memory(job),
                Err(SubmitError::Closed(job)) => {
                    let Ok(replacement) = render_thread(self.budget()) else {
                        return Ran::Lost(job);
                    };
                    *thread = replacement;
                    match thread.submit(job) {
                        Ok(ticket) => ticket,
                        Err(SubmitError::Memory(job)) => return Ran::Memory(job),
                        Err(SubmitError::Closed(job)) => return Ran::Lost(job),
                    }
                }
            }
        };
        Ran::Done(ticket.wait())
    }

    /// A job the render thread did not take: a page in it let go there.
    fn give_back(&self, job: Job) {
        if let Job::Styles {
            styling, arrived, ..
        } = job
        {
            drop(arrived);
            self.let_go(Dropped::Styling(styling));
        }
    }

    /// Hands `item` to the render thread's lane without waiting; a full
    /// lane hands it back. A lost render thread is started again first,
    /// as `run` does.
    #[allow(clippy::result_large_err)]
    pub fn post(&self, item: Lane) -> Result<(), Lane> {
        let mut thread = self.0.thread.lock().unwrap_or_else(PoisonError::into_inner);
        match thread.post(item) {
            Err(item) if thread.closed() => match render_thread(self.budget()) {
                Ok(replacement) => {
                    *thread = replacement;
                    thread.post(item)
                }
                Err(()) => Err(item),
            },
            posted => posted,
        }
    }

    /// Lets `dropped` go on the render thread: posted, else held until
    /// `release` posts it. Only with the lane and `PENDING` held items
    /// all full is it dropped here, which takes a burst of let-goes
    /// while one relayout runs.
    pub fn let_go(&self, dropped: Dropped) {
        self.release();
        let Err(Lane::Drop(dropped)) = self.post(Lane::Drop(dropped)) else {
            return;
        };
        let mut pending = self
            .0
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(free) = pending.iter_mut().find(|held| held.is_none()) {
            *free = Some(dropped);
        } else {
            drop(pending);
            drop(dropped);
        }
    }

    /// Whether the render thread was lost and could not be started
    /// again, so nothing `let_go` holds is posted.
    pub fn lost(&self) -> bool {
        self.0
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed()
    }

    /// Whether `let_go` holds anything not yet posted.
    pub fn holding(&self) -> bool {
        self.0
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(Option::is_some)
    }

    /// Posts what `let_go` held for want of room in the lane, in order;
    /// the window calls it at every poll.
    pub fn release(&self) {
        for at in 0..PENDING {
            let held = {
                let mut pending = self
                    .0
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                pending.get_mut(at).and_then(Option::take)
            };
            let Some(held) = held else {
                continue;
            };
            if let Err(Lane::Drop(held)) = self.post(Lane::Drop(held)) {
                let mut pending = self
                    .0
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(slot) = pending.get_mut(at) {
                    *slot = Some(held);
                }
                return;
            }
        }
    }

    /// `navigated_as` with no encoding chosen.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    pub fn navigated(
        &self,
        handoff: &Budget,
        url: Url,
        status: u16,
        content_type: Option<&str>,
        body: Vec<u8>,
        want: Want,
        name: Option<String>,
        stopped: &Arc<AtomicBool>,
    ) -> Option<Result<Made, Retry>> {
        let reply = (content_type, None, false, None);
        self.navigated_as(
            handoff,
            url,
            status,
            reply,
            body,
            want,
            Delivery {
                attachment: false,
                large: false,
                charge: None,
                tail: None,
                name,
            },
            stopped,
        )
    }

    /// The reply made into a document for `want` on the render thread,
    /// waiting for it there behind the replies handed over before it; an
    /// error page when it could not be made there. A document whose
    /// navigation was stopped while it was made is dropped there too. A
    /// picture the root has no room for is handed back to be tried again,
    /// by value as the worker's answers are. The page is decoded in
    /// `chosen`, the encoding the person chose for it, when they did
    /// (DESIGN.md §5, "Encodings").
    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    pub fn navigated_as(
        &self,
        handoff: &Budget,
        url: Url,
        status: u16,
        (content_type, chosen, source, script): (
            Option<&str>,
            Option<Encoding>,
            bool,
            Option<script::Grant>,
        ),
        body: Vec<u8>,
        want: Want,
        delivery: Delivery,
        stopped: &Arc<AtomicBool>,
    ) -> Option<Result<Made, Retry>> {
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        let Some(shown) = crate::address::copy(self.budget(), &url) else {
            return Some(Ok(Made::Document(Document::resources(Some(url), status))));
        };
        let made = (|| {
            let kind = content_type
                .map(|kind| ContentType::copy(handoff, kind))
                .transpose()?;
            let reply = Reply {
                url,
                status,
                kind,
                chosen,
                source,
                script,
                body,
                want,
                fonts: self.0.fonts.try_clone()?,
                delivery,
                stopped: Arc::clone(stopped),
                ask: true,
            };
            Ok(self.run(Job::Reply(reply)))
        })();
        match made {
            Ok(Ran::Done(Some(Some(Err(reply))))) => Some(Err(Retry { reply, shown })),
            made => self.answered(made, Some(shown), status, want).map(Ok),
        }
    }

    /// A page's sheets that came handed to the render thread, decoded
    /// into it there, and, once they settle or `finish` says, the page
    /// styled with them; else the page again, to wait for the rest. A
    /// page stopped is let go there.
    pub fn styles(&self, styling: Styling, arrived: Arrivals, finish: bool) -> Option<Made> {
        if styling.stopped.load(Ordering::SeqCst) {
            drop(arrived);
            self.let_go(Dropped::Styling(styling));
            return None;
        }
        let gathered = &styling.gathered;
        let (status, want) = (gathered.status, gathered.want);
        let shown = crate::address::copy(self.budget(), &gathered.url);
        let ran = self.run(Job::Styles {
            styling,
            arrived,
            finish,
        });
        self.answered(Ok(ran), shown, status, want)
    }

    /// An inline picture decoded on the render thread into its page's
    /// inbox, waiting for it there; one the render thread did not take is
    /// let go here, a body and handles, no pixels.
    pub fn picture(&self, decode: crate::pictures::Decode) {
        match self.run(Job::Picture(decode)) {
            Ran::Done(_) => {}
            Ran::Memory(job) | Ran::Lost(job) => drop(job),
        }
    }

    /// A page's font decoded on the render thread into its page's inbox,
    /// waiting for it there; one the render thread did not take is let
    /// go here, a body and handles.
    pub fn font(&self, decode: crate::fonts::Decode) {
        match self.run(Job::Font(decode)) {
            Ran::Done(_) => {}
            Ran::Memory(job) | Ran::Lost(job) => drop(job),
        }
    }

    /// A picture handed back made again, the page shown let go; this
    /// time one refused for room is §5's static notice.
    pub fn retry(&self, retry: Retry) -> Option<Document> {
        let Retry { reply, shown } = retry;
        if reply.stopped.load(Ordering::SeqCst) {
            return None;
        }
        let (status, want) = (reply.status, reply.want);
        let made = self.run(Job::Reply(Reply {
            ask: false,
            ..reply
        }));
        match self.answered(Ok(made), Some(shown), status, want)? {
            Made::Document(document) => Some(document),
            // Not reached: a picture has no sheets.
            Made::Styles(styling) => {
                self.let_go(Dropped::Styling(styling));
                Some(Document::resources(None, status))
            }
        }
    }

    fn answered(
        &self,
        made: Result<Ran, BudgetError>,
        shown: Option<crate::address::Held<Url>>,
        status: u16,
        want: Want,
    ) -> Option<Made> {
        let (shown, _room) = shown.map(crate::address::Held::into_charged).unzip();
        let document = match made {
            Ok(Ran::Done(Some(Some(Ok(made))))) => return Some(made),
            // Refused for room again: §5's static notice.
            Ok(Ran::Done(Some(Some(Err(reply))))) => Document::resources(Some(reply.url), status),
            Ok(Ran::Done(Some(None))) => return None,
            Ok(Ran::Done(None)) => self.error(shown, "the page could not be rendered", want),
            Ok(Ran::Lost(job)) => {
                self.give_back(job);
                self.error(shown, "the page could not be rendered", want)
            }
            Ok(Ran::Memory(job)) => {
                self.give_back(job);
                Document::resources(shown, status)
            }
            Err(_) => Document::resources(shown, status),
        };
        Some(Made::Document(document))
    }

    /// `navigated`, a picture refused for room shown refused.
    #[cfg(test)]
    pub fn document(
        &self,
        url: Url,
        status: u16,
        content_type: Option<&str>,
        body: Vec<u8>,
        want: Want,
        stopped: &Arc<AtomicBool>,
    ) -> Option<Document> {
        match self.navigated(
            self.budget(),
            url,
            status,
            content_type,
            body,
            want,
            None,
            stopped,
        )? {
            Ok(Made::Document(document)) => Some(document),
            // No sheet comes: the page styled at once, those wanted late.
            Ok(Made::Styles(styling)) => match self.styles(styling, Default::default(), true)? {
                Made::Document(document) => Some(document),
                Made::Styles(styling) => {
                    self.let_go(Dropped::Styling(styling));
                    None
                }
            },
            Err(retry) => Some(retry.refused()),
        }
    }

    /// The render thread stopped, as a lost one is.
    #[cfg(test)]
    pub fn stop_thread(&self) {
        self.0
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop();
    }

    #[cfg(test)]
    pub fn idle(&self) {
        self.0
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .idle();
    }
}

// The worker catches a rendering's panic, which only an unwinding
// build can: a build that aborts on panic (`panic = "abort"` in a profile,
// `-C panic=abort` from a recipe) would end td-web on any rendering's
// panic, so it does not build.
#[cfg(not(panic = "unwind"))]
compile_error!("td-web's render thread catches a rendering's panic: its build must unwind");

/// How a note of a page cut ends.
const CUT: &str = "are shown";

/// What the status row notes of a page's text (DESIGN.md §8): the
/// encoding it was decoded from when that is not UTF-8, and how much of
/// it is shown when not all of it. Only a note, so none when there is no
/// memory for it.
fn noted(memory: &Budget, encoding: Encoding, read: usize, size: usize) -> Option<String> {
    let named = (encoding != Encoding::Utf8).then(|| encoding.name());
    if read >= size {
        return named.and_then(|name| td_alloc::string_in(memory, name).ok());
    }
    let (name, between) = named.map_or(("", ""), |name| (name, " · "));
    td_alloc::format_in(
        memory,
        format_args!("{name}{between}only the first {read} of the page's {size} bytes {CUT}"),
    )
    .ok()
}

/// What a body of no stated type is: HTML by its start, a picture by its
/// signature, and text by a byte order mark or no byte of binary data in
/// its first `SNIFF_HEADER` bytes, the resource header (MIME Sniffing,
/// "Rules for distinguishing if a resource is text or binary").
fn sniff(body: &[u8]) -> Kind {
    let header = body.get(..SNIFF_HEADER).unwrap_or(body);
    let unmarked = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let mut start = [0u8; 15];
    let mut len = 0;
    for &byte in unmarked
        .iter()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(15)
    {
        if let Some(slot) = start.get_mut(len) {
            *slot = byte.to_ascii_lowercase();
            len += 1;
        }
    }
    let start = start.get(..len).unwrap_or_default();
    if start.starts_with(b"<!doctype html") || start.starts_with(b"<html") {
        Kind::Html
    } else if body.starts_with(b"%PDF-") {
        // A PDF, as the WHATWG sniffing rules know one: not text, whatever
        // its first bytes hold.
        Kind::Other
    } else if let Some(format) = Format::sniff(body) {
        Kind::Picture(format)
    } else if [b"\xfe\xff".as_slice(), b"\xff\xfe", b"\xef\xbb\xbf"]
        .iter()
        .any(|mark| body.starts_with(mark))
        || !header
            .iter()
            .any(|byte| matches!(byte, 0..=8 | 0x0b | 0x0e..=0x1a | 0x1c..=0x1f))
    {
        Kind::Text
    } else {
        Kind::Other
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
pub(crate) mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;

    /// Tells the name of the thread it is dropped on: a page gathering
    /// its sheets, in tests.
    pub(crate) struct Named(std::sync::mpsc::Sender<Option<String>>);

    impl Drop for Named {
        fn drop(&mut self) {
            let name = std::thread::current().name().map(str::to_string);
            let _ = self.0.send(name);
        }
    }

    /// The pages watched, by URL: each made gathering its sheets tells
    /// where it is dropped.
    static WATCHED: Mutex<Vec<(String, std::sync::mpsc::Sender<Option<String>>)>> =
        Mutex::new(Vec::new());

    /// Watches the pages at `url` made from now on.
    pub(crate) fn watch(url: &str) -> std::sync::mpsc::Receiver<Option<String>> {
        let (tell, told) = std::sync::mpsc::channel();
        WATCHED.lock().unwrap().push((url.to_string(), tell));
        told
    }

    pub(crate) fn named(url: &Url) -> Option<Named> {
        let text = url.text();
        let watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        watched
            .iter()
            .find(|(watched, _)| *watched == text)
            .map(|(_, tell)| Named(tell.clone()))
    }

    /// A relayout for this width panics on the render thread.
    pub(crate) const PANICS: f64 = 12_345.0;
    /// A relayout for this width waits on the render thread while `HOLD`.
    pub(crate) const WAITS: f64 = 23_456.0;
    pub(crate) static HOLD: AtomicBool = AtomicBool::new(false);
    /// Held by a test that raises `HOLD`, so no other test's lowers it.
    static HOLDING: Mutex<()> = Mutex::new(());
    /// How many `WAITS` relayouts a render thread has begun since the
    /// last `hold`: only a holder posts one, and each holder waits for
    /// its own to begin, so one counted is the holder's.
    static BEGUN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// `HOLD` raised until the guard goes, a failed assertion's unwinding
    /// included, so a held render thread is let go before it is joined.
    pub(crate) fn hold() -> impl Drop {
        struct Held(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
        impl Drop for Held {
            fn drop(&mut self) {
                HOLD.store(false, Ordering::SeqCst);
            }
        }
        let one = HOLDING.lock().unwrap_or_else(PoisonError::into_inner);
        BEGUN.store(0, Ordering::SeqCst);
        HOLD.store(true, Ordering::SeqCst);
        Held(one)
    }

    /// Waits, under a `hold`, for the render thread to have taken the
    /// `WAITS` relayout posted and to be waiting in it, so the lane
    /// behind it fills.
    pub(crate) fn held_begun() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while BEGUN.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the render thread did not take the held relayout"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// What the lane does for a relayout of one of the widths above.
    pub(crate) fn hook(width: f64) {
        if width == PANICS {
            panic!("a relayout's job panics");
        }
        if width == WAITS {
            BEGUN.fetch_add(1, Ordering::SeqCst);
            while HOLD.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    /// A relayout for this width is cancelled once made, before the lane
    /// answers it.
    pub(crate) const CANCELLED: f64 = 34_567.0;

    /// What the lane does once a relayout of one of the widths above is
    /// made.
    pub(crate) fn made(width: f64, cancel: &AtomicBool) {
        if width == CANCELLED {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    /// A relayout's guard, as the lane holds it.
    pub(crate) fn unanswered(answer: &Answer) -> impl Drop + '_ {
        Unanswered(answer)
    }
    use crate::made::WANT;
    use std::ops::ControlFlow;
    use td_css::values::{ComputedValue, Property};
    use td_page::page::Laid;
    use td_page::pipeline::Rung;
    use td_page::text;
    use td_page::tree::Source;

    fn base() -> Url {
        Url::parse("https://example.org/docs/page").unwrap()
    }

    /// `body` answered with `status` as `content_type`, made into a
    /// document on this thread under a root of its own.
    fn reply(status: u16, content_type: Option<&str>, body: &[u8]) -> Document {
        let root = memory::root(usize::MAX).unwrap();
        Document::from_reply_in(
            base(),
            status,
            content_type,
            body.to_vec(),
            WANT,
            None,
            &AtomicBool::new(false),
            &root,
        )
        .unwrap()
    }

    /// A reply that would be saved as `name`.
    fn named_reply(content_type: &str, name: Option<&str>, body: &[u8]) -> Document {
        let root = memory::root(usize::MAX).unwrap();
        let made = Document::from_reply(
            base(),
            200,
            (Some(content_type), None, false, None),
            body.to_vec(),
            WANT,
            None,
            &AtomicBool::new(false),
            &root,
            &mut Delivery {
                attachment: false,
                large: false,
                charge: None,
                tail: None,
                name: name.map(str::to_owned),
            },
            None,
        );
        match made.unwrap() {
            Ok(doc) => doc,
            Err(_) => panic!("a reply not shown waits for no sheet"),
        }
    }

    fn html_doc(body: &[u8]) -> Document {
        reply(200, Some("text/html"), body)
    }

    /// Everything a laid page holds, as a copy of it all takes it.
    fn copy_of(laid: &Laid) -> String {
        let (start, end) = text::page_bounds(laid);
        let mut out = String::new();
        let _ = text::copy(laid, start, end, &mut |piece| {
            out.push_str(piece);
            ControlFlow::Continue(())
        });
        out
    }

    /// A document's page's text; it must be a page.
    fn text_of(doc: &Document) -> String {
        let page = doc.page().expect("a page");
        copy_of(page.laid.as_ref().expect("laid"))
    }

    /// `body` answered as `content_type`: its text and the note the
    /// status row shows.
    fn shown(content_type: &str, body: &[u8]) -> (String, Option<String>) {
        let doc = reply(200, Some(content_type), body);
        (text_of(&doc), doc.note.clone())
    }

    fn picture(doc: &Document) -> Option<&Picture> {
        match &doc.body {
            Body::Picture(picture) => Some(picture),
            _ => None,
        }
    }

    #[test]
    fn transcoded_text_uses_the_document_budget() {
        let load = |root: &Budget| {
            let url = base();
            let bytes = b"caf\xe9".to_vec();
            {
                Document::from_reply_in(
                    url,
                    200,
                    Some("text/plain; charset=windows-1252"),
                    bytes,
                    WANT,
                    None,
                    &AtomicBool::new(false),
                    root,
                )
                .unwrap()
            }
        };
        let tight = Budget::with_reservation_limit(memory::PAGES, 1).unwrap();
        assert!(resources(&load(&tight)));
        assert_eq!(tight.used(), Budget::metadata_bytes());

        let ample = Budget::with_reservation_limit(memory::PAGES, usize::MAX).unwrap();
        let doc = load(&ample);
        assert_eq!(text_of(&doc), "café");
        assert_eq!(doc.note.as_deref(), Some("windows-1252"));
        drop(doc);
        assert_eq!(ample.used(), Budget::metadata_bytes());
    }

    fn resources(doc: &Document) -> bool {
        matches!(doc.body, Body::Resources)
    }

    #[test]
    fn controls_but_the_tab_are_dropped_and_crlf_ends_a_line() {
        let doc = reply(
            200,
            Some("text/plain"),
            "a\x01b\rc\x1bd\x7fe\u{85}f\r\nnext\tx".as_bytes(),
        );
        assert_eq!(text_of(&doc), "ab\ncdef\nnext\tx");
        // Markup keeps its controls, which td-layout shows as U+FFFD
        // (DESIGN.md §10, "Places, find, selection and links").
        let doc = html_doc(b"<pre>one\r\ntwo\x0cthree</pre>");
        assert_eq!(text_of(&doc), "one\ntwo\u{fffd}three");
    }

    /// A text page is one text node after td-web's prefix, laid
    /// `pre-wrap`, and a copy of it all is its text with CR LF and a lone
    /// CR made LF and every control but the tab dropped.
    #[test]
    fn a_text_page_is_one_text_node_laid_pre_wrap() {
        let text = "first  line\r\nsecond\rthird\t\x07tabbed\u{9b}\n";
        let doc = reply(200, Some("text/plain"), text.as_bytes());
        let page = doc.page().unwrap();
        assert_eq!(page.tree.source(), Source::Text);
        assert_eq!(page.rung, Rung::Own);
        assert!(page.markup.is_none());
        let document = page.tree.document();
        let mut texts = Vec::new();
        let mut at = Some(document.root());
        while let Some(id) = at {
            if td_page::tree::is_text(document, id) {
                texts.push(document.node(id).unwrap().text().unwrap());
            }
            at = page.tree.next(id, false);
        }
        let expected = "first  line\nsecond\nthird\ttabbed\n";
        assert_eq!(texts, [expected]);
        let laid = page.laid.as_ref().unwrap();
        let fragment = laid
            .lines()
            .iter()
            .find_map(|line| line.fragments.iter().next())
            .unwrap();
        let style = laid.styled().style(fragment.style).unwrap();
        assert!(matches!(
            style.get(Property::WhiteSpace),
            Some(ComputedValue::Keyword("pre-wrap"))
        ));
        assert_eq!(copy_of(laid), expected.trim_end_matches('\n'));
        assert!(doc.title.is_none() && doc.note.is_none());
    }

    #[test]
    fn a_page_of_no_stated_type_is_sniffed() {
        let doc = reply(200, None, b"\n <!DOCTYPE html><p>x");
        assert_eq!(doc.page().unwrap().tree.source(), Source::Markup);
        assert_eq!(text_of(&doc), "x");
        let doc = reply(200, None, b"\xef\xbb\xbf<html><p>y");
        assert_eq!(text_of(&doc), "y", "past a byte order mark");
        let doc = reply(200, None, b"plain\ttab");
        assert_eq!(doc.page().unwrap().tree.source(), Source::Text);
        assert_eq!(text_of(&doc), "plain\ttab");
        let doc = reply(200, None, &[0, 1, 2]);
        assert!(text_of(&doc).contains("of no stated type, 3 bytes"));
        // Text in another encoding has no byte of binary data; text in
        // UTF-16 says so by its byte order mark.
        let doc = reply(200, None, b"caf\xe9\x1b");
        assert_eq!(text_of(&doc), "café");
        let doc = reply(200, None, b"\xff\xfeo\x00k\x00");
        assert_eq!(text_of(&doc), "ok");
        let doc = reply(200, None, b"a\x0bb");
        assert!(text_of(&doc).contains("of no stated type"));
        // Only the resource header is read for binary data.
        let mut late = vec![b'a'; SNIFF_HEADER];
        late.push(0);
        let doc = reply(200, None, &late);
        assert_eq!(text_of(&doc), "a".repeat(SNIFF_HEADER));
        late[SNIFF_HEADER - 1] = 0;
        let doc = reply(200, None, &late);
        assert!(text_of(&doc).contains("of no stated type"));
    }

    /// XML shown as text takes XML's rules: UTF-8, not windows-1252,
    /// when it has no label.
    #[test]
    fn xml_shown_as_text_defaults_to_utf8() {
        for media in ["text/xml", "text/vnd.example+xml"] {
            assert_eq!(
                shown(media, b"<a>caf\xe9</a>"),
                ("<a>caf\u{fffd}</a>".into(), None),
                "{media}"
            );
        }
        assert_eq!(
            shown("text/xml; charset=iso-8859-1", b"<a>caf\xe9</a>"),
            ("<a>café</a>".into(), Some("windows-1252".into()))
        );
        // With no label, XML's own declaration names its encoding: shown
        // as text, and an XHTML page, its title too.
        let declared = b"<?xml version=\"1.0\" encoding=\"iso-8859-15\"?><a>\xa4</a>";
        let (text, note) = shown("text/xml", declared);
        assert!(text.ends_with("<a>€</a>"), "{text}");
        assert_eq!(note.as_deref(), Some("ISO-8859-15"));
        // HTML with no `<meta>` reads one too, for compatibility.
        let html = b"<?xml version=\"1.0\" encoding=\"iso-8859-2\"?><p>\xb1";
        assert_eq!(shown("text/html", html).0, "ą");
        let page = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?>\
                     <html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>Caf\xe9</title>\
                     </head><body><p>caf\xe9 \x80</p></body></html>";
        let doc = reply(200, Some("application/xhtml+xml"), page);
        assert_eq!(doc.title.as_deref(), Some("Café"));
        assert_eq!(text_of(&doc), "café €");
        assert_eq!(doc.note.as_deref(), Some("windows-1252"));
    }

    /// A page in another encoding is decoded by the Content-Type's
    /// charset, else a `<meta>` naming one, its `<title>` too, and the
    /// status row names the encoding.
    #[test]
    fn a_legacy_page_is_decoded_by_its_label_else_its_meta() {
        let page = b"<title>Caf\xe9</title><p>\x80 5, caf\xe9";
        let doc = reply(200, Some("text/html; charset=windows-1252"), page);
        assert_eq!(doc.title.as_deref(), Some("Café"));
        assert_eq!(text_of(&doc), "€ 5, café");
        assert_eq!(doc.note.as_deref(), Some("windows-1252"));
        assert_eq!(
            shown("text/html;charset=\"ISO-8859-1\"", page).0,
            "€ 5, café",
            "Latin-1 is windows-1252"
        );
        let (text, note) = shown("text/html", b"<meta charset=windows-1252><p>caf\xe9 \x80");
        assert_eq!(
            (text.as_str(), note.as_deref()),
            ("café €", Some("windows-1252"))
        );
        let page = b"<head><meta http-equiv=\"Content-Type\" \
                     content=\"text/html; charset=iso-8859-15\">\
                     <title>\xa4uro</title></head><p>\xa4";
        let doc = html_doc(page);
        assert_eq!(doc.title.as_deref(), Some("€uro"));
        assert_eq!(text_of(&doc), "€");
        assert_eq!(doc.note.as_deref(), Some("ISO-8859-15"));
    }

    /// Shift_JIS, GBK, Big5, EUC-JP and ISO-2022-JP pages are decoded, by
    /// their labels or a `<meta>`, and the status row names each.
    #[test]
    fn east_asian_pages_are_decoded() {
        let (text, note) = shown(
            "text/html; charset=Shift_JIS",
            b"<p>\x93\xfa\x96{\x8c\xea \xb1",
        );
        assert_eq!(text, "日本語 ｱ");
        assert_eq!(note.as_deref(), Some("Shift_JIS"));
        let (text, note) = shown("text/html", b"<meta charset=gb2312><p>\xd6\xd0\xce\xc4");
        assert_eq!(text, "中文");
        assert_eq!(note.as_deref(), Some("GBK"));
        for (media, body, name) in [
            (
                "text/html; charset=big5",
                b"<p>\xa4\xa4\xa4\xe5".as_slice(),
                "Big5",
            ),
            (
                "text/html",
                b"<meta charset=euc-jp><p>\xc6\xfc\xcb\xdc\xb8\xec",
                "EUC-JP",
            ),
            (
                "text/html; charset=iso-2022-jp",
                b"<p>\x1b$BF|K\\8l\x1b(B",
                "ISO-2022-JP",
            ),
        ] {
            let (text, note) = shown(media, body);
            let want = if name == "Big5" {
                "中文"
            } else {
                "日本語"
            };
            assert_eq!((text.as_str(), note.as_deref()), (want, Some(name)));
        }
    }

    /// A byte order mark decides, over the label, and is not shown.
    #[test]
    fn a_byte_order_mark_wins_over_the_label() {
        let mut page = b"\xff\xfe".to_vec();
        for unit in "<p>é€</p>".encode_utf16() {
            page.extend(unit.to_le_bytes());
        }
        let (text, note) = shown("text/html", &page);
        assert_eq!((text.as_str(), note.as_deref()), ("é€", Some("UTF-16LE")));
        let (text, note) = shown(
            "text/html; charset=windows-1252",
            b"\xef\xbb\xbf<p>caf\xc3\xa9",
        );
        assert_eq!((text.as_str(), note), ("café", None));
    }

    /// Text in another encoding by its label; with none, UTF-8 when it is
    /// UTF-8, else windows-1252, as a page with no label or `<meta>`.
    #[test]
    fn text_is_decoded_by_its_label_else_falls_back() {
        let (text, note) = shown(
            "text/plain; charset=iso-8859-2",
            b"Za\xbf\xf3\xb3\xe6 g\xea\xb6l\xb1 ja\xbc\xf1",
        );
        assert_eq!(text, "Zażółć gęślą jaźń");
        assert_eq!(note.as_deref(), Some("ISO-8859-2"));
        assert_eq!(shown("text/plain", b"caf\xc3\xa9"), ("café".into(), None));
        let windows = ("café".into(), Some("windows-1252".into()));
        assert_eq!(shown("text/plain", b"caf\xe9"), windows);
        assert_eq!(shown("text/html", b"<p>caf\xe9"), windows);
        assert_eq!(shown("text/html", b"<p>caf\xc3\xa9").1, None);
        // XML's default is UTF-8, not windows-1252.
        assert_eq!(
            shown("application/xhtml+xml", b"<p>caf\xe9"),
            ("caf\u{fffd}".into(), None)
        );
    }

    /// Malformed bytes are replacements and the page renders on.
    #[test]
    fn malformed_bytes_are_replaced_and_the_page_renders() {
        let (text, _) = shown("text/html; charset=utf-8", b"<p>a\xffb</p><p>\xe2\x82 next");
        assert_eq!(text, "a\u{fffd}b\n\u{fffd} next");
        let (text, note) = shown("text/html; charset=shift_jis", b"<p>x\x93\xff y\x93");
        assert_eq!(text, "x\u{fffd} y\u{fffd}");
        assert_eq!(note.as_deref(), Some("Shift_JIS"));
        let (text, _) = shown("text/plain; charset=utf-16le", b"o\x00k\x00!");
        assert_eq!(text, "ok\u{fffd}");
    }

    /// The bounds are on the text decoded, in UTF-8: markup decoded three
    /// bytes a byte reaches `MAX_MARKUP` from a third of as many bytes;
    /// text likewise at `MAX_TEXT`.
    #[test]
    fn a_page_that_expands_is_cut_at_its_bound_in_utf8() {
        let size = MAX_MARKUP / 2;
        let mut page = b"<!--".to_vec();
        page.resize(size, 0x80);
        let doc = reply(200, Some("text/html; charset=windows-1252"), &page);
        let read = 4 + (MAX_MARKUP - 4) / 3;
        assert_eq!(
            doc.note.as_deref().unwrap(),
            format!("windows-1252 · only the first {read} of the page's {size} bytes are shown")
        );
        assert!(doc.page().is_some());
        // Halfwidth katakana, each three bytes of UTF-8.
        let size = MAX_TEXT / 3 + 10;
        let doc = reply(
            200,
            Some("text/plain; charset=shift_jis"),
            &vec![0xb1; size],
        );
        let read = (MAX_TEXT - td_page::tree::TEXT_PREFIX.len()) / 3;
        assert_eq!(
            doc.note.as_deref().unwrap(),
            format!("Shift_JIS · only the first {read} of the page's {size} bytes are shown")
        );
        assert!(doc.page().is_some());
        // Text within its prefix's length of the bound is cut, and said.
        let size = MAX_TEXT - 10;
        let doc = reply(200, Some("text/plain"), &vec![b'a'; size]);
        let read = MAX_TEXT - td_page::tree::TEXT_PREFIX.len();
        assert_eq!(
            doc.note.as_deref().unwrap(),
            format!("only the first {read} of the page's {size} bytes are shown")
        );
    }

    /// Markup past `MAX_MARKUP` is parsed to it, and the status row says
    /// how much of it was shown.
    #[test]
    fn a_page_past_the_markup_bound_notes_how_much_was_shown() {
        let mut page = b"<p>shown<!--".to_vec();
        page.resize(MAX_MARKUP + 10, b'x');
        let size = page.len();
        let doc = html_doc(&page);
        assert_eq!(
            doc.note.as_deref(),
            Some(
                format!("only the first {MAX_MARKUP} of the page's {size} bytes are shown")
                    .as_str()
            )
        );
        assert_eq!(text_of(&doc), "shown");
        let doc = html_doc(b"<p>whole");
        assert!(doc.note.is_none());
    }

    #[test]
    fn another_type_is_named_and_not_shown() {
        let doc = reply(200, Some("application/pdf"), &[1; 10]);
        let text = text_of(&doc);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "This is application/pdf, 10 bytes.");
        assert_eq!(lines[1], "Ctrl+S saves it in Downloads.");
        assert!(
            lines[2].contains("F10") && text.contains("Open in Firefox"),
            "{lines:?}"
        );
        assert_eq!(doc.page().unwrap().tree.source(), Source::Own);
        assert_eq!(
            doc.held().as_deref().map(|body| body.as_slice()),
            Some(&[1u8; 10][..]),
            "kept for a save"
        );
        assert!(
            doc.held().is_some(),
            "kept still, for another save or td-pdf-view"
        );
        // An SVG is a picture an `img` shows, not yet one navigated to.
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>";
        let doc = reply(200, Some("image/svg+xml"), svg);
        let text = text_of(&doc);
        assert!(
            text.starts_with("This is image/svg+xml, 62 bytes."),
            "{text}"
        );
        // What the server answered without success is neither offered nor
        // kept; nor is a page td-web shows.
        let doc = reply(404, Some("application/pdf"), &[1; 10]);
        let text = text_of(&doc);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[1].contains("F10") && text.contains("Open in Firefox"),
            "{lines:?}"
        );
        assert!(doc.held().is_none());
        let doc = reply(200, Some("text/plain"), b"x");
        assert!(doc.held().is_none());
        // A type's name shows its controls encoded.
        let doc = reply(200, Some("application/x\x01y"), &[1]);
        assert!(text_of(&doc).starts_with("This is application/x%01y, 1 bytes."));
    }

    #[test]
    fn a_pdf_is_known_by_its_type_name_and_signature_together() {
        let signed = b"%PDF-1.7\n%...";
        assert!(named_reply("application/pdf", None, signed).pdf);
        assert!(named_reply("application/octet-stream", Some("Q3.PDF"), signed).pdf);
        // A type, a name or a signature alone is not one.
        assert!(!named_reply("application/octet-stream", Some("a.bin"), signed).pdf);
        assert!(!named_reply("application/pdf", None, &[1; 10]).pdf);
        assert!(!named_reply("application/zip", Some("a.pdf"), signed).pdf);
        // No viewer is beside a test: nothing offers to open it.
        let doc = named_reply("application/pdf", None, signed);
        assert!(!text_of(&doc).contains("Ctrl+O"), "{}", text_of(&doc));
        assert!(doc.held().is_some());
    }

    #[test]
    fn an_error_status_with_nothing_to_show_is_an_error_page() {
        let doc = reply(404, Some("text/html"), b"");
        assert_eq!(doc.status, 404);
        let notice = text_of(&doc);
        assert!(notice.contains("The server answered 404 and sent nothing to show."));
        assert!(notice.contains("Alt+Left") && notice.contains("whether it arrived"));
        let doc = reply(404, Some("text/html"), b"<p>gone");
        assert_eq!(text_of(&doc), "gone");
    }

    /// The title is the tree's first HTML `title` element's text, its
    /// white space collapsed: not text that looks like one inside a
    /// script, a comment or another element, nor an SVG `title`.
    #[test]
    fn a_title_is_found_only_as_a_title() {
        let title = |markup: &str| html_doc(markup.as_bytes()).title.clone();
        assert_eq!(
            title("<titlebar>x</titlebar><title>y</title>"),
            Some("y".into())
        );
        assert_eq!(
            title("<TITLE lang=en>\n Two\n words </TITLE>"),
            Some("Two words".into())
        );
        assert_eq!(
            title("<title> A &amp; B </title><title>second</title>"),
            Some("A & B".into())
        );
        assert_eq!(title("<title></title>"), None);
        assert_eq!(title("<title>  </title>"), None);
        assert_eq!(title("<title>unclosed"), Some("unclosed".into()));
        assert_eq!(
            title("<script>'<title>no</title>'</script><title>yes</title>"),
            Some("yes".into())
        );
        assert_eq!(title("<!-- <title>no</title> --><p>x"), None);
        assert_eq!(title("<svg><title>no</title></svg><p>x"), None);
        // A text page has none, whatever its text says.
        assert!(reply(200, Some("text/plain"), b"<title>no</title>")
            .title
            .is_none());
    }

    #[test]
    fn a_link_shows_its_controls_encoded() {
        assert_eq!(
            visible("https://example.org/b#x\x01y\u{2028}z\u{85}").to_string(),
            "https://example.org/b#x%01y%E2%80%A8z%C2%85"
        );
        assert_eq!(visible("plain é").to_string(), "plain é");
    }

    #[test]
    fn a_png_is_a_picture_and_one_too_large_is_refused_from_its_header() {
        let png = td_png::encode_rgb8(2, 1, &[255, 0, 0, 0, 255, 0]).unwrap();
        let doc = reply(200, Some("image/png"), &png);
        let shown = picture(&doc).unwrap();
        assert_eq!((shown.width(), shown.height()), (2, 1));
        assert!(doc.page().is_none());
        let wide = td_png::encode_rgb8(
            MAX_PICTURE_AXIS + 1,
            1,
            &vec![0; (MAX_PICTURE_AXIS + 1) * 3],
        )
        .unwrap();
        // Past td-ui's axis, a PNG whose rows come in order is shown at
        // half; interlaced, it has no smaller size and is refused from
        // its header.
        let doc = reply(200, Some("image/png"), &wide);
        let shown = picture(&doc).unwrap();
        assert_eq!(
            (shown.width(), shown.height()),
            ((MAX_PICTURE_AXIS + 1).div_ceil(2), 1)
        );
        let mut interlaced = wide.clone();
        // IHDR's data is bytes 16..29, its interlace method the last; its
        // CRC, over its type and data, follows.
        interlaced[28] = 1;
        let crc = (12..29).fold(!0u32, |crc, at| {
            (0..8).fold(crc ^ u32::from(interlaced[at]), |crc, _| {
                if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                }
            })
        });
        interlaced[29..33].copy_from_slice(&(!crc).to_be_bytes());
        let doc = reply(200, Some("image/png"), &interlaced);
        assert!(picture(&doc).is_none());
        assert!(text_of(&doc).contains("too large to show"));
        let doc = reply(200, Some("image/png"), b"not a png");
        assert!(picture(&doc).is_none());
        assert!(text_of(&doc).starts_with("The PNG could not be read"));
    }

    #[test]
    fn a_jpeg_is_a_picture_in_rgba() {
        let mut encoder = td_jpeg::Encoder::new(8, 8, 90).unwrap();
        encoder
            .encode_rows(&[200; 8 * 8 * 3], &td_jpeg::InOrder)
            .unwrap();
        let jpeg = encoder.finish(&td_jpeg::InOrder).unwrap();
        let doc = reply(200, None, &jpeg);
        let shown = picture(&doc).unwrap();
        assert_eq!((shown.width(), shown.height()), (8, 8));
        assert_eq!(shown.bytes(), 8 * 8 * 4);
    }

    #[test]
    fn gif_mime_sniffing_and_errors_use_the_same_picture_path() {
        for version in [b"GIF87a", b"GIF89a"] {
            let mut gif = picture::tests::GIF.to_vec();
            gif[..6].copy_from_slice(version);
            for media in [
                None,
                Some("application/octet-stream"),
                Some("IMAGE/GIF; x=y"),
            ] {
                let doc = reply(200, media, &gif);
                let fitted = picture(&doc).unwrap().fit(&UNLIMITED, 2, 1).unwrap();
                assert_eq!(fitted.pixel(0, 0), Some([0, 0, 0, 0]));
                assert_eq!(fitted.pixel(1, 0), Some([0, 0, 255, 255]));
            }
        }
        let doc = reply(200, Some("application/pdf"), picture::tests::GIF);
        assert!(picture(&doc).is_none());
        let doc = reply(200, Some("image/gif"), b"not GIF");
        assert!(picture(&doc).is_none());
        assert!(text_of(&doc).starts_with("The GIF could not be read"));
    }

    #[test]
    fn avif_navigation_uses_the_shared_decoder_and_admitted_still_subset() {
        let expected = Picture::new(6, 4, [232, 134, 109, 255].repeat(24)).unwrap();
        for mime in [
            Some("image/avif"),
            Some("IMAGE/AVIF; x=y"),
            None,
            Some("application/octet-stream"),
        ] {
            let doc = reply(200, mime, picture::tests::AVIF);
            assert_eq!(
                picture(&doc).unwrap().fit(&UNLIMITED, 6, 4),
                expected.fit(&UNLIMITED, 6, 4)
            );
        }
        let doc = reply(200, Some("application/pdf"), picture::tests::AVIF);
        assert!(picture(&doc).is_none());
        let doc = reply(
            200,
            Some("image/avif"),
            include_bytes!("../../td-avif/tests/fixtures/libavif.avif"),
        );
        assert!(picture(&doc).is_none());
        assert!(text_of(&doc).starts_with("The AVIF could not be decoded"));
    }

    #[test]
    fn webp_navigation_uses_mime_or_container_signature() {
        let expected = Picture::new(
            35,
            27,
            include_bytes!("../../td-webp/tests/fixtures/palette.rgba").to_vec(),
        )
        .unwrap();
        for mime in [
            Some("image/webp"),
            Some("IMAGE/WEBP; x=y"),
            None,
            Some("application/octet-stream"),
        ] {
            let doc = reply(200, mime, picture::tests::WEBP);
            assert_eq!(
                picture(&doc).unwrap().fit(&UNLIMITED, 35, 27),
                expected.fit(&UNLIMITED, 35, 27)
            );
        }
        let doc = reply(200, Some("application/pdf"), picture::tests::WEBP);
        assert!(picture(&doc).is_none());
    }

    #[test]
    fn fitted_pixels_outlive_their_document_and_refusals_release_credit() {
        // Decoding needs its working allowance and control blocks, not
        // an extra allowance for an error notice that success never uses.
        let limit = memory::PICTURE_WORK + 2 * Budget::metadata_bytes();
        // Child metadata and the GIF canvas spend the first two attempts.
        for attempts in [2, 3] {
            let root = Budget::with_reservation_limit(limit, attempts).unwrap();
            let baseline = root.used();
            let doc = Document::from_reply_in(
                base(),
                200,
                Some("image/gif"),
                picture::tests::GIF.to_vec(),
                WANT,
                None,
                &AtomicBool::new(false),
                &root,
            )
            .unwrap();
            assert!(matches!(doc.body, Body::Picture(_)));
            let pixels = root.used();
            let fitted = doc.fit_picture(4, 4);
            if attempts == 2 {
                assert!(fitted.is_none());
                assert_eq!(root.used(), pixels);
                drop(doc);
            } else {
                let fit = fitted.unwrap();
                let bytes = fit.bgra.capacity();
                assert_eq!(root.used(), pixels + bytes);
                drop(doc);
                assert_eq!(root.used(), baseline + Budget::metadata_bytes() + bytes);
                assert!(!fit.bgra.is_empty());
                drop(fit);
            }
            assert_eq!(root.used(), baseline);
        }
    }

    #[test]
    fn resource_failure_document_needs_no_error_page() {
        let doc = Document::resources(None, 200);
        assert!(resources(&doc));
        assert!(picture(&doc).is_none());
        assert!(doc.page().is_none());
        assert!(doc.fit_picture(4, 4).is_none());
        // A root with no room left gives the notice, not a page.
        let root = memory::root(usize::MAX).unwrap();
        let _blocker = root.charge(root.limit() - root.used()).unwrap();
        let doc = Document::own(None, 0, "an error", WANT, None, &root);
        assert!(resources(&doc));
    }

    #[test]
    fn page_root_refusal_preserves_the_displayed_page_and_held_save_charge() {
        let root = memory::root(usize::MAX).unwrap();
        let baseline = root.used();
        let made = |content_type: &str, body: &[u8]| {
            Document::from_reply_in(
                base(),
                200,
                Some(content_type),
                body.to_vec(),
                WANT,
                None,
                &AtomicBool::new(false),
                &root,
            )
            .unwrap()
        };
        let old = made("text/plain", b"old page");
        let kept = root.used();
        let blocker = root.charge(root.limit() - root.used()).unwrap();
        let refused = made("text/html", b"<p>new page");
        assert!(resources(&refused));
        drop((refused, blocker));
        assert_eq!(root.used(), kept);
        assert_eq!(text_of(&old), "old page");
        drop(old);
        assert_eq!(root.used(), baseline);
        // A handle of a kept body keeps it, charged, after the document
        // goes; the last handle let go frees it all.
        let held = made("application/pdf", &[9; 4096]);
        let body = held.held().unwrap();
        drop(held);
        assert!(root.used() >= baseline + body.bytes.capacity());
        drop(body);
        assert_eq!(root.used(), baseline);
    }

    /// The limits as measured against the jail (DESIGN.md §3 and §10):
    /// decoded text takes its body's place, so is no more than a body
    /// could be; the costliest picture decoding (a 16-bit RGBA PNG of
    /// `MAX_PICTURE_PIXELS` inflated at 8 bytes a pixel beside its 4-byte
    /// RGBA, 201 MB measured) and every decoder's bulk fit its working
    /// allowance; and a picture beside its fitted copy fits the root.
    /// `the_page_budgets_fit_the_jail` (memory.rs) holds the root itself
    /// to the jail.
    #[test]
    fn page_admission_and_decoder_allowances_fit_the_jail() {
        const DOCUMENT: usize = crate::fetch::MAX_DOCUMENT as usize;
        const ROWS: usize = 16 * MAX_PICTURE_AXIS;
        const {
            assert!(MAX_MARKUP <= DOCUMENT && MAX_TEXT <= DOCUMENT);
            assert!(memory::PICTURE_WORK >= (192 << 20) + (1 << 20));
            assert!(memory::PICTURE_WORK >= (16 << 20) + 4 * MAX_PICTURE_PIXELS + ROWS);
            assert!(memory::PICTURE_WORK >= 12 * MAX_PICTURE_PIXELS + ROWS + (1 << 20));
            assert!(memory::PICTURE_WORK >= 2 * DOCUMENT + 8 * MAX_PICTURE_PIXELS + ROWS);
            assert!(memory::PICTURE_WORK >= 3 * DOCUMENT);
            assert!(2 * 4 * MAX_PICTURE_PIXELS <= memory::PAGES);
        }
        let root = memory::root(usize::MAX).unwrap();
        assert_eq!(root.limit(), memory::PAGES + 16 * Budget::metadata_bytes());
        assert!(memory::PICTURE_WORK <= root.limit());
    }

    #[test]
    fn a_stopped_navigation_renders_and_decodes_nothing() {
        let root = memory::root(usize::MAX).unwrap();
        let baseline = root.used();
        let stopped = AtomicBool::new(true);
        for (kind, body) in [
            ("text/html", b"<p>x".to_vec()),
            ("text/plain", b"x".to_vec()),
            ("application/pdf", b"x".to_vec()),
            ("image/png", td_png::encode_rgb8(1, 1, &[0, 0, 0]).unwrap()),
            ("image/gif", picture::tests::GIF.to_vec()),
            ("image/webp", picture::tests::WEBP.to_vec()),
            ("image/avif", picture::tests::AVIF.to_vec()),
        ] {
            let doc =
                Document::from_reply_in(base(), 200, Some(kind), body, WANT, None, &stopped, &root);
            assert!(doc.is_none(), "{kind}");
            assert_eq!(root.used(), baseline, "{kind}");
        }
    }

    /// Replies handed over from several fetch threads at once each come
    /// back as their own document, made on the render thread, and one
    /// whose navigation was stopped is not rendered, or not kept.
    #[test]
    fn the_renderer_answers_each_reply_and_renders_no_stopped_one() {
        let renderer = Renderer::start(None).unwrap();
        let threads: Vec<_> = (0..4)
            .map(|n| {
                let renderer = renderer.clone();
                std::thread::spawn(move || {
                    let body = format!("<title>page {n}</title><p>text {n}").into_bytes();
                    let going = Arc::new(AtomicBool::new(false));
                    let doc = renderer.document(base(), 200, Some("text/html"), body, WANT, &going);
                    (n, doc.unwrap())
                })
            })
            .collect();
        for thread in threads {
            let (n, doc) = thread.join().unwrap();
            assert_eq!(doc.title, Some(format!("page {n}")));
            assert_eq!(text_of(&doc), format!("text {n}"));
        }
        let stopped = Arc::new(AtomicBool::new(true));
        let body = b"<p>x".to_vec();
        let doc = renderer.document(base(), 200, Some("text/html"), body, WANT, &stopped);
        assert!(doc.is_none());
        // Already stopped text is skipped before allocating a handoff too.
        let body = b"x".to_vec();
        let doc = renderer.document(base(), 200, Some("text/plain"), body, WANT, &stopped);
        assert!(doc.is_none());
        // An error page is laid on the calling thread.
        let doc = renderer.error(Some(base()), "nothing here", WANT);
        assert_eq!(doc.status, 0);
        assert_eq!(text_of(&doc), "nothing here");
    }

    /// A page handed back for its styles after it was stopped is let go
    /// on the render thread, not on the fetch thread that hands it.
    #[test]
    fn a_stopped_page_handed_for_its_styles_is_dropped_on_the_render_thread() {
        let renderer = Renderer::start(None).unwrap();
        let url = "https://stopped-styles.example/";
        let dropped = watch(url);
        let going = Arc::new(AtomicBool::new(false));
        let body = b"<link rel=stylesheet href=/a.css><p>x".to_vec();
        let made = renderer.navigated(
            renderer.budget(),
            Url::parse(url).unwrap(),
            200,
            Some("text/html"),
            body,
            WANT,
            None,
            &going,
        );
        let Some(Ok(Made::Styles(styling))) = made else {
            panic!("the page does not wait for its sheet");
        };
        going.store(true, Ordering::SeqCst);
        assert!(renderer
            .styles(styling, Default::default(), false)
            .is_none());
        let name = dropped
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert_eq!(name.as_deref(), Some("td-web render"));
    }

    /// Only a page naming a sheet to gather holds gathered sheets.
    #[test]
    fn a_page_naming_no_sheet_to_gather_holds_none() {
        let renderer = Renderer::start(None).unwrap();
        let going = Arc::new(AtomicBool::new(false));
        for (markup, held) in [
            ("<style>p{}</style><p>x", false),
            ("<style>@import 'data:text/css,p{}';</style><p>x", true),
        ] {
            let body = markup.as_bytes().to_vec();
            let doc = renderer
                .document(base(), 200, Some("text/html"), body, WANT, &going)
                .unwrap();
            let Body::Page(page) = &doc.body else {
                panic!("{markup} is not a page");
            };
            assert_eq!(page.sheets.is_some(), held, "{markup}");
        }
    }

    #[test]
    fn page_root_attempts_cover_worker_start_and_rendering() {
        let going = Arc::new(AtomicBool::new(false));
        let mut refused_start = false;
        let mut refused_render = false;
        for attempts in 0..32 {
            let url = base();
            let body = picture::tests::GIF.to_vec();
            let root = memory::root(attempts).unwrap();
            let made = (|| {
                let renderer = Renderer::with_budget(&root, None).ok()?;
                Some(
                    renderer
                        .document(url, 200, Some("image/gif"), body, WANT, &going)
                        .unwrap(),
                )
            })();
            let success = match made {
                None => {
                    refused_start = true;
                    false
                }
                Some(doc) if resources(&doc) => {
                    refused_render = true;
                    false
                }
                Some(doc) => {
                    assert!(picture(&doc).is_some());
                    true
                }
            };
            assert_eq!(root.used(), Budget::metadata_bytes());
            if success {
                assert!(refused_start && refused_render);
                let url = base();
                let body = picture::tests::GIF.to_vec();
                let recovered = Renderer::start(None)
                    .unwrap()
                    .document(url, 200, Some("image/gif"), body, WANT, &going)
                    .unwrap();
                assert!(picture(&recovered).is_some());
                return;
            }
        }
        panic!("no finite page allowance rendered the fixture");
    }

    #[test]
    fn held_addresses_retry_pays_for_its_fallback_until_refusal() {
        let memory = Budget::new(memory::PICTURE_WORK / 2).unwrap();
        let renderer = Renderer::with_budget(&memory, None).unwrap();
        let going = Arc::new(AtomicBool::new(false));
        let text = format!("https://example.org/{}", "p".repeat(16000));
        let url = td_js_web::address::parse(&memory, &text).unwrap();
        let bytes = url.retained_bytes();
        let initial = memory.charge(bytes).unwrap();
        let baseline = memory.used();
        let Err(retry) = renderer
            .navigated(
                &memory,
                url,
                200,
                Some("image/gif"),
                crate::picture::tests::GIF.to_vec(),
                WANT,
                None,
                &going,
            )
            .unwrap()
        else {
            panic!("expected a picture retry")
        };
        renderer.idle();
        assert!(memory.used() >= baseline + bytes);
        let refused = retry.refused();
        assert_eq!(refused.url.as_ref().unwrap().text(), text);
        assert_eq!(memory.used(), baseline);
        drop((refused, initial));
    }

    #[test]
    fn renderer_handoff_refusal_keeps_the_old_page_and_returns_credit() {
        let root = memory::root(usize::MAX).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        let going = Arc::new(AtomicBool::new(false));
        let old = renderer
            .document(
                base(),
                200,
                Some("text/plain"),
                b"old".to_vec(),
                WANT,
                &going,
            )
            .unwrap();
        renderer.idle();
        let baseline = root.used();
        let long = format!("text/plain; x={}", "x".repeat(128));
        for (kind, needed) in [("text/plain", 0), (long.as_str(), 1)] {
            for allowance in 0..=needed {
                let url = base();
                let body = b"new".to_vec();
                let handoff = root
                    .child_with_reservation_limit(root.limit(), allowance)
                    .unwrap();
                let doc = match renderer
                    .navigated(&handoff, url, 200, Some(kind), body, WANT, None, &going)
                    .unwrap()
                {
                    Ok(Made::Document(doc)) => doc,
                    _ => panic!("expected a plain text document or resource diagnostic"),
                };
                drop(handoff);
                assert_eq!(resources(&doc), allowance < needed);
                drop(doc);
                renderer.idle();
                assert_eq!(root.used(), baseline);
                assert_eq!(text_of(&old), "old");
            }
        }
        let blocker = root.charge(root.limit() - root.used()).unwrap();
        let refused = renderer
            .document(base(), 200, None, b"new".to_vec(), WANT, &going)
            .unwrap();
        assert!(resources(&refused));
        going.store(true, Ordering::SeqCst);
        assert!(renderer
            .document(
                base(),
                200,
                Some("text/plain"),
                b"stopped".to_vec(),
                WANT,
                &going
            )
            .is_none());
        drop((blocker, refused, old, renderer));
        assert_eq!(root.used(), Budget::metadata_bytes());
    }

    #[test]
    fn handoff_headers_keep_every_byte_across_inline_boundary() {
        let root = memory::root(usize::MAX).unwrap();
        let baseline = root.used();
        for len in [0, 127, 128, 129, 8192] {
            let text = "x".repeat(len);
            let kind = ContentType::copy(&root, &text).unwrap();
            assert_eq!(kind.as_str(), text);
            assert_eq!(root.used() == baseline, len <= 128);
            drop(kind);
            assert_eq!(root.used(), baseline);
        }
        let text = format!("{}é", "x".repeat(127));
        assert_eq!(ContentType::copy(&root, &text).unwrap().as_str(), text);
        assert_eq!(
            crate::worker::QUEUED,
            crate::app::MAX_WORKERS + crate::subresource::MAX_SUBRESOURCES
        );
    }

    #[test]
    fn a_renderer_restarts_a_lost_worker() {
        let renderer = Renderer::start(None).unwrap();
        renderer.0.thread.lock().unwrap().stop();
        let going = Arc::new(AtomicBool::new(false));
        for _ in 0..2 {
            let doc = renderer.document(
                base(),
                200,
                Some("text/html"),
                b"<p>still here".to_vec(),
                WANT,
                &going,
            );
            assert_eq!(text_of(&doc.unwrap()), "still here");
        }
    }

    #[test]
    fn cancelled_render_jobs_return_their_page_admission() {
        let root = memory::root(usize::MAX).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        let baseline = root.used();
        let stopped = Arc::new(AtomicBool::new(true));
        for kind in ["text/html", "text/plain", "image/gif"] {
            assert!(renderer
                .document(
                    base(),
                    200,
                    Some(kind),
                    b"<p>cancelled".to_vec(),
                    WANT,
                    &stopped
                )
                .is_none());
            renderer.idle();
            assert_eq!(root.used(), baseline);
        }
        stopped.store(false, Ordering::SeqCst);
        let doc = renderer
            .document(
                base(),
                200,
                Some("text/plain"),
                b"kept".to_vec(),
                WANT,
                &stopped,
            )
            .unwrap();
        drop(renderer);
        assert!(root.used() > Budget::metadata_bytes());
        drop(doc);
        assert_eq!(root.used(), Budget::metadata_bytes());
    }

    /// What a relayout of `page` for `want` is given, its old layout kept
    /// beside it.
    pub(crate) fn again_of(page: &Page, want: Want) -> Again {
        Again {
            tree: page.tree.try_clone().unwrap(),
            markup: page.markup.as_ref().map(|m| m.try_clone().unwrap()),
            sheets: page.sheets.as_ref().map(|s| s.try_clone().unwrap()),
            rung: page.rung,
            notes: page.notes,
            budget: page.budget.try_clone().unwrap(),
            old: page.laid.as_ref().map(|laid| laid.try_clone().unwrap()),
            keep: true,
            want,
            pictures: None,
        }
    }

    /// A relayout whose job panics on the lane is answered refused, by
    /// the guard the lane holds, not left unanswered.
    #[test]
    fn a_relayout_whose_job_panics_is_answered_refused() {
        let root = memory::root(usize::MAX).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        let going = Arc::new(AtomicBool::new(false));
        let doc = renderer
            .document(
                base(),
                200,
                Some("text/html"),
                b"<p>a".to_vec(),
                WANT,
                &going,
            )
            .unwrap();
        let page = doc.page().unwrap();
        let (fonts, cancel, answer) = renderer.relayout_parts(renderer.budget()).unwrap();
        let want = Want {
            width: PANICS,
            ..WANT
        };
        let posted = renderer.post(Lane::Again {
            again: again_of(page, want),
            fonts,
            page_fonts: None,
            cancel,
            answer: answer.try_clone().unwrap(),
        });
        assert!(posted.is_ok());
        renderer.idle();
        assert!(matches!(
            answer.lock().unwrap().take(),
            Some(Err(Refusal::Limit(_)))
        ));
    }

    /// A relayout cancelled after its page was made, before the lane
    /// answers, is answered cancelled, the page dropped there.
    #[test]
    fn a_relayout_cancelled_once_made_is_answered_cancelled() {
        let renderer = Renderer::start(None).unwrap();
        let going = Arc::new(AtomicBool::new(false));
        let doc = renderer
            .document(
                base(),
                200,
                Some("text/html"),
                b"<p>a".to_vec(),
                WANT,
                &going,
            )
            .unwrap();
        let page = doc.page().unwrap();
        let (fonts, cancel, answer) = renderer.relayout_parts(renderer.budget()).unwrap();
        let want = Want {
            width: CANCELLED,
            ..WANT
        };
        let posted = renderer.post(Lane::Again {
            again: again_of(page, want),
            fonts,
            page_fonts: None,
            cancel: cancel.try_clone().unwrap(),
            answer: answer.try_clone().unwrap(),
        });
        assert!(posted.is_ok());
        renderer.idle();
        assert!(cancel.load(Ordering::SeqCst));
        assert!(matches!(
            answer.lock().unwrap().take(),
            Some(Err(Refusal::Cancelled))
        ));
    }

    /// A relayout posted to the lane is laid on the render thread and
    /// answered through its slot; a cancelled one answers so.
    #[test]
    fn a_relayout_through_the_lane_answers_through_its_slot() {
        let renderer = Renderer::start(None).unwrap();
        let going = Arc::new(AtomicBool::new(false));
        let doc = renderer
            .document(
                base(),
                200,
                Some("text/html"),
                b"<p>alpha beta gamma delta".to_vec(),
                WANT,
                &going,
            )
            .unwrap();
        let page = doc.page().unwrap();
        let narrow = Want {
            width: 160.0,
            ..WANT
        };
        let (fonts, cancel, answer) = renderer.relayout_parts(renderer.budget()).unwrap();
        let posted = renderer.post(Lane::Again {
            again: again_of(page, narrow),
            fonts,
            page_fonts: None,
            cancel,
            answer: answer.try_clone().unwrap(),
        });
        assert!(posted.is_ok());
        renderer.idle();
        let laid = answer.lock().unwrap().take().unwrap().unwrap();
        assert_eq!(laid.rung, Rung::Own);
        let new = laid.laid.as_ref().unwrap();
        assert_eq!(new.want, narrow);
        let old = page.laid.as_ref().unwrap();
        assert!(new.lines().len() > old.lines().len());
        assert_eq!(copy_of(new), copy_of(old));
        let (fonts, cancel, answer) = renderer.relayout_parts(renderer.budget()).unwrap();
        cancel.store(true, Ordering::SeqCst);
        let posted = renderer.post(Lane::Again {
            again: again_of(page, narrow),
            fonts,
            page_fonts: None,
            cancel,
            answer: answer.try_clone().unwrap(),
        });
        assert!(posted.is_ok());
        renderer.idle();
        assert_eq!(
            answer.lock().unwrap().take().unwrap().err(),
            Some(Refusal::Cancelled)
        );
    }

    /// A document and a layout let go are dropped on the render thread,
    /// their charges returned to the page root.
    #[test]
    fn a_document_let_go_returns_its_page_charge() {
        let root = memory::root(usize::MAX).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        renderer.idle();
        let baseline = root.used();
        let going = Arc::new(AtomicBool::new(false));
        let doc = renderer
            .document(
                base(),
                200,
                Some("text/html"),
                b"<p>let go".to_vec(),
                WANT,
                &going,
            )
            .unwrap();
        renderer.idle();
        assert!(root.used() > baseline);
        let (told, dropped) = std::sync::mpsc::channel();
        let mut doc = doc;
        doc.recorder = Some(told);
        renderer.let_go(Dropped::Document(doc));
        renderer.idle();
        assert_ne!(dropped.recv().unwrap(), std::thread::current().id());
        assert_eq!(root.used(), baseline);
    }
}
