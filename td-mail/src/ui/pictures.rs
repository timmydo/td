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
//! page lays one without a picture. The parts asked for by `cid:` are
//! those the page's `img`s name, as td-page lists them, once the page is
//! made, never a `cid:` URL elsewhere in the HTML. The page's inline
//! drawings are painted on the page thread too, at the boxes its layout
//! gives them, within the same SVG bounds; they fetch nothing and take
//! none of the places.
//!
//! Beside them, the message's attachments that are pictures (README
//! "Attachment pictures"), as its metadata lists them, at most
//! `MAX_PICTURES` more, within the same terms: each no larger than
//! `MAX_ATTACHMENT_BODY`, a JPEG decoded within `ATTACHMENT_JPEG_WORK`
//! and another within `TERM`, kept by their place among them for td-mail's
//! own markup below the message to name (`attachment_src`), never for
//! the message's HTML.

use std::sync::atomic::AtomicBool;

use crate::jmap::types::{BodyPart, Email};
use crate::ui::worker::{self, Job, Pending, Taken};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_html::document::NodeId;
use td_page::inline::{Blank, Inline};
use td_page::page::Laid;
use td_page::tree::Tree;

/// The largest picture a message's part is fetched for.
pub const MAX_BODY: u64 = 2 << 20;
/// The most pictures one message asks for: the places its fetches take.
/// Its inline drawings, fetched from nowhere, take none: td-page's own
/// list of a page's pictures bounds them (`td_page::inline::MAX_PICTURES`).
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
/// The longest `img` `src` matched against the parts, and the most parts
/// matched: hostile HTML or a message of many parts costs a bounded scan
/// of td-page's bounded list of its pictures.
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
/// Another format may hold `TERM`, as a `cid:` picture may: a 1920x1080
/// PNG whole, about 18 MB, and a larger PNG that is not interlaced at
/// the largest reduced size within it.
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
    /// Its index among the message's attachments, which the A list and
    /// a press on its picture open.
    pub part: usize,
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
    /// Whether the message's page was read for the pictures it names
    /// (`name`): once.
    paged: bool,
    /// The page's inline drawings, by node, until their painting is
    /// asked (`draw`), and those painted, charged to `term`.
    drawings: Option<BudgetVec<NodeId>>,
    drawn: BudgetVec<(NodeId, BudgetShared<Inline>)>,
    /// Their painting, lent the SVG bounds whole as a decoding is: no
    /// part is asked for meanwhile.
    drawing: Option<Pending<Draw, Drew>>,
    /// Those first painted measured only, their box with no area yet,
    /// to paint once more at the box the page laid with them gives
    /// (`draw_again`): no part is asked for meanwhile either.
    again: Option<BudgetVec<NodeId>>,
    /// Whether `drawing` is that painting again.
    drawing_again: bool,
    /// How many were painted again: each one more come.
    repainted: usize,
}

/// What painting the drawings again does (`Pictures::draw_again`).
#[derive(Debug, PartialEq)]
pub enum Redraw {
    /// Nothing: none waits to be painted again, or a job is out.
    Nothing,
    /// Asked of the page thread: its answer comes by `poll`.
    Painting,
    /// Those waiting stay as they are, unpainted: the parts may be
    /// asked for.
    Given,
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
            let painted = td_picture::paint_inline(&self.body, &self.term, LIMITS, paint).ok()?;
            Inline::from_painted(painted, None)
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

/// A message's inline drawings to paint on the page thread into its
/// term, each written out of `tree` and painted as td-web paints one
/// (td-picture's `Paint::inline`): in its box's color, at its box in CSS
/// px at `scale`, within the SVG bounds left, `work`, `reading` and
/// `read`, each attempt and all of a drawing's held to `bounds`.
pub struct Draw {
    tree: BudgetShared<Tree>,
    each: BudgetVec<ToDraw>,
    /// Where those painted go, room made for each by the caller.
    drawn: Option<BudgetVec<(NodeId, BudgetShared<Inline>)>>,
    term: Budget,
    scale: f64,
    work: u64,
    reading: u64,
    read: u64,
    bounds: (u64, u64),
}

/// A drawing to paint: its node, its box's color and its box.
struct ToDraw {
    node: NodeId,
    color: [u8; 4],
    object: Option<(f64, f64)>,
}

/// The drawings painted, by node, and the bounds left.
pub struct Drew {
    drawn: Option<BudgetVec<(NodeId, BudgetShared<Inline>)>>,
    left: u64,
    reading: u64,
    read: u64,
}

impl Draw {
    /// Each drawing in turn until `cancel`: written out within what
    /// td-svg reads, its markup's length charged to what is left of
    /// `MESSAGE_SVG_READ` before it is read, and none read once the paint
    /// work is spent; one td-picture refuses is left blank.
    pub fn run(mut self, cancel: &AtomicBool) -> Drew {
        let mut drawn = self.drawn.take();
        let mut drew = Drew {
            drawn: None,
            left: self.work,
            reading: self.reading,
            read: self.read,
        };
        for each in self.each.iter() {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let Some(inline) = self.one(each, &mut drew, cancel) else {
                continue;
            };
            // Room was made for each.
            let pushed = drawn
                .as_mut()
                .is_some_and(|drawn| drawn.push_within_capacity((each.node, inline)).is_ok());
            if !pushed {
                break;
            }
        }
        drew.drawn = drawn;
        drew
    }

    fn one(
        &self,
        each: &ToDraw,
        drew: &mut Drew,
        cancel: &AtomicBool,
    ) -> Option<BudgetShared<Inline>> {
        // With an allowance spent, none is read: not written out either.
        if drew.left == 0 || drew.reading == 0 || drew.read == 0 {
            return None;
        }
        let mut markup = BudgetString::new(&self.term).ok()?;
        self.tree
            .svg_markup(each.node, &mut markup, td_picture::MAX_SVG_BODY)
            .ok()?;
        let length = u64::try_from(markup.len()).ok()?;
        // Neither its bytes nor its work taken unless both cover it:
        // td-svg's first charge is the markup's length, and one that
        // cannot pay it would spend the work left refusing it.
        if length > drew.read || length > drew.reading {
            return None;
        }
        drew.read -= length;
        let paint = td_picture::Paint {
            scale: self.scale,
            least: td_picture::LEAST_SHARE,
            object: each.object,
            color: each.color,
            inline: true,
            each: self.bounds.0,
            work: &mut drew.left,
            reading: &mut drew.reading,
            cancel,
            total: self.bounds.1,
            // Read again at the box its ratio gives, from what is left.
            bytes: Some(&mut drew.read),
            pixels: None,
        };
        let painted =
            td_picture::paint_inline(markup.as_bytes(), &self.term, LIMITS, paint).ok()?;
        drop(markup);
        BudgetShared::new(&self.term, Inline::from_painted(painted, None)).ok()
    }
}

/// The pictures come, as a page laid on the page thread names them.
pub struct Come {
    named: Vec<(String, BudgetShared<Inline>)>,
    /// The attachments' pictures, by their place among those shown.
    attached: Vec<(usize, BudgetShared<Inline>)>,
    drawn: BudgetVec<(NodeId, BudgetShared<Inline>)>,
    fitted: Budget,
    /// `Pictures::count` when it was taken.
    count: usize,
    /// How many drawings had been painted again.
    repainted: usize,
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
pub const ATTACHMENT_SRC_BYTES: usize = ATTACHMENT_SCHEME.len() + usize::MAX.ilog10() as usize + 1;

pub fn attachment_src(at: usize, buffer: &mut [u8; ATTACHMENT_SRC_BYTES]) -> Option<&str> {
    use std::io::Write;
    let mut rest = buffer.as_mut_slice();
    write!(rest, "{ATTACHMENT_SCHEME}{at}").ok()?;
    let used = ATTACHMENT_SRC_BYTES - rest.len();
    std::str::from_utf8(buffer.get(..used)?).ok()
}

/// The place td-mail's own `src` names, `attachment_src`'s inverse.
pub fn attachment_place(src: &str) -> Option<usize> {
    src.strip_prefix(ATTACHMENT_SCHEME)?.parse().ok()
}

impl Come {
    /// How many had come, as `Pictures::count` says: drawings painted
    /// among them, each painted again once more, so a page laid with
    /// these is laid with all that had.
    pub fn count(&self) -> usize {
        self.count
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
        let at = attachment_place(src)?;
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

    /// Inline drawing `node`'s painting, if it has come.
    pub fn drawn(&self, node: NodeId) -> Option<&BudgetShared<Inline>> {
        self.drawn
            .iter()
            .find_map(|(at, inline)| (*at == node).then_some(inline))
    }

    /// The picture `tree`'s picture `node` shows among `names`': the one
    /// its `src` names, or for the message's page its drawing painted.
    pub fn at(&self, names: Names, tree: &Tree, node: NodeId) -> Option<&BudgetShared<Inline>> {
        let named = tree.src(node).and_then(|src| self.of(names, src));
        match names {
            Names::Cid => named.or_else(|| self.drawn(node)),
            Names::Attached => named,
        }
    }

    /// How many drawings had been painted again when these were taken:
    /// a page laid with fewer is laid again, though it names no more.
    pub fn repainted(&self) -> usize {
        self.repainted
    }

    /// The term a layout's fitted copies are charged to.
    pub fn fitted(&self) -> &Budget {
        &self.fitted
    }
}

impl Pictures {
    /// `email`'s pictures: its attachments that are pictures, as its
    /// metadata lists them, at most `MAX_PICTURES`, and, with its page,
    /// `tree`, the pictures it names (`name`); to be asked for, its HTML
    /// page not yet shown (`show_html`). They are kept in `term` and their
    /// fitted copies in `fitted`, the caller's (`TERM` and `FITTED`), the
    /// drawings' bookkeeping charged to `term`. None when there are none,
    /// or when td-alloc refuses.
    pub fn of(email: &Email, tree: Option<&Tree>, term: Budget, fitted: Budget) -> Option<Self> {
        let mut pictures = Self {
            email: td_alloc::string_in(&term, &email.id).ok()?,
            html_shown: false,
            asked: Vec::new(),
            waiting: None,
            shown: Vec::new(),
            decoding: None,
            drawn: BudgetVec::new(&term).ok()?,
            term,
            fitted,
            paint_left: MESSAGE_PAINT_WORK,
            read_left: MESSAGE_SVG_READ,
            reading_left: MESSAGE_SVG_WORK,
            paint_bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
            paged: false,
            drawings: None,
            drawing: None,
            again: None,
            drawing_again: false,
            repainted: 0,
        };
        pictures.attach(email)?;
        if let Some(tree) = tree {
            pictures.name(email, Some(tree))?;
        }
        (!pictures.asked.is_empty() || pictures.drawings.is_some()).then_some(pictures)
    }

    /// Reads the message's page, `tree`, once, for the pictures it names:
    /// the parts its `img`s name by `cid:` URL, at most `MAX_PICTURES`,
    /// and its inline drawings, to be painted (`draw`). A `cid:` URL
    /// anywhere else, a drawing's `<image>`, a `url()` or a link, names
    /// none; a page refused, no tree, names none at all. An attachment it
    /// names is its page's to show, and no longer counts among the
    /// attachments' places. A blob fetched already is not again, its
    /// picture shown for the new names too. Whether it names any, and so
    /// changes what the page and the band show; none when td-alloc
    /// refuses.
    pub fn name(&mut self, email: &Email, tree: Option<&Tree>) -> Option<bool> {
        if std::mem::replace(&mut self.paged, true) {
            return Some(false);
        }
        let Some(tree) = tree else {
            return Some(false);
        };
        let mut urls: Vec<&str> = Vec::new();
        let mut drawings =
            td_alloc::BudgetVec::with_capacity(&self.term, tree.pictures().len()).ok()?;
        for &node in tree.pictures() {
            if tree.drawing(node) {
                // Within the capacity of one per picture.
                drawings.push_within_capacity(node).ok()?;
                continue;
            }
            let Some(src) = tree.src(node).filter(|src| src.len() <= MAX_URL) else {
                continue;
            };
            if !urls.contains(&src) {
                td_alloc::push_in(&self.term, &mut urls, src).ok()?;
            }
        }
        // A part among the attachments is fetched as an attachment is.
        let parts = [
            (email.html_body.as_deref(), MAX_BODY),
            (email.attachments.as_deref(), MAX_ATTACHMENT_BODY),
        ];
        let listed = parts
            .into_iter()
            .flat_map(|(list, most)| list.into_iter().flatten().map(move |part| (part, most)));
        let mut cids = 0;
        if !urls.is_empty() {
            for (part, most) in listed.take(MAX_PARTS) {
                if cids >= MAX_PICTURES {
                    break;
                }
                let Some(mut wanted) = wanted(&self.term, part, &urls, most).ok()? else {
                    continue;
                };
                if self
                    .asked
                    .iter()
                    .any(|had| had.attached.is_none() && had.cid == wanted.cid)
                {
                    continue;
                }
                let blob = wanted.blob_id.as_str();
                let tried = self
                    .asked
                    .iter()
                    .any(|had| had.tried && had.blob_id == blob);
                let had = self
                    .shown
                    .iter()
                    .find(|(at, _)| blob_of(&self.asked, *at) == blob)
                    .map(|(_, inline)| inline.try_clone());
                wanted.tried = tried;
                let at = self.asked.len();
                td_alloc::push_in(&self.term, &mut self.asked, wanted).ok()?;
                if let Some(inline) = had {
                    td_alloc::push_in(&self.term, &mut self.shown, (at, inline.ok()?)).ok()?;
                }
                cids += 1;
            }
        }
        self.drawings = (!drawings.is_empty()).then_some(drawings);
        self.attach(email)?;
        Some(cids > 0 || self.drawings.is_some())
    }

    /// The drawings waiting to be painted, or painted again, let go
    /// unpainted: the page that would lay them was refused, and names
    /// none.
    pub fn forgo_drawings(&mut self) {
        self.drawings = None;
        self.again = None;
    }

    /// The attachments that are pictures, by their places, as the
    /// `cid:` parts asked for so far name them: those named are their
    /// page's to show, and counted apart from the others, each one of
    /// them, which bound them, so inline images crowd out no photo. An
    /// attachment already listed keeps its place, as a page's names only
    /// free places; one newly within them is added, its blob tried if it
    /// was.
    fn attach(&mut self, email: &Email) -> Option<()> {
        let mut at = 0;
        let mut own = 0;
        let parts = email.attachments.iter().flatten().take(MAX_PARTS);
        for (index, part) in parts.enumerate() {
            let Some(mut wanted) = attachment(&self.term, part, at, index).ok()? else {
                continue;
            };
            let blob = wanted.blob_id.as_str();
            let place = |had: &Wanted| had.attached.as_ref().map(|attached| attached.at);
            // A blob attached twice is shown once, at its first place.
            if self
                .asked
                .iter()
                .any(|had| had.blob_id == blob && place(had).is_some_and(|place| place != at))
            {
                continue;
            }
            let in_html = self
                .asked
                .iter()
                .any(|had| had.attached.is_none() && had.blob_id == blob);
            // Past the count, one the HTML names is still its blob's
            // attachment entry, wherever it is listed.
            if !in_html && own >= MAX_PICTURES {
                continue;
            }
            let tried = self
                .asked
                .iter()
                .any(|had| had.tried && had.blob_id == blob);
            let listed = self
                .asked
                .iter_mut()
                .find(|had| had.blob_id == blob && place(had) == Some(at));
            match listed.and_then(|had| had.attached.as_mut()) {
                Some(attached) => attached.in_html = in_html,
                None => {
                    if let Some(attached) = wanted.attached.as_mut() {
                        attached.in_html = in_html;
                    }
                    wanted.tried = tried;
                    td_alloc::push_in(&self.term, &mut self.asked, wanted).ok()?;
                }
            }
            at += 1;
            if !in_html {
                own += 1;
            }
        }
        Some(())
    }

    /// Asks the page thread, once, to paint the inline drawings at the
    /// boxes `laid`, the layout of the page `tree` is, gives them, each in
    /// its box's color at the layout's scale, lent what is left of the
    /// paint work, `MESSAGE_SVG_WORK` and `MESSAGE_SVG_READ`: a drawing
    /// with no box is skipped, and none asked when no part is asked or
    /// decoding yet, so no two jobs are lent them. Whether it was asked.
    pub fn draw(&mut self, tree: &BudgetShared<Tree>, laid: &Laid) -> bool {
        if !self.idle() {
            return false;
        }
        let Some(drawings) = self.drawings.take() else {
            return false;
        };
        self.ask_draw(&drawings, tree, laid)
    }

    /// Asks the page thread, once, to paint again the drawings first
    /// painted measured only, at the boxes `laid`, a layout of `tree`
    /// laying them so, gives them now, under what is left of the same
    /// bounds: their measuring spent only reading. One still with no box
    /// of an area, or refused for the bounds, stays blank; none is
    /// painted a third time.
    pub fn draw_again(&mut self, tree: &BudgetShared<Tree>, laid: &Laid) -> Redraw {
        if !self.idle() {
            return Redraw::Nothing;
        }
        let Some(again) = self.again.take() else {
            return Redraw::Nothing;
        };
        if self.ask_draw(&again, tree, laid) {
            self.drawing_again = true;
            Redraw::Painting
        } else {
            Redraw::Given
        }
    }

    /// Asks the page thread to paint `drawings` as `laid` lays them,
    /// lent what is left of the bounds: whether it was asked.
    fn ask_draw(&mut self, drawings: &[NodeId], tree: &BudgetShared<Tree>, laid: &Laid) -> bool {
        let Ok((each, drawn)) = batch(drawings, laid, &self.term) else {
            return false;
        };
        if each.is_empty() {
            return false;
        }
        let (Ok(tree), Ok(term)) = (tree.try_clone(), self.term.try_clone()) else {
            return false;
        };
        let job = Draw {
            tree,
            each,
            drawn: Some(drawn),
            term,
            scale: f64::from(laid.want.scale.max(1)),
            work: self.paint_left,
            reading: self.reading_left,
            read: self.read_left,
            bounds: self.paint_bounds,
        };
        let Some(pending) = worker::ask(job, Job::Draw) else {
            return false;
        };
        self.paint_left = 0;
        self.reading_left = 0;
        self.read_left = 0;
        self.drawing = Some(pending);
        true
    }

    /// Whether these are message `email`'s.
    pub fn of_email(&self, email: &str) -> bool {
        self.email == email
    }

    /// Build the request before marking its blob as awaiting a reply.
    pub fn next_fetch(&mut self) -> Option<crate::backend::BackendCommand> {
        self.next_ask()?;
        let at = self.waiting.take()?;
        let part = self.asked.get(at)?;
        let email_id = td_alloc::string_in(&self.term, &self.email).ok()?;
        let blob_id = td_alloc::string_in(&self.term, &part.blob_id).ok()?;
        let content_type = td_alloc::string_in(&self.term, &part.content_type).ok()?;
        self.waiting = Some(at);
        Some(crate::backend::BackendCommand::FetchPicture {
            email_id,
            blob_id,
            content_type,
            limit: self.limit(),
        })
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
    pub fn attachments(
        &self,
        admission: &impl td_alloc::Reservations,
    ) -> Option<Vec<(usize, String)>> {
        let mut names = Vec::new();
        for (at, name) in self.below() {
            let name = td_alloc::string_in(admission, name).ok()?;
            td_alloc::push_in(admission, &mut names, (at, name)).ok()?;
        }
        Some(names)
    }

    /// `attachments`, not copied.
    pub fn below(&self) -> impl Iterator<Item = (usize, &str)> {
        self.asked
            .iter()
            .filter(|part| self.wanted_now(part))
            .filter_map(|part| part.attached.as_ref())
            .map(|attached| (attached.at, attached.name.as_str()))
    }

    /// Whether the message has attachments that are pictures, shown
    /// below it or not: its page's names leave this as it is.
    pub fn any_attachment(&self) -> bool {
        self.asked.iter().any(|part| part.attached.is_some())
    }

    /// The index among the message's attachments of the one shown at
    /// `place` below it.
    pub fn attachment_part(&self, place: usize) -> Option<usize> {
        self.asked
            .iter()
            .filter_map(|part| part.attached.as_ref())
            .find(|attached| attached.at == place)
            .map(|attached| attached.part)
    }

    /// Whether any attachment is shown below the message.
    pub fn any_attached(&self) -> bool {
        self.asked
            .iter()
            .any(|part| part.attached.is_some() && self.wanted_now(part))
    }

    /// Whether none is awaited or decoding, nor the drawings painting:
    /// the next may be asked for, no job lent the bounds.
    pub fn idle(&self) -> bool {
        self.waiting.is_none() && self.decoding.is_none() && self.drawing.is_none()
    }

    /// The next part to fetch as the page is shown, now awaited: each
    /// blob once, though several Content-IDs or an attachment name it;
    /// none when all have been. An SVG part is not fetched once the
    /// message's paint work or `MESSAGE_SVG_WORK` is spent, as it could
    /// not be painted or read, nor when its size is past what is left of
    /// `MESSAGE_SVG_READ`, as it would not be read.
    pub fn next_ask(&mut self) -> Option<&Wanted> {
        self.waiting = None;
        // With the page shown, none is asked before it names its own,
        // which go first. The drawings hold the SVG bounds: none is asked
        // while they paint, nor, with the page shown, before they are
        // painted, again too when one was measured only.
        if self.drawing.is_some()
            || (self.html_shown && (!self.paged || self.drawings.is_some() || self.again.is_some()))
        {
            return None;
        }
        loop {
            // The `cid:` parts first, then the attachments.
            let untried = |part: &Wanted| !part.tried && self.wanted_now(part);
            let at = self
                .asked
                .iter()
                .position(|part| part.attached.is_none() && untried(part))
                .or_else(|| self.asked.iter().position(untried))?;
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
            content_type: td_alloc::string_in(&self.term, &part.content_type).ok()?,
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
        if let Some(pending) = self.drawing.as_ref() {
            let drew = match pending.take() {
                Taken::Waiting => return None,
                Taken::Done(drew) => Some(drew),
                Taken::Lost => None,
            };
            self.drawing = None;
            let Some(drew) = drew else {
                return Some(false);
            };
            self.paint_left = drew.left;
            self.reading_left = drew.reading;
            self.read_left = drew.read;
            let again = std::mem::take(&mut self.drawing_again);
            let Some(drawn) = drew.drawn else {
                return Some(false);
            };
            if again {
                return Some(self.repaint(drawn));
            }
            self.again = measured(&drawn, &self.term);
            let kept = !drawn.is_empty();
            self.drawn = drawn;
            return Some(kept);
        }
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

    /// The drawings painted again, `drawn`, each in place of the one
    /// measured only, which one measured only again stays: whether any
    /// was.
    fn repaint(&mut self, drawn: BudgetVec<(NodeId, BudgetShared<Inline>)>) -> bool {
        let mut painted = 0usize;
        for (node, inline) in drawn {
            if inline.blank().is_some() {
                continue;
            }
            if let Some(slot) = self.drawn.iter_mut().find(|(at, _)| *at == node) {
                slot.1 = inline;
                painted += 1;
            }
        }
        self.repainted = self.repainted.saturating_add(painted);
        painted > 0
    }

    /// The term the pictures, and their bookkeeping, are kept in.
    #[cfg(test)]
    pub fn term(&self) -> &Budget {
        &self.term
    }

    /// Whether a picture is decoding, or the drawings painting.
    pub fn decoding(&self) -> bool {
        self.decoding.is_some() || self.drawing.is_some()
    }

    /// `poll`, waited for.
    #[cfg(test)]
    pub fn settle(&mut self) -> Option<bool> {
        self.wait_decoded();
        self.poll()
    }

    /// Waits until the picture decoding, or the drawings painting, if
    /// one is, has done.
    #[cfg(test)]
    pub fn wait_decoded(&self) {
        if let Some(pending) = self.drawing.as_ref() {
            pending.wait_ready();
        }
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
            if td_alloc::push_in(&self.term, &mut self.shown, (index, shared)).is_err() {
                break;
            }
            kept = true;
        }
        kept
    }

    /// How many have come, drawings painted among them, and each painted
    /// again once more: a page laid with fewer is laid again.
    pub fn count(&self) -> usize {
        self.shown.len() + self.drawn.len() + self.repainted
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
                Some(Attached { at, .. }) => {
                    td_alloc::push_in(&self.term, &mut attached, (*at, inline)).ok()?
                }
                None => {
                    let cid = td_alloc::string_in(&self.term, &part.cid).ok()?;
                    td_alloc::push_in(&self.term, &mut named, (cid, inline)).ok()?;
                }
            }
        }
        let mut drawn = td_alloc::BudgetVec::with_capacity(&self.term, self.drawn.len()).ok()?;
        for (node, inline) in self.drawn.iter() {
            drawn
                .push_within_capacity((*node, inline.try_clone().ok()?))
                .ok()?;
        }
        Some(Come {
            named,
            attached,
            drawn,
            fitted: self.fitted.try_clone().ok()?,
            count: self.count(),
            repainted: self.repainted,
        })
    }
}

/// Those of `drawn` measured only, to paint again, charged to `term`:
/// none when there are none, or `term` refuses their list, as they then
/// stay blank.
fn measured(drawn: &[(NodeId, BudgetShared<Inline>)], term: &Budget) -> Option<BudgetVec<NodeId>> {
    let is_measured = |inline: &BudgetShared<Inline>| inline.blank() == Some(Blank::Measured);
    let count = drawn
        .iter()
        .filter(|(_, inline)| is_measured(inline))
        .count();
    if count == 0 {
        return None;
    }
    let mut again = td_alloc::BudgetVec::with_capacity(term, count).ok()?;
    for (node, inline) in drawn {
        if is_measured(inline) {
            again.push_within_capacity(*node).ok()?;
        }
    }
    Some(again)
}

/// The batch of `drawings` to paint as `laid` lays them, charged to
/// `term`: each with a box in its box's color, at the box in CSS px its
/// layout first gives it, found in one pass over what it replaced
/// (`Laid::replaced_boxes`); and room for each one painted.
#[allow(clippy::type_complexity)]
fn batch(
    drawings: &[NodeId],
    laid: &Laid,
    term: &Budget,
) -> Result<(BudgetVec<ToDraw>, BudgetVec<(NodeId, BudgetShared<Inline>)>), BudgetError> {
    let mut nodes = td_alloc::BudgetVec::with_capacity(term, drawings.len())?;
    for (at, node) in drawings.iter().enumerate() {
        nodes
            .push_within_capacity((node.index(), at))
            .map_err(|_| BudgetError::Limit)?;
    }
    let mut boxes = BudgetVec::filled(term, drawings.len(), None)?;
    laid.replaced_boxes(&mut nodes, &mut boxes);
    let mut each = td_alloc::BudgetVec::with_capacity(term, drawings.len())?;
    for (at, &node) in drawings.iter().enumerate() {
        let Some(color) = laid.color(node) else {
            continue;
        };
        let object = boxes.get(at).copied().flatten();
        each.push_within_capacity(ToDraw {
            node,
            color,
            object,
        })
        .map_err(|_| BudgetError::Limit)?;
    }
    let drawn = td_alloc::BudgetVec::with_capacity(term, each.len())?;
    Ok((each, drawn))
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
fn wanted(
    term: &Budget,
    part: &BodyPart,
    urls: &[&str],
    raster: u64,
) -> Result<Option<Wanted>, td_alloc::Error> {
    let (Some(blob_id), Some(cid), Some(content_type)) = (
        part.blob_id.as_deref(),
        part.cid.as_deref(),
        part.r#type.as_deref(),
    ) else {
        return Ok(None);
    };
    let cid = cid
        .strip_prefix('<')
        .and_then(|cid| cid.strip_suffix('>'))
        .unwrap_or(cid);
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
        return Ok(None);
    }
    Ok(Some(Wanted {
        blob_id: td_alloc::string_in(term, blob_id)?,
        cid: td_alloc::string_in(term, cid)?,
        content_type: td_alloc::string_in(term, content_type)?,
        size: part.size,
        attached: None,
        tried: false,
    }))
}

/// The attachment `part`, the `index`th of its message's, as the `at`th
/// picture shown below its message: one with a blob, a type td-picture
/// reads and a size within `MAX_ATTACHMENT_BODY`, an SVG's within what
/// td-svg reads.
fn attachment(
    term: &Budget,
    part: &BodyPart,
    at: usize,
    index: usize,
) -> Result<Option<Wanted>, td_alloc::Error> {
    let (Some(blob_id), Some(content_type)) = (part.blob_id.as_deref(), part.r#type.as_deref())
    else {
        return Ok(None);
    };
    let decoded = DECODED
        .iter()
        .any(|kind| kind.eq_ignore_ascii_case(content_type));
    let most = if svg_type(content_type) {
        MAX_BODY.min(td_picture::MAX_SVG_BODY as u64)
    } else {
        MAX_ATTACHMENT_BODY
    };
    if !decoded || part.size.is_some_and(|size| size > most) {
        return Ok(None);
    }
    let name = part.name.as_deref().unwrap_or("unnamed");
    Ok(Some(Wanted {
        blob_id: td_alloc::string_in(term, blob_id)?,
        cid: String::new(),
        content_type: td_alloc::string_in(term, content_type)?,
        size: part.size,
        attached: Some(Attached {
            at,
            name: td_alloc::string_in(term, name)?,
            in_html: false,
            part: index,
        }),
        tried: false,
    }))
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
    /// RGB, interlaced so it has no smaller size: enough for a plan,
    /// which reads no further.
    fn header_only(width: u32, height: u32) -> Vec<u8> {
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 1]);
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

    /// `Pictures::of` `email` and the page `html` makes, as td-page
    /// parses it, if one.
    pub(crate) fn of_page(email: &Email, html: Option<&str>) -> Option<Pictures> {
        let budget = Budget::new(64 << 20).unwrap();
        let tree =
            html.map(|html| Tree::parse(html, td_page::tree::Source::Markup, &budget).unwrap());
        Pictures::of(email, tree.as_ref(), terms().0, terms().1)
    }

    /// Message `e1`'s pictures asked for: each `(blob, cid)`, a PNG.
    fn asking(parts: &[(&str, &str)]) -> Pictures {
        asking_as(parts, "image/png")
    }

    /// Message `e1`'s pictures asked for: each `(blob, cid)`, declared
    /// `kind`.
    fn asking_as(parts: &[(&str, &str)], kind: &str) -> Pictures {
        let (term, fitted) = terms();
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
            drawn: BudgetVec::new(&term).unwrap(),
            term,
            fitted,
            paint_left: MESSAGE_PAINT_WORK,
            read_left: MESSAGE_SVG_READ,
            reading_left: MESSAGE_SVG_WORK,
            paint_bounds: (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL),
            paged: true,
            drawings: None,
            drawing: None,
            again: None,
            drawing_again: false,
            repainted: 0,
        }
    }

    /// The pictures the page `html` makes names, as td-page parses it,
    /// shown: its `cid:` parts and its drawings, `email`'s attachments
    /// shown below it left out.
    fn of_html(email: &Email, html: &str) -> Option<Pictures> {
        let mut pictures = of_page(email, Some(html))?;
        pictures.asked.retain(|part| part.attached.is_none());
        pictures.show_html(true);
        (!pictures.asked.is_empty() || pictures.drawings.is_some()).then_some(pictures)
    }

    /// A message's picture terms, as the view gives them.
    pub(crate) fn terms() -> (Budget, Budget) {
        (
            Budget::with_reservation_limit(TERM + 4 * Budget::metadata_bytes(), usize::MAX)
                .unwrap(),
            Budget::with_reservation_limit(FITTED + 4 * Budget::metadata_bytes(), usize::MAX)
                .unwrap(),
        )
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
                    part: at,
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

    pub(crate) fn decoded_attachment(attempts: usize) -> Pictures {
        let message = email(vec![part("b1", "image/png", None, None)]);
        let term = Budget::with_reservation_limit(TERM, attempts).unwrap();
        let mut pictures = Pictures::of(&message, None, term, terms().1).unwrap();
        assert!(pictures.next_fetch().is_some());
        assert_eq!(answer(&mut pictures, "b1", Some(&png(4, 4))), Some(true));
        pictures
    }

    #[test]
    fn a_picture_term_follows_the_attachment_to_the_worker_and_back() {
        use td_alloc::Reservations;

        const ATTEMPTS: usize = 64;
        let message = email(vec![part("b1", "image/png", None, None)]);
        let bytes = png(32, 16);
        let decoded = || {
            let term = Budget::with_reservation_limit(TERM, ATTEMPTS).unwrap();
            let fitted = Budget::with_reservation_limit(FITTED, 0).unwrap();
            let mut pictures =
                Pictures::of(&message, None, term.try_clone().unwrap(), fitted).unwrap();
            assert!(
                matches!(pictures.next_fetch(), Some(crate::backend::BackendCommand::FetchPicture {
                email_id, blob_id, content_type, limit: MAX_ATTACHMENT_BODY,
            }) if email_id == "e1" && blob_id == "b1" && content_type == "image/png")
            );
            let before = term.used();
            assert_eq!(
                pictures.answered("b1", Some(bytes.clone()), 1.0),
                Answered::Decoding
            );
            pictures.wait_decoded();
            assert!(term.used() >= before + 32 * 16 * 4);
            (pictures, term, before)
        };
        let exhaust = |term: &Budget| {
            assert!((0..=ATTEMPTS).any(|_| term.admit_allocation().is_err()));
        };

        let (mut denied, denied_term, before) = decoded();
        exhaust(&denied_term);
        assert_eq!(denied.poll(), Some(false));
        assert_eq!(denied.count(), 0);
        assert_eq!(denied_term.used(), before);

        let (mut pictures, owner, _) = decoded();
        assert_eq!(pictures.poll(), Some(true));
        let come = pictures.come().unwrap();
        assert_eq!(come.count(), 1);
        exhaust(&owner);
        assert!(pictures.come().is_none());
        drop(pictures);
        let inline = come.attached("td-attachment:0").unwrap();
        assert!(owner.ptr_eq(inline.budget()));
        assert_eq!(inline.picture().bgra.len(), 32 * 16 * 4);
        assert!(owner.used() >= Budget::metadata_bytes() + inline.picture().bgra.len());
        drop(come);
        assert_eq!(owner.used(), Budget::metadata_bytes());
    }

    #[test]
    fn an_unadmitted_attachment_or_fetch_never_leaves_the_view_waiting() {
        let message = email(vec![
            part("a", "image/png", None, None),
            part("b", "image/png", None, None),
        ]);
        let mut refused_fetch = false;
        for attempts in 0..32 {
            let term = Budget::with_reservation_limit(TERM, attempts).unwrap();
            let fitted = Budget::with_reservation_limit(FITTED, usize::MAX).unwrap();
            let Some(mut pictures) = Pictures::of(&message, None, term, fitted) else {
                continue;
            };
            assert_eq!(pictures.below().count(), 2);
            if pictures.next_fetch().is_some() {
                assert!(pictures.awaits("a"));
                assert!(refused_fetch);
                return;
            }
            refused_fetch = true;
            assert!(pictures.idle());
        }
        panic!("no allowance admitted the complete fetch");
    }

    /// Message `e1` with two PNG attachments, `logo.png` (blob `b-logo`),
    /// which its HTML may name as `cid:logo@x`, and `photo.png`
    /// (`b-photo`), and its pictures, its page not yet read.
    pub(crate) fn logo_and_photo() -> (Email, Pictures) {
        let named = |blob: &str, cid: Option<&str>, name: &str| BodyPart {
            name: Some(name.to_string()),
            ..part(blob, "image/png", cid, None)
        };
        let message = email(vec![
            named("b-logo", Some("logo@x"), "logo.png"),
            named("b-photo", None, "photo.png"),
        ]);
        let pictures = of_page(&message, None).unwrap();
        (message, pictures)
    }

    /// The `cid:` parts are known only once the page is read for its
    /// names: until then, with it shown, none is asked for. A picture
    /// fetched as an attachment before, its text shown, is then shown for
    /// the `cid:` URL naming it too, and is not fetched again.
    #[test]
    fn a_picture_come_before_its_page_is_read_is_shown_for_its_name() {
        let (message, mut pictures) = logo_and_photo();
        pictures.show_html(true);
        assert!(pictures.next_ask().is_none());
        pictures.show_html(false);
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b-logo");
        assert_eq!(
            answer(&mut pictures, "b-logo", Some(&png(4, 4))),
            Some(true)
        );
        assert_eq!(pictures.count(), 1);
        let page = laid_page("<img src='cid:logo@x'>");
        pictures.name(&message, Some(&page.tree)).unwrap();
        assert_eq!(pictures.count(), 2);
        assert!(pictures.come().unwrap().named("cid:logo@x").is_some());
        pictures.show_html(true);
        let below = pictures.attachments(&td_alloc::Alloc::UNLIMITED).unwrap();
        assert_eq!(below, [(1, "photo.png".to_string())]);
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b-photo");
        assert_eq!(answer(&mut pictures, "b-photo", None), Some(false));
        assert!(pictures.next_ask().is_none());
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
        let below =
            |pictures: &Pictures| pictures.attachments(&td_alloc::Alloc::UNLIMITED).unwrap();
        let place = |at: usize, name: &str| (at, name.to_string());
        let mut text = of_page(&message, html).unwrap();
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

        let mut page = of_page(&message, html).unwrap();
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
        let crowded = of_page(&busy, Some(&html)).unwrap();
        assert_eq!(below(&crowded), [place(0, "photo.jpg")]);
        let mut inline: Vec<BodyPart> = (0..8)
            .map(|n| part(&format!("i{n}"), "image/gif", Some(&format!("i{n}")), None))
            .collect();
        inline.extend((0..4).map(|n| part(&format!("p{n}"), "image/jpeg", None, None)));
        let mixed = of_page(&email(inline), Some(&html)).unwrap();
        assert_eq!(below(&mixed).len(), 12);
        // Sixteen inline images among the attachments, as JMAP lists a
        // related part's, crowd out no photo after them either.
        let mut related: Vec<BodyPart> = (0..MAX_PICTURES)
            .map(|n| part(&format!("i{n}"), "image/gif", Some(&format!("i{n}")), None))
            .collect();
        related.push(named("b-photo", "image/jpeg", None, 100, "photo.jpg"));
        let mut inline = of_page(&email(related), Some(&html)).unwrap();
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
        let mut late = of_page(&email(photos), Some("<img src=cid:wide>")).unwrap();
        late.show_html(false);
        let shown = below(&late);
        assert_eq!(shown.len(), MAX_PICTURES + 1);
        assert_eq!(shown.last(), Some(&place(MAX_PICTURES, "unnamed")));
        late.show_html(true);
        assert_eq!(late.next_ask().unwrap().blob_id, "b-wide");
        assert_eq!(late.limit(), MAX_ATTACHMENT_BODY);
        // No attachment that is a picture, no HTML naming one: none.
        let none = email(vec![part("b-doc", "application/pdf", None, None)]);
        assert!(of_page(&none, None).is_none());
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
        let src = "td-attachment:1";
        assert!(come.attached(src).is_some());
        assert!(come.of(Names::Attached, src).is_some());
        assert!(come.of(Names::Cid, src).is_none());
        assert!(come.attached("td-attachment:2").is_none());
        assert!(come.attached("cid:b.png").is_none());
        let cid = super::tests::come("a@x", &png).come().unwrap();
        assert!(cid.of(Names::Cid, "cid:a@x").is_some());
        assert!(cid.of(Names::Attached, "cid:a@x").is_none());
        assert!(cid.of(Names::Attached, "td-attachment:0").is_none());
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
        // A `srcset`, though it names a part, asks for nothing.
        assert!(of_html(&email, "<img srcset='cid:a%40x'>").is_none());
        // Nor does a `picture`'s source: its `img`'s `cid:` part alone.
        let picture = "<picture><source srcset='cid:jpg'>\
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

    /// The parts are matched against td-page's bounded list of the
    /// page's pictures, however hostile the HTML: a run of `cid:` with
    /// nothing between names none, an `img` past td-page's list is not
    /// read though a part matches it, a part past `MAX_PARTS` is not
    /// matched though an `img` names it, and many parts cost a bounded
    /// match. A `src` of `MAX_URL` names its part; one longer, none.
    #[test]
    fn the_pages_imgs_are_matched_within_bounds() {
        let at = |url: usize| format!("{}{}", "u", "x".repeat(url - 5));
        let mut parts = vec![
            part("b-past-img", "image/png", Some("past-img"), None),
            part("b-at", "image/png", Some(&at(MAX_URL)), None),
            part("b-over", "image/png", Some(&at(MAX_URL + 1)), None),
        ];
        let filler = MAX_PARTS - parts.len() - 1;
        parts.extend(
            (0..filler).map(|n| part(&format!("b{n}"), "image/png", Some(&format!("c{n}")), None)),
        );
        // The last part matched, and the first past them.
        parts.push(part("b-last", "image/png", Some("last-part"), None));
        parts.push(part("b-past", "image/png", Some("past-part"), None));
        let email = email(parts);
        let asked = |html: &str| -> Vec<String> {
            of_html(&email, html).map_or(Vec::new(), |pictures| {
                pictures.asked.iter().map(|p| p.cid.clone()).collect()
            })
        };
        let started = std::time::Instant::now();
        assert!(of_html(&email, &"cid:".repeat(128 << 10)).is_none());
        let many = "<img src=cid:c1 >".repeat(32 << 10);
        assert_eq!(asked(&many), ["c1"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // td-page lists 128 pictures: the 129th `img` names nothing.
        let listed: String = (0..td_page::inline::MAX_PICTURES)
            .map(|n| format!("<img src=cid:none{n}>"))
            .collect();
        assert!(asked(&format!("{listed}<img src=cid:past-img>")).is_empty());
        assert_eq!(asked("<img src=cid:past-img>"), ["past-img"]);
        let parted = asked("<img src=cid:last-part><img src=cid:past-part>");
        assert_eq!(parted, ["last-part"]);
        let url = |len: usize| format!("<img src=cid:{}>", at(len));
        assert_eq!(asked(&url(MAX_URL)), [at(MAX_URL)]);
        assert!(asked(&url(MAX_URL + 1)).is_empty());
    }

    /// `html` made and laid as td-mail lays a message's page, 600 CSS px
    /// wide at scale one.
    fn laid_page(html: &str) -> td_page::pipeline::Page {
        use td_ui::raster::TextFamily;
        let budget = Budget::new(64 << 20).unwrap();
        let want = td_page::page::Want {
            width: 600.0,
            height: 400.0,
            scale: 1,
            zoom: Default::default(),
            body: TextFamily::Sans,
            styles: true,
            dark: false,
            pictures: 0,
        };
        let metrics = td_ui::prose::Metrics::new(None, td_ui::raster::Scale::default());
        let mut measure = td_page::fonts::Measure::new(metrics, TextFamily::Sans);
        let markup = td_alloc::BudgetString::copy(&budget, html).unwrap();
        let markup = BudgetShared::new(&budget, markup).unwrap();
        let cancel = AtomicBool::new(false);
        td_page::pipeline::markup_page(markup, want, &mut measure, &cancel, &budget).unwrap()
    }

    /// Message `email`'s pictures of `page`, its drawings asked painted
    /// and that painting waited for: whether it was asked.
    fn drawn_on(email: &Email, page: &td_page::pipeline::Page) -> (Pictures, bool) {
        let mut pictures = Pictures::of(email, Some(&page.tree), terms().0, terms().1).unwrap();
        pictures.show_html(true);
        let asked = pictures.draw(&page.tree, page.laid.as_deref().unwrap());
        pictures.wait_decoded();
        pictures.poll();
        (pictures, asked)
    }

    /// The `[blue, green, red, alpha]` of `inline`'s picture at `(x, y)`.
    fn bgra(inline: &Inline, (x, y): (usize, usize)) -> [u8; 4] {
        let picture = inline.picture();
        let at = (y * picture.width + x) * 4;
        picture.bgra[at..at + 4].try_into().unwrap()
    }

    /// An inline drawing is painted on the page thread as td-web paints
    /// one: in its box's color, its `currentColor` blue, at the box its
    /// layout gives it, 40 by 20 CSS px by its style, not its own 20 by
    /// 10; and named by its node for the page laid again.
    #[test]
    fn an_inline_drawing_is_painted_in_its_boxs_color_at_its_box() {
        let page = laid_page(
            "<body style=margin:0><p style=color:#0000ff>\
             <svg width=20 height=10 style='width:40px;height:20px'>\
             <rect width=20 height=10 fill=currentColor /></svg>",
        );
        let (pictures, asked) = drawn_on(&email(Vec::new()), &page);
        assert!(asked);
        assert_eq!(pictures.count(), 1);
        let node = page.tree.pictures()[0];
        let come = pictures.come().unwrap();
        let drawn = come.drawn(node).unwrap();
        assert_eq!((drawn.picture().width, drawn.picture().height), (40, 20));
        assert_eq!(bgra(drawn, (5, 5)), [255, 0, 0, 255]);
    }

    /// The pictures of message `parts` named by page `a`, its drawing
    /// first painted measured only for want of a box with an area, then
    /// asked painted again at the boxes page `b` gives, its nodes `a`'s:
    /// the pictures, whether that was asked, and what came of it.
    fn drawn_again(
        parts: Vec<BodyPart>,
        a: &td_page::pipeline::Page,
        b: &td_page::pipeline::Page,
        spent: bool,
    ) -> (Pictures, Redraw, Option<bool>) {
        let (mut pictures, asked) = drawn_on(&email(parts), a);
        assert!(asked);
        let node = a.tree.pictures()[0];
        let first = pictures.come().unwrap();
        assert_eq!(first.drawn(node).unwrap().blank(), Some(Blank::Measured));
        // The part waits for the drawing painted again.
        assert!(pictures.again.is_some());
        assert!(pictures.next_ask().is_none());
        if spent {
            pictures.paint_left = 0;
        }
        let redraw = pictures.draw_again(&b.tree, b.laid.as_deref().unwrap());
        let came = pictures.settle();
        (pictures, redraw, came)
    }

    /// Pictures of a message with no parts whose page `html` holds one
    /// drawing with no size: painted measured only at first, then again
    /// at the box page `sized`, the same but for its size, lays it in;
    /// its count is 2, one drawn and one painted again.
    pub(crate) fn repainted(html: &str, sized: &str) -> Pictures {
        let (a, b) = (laid_page(html), laid_page(sized));
        let (pictures, redraw, came) = drawn_again(Vec::new(), &a, &b, false);
        assert_eq!(
            (redraw, came, pictures.count()),
            (Redraw::Painting, Some(true), 2)
        );
        pictures
    }

    /// A drawing painted measured only, its first box of no area, is
    /// painted once more at the box a page laid with it gives, before any
    /// part is asked for: one more come, which lays the page again. It is
    /// not painted a third time.
    #[test]
    fn a_drawing_measured_only_is_painted_once_more_at_its_box() {
        let page = |svg: &str| {
            laid_page(&format!(
                "<body style=margin:0>{svg}<rect width=99 height=99 fill=red /></svg>\
                 <img src=cid:a@x>"
            ))
        };
        let (a, b) = (page("<svg>"), page("<svg width=40 height=20>"));
        let parts = vec![part("blob-a", "image/png", Some("<a@x>"), None)];
        let (mut pictures, redraw, came) = drawn_again(parts, &a, &b, false);
        assert_eq!(
            (redraw, came, pictures.count()),
            (Redraw::Painting, Some(true), 2)
        );
        let node = a.tree.pictures()[0];
        let come = pictures.come().unwrap();
        let drawn = come.drawn(node).unwrap();
        assert_eq!(drawn.blank(), None);
        assert_eq!((drawn.picture().width, drawn.picture().height), (40, 20));
        assert_eq!(bgra(drawn, (20, 10)), [0, 0, 255, 255]);
        let laid = b.laid.as_deref().unwrap();
        assert_eq!(pictures.draw_again(&b.tree, laid), Redraw::Nothing);
        assert_eq!(
            pictures.next_ask().map(|part| part.blob_id.as_str()),
            Some("blob-a")
        );
    }

    /// A drawing painted measured only again, its box still of no area,
    /// or refused its painting for want of the message's bounds, stays as
    /// it came, blank: nothing more has come, and it is not tried again.
    #[test]
    fn a_drawing_measured_again_or_refused_its_bounds_stays_blank() {
        let page = |svg: &str| {
            laid_page(&format!(
                "<body style=margin:0>{svg}<rect width=99 height=99 fill=red /></svg>"
            ))
        };
        let none = page("<svg viewBox='0 0 2 1' style='width:0;height:0'>");
        let (bare, sized) = (page("<svg>"), page("<svg width=40 height=20>"));
        for (a, b, spent) in [(&none, &none, false), (&bare, &sized, true)] {
            let (mut pictures, redraw, came) = drawn_again(Vec::new(), a, b, spent);
            assert_eq!(
                (redraw, came, pictures.count()),
                (Redraw::Painting, Some(false), 1)
            );
            let node = a.tree.pictures()[0];
            let come = pictures.come().unwrap();
            assert_eq!(come.drawn(node).unwrap().blank(), Some(Blank::Measured));
            let laid = b.laid.as_deref().unwrap();
            assert_eq!(pictures.draw_again(&b.tree, laid), Redraw::Nothing);
        }
    }

    /// The drawings are charged to the message's SVG bounds as its SVG
    /// parts are: their markup's length to `MESSAGE_SVG_READ` before it
    /// is read, their reading to `MESSAGE_SVG_WORK` and their painting to
    /// the paint work. One whose markup is past the bytes left, or with
    /// no paint work left, is not read, and nothing is charged for it.
    /// While they paint, holding the bounds, no part is asked for; then
    /// the part is.
    #[test]
    fn inline_drawings_are_charged_to_the_messages_svg_bounds() {
        let html = "<img src=cid:a><svg width=20 height=10>\
                    <rect width=20 height=10 fill=red /></svg>";
        let page = laid_page(html);
        let node = page.tree.pictures()[1];
        let mut markup = td_alloc::BudgetString::new(&page.budget).unwrap();
        page.tree
            .svg_markup(node, &mut markup, td_picture::MAX_SVG_BODY)
            .unwrap();
        let length = markup.len() as u64;
        let message = email(vec![part("b-a", "image/png", Some("a"), None)]);
        let mut pictures = Pictures::of(&message, Some(&page.tree), terms().0, terms().1).unwrap();
        assert!(pictures.draw(&page.tree, page.laid.as_deref().unwrap()));
        assert!(pictures.next_ask().is_none());
        pictures.wait_decoded();
        assert_eq!(pictures.poll(), Some(true));
        assert_eq!(pictures.read_left, MESSAGE_SVG_READ - length);
        assert!(pictures.reading_left < MESSAGE_SVG_WORK);
        assert!(pictures.paint_left < MESSAGE_PAINT_WORK);
        assert_eq!(pictures.next_ask().unwrap().blob_id, "b-a");
        for (read, paint) in [(length - 1, MESSAGE_PAINT_WORK), (length, 0)] {
            let mut pictures =
                Pictures::of(&message, Some(&page.tree), terms().0, terms().1).unwrap();
            pictures.read_left = read;
            pictures.paint_left = paint;
            assert!(pictures.draw(&page.tree, page.laid.as_deref().unwrap()));
            pictures.wait_decoded();
            assert_eq!(pictures.poll(), Some(false));
            assert_eq!(pictures.count(), 0);
            assert_eq!(
                (pictures.read_left, pictures.paint_left),
                (read, paint),
                "{read} {paint}"
            );
            assert_eq!(pictures.reading_left, MESSAGE_SVG_WORK);
        }
    }

    /// A drawing whose markup's length is past the td-svg work left,
    /// which td-svg would refuse at its first charge, is not read, and
    /// none of the bytes or the work is spent on it: a smaller one after
    /// it in the batch is painted. With an allowance spent, none is
    /// written out.
    #[test]
    fn a_drawing_past_the_work_left_leaves_the_next_its_allowance() {
        let big = format!(
            "<svg width=20 height=10>{}</svg>",
            "<rect width=20 height=10 fill=red />".repeat(2000)
        );
        let html = format!("{big}<svg width=20 height=10><rect width=20 height=10 /></svg>");
        let page = laid_page(&html);
        let length = |at: usize| {
            let mut markup = td_alloc::BudgetString::new(&page.budget).unwrap();
            let node = page.tree.pictures()[at];
            page.tree
                .svg_markup(node, &mut markup, td_picture::MAX_SVG_BODY)
                .unwrap();
            markup.len() as u64
        };
        let (big, small) = (length(0), length(1));
        let mut pictures =
            Pictures::of(&email(Vec::new()), Some(&page.tree), terms().0, terms().1).unwrap();
        pictures.reading_left = big - 1;
        assert!(pictures.draw(&page.tree, page.laid.as_deref().unwrap()));
        pictures.wait_decoded();
        assert_eq!(pictures.poll(), Some(true));
        let come = pictures.come().unwrap();
        assert!(come.drawn(page.tree.pictures()[0]).is_none());
        assert!(come.drawn(page.tree.pictures()[1]).is_some());
        assert_eq!(pictures.read_left, MESSAGE_SVG_READ - small);
    }

    /// The drawings' bookkeeping is the caller's: their list, their batch,
    /// the room for those painted and the snapshot a layout takes are
    /// charged to the term the view gives, and under a stepped
    /// reservation limit each step either asks their painting or refuses
    /// cleanly, nothing lent and nothing panicking, until one admits it.
    #[test]
    fn the_drawings_bookkeeping_is_the_terms_and_refuses_cleanly() {
        let html = "<svg width=20 height=10><rect width=20 height=10 /></svg>\
                    <svg width=20 height=10><rect width=20 height=10 /></svg>";
        let page = laid_page(html);
        let laid = page.laid.as_deref().unwrap();
        let (term, fitted) = terms();
        let held = term.try_clone().unwrap();
        let bare = held.used();
        let mut pictures =
            Pictures::of(&email(Vec::new()), Some(&page.tree), term, fitted).unwrap();
        let listed = held.used();
        assert!(listed > bare, "{listed} {bare}");
        assert!(pictures.draw(&page.tree, laid));
        pictures.wait_decoded();
        assert_eq!(pictures.poll(), Some(true));
        let before = held.used();
        let come = pictures.come().unwrap();
        assert!(held.used() > before);
        drop(come);
        assert_eq!(held.used(), before);
        let mut asked = None;
        for limit in 0..1024 {
            let term = Budget::with_reservation_limit(TERM, limit).unwrap();
            let fitted = Budget::with_reservation_limit(FITTED, usize::MAX).unwrap();
            let made = Pictures::of(&email(Vec::new()), Some(&page.tree), term, fitted).map(
                |mut pictures| {
                    let drew = pictures.draw(&page.tree, laid);
                    (pictures, drew)
                },
            );
            match made {
                Some((mut pictures, true)) => {
                    pictures.wait_decoded();
                    assert_eq!(pictures.poll(), Some(pictures.count() != 0), "{limit}");
                    assert!(pictures.idle());
                    if pictures.count() == 2 {
                        asked = Some(limit);
                        break;
                    }
                }
                Some((pictures, false)) => {
                    assert_eq!(pictures.paint_left, MESSAGE_PAINT_WORK, "{limit}");
                    assert!(!pictures.decoding(), "{limit}");
                }
                None => {}
            }
        }
        assert!(asked.is_some_and(|limit| limit > 0));
    }

    /// A drawing with no box, as one hidden, is skipped: not painted,
    /// nothing charged, nothing asked of the page thread.
    #[test]
    fn a_drawing_with_no_box_is_skipped() {
        let page = laid_page(
            "<svg width=20 height=10 style=display:none>\
             <rect width=20 height=10 fill=red /></svg>",
        );
        let (pictures, asked) = drawn_on(&email(Vec::new()), &page);
        assert!(!asked);
        assert_eq!(pictures.count(), 0);
        assert_eq!(pictures.paint_left, MESSAGE_PAINT_WORK);
        assert_eq!(pictures.read_left, MESSAGE_SVG_READ);
        assert_eq!(pictures.reading_left, MESSAGE_SVG_WORK);
    }

    /// Only an `img`'s `cid:` URL, as td-page lists the page's pictures,
    /// names a part: one a drawing's `<image>` names, one in a `url()`, a
    /// link's or the text's, names none, takes no place and is fetched
    /// for nothing. Drawings take none of the `MAX_PICTURES` places.
    #[test]
    fn only_an_imgs_cid_url_names_a_part() {
        let message = email(vec![
            part("b-a", "image/png", Some("a"), None),
            part("b-b", "image/png", Some("b"), None),
            part("b-c", "image/png", Some("c"), None),
            part("b-d", "image/png", Some("d"), None),
        ]);
        let html = "<svg width=4 height=4><image href='cid:a' width=4 height=4/>\
                    <image xlink:href='cid:a' width=4 height=4/></svg>\
                    <p style='background:url(cid:b)'>cid:c <a href='cid:d'>d</a>";
        let mut pictures = of_html(&message, html).unwrap();
        assert!(pictures.asked.is_empty());
        assert_eq!(pictures.drawings.as_ref().map_or(0, |d| d.len()), 1);
        assert!(pictures.next_ask().is_none());
        assert!(of_html(&message, "<p style='background:url(cid:b)'>cid:c").is_none());
        let many: Vec<BodyPart> = (0..MAX_PICTURES)
            .map(|n| part(&format!("b{n}"), "image/gif", Some(&format!("p{n}")), None))
            .collect();
        let html: String = (0..MAX_PICTURES)
            .map(|n| format!("<img src=cid:p{n}><svg width=4 height=4></svg>"))
            .collect();
        let pictures = of_html(&email(many), &html).unwrap();
        assert_eq!(
            (
                pictures.asked.len(),
                pictures.drawings.as_ref().map_or(0, |d| d.len())
            ),
            (MAX_PICTURES, MAX_PICTURES)
        );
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
        // A picture whose reckoned peak passes the term at every size it
        // has is refused before its pixels: 3000 by 3000, interlaced, is
        // 36 MB of RGBA alone.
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
