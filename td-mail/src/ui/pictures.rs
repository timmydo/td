//! The pictures an HTML message carries in its own parts, for its `cid:`
//! URLs (README "HTML mail"): asked of the account's own server, never
//! another, one at a time, each no larger than `MAX_BODY`; decoded
//! through td-picture within `TERM`, which a decoding's reckoned peak is
//! charged to first and the pictures kept fill; and kept for the
//! message's pages to lay, each laid in a copy fitted to its box within
//! `FITTED`. An SVG part is painted by td-picture instead, at its natural
//! size at the window's scale, within the message's paint work; it reads
//! no other document, so nothing it names is fetched. A picture that does
//! not come, or does not decode, paint or fit, leaves its `img` as the
//! page lays one without a picture.
//!
//! Beside them, the message's attachments that are pictures (README
//! "Attachment pictures"), after the `cid:` ones, at most `MAX_PICTURES`
//! more, within the same terms: each no larger than
//! `MAX_ATTACHMENT_BODY`, a JPEG decoded within `ATTACHMENT_JPEG_WORK`
//! and another within `TERM`, kept by their place among them for td-mail's
//! own markup below the message to name (`attachment_src`), never for
//! the message's HTML.

use std::sync::atomic::AtomicBool;

use crate::jmap::types::{BodyPart, Email};
use crate::ui::worker::{self, Job, Pending, Taken};
use td_alloc::{Budget, BudgetShared};
use td_page::inline::Inline;

/// The largest picture a message's part is fetched for.
pub const MAX_BODY: u64 = 2 << 20;
/// The most pictures one message asks for.
pub const MAX_PICTURES: usize = 16;
/// The term a message's decoded pictures are kept in, each decoding's
/// reckoned peak charged to it first: no one picture needs more, and
/// together they fill it.
pub const TERM: usize = 24 << 20;
/// The term the copies fitted to a layout's boxes are charged to.
pub const FITTED: usize = 16 << 20;
/// The overlap steps one layout's fitted copies may take (td-web's).
pub const FIT_WORK: u64 = 32 << 20;
/// The most one attempt at painting an SVG part may spend, in td-page's
/// units, about a third of a second at their slowest (td-web's
/// `PICTURE_PAINT_WORK`).
pub const PICTURE_PAINT_WORK: u64 = 64 << 20;
/// The most all attempts at one SVG part spend together (td-web's
/// `PICTURE_PAINT_TOTAL`).
pub const PICTURE_PAINT_TOTAL: u64 = 128 << 20;
/// The most a message's SVG parts spend together, on the page thread
/// (td-web's `PAGE_PAINT_WORK`): what is left is lent to each in turn.
pub const MESSAGE_PAINT_WORK: u64 = 192 << 20;
/// The most SVG body bytes a message's parts have read on the page
/// thread, the bound on the shapes whose units of td-svg's work cost
/// more than a unit is meant to, such as unknown character references
/// and runs of `<`: four 1 MiB parts of references spend 14.8 Mi of
/// `MESSAGE_SVG_WORK` (`measure_svg_reading`).
pub const MESSAGE_SVG_READ: u64 = 4 << 20;
/// The most of td-svg's work (`td_svg::Options::max_work`'s units) a
/// message's SVG parts spend reading on the page thread, all together:
/// each is read within what is left (`td_picture::Paint::reading`), at
/// most td-svg's own `MAX_WORK`, and none is asked for once it is spent;
/// td-html's parse steps are among it. A unit is meant to cost about a
/// tokenizer step, about 5 to 10 ns on this host; sixteen 256 KiB diagrams
/// spend 15.3 Mi.
pub const MESSAGE_SVG_WORK: u64 = 16 << 20;
/// The most distinct `cid:` URLs read from the HTML, the longest of them,
/// and the most parts matched against them: hostile HTML or a message of
/// many parts costs a bounded scan.
const MAX_URLS: usize = 64;
const MAX_URL: usize = 1024;
const MAX_PARTS: usize = 256;
const LIMITS: td_picture::Limits = td_picture::Limits {
    body: MAX_BODY,
    work: TERM,
};
/// The largest attachment fetched to be shown below its message: a
/// phone's photo, most of them.
pub const MAX_ATTACHMENT_BODY: u64 = 8 << 20;
/// The most an attached JPEG's decoding may hold, which td-picture
/// reaches by decoding it smaller: a 12 MP photo at a quarter of its
/// size (about 6.5 MB at its peak, 3 MB kept), so several share `TERM`.
/// Another format, which has no smaller size, may hold `TERM`, as a
/// `cid:` picture may: a 1920x1080 PNG, about 18 MB.
pub const ATTACHMENT_JPEG_WORK: usize = 8 << 20;
/// The scheme td-mail's own markup names an attachment's picture by,
/// with its place among them; the message's HTML names none so.
const ATTACHMENT_SCHEME: &str = "td-attachment:";
/// The part types td-picture decodes, as mailers name them: another is
/// not fetched.
const DECODED: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/pjpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/svg+xml",
];

/// One part a message's HTML names by its Content-ID, or one of its
/// attachments that are pictures.
pub struct Wanted {
    pub blob_id: String,
    /// Empty for an attachment.
    pub cid: String,
    pub content_type: String,
    /// The size the message gives the part, if it does.
    pub size: Option<u64>,
    pub attached: Option<Attached>,
    /// Fetched, or passed over for good: so is every entry of its blob.
    tried: bool,
}

/// An attachment that is a picture: its place among them, which
/// td-mail's own markup names it by, its name, and whether the HTML
/// names its blob too, so its page shows it.
pub struct Attached {
    pub at: usize,
    pub name: String,
    pub in_html: bool,
}

/// What a raster of `format` is decoded within: an attachment's
/// `MAX_ATTACHMENT_BODY`, an attached JPEG's peak `ATTACHMENT_JPEG_WORK`;
/// a `cid:` part's within `LIMITS`.
fn limits(attached: bool, format: td_picture::Format) -> td_picture::Limits {
    match (attached, format) {
        (false, _) => LIMITS,
        (true, td_picture::Format::Jpeg) => td_picture::Limits {
            body: MAX_ATTACHMENT_BODY,
            work: ATTACHMENT_JPEG_WORK,
        },
        (true, _) => td_picture::Limits {
            body: MAX_ATTACHMENT_BODY,
            work: TERM,
        },
    }
}

/// A message's pictures: the parts asked for, the one awaited, and those
/// come and decoded.
pub struct Pictures {
    email: String,
    /// Whether the message's HTML page is shown: its `cid:` parts are
    /// fetched only then, and the attachments it shows are then not
    /// shown below it.
    html_shown: bool,
    asked: Vec<Wanted>,
    /// The one of `asked` fetched and not answered.
    waiting: Option<usize>,
    shown: Vec<(usize, BudgetShared<Inline>)>,
    /// The body come for `asked`'s entry, decoding on the page thread.
    decoding: Option<(usize, Pending<Decode, Decoded>)>,
    term: Budget,
    fitted: Budget,
    /// What is left of `MESSAGE_PAINT_WORK`, lent whole to the one
    /// decoding and given back as it is done.
    paint_left: u64,
    /// What is left of `MESSAGE_SVG_READ`, each SVG body come charged
    /// its length before it is read.
    read_left: u64,
    /// What is left of `MESSAGE_SVG_WORK`, lent whole to the one decoding
    /// as the paint work is.
    reading_left: u64,
    /// The most an SVG's attempt and all its attempts spend:
    /// `PICTURE_PAINT_WORK` and `PICTURE_PAINT_TOTAL`, smaller in tests.
    paint_bounds: (u64, u64),
}

/// What an answer for a part asks of the view.
#[derive(Debug, PartialEq)]
pub enum Answered {
    /// Not the part awaited: nothing.
    Elsewhere,
    /// Ask for the next part: this one has no picture.
    Next,
    /// Wait: its body decodes on the page thread (`Pictures::poll`).
    Decoding,
}

/// A body to decode on the page thread into the message's term: an SVG
/// read within `reading`, the message's td-svg work left, and painted at
/// `scale` device pixels a CSS px from `work`, the message's paint work
/// left, each attempt and all of them held to `bounds`.
pub struct Decode {
    body: Vec<u8>,
    content_type: String,
    attached: bool,
    term: Budget,
    scale: f64,
    work: u64,
    reading: u64,
    bounds: (u64, u64),
}

/// A body decoded: its picture, if one, and the paint work and td-svg
/// work left.
pub struct Decoded {
    pub inline: Option<BudgetShared<Inline>>,
    pub left: u64,
    pub reading: u64,
}

impl Decode {
    /// The picture, its format the part's declared type's
    /// (`td_picture::declared_format`: an SVG only as declared, a raster
    /// by its signature); an SVG painted until `cancel`, as when the
    /// message is let go.
    pub fn run(self, cancel: &AtomicBool) -> Decoded {
        let mut left = self.work;
        let mut reading = self.reading;
        let inline = self.picture(&mut left, &mut reading, cancel);
        Decoded {
            inline,
            left,
            reading,
        }
    }

    fn picture(
        &self,
        left: &mut u64,
        reading: &mut u64,
        cancel: &AtomicBool,
    ) -> Option<BudgetShared<Inline>> {
        let format = td_picture::declared_format(Some(&self.content_type), &self.body)?;
        let inline = if format == td_picture::Format::Svg {
            // Read only with work to paint it: td-svg's reading, bounded
            // by `MESSAGE_SVG_WORK`, is not charged to the paint work.
            if *left == 0 {
                return None;
            }
            let paint = td_picture::Paint {
                scale: self.scale,
                least: td_picture::LEAST_SHARE,
                object: None,
                color: td_picture::BLACK,
                inline: false,
                each: self.bounds.0,
                work: left,
                reading,
                cancel,
                total: self.bounds.1,
                bytes: None,
                pixels: None,
            };
            td_picture::paint_inline(&self.body, &self.term, LIMITS, paint)
                .ok()?
                .into_inline(None)
        } else {
            let (picture, natural) = td_picture::decode_inline(
                format,
                &self.body,
                &self.term,
                limits(self.attached, format),
            )
            .ok()?;
            Inline::new(picture, natural, None)
        };
        BudgetShared::new(&self.term, inline).ok()
    }
}

/// The pictures come, as a page laid on the page thread names them.
pub struct Come {
    named: Vec<(String, BudgetShared<Inline>)>,
    /// The attachments' pictures, by their place among those shown.
    attached: Vec<(usize, BudgetShared<Inline>)>,
    fitted: Budget,
}

/// Which pictures an `img`'s `src` may name: the message's HTML names a
/// part by its `cid:` URL, td-mail's own markup an attachment by its
/// place (`attachment_src`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
    Cid,
    Attached,
}

/// The `src` td-mail's own markup names the `at`th attachment shown by.
pub fn attachment_src(at: usize) -> Option<String> {
    td_alloc::format(format_args!("{ATTACHMENT_SCHEME}{at}")).ok()
}

impl Come {
    /// How many have come.
    pub fn count(&self) -> usize {
        self.named.len() + self.attached.len()
    }

    /// The picture an `img`'s `src` names, if it has come.
    pub fn named(&self, src: &str) -> Option<&BudgetShared<Inline>> {
        self.named
            .iter()
            .find_map(|(cid, inline)| names(src, cid).then_some(inline))
    }

    /// The attachment's picture td-mail's own `src` names, if it has
    /// come.
    pub fn attached(&self, src: &str) -> Option<&BudgetShared<Inline>> {
        let at: usize = src.strip_prefix(ATTACHMENT_SCHEME)?.parse().ok()?;
        self.attached
            .iter()
            .find_map(|(place, inline)| (*place == at).then_some(inline))
    }

    /// The picture `src` names among `names`'.
    pub fn of(&self, names: Names, src: &str) -> Option<&BudgetShared<Inline>> {
        match names {
            Names::Cid => self.named(src),
            Names::Attached => self.attached(src),
        }
    }

    /// The term a layout's fitted copies are charged to.
    pub fn fitted(&self) -> &Budget {
        &self.fitted
    }
}

impl Pictures {
    /// The pictures `email`'s `html`, as far as its page lays it, names
    /// by `cid:` URL among its parts, then its attachments that are
    /// pictures, at most `MAX_PICTURES` of each, to be asked for, its
    /// HTML page not yet shown (`show_html`); none when there are none,
    /// or when td-alloc refuses the terms.
    pub fn of(email: &Email, html: Option<&str>) -> Option<Self> {
        let urls = match html {
            Some(html) => cid_urls(html)?,
            None => Vec::new(),
        };
        let mut asked: Vec<Wanted> = Vec::new();
        // A part among the attachments is fetched as an attachment is.
        let parts = [
            (email.html_body.as_deref(), MAX_BODY),
            (email.attachments.as_deref(), MAX_ATTACHMENT_BODY),
        ];
        let listed = parts
            .into_iter()
            .flat_map(|(list, most)| list.into_iter().flatten().map(move |part| (part, most)));
        if !urls.is_empty() {
            for (part, most) in listed.take(MAX_PARTS) {
                if asked.len() >= MAX_PICTURES {
                    break;
                }
                let Some(wanted) = wanted(part, &urls, most) else {
                    continue;
                };
                if asked.iter().any(|had| had.cid == wanted.cid) {
                    continue;
                }
                td_alloc::push(&mut asked, wanted).ok()?;
            }
        }
        // Counted apart from the `cid:` parts, those the HTML names not at
        // all: each is one of them, which bound them, so inline images
        // crowd out no photo. Their places run on whole.
        let mut at = 0;
        let mut own = 0;
        for part in email.attachments.iter().flatten().take(MAX_PARTS) {
            let Some(mut wanted) = attachment(part, at) else {
                continue;
            };
            let blob = wanted.blob_id.as_str();
            if asked
                .iter()
                .any(|had| had.attached.is_some() && had.blob_id == blob)
            {
                continue;
            }
            let in_html = asked
                .iter()
                .any(|had| had.attached.is_none() && had.blob_id == blob);
            // Past the count, one the HTML names is still its blob's
            // attachment entry, wherever it is listed.
            if !in_html && own >= MAX_PICTURES {
                continue;
            }
            if let Some(attached) = wanted.attached.as_mut() {
                attached.in_html = in_html;
            }
            td_alloc::push(&mut asked, wanted).ok()?;
            at += 1;
            if !in_html {
                own += 1;
            }
        }
        if asked.is_empty() {
            return None;
        }
        Some(Self {
            email: td_alloc::string(&email.id).ok()?,
            html_shown: false,
            asked,
            waiting: None,
            shown: Vec::new(),
            decoding: None,
            term: Budget::new(TERM + 4 * Budget::metadata_bytes()).ok()?,
            fitted: Budget::new(FITTED + 4 * Budget::metadata_bytes()).ok()?,
            paint_left: MESSAGE_PAINT_WORK,
            read_left: MESSAGE_SVG_READ,
            reading_left: MESSAGE_SVG_WORK,
            paint_bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
        })
    }

    /// Whether these are message `email`'s.
    pub fn of_email(&self, email: &str) -> bool {
        self.email == email
    }

    /// The message these are.
    pub fn email(&self) -> &str {
        &self.email
    }

    /// The message's HTML page shown, or not: its `cid:` parts are then
    /// fetched, and the attachments it shows are no longer below it.
    pub fn show_html(&mut self, shown: bool) {
        self.html_shown = shown;
    }

    /// Whether `part` is fetched as the page is shown: a `cid:` part
    /// with the HTML page, an attachment unless that page shows it.
    fn wanted_now(&self, part: &Wanted) -> bool {
        match part.attached.as_ref() {
            Some(attached) => !(self.html_shown && attached.in_html),
            None => self.html_shown,
        }
    }

    /// The attachments shown below the message, by their places and
    /// names: those the HTML page, when shown, does not show. None when
    /// td-alloc refuses the copy.
    pub fn attachments(&self) -> Option<Vec<(usize, String)>> {
        let mut names = Vec::new();
        for part in self.asked.iter().filter(|part| self.wanted_now(part)) {
            if let Some(attached) = part.attached.as_ref() {
                let name = td_alloc::string(&attached.name).ok()?;
                td_alloc::push(&mut names, (attached.at, name)).ok()?;
            }
        }
        Some(names)
    }

    /// Whether any attachment is shown below the message.
    pub fn any_attached(&self) -> bool {
        self.asked
            .iter()
            .any(|part| part.attached.is_some() && self.wanted_now(part))
    }

    /// Whether none is awaited or decoding: the next may be asked for.
    pub fn idle(&self) -> bool {
        self.waiting.is_none() && self.decoding.is_none()
    }

    /// The next part to fetch as the page is shown, now awaited: each
    /// blob once, though several Content-IDs or an attachment name it;
    /// none when all have been. An SVG part is not fetched once the
    /// message's paint work or `MESSAGE_SVG_WORK` is spent, as it could
    /// not be painted or read, nor when its size is past what is left of
    /// `MESSAGE_SVG_READ`, as it would not be read.
    pub fn next_ask(&mut self) -> Option<&Wanted> {
        self.waiting = None;
        loop {
            let at = self
                .asked
                .iter()
                .position(|part| !part.tried && self.wanted_now(part))?;
            let (before, rest) = self.asked.split_at_mut(at);
            let (part, after) = rest.split_first_mut()?;
            part.tried = true;
            for other in before.iter_mut().chain(after.iter_mut()) {
                if other.blob_id == part.blob_id {
                    other.tried = true;
                }
            }
            let unread = is_svg(part)
                && (self.paint_left == 0
                    || self.reading_left == 0
                    || self.read_left == 0
                    || part.size.is_some_and(|size| size > self.read_left));
            if !unread {
                self.waiting = Some(at);
                return self.asked.get(at);
            }
        }
    }

    /// The most bytes the part awaited is fetched for: `MAX_BODY`, an
    /// attachment's blob's `MAX_ATTACHMENT_BODY` whichever entry asks
    /// for it, an SVG's no more than td-svg
    /// reads nor what is left of `MESSAGE_SVG_READ`, whatever size the
    /// message gives it.
    pub fn limit(&self) -> u64 {
        let Some(part) = self.waiting.and_then(|at| self.asked.get(at)) else {
            return MAX_BODY;
        };
        if is_svg(part) {
            MAX_BODY
                .min(td_picture::MAX_SVG_BODY as u64)
                .min(self.read_left)
        } else if self.attached_blob(part) {
            MAX_ATTACHMENT_BODY
        } else {
            MAX_BODY
        }
    }

    /// Whether `part`'s blob is an attachment's: fetched and decoded as
    /// one by whichever entry asks, so the HTML page and the text show
    /// it alike.
    fn attached_blob(&self, part: &Wanted) -> bool {
        self.asked
            .iter()
            .any(|other| other.attached.is_some() && other.blob_id == part.blob_id)
    }

    /// Whether part `blob_id` is the one awaited.
    pub fn awaits(&self, blob_id: &str) -> bool {
        self.waiting
            .and_then(|at| self.asked.get(at))
            .is_some_and(|part| part.blob_id == blob_id)
    }

    /// The answer for part `blob_id`, its `body` or none, when it is the
    /// one awaited: its body, the caller's, moves to the page thread to be
    /// decoded, an SVG painted at `scale`, the window's.
    pub fn answered(&mut self, blob_id: &str, body: Option<Vec<u8>>, scale: f64) -> Answered {
        let Some(at) = self.waiting.filter(|&at| {
            self.asked
                .get(at)
                .is_some_and(|part| part.blob_id == blob_id)
        }) else {
            return Answered::Elsewhere;
        };
        self.waiting = None;
        match body.and_then(|body| self.decode(at, body, scale)) {
            Some(pending) => {
                self.decoding = Some((at, pending));
                Answered::Decoding
            }
            None => Answered::Next,
        }
    }

    /// The job decoding `body`, lent what is left of the paint work and
    /// of `MESSAGE_SVG_WORK`: a job lost keeps what it was lent. An SVG
    /// body is charged its length to what is left of `MESSAGE_SVG_READ`
    /// first, and is not read past it.
    fn decode(&mut self, at: usize, body: Vec<u8>, scale: f64) -> Option<Pending<Decode, Decoded>> {
        if is_svg(self.asked.get(at)?) {
            let length = u64::try_from(body.len()).ok()?;
            self.read_left = self.read_left.checked_sub(length)?;
        }
        let part = self.asked.get(at)?;
        let job = Decode {
            body,
            content_type: td_alloc::string(&part.content_type).ok()?,
            attached: self.attached_blob(part),
            term: self.term.try_clone().ok()?,
            scale,
            work: self.paint_left,
            reading: self.reading_left,
            bounds: self.paint_bounds,
        };
        let pending = worker::ask(job, Job::Decode)?;
        self.paint_left = 0;
        self.reading_left = 0;
        Some(pending)
    }

    /// The picture decoding, once it is done: whether it was kept, shown
    /// for every Content-ID naming its blob. None while it decodes, or
    /// when none does.
    pub fn poll(&mut self) -> Option<bool> {
        let (at, pending) = self.decoding.as_ref()?;
        let inline = match pending.take() {
            Taken::Waiting => return None,
            Taken::Done(decoded) => {
                self.paint_left = decoded.left;
                self.reading_left = decoded.reading;
                decoded.inline
            }
            Taken::Lost => None,
        };
        let at = *at;
        self.decoding = None;
        Some(inline.is_some_and(|inline| self.keep(at, inline)))
    }

    /// Whether a picture is decoding.
    pub fn decoding(&self) -> bool {
        self.decoding.is_some()
    }

    /// `poll`, waited for.
    #[cfg(test)]
    pub fn settle(&mut self) -> Option<bool> {
        self.wait_decoded();
        self.poll()
    }

    /// Waits until the picture decoding, if one is, has done.
    #[cfg(test)]
    pub fn wait_decoded(&self) {
        if let Some((_, pending)) = self.decoding.as_ref() {
            pending.wait_ready();
        }
    }

    fn keep(&mut self, at: usize, inline: BudgetShared<Inline>) -> bool {
        let mut kept = false;
        for (index, part) in self.asked.iter().enumerate() {
            if part.blob_id != blob_of(&self.asked, at) {
                continue;
            }
            let Ok(shared) = inline.try_clone() else {
                break;
            };
            if td_alloc::push(&mut self.shown, (index, shared)).is_err() {
                break;
            }
            kept = true;
        }
        kept
    }

    /// How many have come: a page laid with fewer is laid again.
    pub fn count(&self) -> usize {
        self.shown.len()
    }

    /// The pictures come, for a page laid on the page thread. None when
    /// td-alloc refuses the copy.
    pub fn come(&self) -> Option<Come> {
        let mut named = Vec::new();
        let mut attached = Vec::new();
        for (at, inline) in &self.shown {
            let part = self.asked.get(*at)?;
            let inline = inline.try_clone().ok()?;
            match part.attached.as_ref() {
                Some(Attached { at, .. }) => td_alloc::push(&mut attached, (*at, inline)).ok()?,
                None => {
                    let cid = td_alloc::string(&part.cid).ok()?;
                    td_alloc::push(&mut named, (cid, inline)).ok()?;
                }
            }
        }
        Some(Come {
            named,
            attached,
            fitted: self.fitted.try_clone().ok()?,
        })
    }
}

/// Whether `part` is declared an SVG.
fn is_svg(part: &Wanted) -> bool {
    svg_type(&part.content_type)
}

/// Whether `kind` is SVG's type, as td-picture reads a declared one.
fn svg_type(kind: &str) -> bool {
    td_picture::declared_format(Some(kind), &[]) == Some(td_picture::Format::Svg)
}

fn blob_of(asked: &[Wanted], at: usize) -> &str {
    asked.get(at).map_or("", |part| part.blob_id.as_str())
}

/// `part` as a picture one of `urls` names: one with a blob, a
/// Content-ID (without the angle brackets a server may leave on it), a
/// type td-picture reads and a size within `raster` (`MAX_BODY`, an
/// attachment's `MAX_ATTACHMENT_BODY`), an SVG's within `MAX_BODY` and
/// what td-svg reads (`td_picture::MAX_SVG_BODY`).
fn wanted(part: &BodyPart, urls: &[&str], raster: u64) -> Option<Wanted> {
    let blob_id = part.blob_id.as_deref()?;
    let cid = part.cid.as_deref()?;
    let cid = cid
        .strip_prefix('<')
        .and_then(|cid| cid.strip_suffix('>'))
        .unwrap_or(cid);
    let content_type = part.r#type.as_deref()?;
    let decoded = DECODED
        .iter()
        .any(|kind| kind.eq_ignore_ascii_case(content_type));
    let most = if svg_type(content_type) {
        MAX_BODY.min(td_picture::MAX_SVG_BODY as u64)
    } else {
        raster
    };
    if cid.is_empty()
        || !decoded
        || part.size.is_some_and(|size| size > most)
        || !urls.iter().any(|url| names(url, cid))
    {
        return None;
    }
    Some(Wanted {
        blob_id: td_alloc::string(blob_id).ok()?,
        cid: td_alloc::string(cid).ok()?,
        content_type: td_alloc::string(content_type).ok()?,
        size: part.size,
        attached: None,
        tried: false,
    })
}

/// The attachment `part` as the `at`th picture shown below its message:
/// one with a blob, a type td-picture reads and a size within
/// `MAX_ATTACHMENT_BODY`, an SVG's within what td-svg reads.
fn attachment(part: &BodyPart, at: usize) -> Option<Wanted> {
    let blob_id = part.blob_id.as_deref()?;
    let content_type = part.r#type.as_deref()?;
    let decoded = DECODED
        .iter()
        .any(|kind| kind.eq_ignore_ascii_case(content_type));
    let most = if svg_type(content_type) {
        MAX_BODY.min(td_picture::MAX_SVG_BODY as u64)
    } else {
        MAX_ATTACHMENT_BODY
    };
    if !decoded || part.size.is_some_and(|size| size > most) {
        return None;
    }
    let name = part.name.as_deref().unwrap_or("unnamed");
    Some(Wanted {
        blob_id: td_alloc::string(blob_id).ok()?,
        cid: String::new(),
        content_type: td_alloc::string(content_type).ok()?,
        size: part.size,
        attached: Some(Attached {
            at,
            name: td_alloc::string(name).ok()?,
            in_html: false,
        }),
        tried: false,
    })
}

/// The distinct `cid:` URLs in `html`, its scheme in any case, each read
/// to the next quote, space or angle bracket, in one pass: at most
/// `MAX_URLS`, none longer than `MAX_URL`. None when td-alloc refuses.
fn cid_urls(html: &str) -> Option<Vec<&str>> {
    let bytes = html.as_bytes();
    let mut urls: Vec<&str> = Vec::new();
    let mut at = 0;
    while let Some(rest) = bytes.get(at..) {
        let Some(found) = rest
            .windows(4)
            .position(|four| four.eq_ignore_ascii_case(b"cid:"))
        else {
            break;
        };
        let start = at + found;
        let tail = bytes.get(start..).unwrap_or_default();
        let len = tail
            .iter()
            .position(|&byte| {
                matches!(byte, b'"' | b'\'' | b'>' | b'<') || byte.is_ascii_whitespace()
            })
            .unwrap_or(tail.len());
        at = start + len;
        let Some(url) = html.get(start..at).filter(|url| url.len() <= MAX_URL) else {
            continue;
        };
        if !urls.contains(&url) {
            td_alloc::push(&mut urls, url).ok()?;
            if urls.len() >= MAX_URLS {
                break;
            }
        }
    }
    Some(urls)
}

/// Whether `url`, a `cid:` URL, names `cid`: its scheme in any case, then
/// its rest percent-decoded byte for byte (RFC 2392).
pub fn names(url: &str, cid: &str) -> bool {
    let Some(rest) = url
        .get(..4)
        .filter(|scheme| scheme.eq_ignore_ascii_case("cid:"))
        .and_then(|_| url.get(4..))
    else {
        return false;
    };
    let mut want = cid.bytes();
    let mut have = rest.bytes();
    loop {
        let got = match have.next() {
            Some(b'%') => {
                let hi = have.next().and_then(hex);
                let lo = have.next().and_then(hex);
                match hi.zip(lo) {
                    Some((hi, lo)) => Some(hi << 4 | lo),
                    None => return false,
                }
            }
            other => other,
        };
        match (got, want.next()) {
            (None, None) => return true,
            (Some(got), Some(wanted)) if got == wanted => {}
            _ => return false,
        }
    }
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;

    /// A PNG `width` by `height`, one colour.
    pub(crate) fn png(width: usize, height: usize) -> Vec<u8> {
        td_png::encode_rgb8(width, height, &[40, 90, 160].repeat(width * height)).unwrap()
    }

    /// A PNG's signature and header alone, `width` by `height`, 8-bit
    /// RGB: enough for a plan, which reads no further.
    fn header_only(width: u32, height: u32) -> Vec<u8> {
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut crc = !0u32;
        for byte in &ihdr {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&(!crc).to_be_bytes());
        png
    }

    /// The pictures `email`'s shown `html` names by `cid:` URL alone,
    /// its attachments shown below it left out.
    fn of_html(email: &Email, html: &str) -> Option<Pictures> {
        let mut pictures = Pictures::of(email, Some(html))?;
        pictures.asked.retain(|part| part.attached.is_none());
        pictures.show_html(true);
        (!pictures.asked.is_empty()).then_some(pictures)
    }

    /// Message `e1`'s pictures asked for: each `(blob, cid)`, a PNG.
    fn asking(parts: &[(&str, &str)]) -> Pictures {
        asking_as(parts, "image/png")
    }

    /// Message `e1`'s pictures asked for: each `(blob, cid)`, declared
    /// `kind`.
    fn asking_as(parts: &[(&str, &str)], kind: &str) -> Pictures {
        Pictures {
            email: "e1".to_string(),
            html_shown: true,
            asked: parts
                .iter()
                .map(|(blob, cid)| Wanted {
                    blob_id: blob.to_string(),
                    cid: cid.to_string(),
                    content_type: kind.to_string(),
                    size: None,
                    attached: None,
                    tried: false,
                })
                .collect(),
            waiting: None,
            shown: Vec::new(),
            decoding: None,
            term: Budget::new(TERM + 4 * Budget::metadata_bytes()).unwrap(),
            fitted: Budget::new(FITTED + 4 * Budget::metadata_bytes()).unwrap(),
            paint_left: MESSAGE_PAINT_WORK,
            read_left: MESSAGE_SVG_READ,
            reading_left: MESSAGE_SVG_WORK,
            paint_bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
        }
    }

    /// Message `e1`'s pictures with each `(cid, body)` come, decoded.
    pub(crate) fn all_come(parts: &[(&str, &[u8])]) -> Pictures {
        let blobs: Vec<String> = (0..parts.len()).map(|n| format!("b{n}")).collect();
        let asked: Vec<(&str, &str)> = blobs
            .iter()
            .zip(parts)
            .map(|(blob, (cid, _))| (blob.as_str(), *cid))
            .collect();
        let mut pictures = asking(&asked);
        for (blob, (_, body)) in blobs.iter().zip(parts) {
            assert_eq!(pictures.next_ask().unwrap().blob_id, *blob);
            assert_eq!(answer(&mut pictures, blob, Some(body)), Some(true));
        }
        pictures
    }

    /// `pictures.answered`, its decoding waited for: None when the part
    /// was not the one awaited, else whether a picture was kept.
    pub(crate) fn answer(pictures: &mut Pictures, blob: &str, body: Option<&[u8]>) -> Option<bool> {
        match pictures.answered(blob, body.map(<[u8]>::to_vec), 1.0) {
            Answered::Elsewhere => None,
            Answered::Next => Some(false),
            Answered::Decoding => pictures.settle(),
        }
    }

    /// Message `e1`'s pictures with one come: `cid`'s, `body` decoded.
    pub(crate) fn come(cid: &str, body: &[u8]) -> Pictures {
        come_as(cid, body, "image/png")
    }

    /// Message `e1`'s attachments, each `(name, body)` a PNG come and
    /// decoded, in their places, its HTML page not shown.
    pub(crate) fn attached_come(parts: &[(&str, &[u8])]) -> Pictures {
        let names: Vec<&str> = parts.iter().map(|(name, _)| *name).collect();
        let mut pictures = attached_asking(&names);
        for (at, (_, body)) in parts.iter().enumerate() {
            let blob = format!("a{at}");
            assert_eq!(pictures.next_ask().unwrap().blob_id, blob);
            assert_eq!(answer(&mut pictures, &blob, Some(body)), Some(true));
        }
        pictures
    }

    /// Message `e1`'s attachments `names`, PNGs `a0`, `a1` and on, asked
    /// for in their places, none come, its HTML page not shown.
    pub(crate) fn attached_asking(names: &[&str]) -> Pictures {
        let mut pictures = asking(&[]);
        pictures.html_shown = false;
        attaching(pictures, names)
    }

    /// Message `e1`'s `cid:` part `cid`, a PNG `b1`, and its attachments
    /// `names`, none come, its HTML page shown.
    pub(crate) fn cid_and_attached(cid: &str, names: &[&str]) -> Pictures {
        attaching(asking(&[("b1", cid)]), names)
    }

    /// `pictures` with the attachments `names` asked for after its own,
    /// PNGs `a0`, `a1` and on in their places, none named by its HTML.
    pub(crate) fn attaching(mut pictures: Pictures, names: &[&str]) -> Pictures {
        for (at, name) in names.iter().enumerate() {
            pictures.asked.push(Wanted {
                blob_id: format!("a{at}"),
                cid: String::new(),
                content_type: "image/png".to_string(),
                size: None,
                attached: Some(Attached {
                    at,
                    name: name.to_string(),
                    in_html: false,
                }),
                tried: false,
            });
        }
        pictures
    }

    /// `come`, the part declared `kind`.
    pub(crate) fn come_as(cid: &str, body: &[u8], kind: &str) -> Pictures {
        let mut pictures = asking_as(&[("b1", cid)], kind);
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b1");
        assert_eq!(answer(&mut pictures, "b1", Some(body)), Some(true));
        pictures
    }

    /// An SVG 24 by 12 CSS px, blue in its left half, and whatever
    /// `extra` adds.
    pub(crate) fn svg(extra: &str) -> Vec<u8> {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' \
             xmlns:xlink='http://www.w3.org/1999/xlink' width='24' height='12'>\
             <defs><rect id='r' width='24' height='12' fill='red'/>\
             <linearGradient id='g'><stop stop-color='lime'/></linearGradient></defs>\
             {extra}<rect width='12' height='12' fill='blue'/></svg>"
        )
        .into_bytes()
    }

    fn part(blob: &str, kind: &str, cid: Option<&str>, size: Option<u64>) -> BodyPart {
        BodyPart {
            part_id: blob.to_string(),
            blob_id: Some(blob.to_string()),
            r#type: Some(kind.to_string()),
            name: None,
            size,
            cid: cid.map(str::to_string),
        }
    }

    fn email(parts: Vec<BodyPart>) -> Email {
        use std::collections::HashMap;
        Email {
            id: "e1".to_string(),
            thread_id: None,
            from: None,
            to: None,
            cc: None,
            reply_to: None,
            subject: None,
            received_at: None,
            sent_at: None,
            preview: None,
            text_body: None,
            html_body: None,
            body_values: HashMap::new(),
            keywords: HashMap::new(),
            mailbox_ids: HashMap::new(),
            message_id: None,
            references: None,
            attachments: Some(parts),
            extra: HashMap::new(),
        }
    }

    /// A message's attachments that are pictures are each asked for once,
    /// within `MAX_ATTACHMENT_BODY`: one of a type td-picture reads and a
    /// size within it, an SVG within what td-svg reads, a blob twice
    /// attached once. Its text shown, all are below it; its HTML page
    /// shown, those its HTML names are its, fetched as its `cid:` parts
    /// first, and the others below it; a blob fetched either way is not
    /// fetched again.
    #[test]
    fn a_messages_attachments_that_are_pictures_are_asked_for() {
        let named = |blob: &str, kind: &str, cid: Option<&str>, size: u64, name: &str| BodyPart {
            name: Some(name.to_string()),
            ..part(blob, kind, cid, Some(size))
        };
        let message = email(vec![
            named("b-a", "image/png", Some("a@x"), 100, "logo.png"),
            named("b-photo", "image/jpeg", None, 5 << 20, "photo.jpg"),
            named("b-photo", "image/jpeg", None, 5 << 20, "again.jpg"),
            named(
                "b-huge",
                "image/png",
                None,
                MAX_ATTACHMENT_BODY + 1,
                "huge.png",
            ),
            named("b-doc", "application/pdf", None, 100, "doc.pdf"),
            named("b-svg", "image/svg+xml", None, 2 << 20, "big.svg"),
            part("b-anon", "image/gif", None, None),
        ]);
        let html = Some("<img src=cid:a@x>");
        let below = |pictures: &Pictures| pictures.attachments().unwrap();
        let place = |at: usize, name: &str| (at, name.to_string());
        let mut text = Pictures::of(&message, html).unwrap();
        assert_eq!(
            below(&text),
            [
                place(0, "logo.png"),
                place(1, "photo.jpg"),
                place(2, "unnamed")
            ]
        );
        let mut asked = Vec::new();
        while let Some(blob) = text.next_ask().map(|part| part.blob_id.clone()) {
            assert_eq!(text.limit(), MAX_ATTACHMENT_BODY);
            assert_eq!(text.answered(&blob, None, 1.0), Answered::Next);
            asked.push(blob);
        }
        assert_eq!(asked, ["b-a", "b-photo", "b-anon"]);
        // Shown, the HTML page asks for nothing fetched already.
        text.show_html(true);
        assert_eq!(below(&text), [place(1, "photo.jpg"), place(2, "unnamed")]);
        assert!(text.next_ask().is_none());

        let mut page = Pictures::of(&message, html).unwrap();
        page.show_html(true);
        assert_eq!(page.next_ask().unwrap().blob_id, "b-a");
        // Attached too, so fetched as an attachment whichever entry asks.
        assert_eq!(page.limit(), MAX_ATTACHMENT_BODY);
        assert_eq!(page.answered("b-a", None, 1.0), Answered::Next);
        assert_eq!(page.next_ask().unwrap().blob_id, "b-photo");
        assert_eq!(page.limit(), MAX_ATTACHMENT_BODY);
        // The `cid:` parts and the attachments are counted apart: the
        // HTML's sixteen icons crowd out no photo, and attachments its
        // HTML names count once among the attachments.
        let icons: Vec<BodyPart> = (0..MAX_PICTURES)
            .map(|n| part(&format!("i{n}"), "image/gif", Some(&format!("i{n}")), None))
            .collect();
        let html: String = (0..MAX_PICTURES)
            .map(|n| format!("<img src=cid:i{n}>"))
            .collect();
        let mut busy = email(icons.clone());
        busy.html_body = Some(icons);
        busy.attachments = Some(vec![named("b-photo", "image/jpeg", None, 100, "photo.jpg")]);
        let crowded = Pictures::of(&busy, Some(&html)).unwrap();
        assert_eq!(below(&crowded), [place(0, "photo.jpg")]);
        let mut inline: Vec<BodyPart> = (0..8)
            .map(|n| part(&format!("i{n}"), "image/gif", Some(&format!("i{n}")), None))
            .collect();
        inline.extend((0..4).map(|n| part(&format!("p{n}"), "image/jpeg", None, None)));
        let mixed = Pictures::of(&email(inline), Some(&html)).unwrap();
        assert_eq!(below(&mixed).len(), 12);
        // Sixteen inline images among the attachments, as JMAP lists a
        // related part's, crowd out no photo after them either.
        let mut related: Vec<BodyPart> = (0..MAX_PICTURES)
            .map(|n| part(&format!("i{n}"), "image/gif", Some(&format!("i{n}")), None))
            .collect();
        related.push(named("b-photo", "image/jpeg", None, 100, "photo.jpg"));
        let mut inline = Pictures::of(&email(related), Some(&html)).unwrap();
        inline.show_html(true);
        assert_eq!(below(&inline), [place(MAX_PICTURES, "photo.jpg")]);
        inline.show_html(false);
        assert_eq!(below(&inline).len(), MAX_PICTURES + 1);
        // Nor do sixteen photos before an inline image past MAX_BODY drop
        // it: it is its blob's attachment still, fetched as one.
        let mut photos: Vec<BodyPart> = (0..MAX_PICTURES)
            .map(|n| part(&format!("p{n}"), "image/jpeg", None, None))
            .collect();
        photos.push(part(
            "b-wide",
            "image/png",
            Some("wide"),
            Some(MAX_BODY + 1),
        ));
        photos.push(part("b-17th", "image/jpeg", None, None));
        let mut late = Pictures::of(&email(photos), Some("<img src=cid:wide>")).unwrap();
        late.show_html(false);
        let shown = below(&late);
        assert_eq!(shown.len(), MAX_PICTURES + 1);
        assert_eq!(shown.last(), Some(&place(MAX_PICTURES, "unnamed")));
        late.show_html(true);
        assert_eq!(late.next_ask().unwrap().blob_id, "b-wide");
        assert_eq!(late.limit(), MAX_ATTACHMENT_BODY);
        // No attachment that is a picture, no HTML naming one: none.
        let none = email(vec![part("b-doc", "application/pdf", None, None)]);
        assert!(Pictures::of(&none, None).is_none());
    }

    /// An attachment is decoded within its own limits: a PNG past a
    /// `cid:` part's `MAX_BODY` is shown below the message, as the same
    /// body named by `cid:` is not.
    #[test]
    fn an_attachment_is_decoded_within_its_own_limits() {
        // Noise does not compress: its PNG is past 2 MiB.
        let mut seed = 1u32;
        let noise: Vec<u8> = (0..900 * 900 * 3)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed >> 16) as u8
            })
            .collect();
        let big = td_png::encode_rgb8(900, 900, &noise).unwrap();
        assert!(big.len() as u64 > MAX_BODY, "{}", big.len());
        let below = attached_come(&[("noise.png", &big)]);
        assert_eq!(below.count(), 1);
        let mut named = asking(&[("b1", "n@x")]);
        assert_eq!(named.next_ask().unwrap().blob_id, "b1");
        assert_eq!(answer(&mut named, "b1", Some(&big)), Some(false));
        // An attached JPEG is held to `ATTACHMENT_JPEG_WORK`, another
        // format to the term.
        let jpeg = limits(true, td_picture::Format::Jpeg);
        assert_eq!(
            (jpeg.body, jpeg.work),
            (MAX_ATTACHMENT_BODY, ATTACHMENT_JPEG_WORK)
        );
        assert_eq!(limits(true, td_picture::Format::Png).work, TERM);
        assert_eq!(limits(false, td_picture::Format::Jpeg), LIMITS);
    }

    /// An attachment's picture is named only by td-mail's own `src` for
    /// its place, and a `cid:` picture only by its URL: the message's
    /// HTML cannot name an attachment's.
    #[test]
    fn an_attachments_picture_is_named_by_its_place_alone() {
        let png = png(4, 4);
        let come = attached_come(&[("a.png", &png), ("b.png", &png)])
            .come()
            .unwrap();
        let src = attachment_src(1).unwrap();
        assert!(come.attached(&src).is_some());
        assert!(come.of(Names::Attached, &src).is_some());
        assert!(come.of(Names::Cid, &src).is_none());
        assert!(come.attached(&attachment_src(2).unwrap()).is_none());
        assert!(come.attached("cid:b.png").is_none());
        let cid = super::tests::come("a@x", &png).come().unwrap();
        assert!(cid.of(Names::Cid, "cid:a@x").is_some());
        assert!(cid.of(Names::Attached, "cid:a@x").is_none());
        assert!(cid
            .of(Names::Attached, &attachment_src(0).unwrap())
            .is_none());
    }

    /// A `cid:` URL names a Content-ID by its scheme in any case and its
    /// rest percent-decoded, byte for byte.
    #[test]
    fn a_cid_url_names_its_content_id() {
        assert!(names("cid:logo@e.example", "logo@e.example"));
        assert!(names("CID:logo%40e.example", "logo@e.example"));
        assert!(names("cid:a%2fb", "a/b"));
        assert!(!names("cid:logo@e.example", "Logo@e.example"));
        assert!(!names("cid:logo", "logo@e.example"));
        assert!(!names("cid:logo@e.example.x", "logo@e.example"));
        assert!(!names("cid:a%2", "a"));
        assert!(!names("mid:logo@e.example", "logo@e.example"));
        assert!(!names("cid", ""));
    }

    /// Only a part with a blob, a Content-ID, a type td-picture reads
    /// and a size within the bound (an HTML body part's `MAX_BODY`, an
    /// attachment's `MAX_ATTACHMENT_BODY`), named by a `cid:` URL in the
    /// HTML, is asked for, once each Content-ID, at most `MAX_PICTURES`,
    /// from the HTML body's parts and the attachments; a Content-ID left
    /// in angle brackets is matched without them; HTML naming none asks
    /// for none.
    #[test]
    fn only_the_pictures_the_html_names_are_asked_for() {
        let html = "<img src='cid:a%40x'><img src=\"CID:big\"><IMG src=cid:text>\
                    <img src=cid:tiff><img src=cid:jpg><img src=cid:inline>\
                    <img src=cid:mid><img src=cid:bigin>";
        let mut email = email(vec![
            part("b-a", "image/png", Some("a@x"), Some(100)),
            part("b-a-again", "image/png", Some("a@x"), None),
            part("b-unnamed", "image/png", Some("unnamed"), None),
            part("b-text", "text/plain", Some("text"), None),
            part("b-tiff", "image/tiff", Some("tiff"), None),
            part("b-jpg", "IMAGE/JPG", Some("<jpg>"), None),
            part("b-mid", "image/png", Some("mid"), Some(MAX_BODY + 1)),
            part(
                "b-big",
                "image/png",
                Some("big"),
                Some(MAX_ATTACHMENT_BODY + 1),
            ),
            part("b-none", "image/png", None, None),
        ]);
        email.html_body = Some(vec![
            part("b-inline", "image/gif", Some("inline"), None),
            part("b-bigin", "image/gif", Some("bigin"), Some(MAX_BODY + 1)),
        ]);
        let pictures = of_html(&email, html).unwrap();
        let asked: Vec<(&str, &str)> = pictures
            .asked
            .iter()
            .map(|p| (p.blob_id.as_str(), p.cid.as_str()))
            .collect();
        assert_eq!(
            asked,
            [
                ("b-inline", "inline"),
                ("b-a", "a@x"),
                ("b-jpg", "jpg"),
                ("b-mid", "mid")
            ]
        );
        assert!(pictures.of_email("e1") && !pictures.of_email("e2"));
        assert!(of_html(&email, "<img src='https://e.example/a'>").is_none());
        // A `srcset` elsewhere asks for nothing.
        assert!(of_html(&email, "<img srcset='https://e.example/a 2x'>").is_none());
        // Nor does a `picture`'s source: its `img`'s `cid:` part alone.
        let picture = "<picture><source srcset='https://e.example/a 2x'>\
                       <img src='cid:a%40x'></picture>";
        let asked: Vec<String> = of_html(&email, picture)
            .unwrap()
            .asked
            .iter()
            .map(|p| p.cid.clone())
            .collect();
        assert_eq!(asked, ["a@x"]);
        let many: Vec<BodyPart> = (0..MAX_PICTURES + 4)
            .map(|n| part(&format!("b{n}"), "image/gif", Some(&format!("p{n}")), None))
            .collect();
        let html: String = (0..MAX_PICTURES + 4)
            .map(|n| format!("<img src=cid:p{n}>"))
            .collect();
        let pictures = of_html(&super::tests::email(many), &html).unwrap();
        assert_eq!(pictures.asked.len(), MAX_PICTURES);
    }

    /// The HTML is read once for its `cid:` URLs, however hostile: a run
    /// of `cid:` with nothing between, which a scan from each occurrence
    /// to its end makes quadratic, and many parts to match, cost one pass
    /// and a bounded match. At most `MAX_URLS` distinct URLs are read, and
    /// none longer than `MAX_URL`.
    #[test]
    fn the_html_is_read_once_for_its_cid_urls() {
        let hostile = "cid:".repeat(128 << 10);
        assert!(cid_urls(&hostile).unwrap().is_empty());
        let parts: Vec<BodyPart> = (0..2 * MAX_PARTS)
            .map(|n| part(&format!("b{n}"), "image/png", Some(&format!("c{n}")), None))
            .collect();
        let email = email(parts);
        let started = std::time::Instant::now();
        assert!(of_html(&email, &hostile).is_none());
        let many = "<img src=cid:c1 >".repeat(32 << 10);
        assert_eq!(of_html(&email, &many).unwrap().asked.len(), 1);
        // Quadratic, these took minutes; read once, well under a second
        // in a debug build.
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let distinct: String = (0..2 * MAX_URLS).map(|n| format!("cid:u{n} ")).collect();
        let urls = cid_urls(&distinct).unwrap();
        assert_eq!(urls.len(), MAX_URLS);
        assert_eq!(urls.first(), Some(&"cid:u0"));
        let long = format!("cid:{} cid:short", "x".repeat(MAX_URL));
        assert_eq!(cid_urls(&long).unwrap(), ["cid:short"]);
    }

    /// Pictures are asked for one at a time, each blob once: the next on
    /// the answer for the one awaited, whether a picture or not; an
    /// answer for another is not taken. A blob two Content-IDs name is
    /// shown for both.
    #[test]
    fn pictures_are_asked_for_one_at_a_time() {
        let mut pictures = asking(&[("b1", "one"), ("b2", "two"), ("b1", "again")]);
        assert_eq!(answer(&mut pictures, "b1", Some(&png(2, 2))), None);
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b1");
        assert_eq!(answer(&mut pictures, "b2", Some(&png(2, 2))), None);
        assert_eq!(answer(&mut pictures, "b1", Some(&png(3, 5))), Some(true));
        assert_eq!(answer(&mut pictures, "b1", Some(&png(3, 5))), None);
        assert_eq!(pictures.count(), 2);
        assert_eq!(
            pictures
                .come()
                .unwrap()
                .named("cid:again")
                .map(|p| p.natural()),
            Some((3, 5))
        );
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b2");
        assert_eq!(answer(&mut pictures, "b2", None), Some(false));
        assert!(pictures.next_ask().is_none());
        assert!(pictures.come().unwrap().named("cid:two").is_none());
    }

    /// A picture come decodes and is named by its `cid:` URL; a body not
    /// a picture, and one whose decoding alone would pass the term, are
    /// not kept; and the pictures kept fill the term, so one whose
    /// decoding does not fit beside them is not kept either.
    #[test]
    fn a_picture_come_is_kept_within_the_term() {
        let pictures = come("a@x", &png(40, 60));
        assert_eq!(pictures.count(), 1);
        // A raster is not charged to what SVG parts may read.
        assert_eq!(pictures.read_left, MESSAGE_SVG_READ);
        let shown = pictures.come().unwrap();
        assert_eq!(shown.count(), 1);
        let inline = shown.named("cid:a%40x").unwrap();
        assert_eq!(inline.natural(), (40, 60));
        assert!(shown.named("cid:b@x").is_none());
        let mut fresh = asking(&[("b1", "a"), ("b2", "b")]);
        fresh.next_ask();
        assert_eq!(
            answer(&mut fresh, "b1", Some(b"not a picture")),
            Some(false)
        );
        // A picture whose reckoned peak passes the term is refused before
        // its pixels: 3000 by 3000 is 36 MB of RGBA alone.
        let huge = header_only(3000, 3000);
        let admission = td_alloc::Alloc::UNLIMITED;
        assert!(matches!(
            td_picture::plan(&admission, td_picture::Format::Png, &huge, LIMITS),
            Err(td_picture::Error::Work(..))
        ));
        fresh.next_ask();
        assert_eq!(answer(&mut fresh, "b2", Some(&huge)), Some(false));
        assert_eq!(fresh.count(), 0);
        let big = png(1600, 1200);
        let blobs: Vec<String> = (0..4).map(|n| format!("b{n}")).collect();
        let parts: Vec<(&str, &str)> = blobs.iter().map(|b| (b.as_str(), b.as_str())).collect();
        let mut filling = asking(&parts);
        let kept: Vec<bool> = blobs
            .iter()
            .map(|blob| {
                filling.next_ask();
                answer(&mut filling, blob, Some(&big)).unwrap()
            })
            .collect();
        assert_eq!(kept.first(), Some(&true));
        assert_eq!(kept.last(), Some(&false));
    }

    /// An SVG part, named by `cid:` from the HTML part's list or the
    /// attachments, is asked for as declared and painted at its natural
    /// size at the window's scale, not decoded as a raster: shown.
    #[test]
    fn an_svg_part_is_painted_at_the_windows_scale() {
        let html = "<img src=cid:logo><img src=cid:mark>";
        let mut email = email(vec![part("b-logo", "image/svg+xml", Some("logo"), None)]);
        email.html_body = Some(vec![part("b-mark", "Image/SVG+XML", Some("mark"), None)]);
        let mut pictures = of_html(&email, html).unwrap();
        let asked: Vec<&str> = pictures.asked.iter().map(|p| p.cid.as_str()).collect();
        assert_eq!(asked, ["mark", "logo"]);
        for (blob, scale) in [("b-mark", 1.0), ("b-logo", 2.0)] {
            assert_eq!(pictures.next_ask().unwrap().blob_id, blob);
            assert_eq!(
                pictures.answered(blob, Some(svg("")), scale),
                Answered::Decoding
            );
            assert_eq!(pictures.settle(), Some(true), "{blob}");
        }
        let come = pictures.come().unwrap();
        let mark = come.named("cid:mark").unwrap();
        let logo = come.named("cid:logo").unwrap();
        assert!(mark.is_painted() && logo.is_painted());
        assert_eq!((mark.picture().width, mark.picture().height), (24, 12));
        assert_eq!((logo.picture().width, logo.picture().height), (48, 24));
        // Its natural size its drawing's, in 1/64 CSS px, at any scale.
        assert_eq!(mark.natural(), (24 * 64, 12 * 64));
        assert_eq!(logo.natural(), mark.natural());
        assert!(pictures.paint_left < MESSAGE_PAINT_WORK);
    }

    /// An SVG job's cancel is the one the page thread gives it: set, the
    /// painting stops and keeps nothing.
    #[test]
    fn an_svg_job_stops_at_its_cancel() {
        let job = || Decode {
            body: svg(""),
            content_type: "image/svg+xml".to_string(),
            attached: false,
            term: Budget::new(TERM).unwrap(),
            scale: 1.0,
            work: MESSAGE_PAINT_WORK,
            reading: MESSAGE_SVG_WORK,
            bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
        };
        assert!(job().run(&AtomicBool::new(false)).inline.is_some());
        assert!(job().run(&AtomicBool::new(true)).inline.is_none());
    }

    /// A message's SVG parts are read within `MESSAGE_SVG_WORK` of
    /// td-svg's work: a part is charged what its reading spent, one past
    /// what is left is refused and charged all of it, as it spent it, and
    /// with none left no SVG part is asked for, though a raster still is.
    #[test]
    fn a_messages_svg_parts_are_read_within_its_work() {
        let job = |reading| Decode {
            body: svg(""),
            content_type: "image/svg+xml".to_string(),
            attached: false,
            term: Budget::new(TERM).unwrap(),
            scale: 1.0,
            work: MESSAGE_PAINT_WORK,
            reading,
            bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
        };
        let read = job(MESSAGE_SVG_WORK).run(&AtomicBool::new(false));
        assert!(read.inline.is_some());
        let spent = MESSAGE_SVG_WORK - read.reading;
        assert!(spent >= svg("").len() as u64, "{spent}");
        let refused = job(spent - 1).run(&AtomicBool::new(false));
        assert!(refused.inline.is_none());
        assert_eq!(refused.reading, 0);
        let html = "<img src=cid:a><img src=cid:b>";
        let message = email(vec![
            part("b-a", "image/svg+xml", Some("a"), None),
            part("b-b", "image/png", Some("b"), None),
        ]);
        let mut pictures = of_html(&message, html).unwrap();
        pictures.reading_left = 0;
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b-b");
        assert!(pictures.next_ask().is_none());
        // What is left is what a part is lent.
        let mut pictures = asking_as(&[("b1", "a")], "image/svg+xml");
        pictures.reading_left = spent - 1;
        pictures.next_ask();
        assert_eq!(answer(&mut pictures, "b1", Some(&svg(""))), Some(false));
        assert_eq!(pictures.reading_left, 0);
    }

    /// A part td-svg refuses is charged the work reading it spent, not
    /// all it was lent: a broken part leaves the next one shown.
    #[test]
    fn a_broken_svg_part_leaves_the_next_shown() {
        let broken = format!("<html><p>{}</p></html>", "x".repeat(4000));
        let mut pictures = asking_as(&[("b1", "a"), ("b2", "b")], "image/svg+xml");
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b1");
        assert_eq!(
            answer(&mut pictures, "b1", Some(broken.as_bytes())),
            Some(false)
        );
        let spent = MESSAGE_SVG_WORK - pictures.reading_left;
        assert!(
            spent >= broken.len() as u64 && spent < 4 * broken.len() as u64,
            "{spent}"
        );
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b2");
        assert_eq!(answer(&mut pictures, "b2", Some(&svg(""))), Some(true));
    }

    /// A decoding is lent all the message has left of its paint work and
    /// td-svg work: none is left meanwhile, and a job lost keeps it.
    #[test]
    fn a_decoding_is_lent_the_messages_work_whole() {
        let mut pictures = asking_as(&[("b1", "a")], "image/svg+xml");
        pictures.next_ask();
        let answered = pictures.answered("b1", Some(svg("")), 1.0);
        assert_eq!(answered, Answered::Decoding);
        assert_eq!((pictures.paint_left, pictures.reading_left), (0, 0));
        assert_eq!(pictures.settle(), Some(true));
        assert!(pictures.reading_left > MESSAGE_SVG_WORK / 2);
    }

    /// A hostile message spends no more of the page thread's time reading
    /// than its work allows: of sixteen parts of children each stepped
    /// over a unit, td-svg's costliest work for its time, about 15.8 Mi
    /// each, only the first two are read, the second refused.
    #[test]
    fn a_hostile_messages_reading_stays_within_its_work() {
        let mut defs = format!("<defs><g id='l0'>{}</g>", "<!>".repeat(1100));
        for n in 1..=3 {
            let uses = format!("<use href='#l{}'/>", n - 1).repeat(24);
            defs.push_str(&format!("<g id='l{n}'>{uses}</g>"));
        }
        let stepped = svg(&format!("{defs}</defs><use href='#l3'/>"));
        let parts: Vec<(String, String)> = (0..MAX_PICTURES)
            .map(|n| (format!("b{n}"), format!("c{n}")))
            .collect();
        let asked: Vec<(&str, &str)> = parts
            .iter()
            .map(|(blob, cid)| (blob.as_str(), cid.as_str()))
            .collect();
        let mut pictures = asking_as(&asked, "image/svg+xml");
        let mut read = Vec::new();
        while let Some(wanted) = pictures.next_ask() {
            let blob = wanted.blob_id.clone();
            read.push(answer(&mut pictures, &blob, Some(&stepped)));
        }
        assert_eq!(read, [Some(true), Some(false)]);
        assert_eq!(pictures.reading_left, 0);
    }

    /// A message of realistic SVG parts is shown whole within its
    /// budgets: a 256 KiB diagram as a tool exports one, and three logos.
    #[test]
    fn a_message_of_a_diagram_and_logos_is_all_shown() {
        let unit = "<g transform='translate(10 20)'><path style='fill:#dbe7f5;stroke:#1c71d8;\
                    stroke-width:1.5' d='M10 10 C20 20 40 5 60 26 S90 40 120 10 L130 60 \
                    Q140 70 150 60 Z'/><text x='12' y='30' font-size='12'>label</text></g>";
        let diagram = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='90'>{}</svg>",
            unit.repeat((256 << 10) / unit.len())
        );
        let logo = svg("<circle cx='6' cy='6' r='5' fill='url(#g)'/>");
        let parts: Vec<(&str, &[u8])> = vec![
            ("d", diagram.as_bytes()),
            ("l1", &logo),
            ("l2", &logo),
            ("l3", &logo),
        ];
        let blobs: Vec<String> = (0..parts.len()).map(|n| format!("b{n}")).collect();
        let asked: Vec<(&str, &str)> = blobs
            .iter()
            .zip(&parts)
            .map(|(blob, (cid, _))| (blob.as_str(), *cid))
            .collect();
        let mut pictures = asking_as(&asked, "image/svg+xml");
        for (blob, (_, body)) in blobs.iter().zip(&parts) {
            assert_eq!(pictures.next_ask().unwrap().blob_id, *blob);
            assert_eq!(
                answer(&mut pictures, blob, Some(body)),
                Some(true),
                "{blob}"
            );
        }
        assert_eq!(pictures.count(), 4);
        assert!(pictures.reading_left > MESSAGE_SVG_WORK / 2);
    }

    /// With the message's paint work spent, no SVG part is asked for, and
    /// none come is read: a drawing of no size, which costs no work to
    /// paint, is kept only while some is left. A raster part is still
    /// asked for.
    #[test]
    fn with_no_paint_work_left_no_svg_is_asked_for_or_read() {
        let empty = b"<svg xmlns='http://www.w3.org/2000/svg' width='0' height='0'/>";
        let job = |work| Decode {
            body: empty.to_vec(),
            content_type: "image/svg+xml".to_string(),
            attached: false,
            term: Budget::new(TERM).unwrap(),
            scale: 1.0,
            work,
            reading: MESSAGE_SVG_WORK,
            bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
        };
        assert!(job(1).run(&AtomicBool::new(false)).inline.is_some());
        assert!(job(0).run(&AtomicBool::new(false)).inline.is_none());
        let html = "<img src=cid:a><img src=cid:b><img src=cid:c>";
        let message = email(vec![
            part("b-a", "image/svg+xml", Some("a"), None),
            part("b-b", "image/png", Some("b"), None),
            part("b-c", "image/svg+xml", Some("c"), None),
        ]);
        let mut pictures = of_html(&message, html).unwrap();
        pictures.paint_left = 0;
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b-b");
        assert!(pictures.next_ask().is_none());
        let mut pictures = of_html(&message, html).unwrap();
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b-a");
    }

    /// A message's SVG parts are read to `MESSAGE_SVG_READ` bytes: of five
    /// parts of 1 MiB, four are asked for and the fifth is not, past the
    /// little their bodies left; a body come is charged its own length,
    /// not the size the message gave it.
    #[test]
    fn a_messages_svg_parts_are_read_to_its_bytes() {
        let mib = 1u64 << 20;
        let cids = ["a", "b", "c", "d", "e"];
        let html: String = cids
            .iter()
            .map(|cid| format!("<img src=cid:{cid}>"))
            .collect();
        let parts: Vec<BodyPart> = cids
            .iter()
            .map(|cid| part(&format!("b-{cid}"), "image/svg+xml", Some(cid), Some(mib)))
            .collect();
        let mut pictures = of_html(&email(parts), &html).unwrap();
        // No drawing: read and refused at once.
        let body = vec![b' '; mib as usize - 1024];
        let mut asked = Vec::new();
        while let Some(wanted) = pictures.next_ask() {
            let blob = wanted.blob_id.clone();
            assert_eq!(answer(&mut pictures, &blob, Some(&body)), Some(false));
            asked.push(blob);
        }
        assert_eq!(asked, ["b-a", "b-b", "b-c", "b-d"]);
        assert_eq!(pictures.read_left, MESSAGE_SVG_READ - 4 * (mib - 1024));
        // A part of no size given is asked for while bytes are left, and
        // fetched for no more than them; a body past them is not read; a
        // part of just what is left is asked for; and with none left,
        // none is.
        let mut pictures = asking_as(&[("b1", "a"), ("b2", "b"), ("b3", "c")], "image/svg+xml");
        pictures.read_left = 10;
        pictures.next_ask();
        assert_eq!(pictures.limit(), 10);
        assert_eq!(answer(&mut pictures, "b1", Some(&svg(""))), Some(false));
        assert_eq!(pictures.read_left, 10);
        assert_eq!(pictures.paint_left, MESSAGE_PAINT_WORK);
        pictures.asked[1].size = Some(10);
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b2");
        pictures.read_left = 0;
        assert!(pictures.next_ask().is_none());
    }

    /// An SVG part larger than td-svg reads is not fetched; a raster part
    /// that large is.
    #[test]
    fn an_svg_part_past_what_td_svg_reads_is_not_fetched() {
        let most = td_picture::MAX_SVG_BODY as u64;
        assert!(most < MAX_BODY);
        let html = "<img src=cid:a><img src=cid:b><img src=cid:c>";
        let message = email(vec![
            part("b-a", "image/svg+xml", Some("a"), Some(most + 1)),
            part("b-b", "image/svg+xml", Some("b"), Some(most)),
            part("b-c", "image/png", Some("c"), Some(most + 1)),
        ]);
        let pictures = of_html(&message, html).unwrap();
        let asked: Vec<&str> = pictures.asked.iter().map(|p| p.blob_id.as_str()).collect();
        assert_eq!(asked, ["b-b", "b-c"]);
    }

    /// An SVG part with a ratio and no size of its own comes as td-svg
    /// paints it, 300 CSS px wide, but is laid by its ratio alone.
    #[test]
    fn an_svg_part_with_a_ratio_alone_is_laid_by_it() {
        let wide = b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 1'>\
                     <rect width='4' height='1' fill='blue'/></svg>";
        let pictures = come_as("a", wide, "image/svg+xml");
        let come = pictures.come().unwrap();
        let inline = come.named("cid:a").unwrap();
        assert_eq!((inline.picture().width, inline.picture().height), (300, 75));
        let intrinsic = inline.intrinsic();
        assert_eq!((intrinsic.width, intrinsic.height), (None, None));
        let side = 1 << 24;
        assert_eq!(intrinsic.ratio, Some((side, side / 4)));
    }

    /// A part declared a raster whose body is markup is no picture: SVG
    /// is never sniffed, so it is not painted, and spends none of the
    /// message's paint work.
    #[test]
    fn a_part_declared_png_whose_body_is_svg_is_not_painted() {
        let mut pictures = asking(&[("b1", "a")]);
        pictures.next_ask();
        assert_eq!(answer(&mut pictures, "b1", Some(&svg(""))), Some(false));
        assert_eq!(pictures.paint_left, MESSAGE_PAINT_WORK);
        assert_eq!(pictures.count(), 0);
    }

    /// An SVG past what its attempts may spend is refused within them:
    /// each of its four attempts held to the first bound, and all
    /// together to the second, the rest of the message's work left for
    /// the next; with none left, the next is not asked for.
    #[test]
    fn an_expensive_svg_is_held_to_its_paint_work() {
        let costly: String = "<rect width='64' height='64' fill='blue'/>".repeat(400);
        let costly = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='64' height='64'>{costly}</svg>"
        );
        let left = 1 << 20;
        for (bounds, most) in [((20_000, left), 4 * 20_000), ((left, 40_000), 40_000)] {
            let mut pictures = asking_as(&[("b1", "a"), ("b2", "b")], "image/svg+xml");
            pictures.paint_left = left;
            pictures.paint_bounds = bounds;
            pictures.next_ask();
            assert_eq!(
                answer(&mut pictures, "b1", Some(costly.as_bytes())),
                Some(false)
            );
            let spent = left - pictures.paint_left;
            assert!(spent > 0 && spent <= most, "{bounds:?}: {spent}");
            pictures.paint_left = 0;
            assert!(pictures.next_ask().is_none());
        }
    }

    /// The pictures a message's SVG parts are painted in name no other
    /// document: an `<image>`, a `<use>` and a fill naming one elsewhere
    /// draw what the SVG draws without them, so nothing they name is
    /// fetched or half-read (td-picture's
    /// `an_svg_picture_names_no_other_document` holds each reference
    /// td-svg would read).
    #[test]
    fn an_svg_parts_references_elsewhere_draw_nothing() {
        let named = svg(
            "<image href='http://e.example/a.png' width='24' height='12'/>\
             <image xlink:href='http://e.example/b.png' width='24' height='12'/>\
             <use href='http://e.example/c.svg#r'/>\
             <rect width='24' height='12' fill='url(http://e.example/d.svg#g)'/>",
        );
        let painted = |body: &[u8]| {
            let pictures = come_as("a", body, "image/svg+xml");
            let come = pictures.come().unwrap();
            come.named("cid:a").unwrap().picture().bgra.to_vec()
        };
        let alone = painted(&svg(""));
        assert_eq!(painted(&named), alone);
        // Blue where its own rect is, nothing elsewhere.
        assert_eq!(alone.get(..4), Some(&[255, 0, 0, 255][..]));
        assert_eq!(alone.get(4 * 20..4 * 21), Some(&[0, 0, 0, 0][..]));
    }

    /// What reading a message's SVG parts costs the page thread before
    /// any of them is painted, each read with one unit of paint work, as
    /// many parts as `MAX_PICTURES`, `MESSAGE_SVG_READ` and
    /// `MESSAGE_SVG_WORK` let a message have read: bodies near td-svg's
    /// `MAX_INPUT`, the bytes the bound, and small bodies costly for
    /// their work, the work the bound. Each message's time and work, and
    /// how its first part's reading ended unbounded. Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_svg_reading() {
        let fit = |unit: &str, bytes: usize| unit.repeat(bytes / unit.len());
        let large = td_picture::MAX_SVG_BODY - 200;
        let small = (MESSAGE_SVG_READ as usize / MAX_PICTURES) - 200;
        // Each child stepped over a unit of td-svg's work, its costliest
        // for the unit: a group of empty comments used 24 by 24 by 24
        // times.
        let stepped = {
            let mut defs = format!("<defs><g id='l0'>{}</g>", "<!>".repeat(1100));
            for n in 1..=3 {
                let uses = format!("<use href='#l{}'/>", n - 1).repeat(24);
                defs.push_str(&format!("<g id='l{n}'>{uses}</g>"));
            }
            format!("{defs}</defs><use href='#l3'/>")
        };
        let attributes = {
            let tag: String = (0..255).map(|n| format!(" a{n}='0'")).collect();
            fit(&format!("<rect{tag}/>"), large)
        };
        let deep = format!("{}{}", "<g>".repeat(58), fit("</x>", large - 200));
        // 255 valueless attributes a tag of one or two letters, which
        // td-html compares with each other: its steps, not td-svg's, the
        // cost; and in `<body>` tags, which td-html merges into the
        // document's body.
        let short_tag: String = (0..255usize)
            .map(|n| match n {
                0..26 => format!(" {}", char::from(b'a' + n as u8)),
                _ => format!(
                    " {}{}",
                    char::from(b'a' + (n / 26) as u8),
                    char::from(b'a' + (n % 26) as u8)
                ),
            })
            .collect();
        let short = |bytes: usize| fit(&format!("<x{short_tag}/>"), bytes);
        let bodies = |bytes: usize| fit(&format!("<body{short_tag}>"), bytes);
        // A `<b>` of 255 attributes left open, which each paragraph after
        // reconstructs: td-html clones its attributes 2000 times.
        let clones = {
            let attributes: String = (0..255).map(|n| format!(" a{n}=v")).collect();
            format!("<p><b{attributes}>x</p>{}", "<p>x</p>".repeat(2000))
        };
        // Each element visited is 8 units of td-svg's work, costlier for
        // its time than a child stepped over: 14 rects used 16 by 16 by
        // 16 times.
        let visits = {
            let mut defs = format!("<defs><g id='l0'>{}</g>", "<rect/>".repeat(14));
            for n in 1..=3 {
                let uses = format!("<use href='#l{}'/>", n - 1).repeat(16);
                defs.push_str(&format!("<g id='l{n}'>{uses}</g>"));
            }
            format!("{defs}</defs><use href='#l3'/>")
        };
        let path = format!("<path d='M0 0{}'/>", fit(" L1 1", large - 20));
        let uses = format!(
            "<defs><g id='a'>{}</g></defs>{}",
            "<rect width='1' height='1'/>".repeat(64),
            fit("<use href='#a'/>", large - 2000)
        );
        let universal = |rules: usize| {
            let sheet = format!("<style>{}</style>", "*{fill:red}".repeat(rules));
            let rects = fit("<rect width='1' height='1'/>", small - sheet.len());
            format!("{sheet}{rects}")
        };
        let declarations = {
            let sheet = format!(
                "<style>{}</style>",
                "*{fill:red;stroke:blue;opacity:.5;stroke-width:2}".repeat(500)
            );
            let rects = fit("<rect width='1' height='1'/>", small - sheet.len());
            format!("{sheet}{rects}")
        };
        let classes = {
            let sheet = format!(
                "<style>{}</style>",
                ".a.b.c.d.e.f.g.h{fill:red}".repeat(500)
            );
            let rects = fit(
                "<rect class='a b c d e f g h' width='1' height='1'/>",
                small - sheet.len(),
            );
            format!("{sheet}{rects}")
        };
        let pseudo = {
            let sheet = format!(
                "<style>{}</style>",
                "rect:first-child:last-child:not(.x){fill:red}".repeat(500)
            );
            let rects = fit("<rect width='1' height='1'/>", small - sheet.len());
            format!("{sheet}{rects}")
        };
        let descendants = {
            let sheet = format!("<style>{}</style>", "g g g g rect{fill:red}".repeat(1000));
            let nested = format!("{}{}", "<g>".repeat(60), "</g>".repeat(60));
            let groups = fit(
                &nested.replacen("</g>", "<rect/></g>", 1),
                small - sheet.len(),
            );
            format!("{sheet}{groups}")
        };
        // td-html reads each unknown character reference as text.
        let references =
            |unit: &str, bytes: usize| format!("<desc>{}</desc>", fit(unit, bytes - 20));
        let half_references = {
            let sheet = format!("<style>{}</style>", "*{fill:red}".repeat(500));
            let rects = fit("<rect width='1' height='1'/>", small / 2 - sheet.len());
            let text = references("&CounterClockwiseContourIntegra ", small / 2);
            format!("{text}{sheet}{rects}")
        };
        let fan_out = {
            let mut defs = format!(
                "<g id='g0'>{}</g>",
                "<rect width='1' height='1'/>".repeat(16)
            );
            for n in 1..40 {
                let before = n - 1;
                defs.push_str(&format!(
                    "<g id='g{n}'><use href='#g{before}'/><use href='#g{before}'/></g>"
                ));
            }
            format!("<defs>{defs}</defs><use href='#g39'/>")
        };
        for (name, inner) in [
            ("stepped children", stepped),
            ("element visits", visits),
            ("formatting clones, 18 KiB", clones),
            ("runs of <, large", fit("<", large)),
            ("255 short attributes a tag, small", short(small)),
            ("255 short attributes a tag, large", short(large)),
            ("<body> of 255 short attributes, small", bodies(small)),
            ("<body> of 255 short attributes, large", bodies(large)),
            ("255 attributes a tag", attributes),
            ("58 deep and end tags", deep),
            (
                "a diagram",
                fit(
                    "<g transform='translate(10 20)'><path style='fill:#dbe7f5;\
                     stroke:#1c71d8;stroke-width:1.5' d='M10 10 C20 20 40 5 60 26 S90 40 \
                     120 10 L130 60 Q140 70 150 60 Z'/><text x='12' y='30' \
                     font-size='12'>label</text></g>",
                    small,
                ),
            ),
            ("rects", fit("<rect width='1' height='1'/>", large)),
            (
                "styled rects",
                fit(
                    "<rect class='a b' style='fill:red;stroke:blue' width='1' height='1'/>",
                    large,
                ),
            ),
            (
                "a sheet",
                format!(
                    "<style>{}</style>",
                    fit(
                        "g rect.a > rect, svg g.b rect:first-child{fill:red}",
                        large - 20
                    )
                ),
            ),
            ("one path", path),
            ("uses", uses),
            ("500 universal rules", universal(500)),
            ("4000 universal rules", universal(4000)),
            ("declarations", declarations),
            ("classes", classes),
            ("pseudo-classes", pseudo),
            ("descendants", descendants),
            ("use fan-out", fan_out),
            (
                "unknown references, small",
                references("&CounterClockwiseContourIntegra ", small),
            ),
            (
                "unknown references, large",
                references("&notanentity;", large),
            ),
            ("half references, half a sheet", half_references),
        ] {
            let body = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'>{inner}</svg>"
            );
            assert!(body.len() <= td_picture::MAX_SVG_BODY, "{name}");
            let parts = (MESSAGE_SVG_READ as usize / body.len()).min(MAX_PICTURES);
            let ended = {
                let mut work = 1;
                let paint = td_picture::Paint {
                    scale: 1.0,
                    least: td_picture::LEAST_SHARE,
                    object: None,
                    color: td_picture::BLACK,
                    inline: false,
                    each: PICTURE_PAINT_WORK,
                    work: &mut work,
                    reading: &mut { u64::MAX },
                    cancel: &AtomicBool::new(false),
                    total: PICTURE_PAINT_TOTAL,
                    bytes: None,
                    pixels: None,
                };
                let term = Budget::new(TERM).unwrap();
                match td_picture::paint_inline(body.as_bytes(), &term, LIMITS, paint) {
                    Ok(_) => "painted".to_string(),
                    Err(e) => format!("{e:?}"),
                }
            };
            let mut reading = MESSAGE_SVG_WORK;
            let mut read = 0;
            let started = std::time::Instant::now();
            while read < parts && reading > 0 {
                let job = Decode {
                    body: body.clone().into_bytes(),
                    content_type: "image/svg+xml".to_string(),
                    attached: false,
                    term: Budget::new(TERM).unwrap(),
                    scale: 1.0,
                    work: 1,
                    reading,
                    bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
                };
                reading = job.run(&AtomicBool::new(false)).reading;
                read += 1;
            }
            println!(
                "{name}: {read} x {} KiB, {:.2?}, {:.1} Mi of td-svg's work ({ended})",
                body.len() >> 10,
                started.elapsed(),
                (MESSAGE_SVG_WORK - reading) as f64 / f64::from(1u32 << 20),
            );
        }
    }

    /// The host measurement behind README "Memory"'s page-thread time for
    /// a message's SVG parts: pictures costlier than their work, painted
    /// one after another as the view asks, until `MESSAGE_PAINT_WORK` is
    /// spent; each one's time and work, and the whole. Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_message_paint() {
        for (name, shape) in [
            (
                "translucent fills",
                "<rect width='1600' height='1200' fill='blue' opacity='0.5'/>",
            ),
            (
                "strokes",
                "<circle cx='800' cy='600' r='560' fill='none' stroke='blue' \
                 stroke-width='40' stroke-dasharray='7 3'/>",
            ),
            (
                "gradients",
                "<rect width='1600' height='1200' fill='url(#g)'/>",
            ),
        ] {
            let costly = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='1600' height='1200'>\
                 <defs><linearGradient id='g'><stop stop-color='red'/>\
                 <stop offset='1' stop-color='blue' stop-opacity='0.5'/></linearGradient></defs>\
                 {}</svg>",
                shape.repeat(200)
            );
            let blobs: Vec<String> = (0..MAX_PICTURES).map(|n| format!("b{n}")).collect();
            let parts: Vec<(&str, &str)> = blobs.iter().map(|b| (b.as_str(), b.as_str())).collect();
            let mut pictures = asking_as(&parts, "image/svg+xml");
            let started = std::time::Instant::now();
            let mut painted = 0;
            for blob in &blobs {
                if pictures.paint_left == 0 {
                    break;
                }
                pictures.next_ask();
                painted += 1;
                answer(&mut pictures, blob, Some(costly.as_bytes()));
            }
            println!(
                "{name}: {painted} pictures, {:.1} Mi of {} Mi, {:.0?}",
                (MESSAGE_PAINT_WORK - pictures.paint_left) as f64 / f64::from(1u32 << 20),
                MESSAGE_PAINT_WORK >> 20,
                started.elapsed()
            );
        }
    }
}
