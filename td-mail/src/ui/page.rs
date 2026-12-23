//! A message's HTML as a styled page (README.md, "HTML mail"): made by
//! td-page from the HTML part, its `style` elements and `style`
//! attributes, and the pictures its `cid:` URLs name among the message's
//! own parts (`pictures`), never a sheet or picture it names elsewhere;
//! and above it td-mail's own text of the headers and the
//! attachments, a page of its own the message's styles cannot reach,
//! under a rule td-mail draws. A message shown as its text with
//! pictures to show is instead td-page's text page of that text
//! (README.md, "Attachment pictures"). Below either, under a second
//! rule, td-mail's own page of the attachments that are pictures (the
//! band), which names them by place, never by the message's markup. All
//! scroll as one document. They are made on td-mail's page thread
//! (`ui::worker`) within one budget, made again when the body's size
//! changes, laid out again there for the pictures that come while
//! shown, and let go, or their making cancelled, by the view before it
//! renders a text.

use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::ui::pictures::{self, Come, Names, Pictures};
use crate::ui::worker::{self, Job, Pending, Taken};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_page::fonts::Measure;
use td_page::inline::{Set, Shown};
use td_page::page::{Laid, Want};
use td_page::paint::{self, Frame, Marks, Scratch};
use td_page::pipeline::{self, Again, Page, Refusal};
use td_page::selection::{self, Click, Pointer, Press};
use td_page::tree::Tree;
use td_page::view::{Pane, Selection, View};
use td_ui::clipboard::{OwnedText, TextError};
use td_ui::picture::Fitted;
use td_ui::prose::{Faces, Metrics};
use td_ui::raster::{Draw, Primitive, Rect, Scale, TextFamily, BORDER, PAPER};

/// The pictures come that `tree`'s `img`s name among `names`', and for
/// the message's page its inline drawings painted, by node, charged to
/// the page's `budget`, and how many: none when none is or td-alloc
/// refuses.
fn set_of(tree: &Tree, budget: &Budget, pictures: &Come, names: Names) -> Option<(Set, u32)> {
    let mut shown = BudgetVec::new(budget).ok()?;
    for &node in tree.pictures() {
        let Some(inline) = pictures.at(names, tree, node) else {
            continue;
        };
        shown
            .try_push(Shown::new(node, inline.try_clone().ok()?))
            .ok()?;
    }
    let laid = u32::try_from(shown.as_slice().len()).ok()?;
    (laid > 0).then_some(())?;
    Some((
        Set::new(shown, pictures.fitted(), pictures::FIT_WORK).ok()?,
        laid,
    ))
}

/// `page` laid again with the pictures come that its `img`s name among
/// `names`'; as it was when none is named. Refused with them, it is laid
/// again without them at its rung; refused so, it steps down td-page's
/// ladder.
fn with_pictures(
    page: Page,
    pictures: Option<&Come>,
    names: Names,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
) -> Result<Page, Refusal> {
    let Some(pictures) = pictures.filter(|pictures| pictures.count() > 0) else {
        return Ok(page);
    };
    let Some((set, laid)) = set_of(&page.tree, &page.budget, pictures, names) else {
        return Ok(page);
    };
    let Page {
        tree,
        markup,
        sheets,
        laid: old,
        rung,
        notes,
        budget,
        ..
    } = page;
    drop(old);
    // Refused with pictures, `again` keeping nothing returns the refusal
    // rather than stepping down: the page is laid again without them at
    // its rung, as it was made, and only refused so steps down.
    let parts = |pictures: Option<Set>, want: Want, keep: bool| -> Result<Again, Refusal> {
        Ok(Again {
            tree: tree.try_clone()?,
            markup: markup.as_ref().map(BudgetShared::try_clone).transpose()?,
            sheets: sheets.as_ref().map(BudgetShared::try_clone).transpose()?,
            rung,
            notes,
            budget: budget.try_clone()?,
            old: None,
            keep,
            want,
            pictures,
        })
    };
    let with = Want {
        pictures: laid,
        ..want
    };
    match pipeline::again(parts(Some(set), with, true)?, measure, cancel) {
        Ok(page) => Ok(page),
        Err(Refusal::Cancelled) => Err(Refusal::Cancelled),
        Err(Refusal::Limit(_)) => pipeline::again(parts(None, want, false)?, measure, cancel),
    }
}

/// What a message's page shows, as the view hands it: its HTML, or its
/// text, which td-mail lays as its own text page.
#[derive(Clone, Copy, Debug)]
pub enum Content<'a> {
    Html(&'a str),
    Text(&'a str),
}

/// `Content` as the page thread makes it: the HTML as far as td-mail
/// reads it, or the text to the same limit, and whether either was cut
/// there.
enum Source {
    Html { markup: String, cut: bool },
    Text { text: String, cut: bool },
}

impl Source {
    /// `content`'s copy for the page thread: none when td-alloc refuses.
    fn of(budget: &Budget, content: Content) -> Option<Self> {
        Some(match content {
            Content::Html(html) => {
                let markup = crate::compose::HTML_LIMITS.read(html);
                Source::Html {
                    markup: td_alloc::string_in(budget, markup).ok()?,
                    cut: markup.len() < html.len(),
                }
            }
            Content::Text(text) => {
                // Of the same bound as the HTML, so a text of HTML, as
                // long as td-html renders it, is not copied whole.
                let shown = crate::compose::HTML_LIMITS.read(text);
                Source::Text {
                    text: td_alloc::string_in(budget, shown).ok()?,
                    cut: shown.len() < text.len(),
                }
            }
        })
    }
}

/// The style of td-mail's own markup below a message: each attachment's
/// name, then its picture within the body's width and 20 em, so a photo
/// is seen whole and several share the fitted copies' term.
const BAND_STYLE: &str = "<!doctype html><style>p{margin:1em 0 0.25em}\
                          img{display:block;max-width:100%;max-height:20em}</style><body>";

/// td-mail's own markup for the attachments `names`, in their places:
/// each name escaped, then an `img` naming its picture
/// (`pictures::attachment_src`), within `budget`.
fn band_markup(names: &[(usize, String)], budget: &Budget) -> Option<BudgetString> {
    let mut out = td_alloc::BudgetString::with_capacity(budget, BAND_STYLE.len()).ok()?;
    out.try_push_str(BAND_STYLE).ok()?;
    let mut src = [0; pictures::ATTACHMENT_SRC_BYTES];
    for (at, name) in names {
        out.try_push_str("<p>").ok()?;
        for c in name.chars() {
            match c {
                '&' => out.try_push_str("&amp;").ok()?,
                '<' => out.try_push_str("&lt;").ok()?,
                '>' => out.try_push_str("&gt;").ok()?,
                c if c.is_control() => out.try_push(' ').ok()?,
                c => out.try_push(c).ok()?,
            }
        }
        out.try_push_str("</p><img alt=\"\" src=\"").ok()?;
        out.try_push_str(pictures::attachment_src(*at, &mut src)?)
            .ok()?;
        out.try_push_str("\">").ok()?;
    }
    Some(out)
}

/// A message's pages to make on the page thread (`Paged::build`).
pub struct MakeJob {
    key: String,
    head: String,
    source: Source,
    rect: Rect,
    scale: Scale,
    faces: Option<Faces>,
    budget: Budget,
    /// The attachments shown below the message, by name in their places.
    band: Vec<(usize, String)>,
    pictures: Option<Come>,
}

impl MakeJob {
    pub fn run(self, cancel: &AtomicBool) -> Option<Paged> {
        Paged::build(
            &self.key,
            &self.head,
            &self.source,
            self.rect,
            self.scale,
            self.faces.as_ref(),
            self.budget,
            &self.band,
            self.pictures.as_ref(),
            cancel,
        )
    }
}

/// A shown message's HTML page, its band of attachments, or both, to lay
/// out again with the pictures come since, on the page thread, their old
/// layouts kept beside the new within the pages' budget while the window
/// paints them; refused so, the refusal.
pub struct LayJob {
    page: Option<Again>,
    band: Option<Again>,
    budget: Budget,
    pictures: Come,
    faces: Option<Faces>,
    scale: Scale,
}

/// What a `LayJob` laid again: the HTML page, the band, or both, and
/// how many drawings painted again it was laid with.
pub struct Relaid {
    page: Option<Page>,
    band: Option<Page>,
    repainted: usize,
}

/// `again` laid with the pictures come that it names among `names`'.
fn lay_again(
    mut again: Again,
    pictures: &Come,
    names: Names,
    measure: &mut Measure,
    cancel: &AtomicBool,
) -> Result<Page, Refusal> {
    let (set, laid) =
        set_of(&again.tree, &again.budget, pictures, names).ok_or(Refusal::Limit("memory"))?;
    again.pictures = Some(set);
    again.want = Want {
        pictures: laid,
        ..again.want
    };
    pipeline::again(again, measure, cancel)
}

impl LayJob {
    pub fn run(self, cancel: &AtomicBool) -> Result<Relaid, Refusal> {
        let metrics = Metrics::new_in(self.faces.as_ref(), self.scale, &self.budget);
        let mut measure = Measure::new(metrics, TextFamily::Sans);
        let page = self
            .page
            .map(|again| lay_again(again, &self.pictures, Names::Cid, &mut measure, cancel))
            .transpose()?;
        let band = self
            .band
            .map(|again| lay_again(again, &self.pictures, Names::Attached, &mut measure, cancel))
            .transpose()?;
        Ok(Relaid {
            page,
            band,
            repainted: self.pictures.repainted(),
        })
    }
}

/// What a message's pages are made in: the HTML's tree, styles and
/// layouts, and the head's. A page past it steps down td-page's ladder,
/// to the user-agent sheets, then to its text.
pub const BUDGET: usize = 32 << 20;
/// The inset each side of the pages, in device pixels at scale one.
const INSET: i64 = 8;
/// The space above and below the rule between the head and the page,
/// and the rule's own height, in device pixels at scale one.
const GAP: i64 = 6;
const RULE: i64 = 1;

/// The bases a link is resolved against when the message names none:
/// one name under `.invalid`, which no host has, by both schemes. A link
/// that resolves to a different scheme against each took its scheme from
/// the base, so was relative, `//host` too, and is refused.
const NO_BASE_HTTPS: &str = "https://relative.invalid/";
const NO_BASE_HTTP: &str = "http://relative.invalid/";

/// The most of a link's host the status row shows; a longer one keeps
/// only its end, where the name it is registered under is, after an
/// ellipsis: its start, which the sender chooses, could name anyone.
const HOST_SHOWN: usize = 32;

/// `target`, an absolute URL in printable ASCII, as the status row shows
/// it: its host, port included, cut to its end past `HOST_SHOWN`, so a
/// long host cannot push its own end off the row.
fn shown_target(admission: &Budget, target: String) -> Option<String> {
    let after = target.find("://")? + 3;
    let rest = target.get(after..)?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let host = rest.get(..end)?;
    if host.len() <= HOST_SHOWN {
        return Some(target);
    }
    let tail = host.len() - (HOST_SHOWN - 1);
    td_alloc::format_in(
        admission,
        format_args!(
            "{}…{}{}",
            target.get(..after)?,
            host.get(tail..)?,
            rest.get(end..)?
        ),
    )
    .ok()
}

/// What a link resolved to: an `http` or `https` URL and its fragment, or
/// why it is not opened.
fn fetched(
    admission: &Budget,
    reference: td_url::Reference,
) -> Result<(td_url::Url, Option<String>), std::borrow::Cow<'static, str>> {
    match reference {
        td_url::Reference::Fetch { url, fragment } => Ok((url, fragment)),
        td_url::Reference::Other { scheme } => Err(td_alloc::format_in(
            admission,
            format_args!("a {scheme} link"),
        )
        .map(std::borrow::Cow::Owned)
        .unwrap_or(std::borrow::Cow::Borrowed("no memory for the link"))),
    }
}

/// The span to show in device pixels below the page's top. When the
/// line is taller than the pane, keep its text baseline in view.
fn line_span(laid: &Laid, line: usize, scale: i64, height: i64) -> Option<(i64, i64)> {
    let line = laid.lines().get(line)?;
    let s = scale as f64;
    let top = (line.y * s).floor() as i64;
    let bottom = ((line.y + line.height) * s).ceil() as i64;
    if bottom - top > height {
        let baseline = ((line.y + line.baseline) * s).round() as i64;
        let start = (baseline - height / 2).clamp(top, bottom - height);
        return Some((start, start + height));
    }
    Some((top, bottom))
}

/// How far a laid page reaches below its top, in device pixels.
fn bottom(laid: &Laid, scale: i64) -> i64 {
    let o = laid.layout.overflow;
    ((o.y + o.height).max(laid.layout.height).max(0.0) * scale as f64).ceil() as i64
}

/// The band of `rect` from `top` to `end`, none when they leave nothing.
fn band(rect: Rect, top: i64, end: i64) -> Option<Rect> {
    let top = top.max(rect.y);
    let end = end.min(rect.y + i64::from(rect.height));
    let height = u32::try_from(end - top).ok().filter(|h| *h > 0)?;
    Some(Rect {
        y: top,
        height,
        ..rect
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum LinkClick {
    Name,
    Open,
    OtherBrowser,
}

struct LinkPress {
    at: (i64, i64),
    link: usize,
    action: LinkClick,
}

/// A message shown as its pages: the head, a rule, then the page, and
/// below it the band of its attachments' pictures when it has one, laid
/// out for the body they fill and scrolled through it together.
pub struct Paged {
    key: BudgetString,
    /// The body laid out for, its scale and its line.
    rect: Rect,
    scale: i64,
    line: i64,
    head: Page,
    page: Page,
    /// td-mail's own page of the attachments' pictures, below the page.
    band: Option<Page>,
    /// The page is the message's text, not its HTML.
    text: bool,
    /// The head's height, and the page's top, below the body's top in
    /// device pixels when scrolled to the top.
    head_height: i64,
    page_top: i64,
    /// Scrolled down, in device pixels.
    y: i64,
    /// The page's focused link and the one under the pointer, by their
    /// index among its links.
    focus: Option<usize>,
    hover: Option<usize>,
    selection: Option<Selection>,
    gesture: Pointer<LinkPress>,
    epoch: Instant,
    /// The pointer as last seen, and whether a key has stepped the focus
    /// since: until the pointer moves, the link under it is not the one
    /// shown, so the status row and Return speak of the focused one.
    pointer: Option<(i64, i64)>,
    stepped: bool,
    /// A press named the link under it: its button held, td-ui reports no
    /// pointer, and the link stays named until the pointer is seen again.
    named: bool,
    /// The HTML, or the text, was longer than td-mail's input limit and
    /// cut at it.
    cut: bool,
    /// How many of the message's pictures had come when it was made: one
    /// more come, it is made again.
    pictures: usize,
    /// How many of its drawings had been painted again when its page was
    /// laid (`Come::repainted`).
    repainted: usize,
    /// The attachments it shows below, hashed (`band_hash`).
    band_of: u64,
    /// The limit the message's HTML was refused by at every rung, or its
    /// text page by, when it was: td-mail's notice is shown in its place.
    pub refused: Option<&'static str>,
    measure: RefCell<Measure>,
    scratch: RefCell<Scratch>,
    /// The pages' budget, their parent: let go after them.
    budget: Budget,
    /// The thread they were made on.
    #[cfg(test)]
    made_on: Option<String>,
}

fn want(rect: Rect, scale: i64) -> Option<Want> {
    let css = |px: i64| (px.max(1) as f64) / scale as f64;
    Some(Want {
        width: css(i64::from(rect.width) - 2 * INSET * scale),
        height: css(i64::from(rect.height)),
        scale: u8::try_from(scale).ok()?,
        zoom: Default::default(),
        body: TextFamily::Sans,
        styles: true,
        dark: false,
        pictures: 0,
    })
}

impl Paged {
    /// `build`'s pages for `content`, as far as td-mail reads it, with
    /// the attachments `band` below, on this thread: the tests'.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn make_with(
        key: &str,
        head: &str,
        content: Content,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        limit: usize,
        band: &[(usize, String)],
        pictures: Option<&Pictures>,
    ) -> Option<Self> {
        let come = pictures.and_then(Pictures::come);
        let cancel = AtomicBool::new(false);
        let budget = Budget::with_reservation_limit(limit, usize::MAX).ok()?;
        Self::build(
            key,
            head,
            &Source::of(&budget, content)?,
            rect,
            scale,
            faces,
            budget,
            band,
            come.as_ref(),
            &cancel,
        )
    }

    /// `make_with` for `html` and no attachments shown.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn make(
        key: &str,
        head: &str,
        html: &str,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        limit: usize,
        pictures: Option<&Pictures>,
    ) -> Option<Self> {
        Self::make_with(
            key,
            head,
            Content::Html(html),
            rect,
            scale,
            faces,
            limit,
            &[],
            pictures,
        )
    }

    /// The message whose view names it `key`: `head` as td-mail's text,
    /// `source` as its page (HTML cut at td-mail's input limit, or its
    /// text), and the attachments `band` names below it, laid out for
    /// `rect` at `scale` over `faces` within the window's page budget,
    /// with the `pictures` come. None when td-alloc refuses even the
    /// head's, or when `cancel` is raised.
    #[allow(clippy::too_many_arguments)]
    fn build(
        key: &str,
        head: &str,
        source: &Source,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        budget: Budget,
        band: &[(usize, String)],
        pictures: Option<&Come>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let s = i64::try_from(scale.value()).ok()?.max(1);
        let want = want(rect, s)?;
        let metrics = Metrics::new_in(faces, scale, &budget);
        let line = i64::from(metrics.line().height.max(1));
        let mut measure = Measure::new(metrics, TextFamily::Sans);
        let head_page = pipeline::text_page(head, want, &mut measure, cancel, &budget).ok()?;
        let head_height = head_page.laid.as_deref().map_or(0, |laid| bottom(laid, s));
        let (made, cut, text) = match source {
            Source::Html { markup, cut } => {
                let page = BudgetString::copy(&budget, markup)
                    .ok()
                    .and_then(|markup| BudgetShared::new(&budget, markup).ok());
                let made = match page {
                    Some(markup) => pipeline::markup_page(
                        markup,
                        want,
                        &mut measure,
                        cancel,
                        &budget,
                    )
                    .and_then(|page| {
                        with_pictures(page, pictures, Names::Cid, want, &mut measure, cancel)
                    }),
                    None => Err(Refusal::Limit("memory")),
                };
                (made, *cut, false)
            }
            Source::Text { text, cut } => (
                pipeline::text_page(text, want, &mut measure, cancel, &budget),
                *cut,
                true,
            ),
        };
        let (page, refused) = match made {
            Ok(made) => (made, None),
            Err(Refusal::Limit(name)) => {
                let notice = if text {
                    "This message is past what td-mail lays out; \
                     i shows it as text."
                } else {
                    "This message's HTML is past what td-mail lays out; \
                     h shows it as text."
                };
                let own = pipeline::own_page(notice, want, &mut measure, cancel, &budget).ok()?;
                (own, Some(name))
            }
            Err(Refusal::Cancelled) => return None,
        };
        let band_of = band_hash(band.iter().map(|(at, name)| (*at, name.as_str())));
        // The band refused, the message is shown without it.
        let band = match Self::band(band, want, &mut measure, pictures, cancel, &budget) {
            Err(Refusal::Cancelled) => return None,
            made => made.ok().flatten(),
        };
        Some(Self {
            key: BudgetString::copy(&budget, key).ok()?,
            rect,
            scale: s,
            line,
            head: head_page,
            page,
            band,
            text,
            head_height,
            page_top: head_height + (2 * GAP + RULE) * s,
            y: 0,
            focus: None,
            hover: None,
            selection: None,
            gesture: Pointer::new(td_ui::messages::MULTI_CLICK_MS),
            epoch: Instant::now(),
            pointer: None,
            stepped: false,
            named: false,
            cut,
            pictures: pictures.map_or(0, Come::count),
            repainted: pictures.map_or(0, Come::repainted),
            band_of,
            refused,
            measure: RefCell::new(measure),
            scratch: RefCell::new(Scratch::new_empty()),
            budget,
            #[cfg(test)]
            made_on: std::thread::current().name().map(str::to_string),
        })
    }

    /// td-mail's own page of the attachments `names`, with their
    /// `pictures` come: none when there are none.
    fn band(
        names: &[(usize, String)],
        want: Want,
        measure: &mut Measure,
        pictures: Option<&Come>,
        cancel: &AtomicBool,
        budget: &Budget,
    ) -> Result<Option<Page>, Refusal> {
        if names.is_empty() {
            return Ok(None);
        }
        let markup = band_markup(names, budget).ok_or(Refusal::Limit("memory"))?;
        let markup = BudgetShared::new(budget, markup)?;
        let page = pipeline::markup_page(markup, want, measure, cancel, budget)?;
        with_pictures(page, pictures, Names::Attached, want, measure, cancel).map(Some)
    }

    /// The message's page, as made: its tree, and its layout, if laid.
    pub fn page(&self) -> &Page {
        &self.page
    }

    /// How many of the message's pictures had come when it was laid
    /// (`Pictures::count`).
    pub fn pictures_come(&self) -> usize {
        self.pictures
    }

    /// Whether it is the message `key`'s, at any frame.
    pub fn of_key(&self, key: &str) -> bool {
        self.key.as_str() == key
    }

    /// Whether it is the message `key` laid out for `rect` at `scale`.
    pub fn is(&self, key: &str, rect: Rect, scale: Scale) -> bool {
        self.key.as_str() == key
            && self.rect == rect
            && i64::try_from(scale.value()).is_ok_and(|s| s.max(1) == self.scale)
    }

    /// The body it was laid out for.
    #[cfg(test)]
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// What the status row says of how the page was made, when it was not
    /// made whole: its styles left out, laid out as its text, refused, or
    /// its HTML cut at the input limit.
    pub fn note(&self) -> Option<std::borrow::Cow<'static, str>> {
        let cut = crate::compose::HTML_LIMITS.input >> 10;
        let notice = |args: std::fmt::Arguments<'_>, fallback: &'static str| {
            td_alloc::format_in(&self.budget, args)
                .map(std::borrow::Cow::Owned)
                .unwrap_or(std::borrow::Cow::Borrowed(fallback))
        };
        if self.text {
            // td-page's cut of the text, when it cut it, is the earlier.
            return Some(
                match (self.refused, self.page.notes.shown.is_some(), self.cut) {
                    (Some(limit), _, _) => notice(
                        format_args!("Message past td-mail's limits ({limit}); i: text"),
                        "Message past td-mail's limits; i: text",
                    ),
                    (None, true, _) => "Message cut where td-page lays text; i: text".into(),
                    (None, false, true) => notice(
                        format_args!("Message past {cut} KiB not shown; i: text"),
                        "Message cut; i: text",
                    ),
                    (None, false, false) => return None,
                },
            );
        }
        let notes = self.page.notes;
        let rung = if let Some(limit) = self.refused {
            Some(("HTML past td-mail's limits", limit))
        } else if let Some(limit) = notes.text {
            Some(("HTML shown as its text", limit))
        } else {
            notes.styles.map(|limit| ("HTML without its styles", limit))
        };
        Some(match (rung, self.cut) {
            (None, false) => return None,
            (None, true) => notice(
                format_args!("HTML past {cut} KiB not shown; h: text"),
                "HTML cut; h: text",
            ),
            (Some((what, limit)), false) => notice(format_args!("{what} ({limit}); h: text"), what),
            (Some((what, limit)), true) => notice(
                format_args!("{what} ({limit}), past {cut} KiB not shown; h: text"),
                what,
            ),
        })
    }

    /// The lines the body shows, which the page keys move by.
    pub fn rows(&self) -> usize {
        usize::try_from(i64::from(self.rect.height) / self.line)
            .unwrap_or(1)
            .max(1)
    }

    /// How far it scrolls: the head, the page and the band, less the
    /// body.
    fn most(&self) -> i64 {
        let end = match self.band_laid() {
            Some(band) => self.band_top() + bottom(band, self.scale),
            None => self.band_top(),
        };
        (end - i64::from(self.rect.height)).max(0)
    }

    /// The band's top below the body's top when scrolled to the top, in
    /// device pixels: below the page, a rule between.
    fn band_top(&self) -> i64 {
        let page = self
            .page
            .laid
            .as_deref()
            .map_or(0, |laid| bottom(laid, self.scale));
        let below = self.page_top + page;
        if self.band.is_some() {
            below + (2 * GAP + RULE) * self.scale
        } else {
            below
        }
    }

    /// How far it is scrolled, in device pixels.
    #[cfg(test)]
    pub fn y(&self) -> i64 {
        self.y
    }

    /// Whether attachments are laid below the page.
    #[cfg(test)]
    pub fn has_band(&self) -> bool {
        self.band.is_some()
    }

    fn band_laid(&self) -> Option<&Laid> {
        self.band.as_ref()?.laid.as_deref()
    }

    /// The place of the attachment whose picture the band draws under a
    /// window point (`pictures::attachment_place`): in its box as `emit`
    /// paints the band, scrolled, never its name or a margin. A picture is
    /// a block's replaced box under the band's own style, or an inline one
    /// in a line's under the user agent's alone, which the band may be
    /// laid with; each is rounded to device pixels as td-page paints it.
    pub fn band_picture_at(&self, x: i64, y: i64) -> Option<usize> {
        let band_page = self.band.as_ref()?;
        let laid = band_page.laid.as_deref()?;
        let top = self.rect.y - self.y + self.band_top();
        band(self.rect, top, i64::MAX).filter(|shown| shown.contains(x, y))?;
        let left = self.rect.x + INSET * self.scale;
        let scale = self.scale as f64;
        let at = |origin: i64, css: f64| origin.saturating_add((css * scale).round() as i64);
        let blocks = laid
            .layout
            .boxes
            .iter()
            .filter(|geometry| geometry.replaced)
            .map(|geometry| {
                let c = geometry.content;
                (geometry.node, c.x, c.y, c.width, c.height)
            });
        let inline = laid
            .layout
            .lines
            .iter()
            .flat_map(|line| line.replaced.iter())
            .filter(|fragment| !fragment.atomic)
            .map(|r| (r.node, r.x, r.y, r.width, r.height));
        let (node, ..) = blocks.chain(inline).find(|&(_, cx, cy, width, height)| {
            (at(left, cx)..at(left, cx + width)).contains(&x)
                && (at(top, cy)..at(top, cy + height)).contains(&y)
        })?;
        pictures::attachment_place(band_page.tree.src(node)?)
    }

    /// How many pictures the band lays, when it has one: the tests'.
    #[cfg(test)]
    pub fn band_pictures(&self) -> Option<u32> {
        self.band_laid().map(|laid| laid.want.pictures)
    }

    /// Where the page's part of the window ends, as scrolled: at its own
    /// end with the band below it, else with the body.
    fn page_end(&self) -> i64 {
        if self.band.is_some() {
            self.rect.y - self.y + self.band_top() - (2 * GAP + RULE) * self.scale
        } else {
            i64::MAX
        }
    }

    /// Scrolled by `lines` body lines; whether it moved.
    pub fn scroll_lines(&mut self, lines: isize) -> bool {
        self.scroll_by(self.line.saturating_mul(lines as i64))
    }

    /// Scrolled by `pages` bodies, less a line so one stays in view.
    pub fn scroll_pages(&mut self, pages: isize) -> bool {
        let step = (i64::from(self.rect.height) - self.line).max(self.line);
        self.scroll_by(step.saturating_mul(pages as i64))
    }

    /// To the top, or the bottom.
    pub fn scroll_to(&mut self, bottom: bool) -> bool {
        let was = self.y;
        self.y = if bottom { self.most() } else { 0 };
        if self.y != was {
            self.reselect();
        }
        self.y != was
    }

    fn scroll_by(&mut self, dy: i64) -> bool {
        let was = self.y;
        self.y = self.y.saturating_add(dy).clamp(0, self.most());
        if self.y != was {
            self.reselect();
        }
        self.y != was
    }

    /// The page's top in the window, as scrolled.
    fn page_y(&self) -> i64 {
        self.rect.y - self.y + self.page_top
    }

    fn pane(&self) -> Pane {
        Pane {
            rect: self.rect,
            inset: INSET * self.scale,
            scale: self.scale,
            zoom: Default::default(),
            line: self.line,
        }
    }

    // The body has its own tree. Its origin follows the head, even for
    // fixed boxes. Keep hit testing and painting in the same frame.
    fn body_view(&self) -> View {
        View {
            y: self.y - self.page_top,
            fixed_scrolls: true,
            focus: self.focus,
            selection: self.selection,
            ..View::default()
        }
    }

    fn on_body(&self, x: i64, y: i64) -> bool {
        band(self.rect, self.page_y(), self.page_end()).is_some_and(|body| body.contains(x, y))
    }

    pub fn link_at(&self, x: i64, y: i64) -> Option<usize> {
        if !self.on_body(x, y) {
            return None;
        }
        let laid = self.page.laid.as_deref()?;
        let mut measure = self.measure.try_borrow_mut().ok()?;
        self.body_view()
            .link_at(laid, &mut *measure, &self.pane(), x, y)
    }

    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn begin(&mut self, x: i64, y: i64, shift: bool) {
        if !self.on_body(x, y) {
            self.gesture.cancel();
            self.selection = None;
            return;
        }
        let Some(laid) = self.page.laid.as_deref() else {
            return;
        };
        let link = self.link_at(x, y).map(|link| LinkPress {
            at: (x, y),
            link,
            action: if self.shown_link() != Some(link) {
                LinkClick::Name
            } else if shift {
                LinkClick::OtherBrowser
            } else {
                LinkClick::Open
            },
        });
        let press = Press {
            at: (x, y),
            extend: shift && link.is_none(),
            now: self.now(),
        };
        let mut view = self.body_view();
        let pane = self.pane();
        self.gesture.press(
            &mut view,
            laid,
            self.measure.get_mut(),
            &pane,
            press,
            |_, _| link,
        );
        self.selection = view.selection;
        self.focus = view.focus;
    }

    pub fn held(&self) -> bool {
        self.gesture.held()
    }

    pub fn cancel_pointer(&mut self) {
        self.gesture.cancel();
    }

    pub fn drag(&mut self, x: i64, y: i64) {
        self.gesture.motion((x, y), self.scale);
        self.reselect();
    }

    fn reselect(&mut self) {
        if !self.held() {
            return;
        }
        let Some(laid) = self.page.laid.as_deref() else {
            return;
        };
        let mut view = self.body_view();
        let pane = self.pane();
        self.gesture
            .reselect(&mut view, laid, self.measure.get_mut(), &pane);
        self.selection = view.selection;
        self.focus = view.focus;
    }

    pub fn drag_past(&self) -> bool {
        self.gesture.drag_past(&self.pane()).is_some()
    }

    pub fn drag_scroll(&mut self, now: u64) -> bool {
        let Some(lines) = self.gesture.scroll_due(&self.pane(), now) else {
            return false;
        };
        self.scroll_lines(lines as isize)
    }

    /// Preserve which link the row named before the button hid the hover.
    pub fn release(&mut self, x: i64, y: i64) -> Option<LinkClick> {
        let Click::Activate(hit) = self.gesture.release((x, y), self.now())? else {
            return None;
        };
        let (px, py) = hit.at;
        if self.link_at(px, py) != Some(hit.link) {
            return None;
        }
        self.pointer = Some(hit.at);
        self.stepped = false;
        self.named = hit.action == LinkClick::Name;
        self.hover = Some(hit.link);
        Some(hit.action)
    }

    pub fn selection_key(&mut self, chord: &str) -> bool {
        let Some(laid) = self.page.laid.as_deref() else {
            return false;
        };
        let mut view = self.body_view();
        if chord == "C-a" {
            view.select_all(laid);
        } else if let Some(motion) = selection::motion(chord) {
            let pane = self.pane();
            if let Some(focus) = view.extend_selection(laid, self.measure.get_mut(), &pane, motion)
            {
                let line = td_page::text::line_of(laid, focus);
                if let Some((top, bottom)) =
                    line_span(laid, line, self.scale, i64::from(self.rect.height))
                {
                    self.reveal(self.page_top + top, self.page_top + bottom);
                }
            }
        } else {
            return false;
        }
        self.gesture.cancel();
        self.selection = view.selection;
        self.focus = view.focus;
        true
    }

    pub fn selected_text(&self) -> Result<Option<OwnedText>, TextError> {
        let Some((start, end)) = self.selection.and_then(Selection::range) else {
            return Ok(None);
        };
        let Some(laid) = self.page.laid.as_deref() else {
            return Ok(None);
        };
        let text =
            td_page::text::copied(laid, start, end, td_ui::clipboard::MAX_BYTES, &self.budget)?
                .ok_or(TextError::TooLong)?;
        if text.is_empty() {
            return Ok(None);
        }
        OwnedText::copy(&self.budget, &text).map(Some)
    }

    /// The link under `at`, a window point or none; whether that changed.
    /// After a key step it is none until the pointer moves; after a press
    /// named a link, an absent pointer leaves it named.
    pub fn hover(&mut self, at: Option<(i64, i64)>) -> bool {
        if at.is_none() && self.named {
            return false;
        }
        self.named = false;
        if at != self.pointer {
            self.stepped = false;
        }
        self.pointer = at;
        let hover = at
            .filter(|_| !self.stepped)
            .and_then(|(x, y)| self.link_at(x, y));
        let changed = hover != self.hover;
        self.hover = hover;
        changed
    }

    /// Clear the selection and focused link on Escape.
    pub fn unfocus(&mut self) -> bool {
        self.gesture.cancel();
        let selected = self.selection.take().is_some();
        self.focus.take().is_some() || selected
    }

    /// Focuses the next or previous link, scrolling it into the body;
    /// with none focused, from the body: the first link whose line starts
    /// at its top or below, or the last ending at its bottom or above,
    /// else round. False when the page has no link.
    pub fn step_link(&mut self, forward: bool) -> bool {
        let Some(laid) = self.page.laid.as_deref() else {
            return false;
        };
        let links = laid.links();
        let count = links.len();
        if count == 0 {
            return false;
        }
        let (scale, page_top, y) = (self.scale, self.page_top, self.y);
        let height = i64::from(self.rect.height);
        let span = |line: u32| {
            line_span(laid, line as usize, scale, height)
                .map(|(top, bottom)| (page_top + top, page_top + bottom))
        };
        let next = match (self.focus, forward) {
            (None, true) => links
                .iter()
                .position(|&(_, line)| span(line).is_some_and(|(top, _)| top >= y))
                .unwrap_or(0),
            (None, false) => links
                .iter()
                .rposition(|&(_, line)| span(line).is_some_and(|(_, bottom)| bottom <= y + height))
                .unwrap_or(count - 1),
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => (at + count - 1) % count,
        };
        let shown = links.get(next).and_then(|&(_, line)| span(line));
        self.gesture.cancel();
        self.selection = None;
        self.focus = Some(next);
        self.hover = None;
        self.stepped = true;
        self.named = false;
        if let Some((top, bottom)) = shown {
            self.reveal(top, bottom);
        }
        true
    }

    // Scroll the whole message, including the head above the body.
    fn reveal(&mut self, top: i64, bottom: i64) {
        let height = i64::from(self.rect.height);
        if top < self.y {
            self.y = top;
        } else if bottom > self.y + height {
            self.y = bottom - height;
        }
        self.y = self.y.clamp(0, self.most());
    }

    /// Opens link `at` in `browser` (`td_ui::open::url`): what the status
    /// row says of it.
    pub fn open(&self, at: usize, browser: Option<&str>) -> Option<std::borrow::Cow<'static, str>> {
        use std::borrow::Cow;
        Some(match self.target(at) {
            Ok(target) => match td_ui::open::url(&target, browser) {
                Ok(program) => td_alloc::format_in(
                    &self.budget,
                    format_args!("opened {target} with {program}"),
                )
                .map(Cow::Owned)
                .unwrap_or(Cow::Borrowed("link opened")),
                Err(why) => {
                    td_alloc::format_in(&self.budget, format_args!("link not opened: {why}"))
                        .map(Cow::Owned)
                        .unwrap_or(Cow::Borrowed("link not opened"))
                }
            },
            Err(why) => td_alloc::format_in(&self.budget, format_args!("link not opened: {why}"))
                .map(Cow::Owned)
                .unwrap_or(why),
        })
    }

    /// Opens the link the status row names, as `open`: Return's. None
    /// when it names none.
    pub fn open_shown(&self, browser: Option<&str>) -> Option<std::borrow::Cow<'static, str>> {
        self.open(self.shown_link()?, browser)
    }

    /// What the status row says of the link under the pointer, else the
    /// focused one: where it goes, a long host cut in its middle, or why
    /// it does not.
    pub fn link_note(&self) -> Option<std::borrow::Cow<'static, str>> {
        use std::borrow::Cow;
        Some(match self.target(self.shown_link()?) {
            Ok(target) => shown_target(&self.budget, target)
                .map(Cow::Owned)
                .unwrap_or(Cow::Borrowed("no memory for the link")),
            Err(why) => td_alloc::format_in(&self.budget, format_args!("not opened: {why}"))
                .map(Cow::Owned)
                .unwrap_or(why),
        })
    }

    /// The link the pointer is over, else the focused one.
    pub fn shown_link(&self) -> Option<usize> {
        self.hover.or(self.focus)
    }

    /// Where link `at` goes, as the browser is given it: its `href`
    /// resolved by td-url against the message's `<base href>` when that
    /// is an absolute URL, an `http` or `https` URL in td-url's printable
    /// ASCII, its fragment kept when that is printable ASCII without a
    /// backslash too. A link relative to no base, `//host` included, of
    /// another scheme or one td-url refuses says why it is not opened.
    pub fn target(&self, at: usize) -> Result<String, std::borrow::Cow<'static, str>> {
        let laid = self.page.laid.as_deref().ok_or("no page is laid out")?;
        let &(node, _) = laid.links().get(at).ok_or("no such link")?;
        let tree = laid.tree();
        let href = tree.href(node).ok_or("the link names no target")?.trim();
        let base = tree
            .base()
            .and_then(|base| td_url::Url::parse(base.trim()).ok());
        let (url, fragment) = match base {
            Some(base) => fetched(&self.budget, td_url::resolve(&base, href)?)?,
            None => {
                let https = td_url::Url::parse(NO_BASE_HTTPS)?;
                let http = td_url::Url::parse(NO_BASE_HTTP)?;
                let (url, fragment) = fetched(&self.budget, td_url::resolve(&https, href)?)?;
                let (other, _) = fetched(&self.budget, td_url::resolve(&http, href)?)?;
                if url.https != other.https {
                    return Err("a link relative to the message, which names no base".into());
                }
                (url, fragment)
            }
        };
        let fragment = fragment.filter(|f| f.bytes().all(|b| b.is_ascii_graphic() && b != b'\\'));
        let (hash, fragment) = fragment.as_deref().map_or(("", ""), |value| ("#", value));
        let parts = [url.origin(), url.path_and_query(), hash, fragment];
        let size = parts
            .iter()
            .try_fold(0usize, |n, part| n.checked_add(part.len()))
            .ok_or("no memory for the link")?;
        let mut target = String::new();
        td_alloc::reserve_string_in(&self.budget, &mut target, size)
            .map_err(|_| "no memory for the link")?;
        for part in parts {
            td_alloc::push_str_in(&self.budget, &mut target, part)
                .map_err(|_| "no memory for the link")?;
        }
        Ok(target)
    }

    /// The body painted: paper, the head, the rule, the page, and below
    /// a second rule the band of attachments, each clipped to its own
    /// band, so nothing the message lays out, wherever it places it,
    /// reaches the head, the band or either rule.
    pub fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let Some(damage) = damage.intersection(self.rect) else {
            return;
        };
        sink(Draw {
            clip: damage,
            primitive: Primitive::Fill {
                rect: self.rect,
                color: PAPER,
            },
        });
        let top = self.rect.y - self.y;
        let rule = top + self.head_height + GAP * self.scale;
        let inset = INSET * self.scale;
        let band_top = self.band.as_ref().map(|_| top + self.band_top());
        let band_rule = band_top.map(|band_top| band_top - (GAP + RULE) * self.scale);
        for at in std::iter::once(rule).chain(band_rule) {
            let Some(line) = band(self.rect, at, at + RULE * self.scale) else {
                continue;
            };
            let line = Rect {
                x: line.x + inset,
                width: u32::try_from(i64::from(line.width) - 2 * inset).unwrap_or(0),
                ..line
            };
            if let Some(clip) = damage.intersection(line) {
                sink(Draw {
                    clip,
                    primitive: Primitive::Fill {
                        rect: line,
                        color: BORDER,
                    },
                });
            }
        }
        let (Ok(mut measure), Ok(mut scratch)) =
            (self.measure.try_borrow_mut(), self.scratch.try_borrow_mut())
        else {
            return;
        };
        let page_end = self.page_end();
        let parts = [
            Some((&self.head, top, band(self.rect, top, rule))),
            Some((
                &self.page,
                top + self.page_top,
                band(self.rect, top + self.page_top, page_end),
            )),
            self.band
                .as_ref()
                .zip(band_top)
                .map(|(page, at)| (page, at, band(self.rect, at, i64::MAX))),
        ];
        let link = self.shown_link();
        // Each part by its place, which tags its pictures (`picture_scaled`).
        for (index, part) in parts.into_iter().enumerate() {
            let Some((page, y, clip)) = part else {
                continue;
            };
            let (Some(laid), Some(clip)) = (page.laid.as_deref(), clip) else {
                continue;
            };
            // The focused or hovered link, drawn as selected, on the page.
            let marks = Marks {
                selection: self
                    .selection
                    .filter(|_| index == 1)
                    .and_then(Selection::range),
                link: link
                    .filter(|_| index == 1 && self.selection.and_then(Selection::range).is_none())
                    .and_then(|at| laid.links().get(at))
                    .map(|&(node, _)| node),
                ..Marks::default()
            };
            let Some(damage) = damage.intersection(clip) else {
                continue;
            };
            // The window reserves a paint's glyph scratch so glyphs are
            // drawn by face and size; one it cannot have draws them as
            // they come.
            let _ = paint::reserve(&mut scratch, &self.budget);
            let frame = Frame {
                pane: clip,
                x: self.rect.x + inset,
                y,
                scale: self.scale,
                zoom: Default::default(),
                // A message's fixed boxes scroll with it: its parts are
                // stacked in one pane, no part a viewport of its own.
                fixed: (self.rect.x + inset, y),
            };
            // Each part's pictures are named by its own layout's ids:
            // tagged with the part, so `picture` finds them in it.
            let mut tagged = |draw: Draw| match draw.primitive {
                Primitive::Image { id, rect } => {
                    let tagged = id
                        .checked_mul(PARTS)
                        .and_then(|id| id.checked_add(index as u64));
                    if let Some(id) = tagged {
                        sink(Draw {
                            primitive: Primitive::Image { id, rect },
                            ..draw
                        });
                    }
                }
                _ => sink(draw),
            };
            paint::paint(
                laid,
                &mut measure,
                &frame,
                damage,
                &marks,
                &mut scratch,
                &mut tagged,
            );
        }
    }

    /// Hands `with` the fitted picture an `Image` draw `emit` emitted
    /// names, from the head, the page or the band as its id is tagged,
    /// and the whole multiple of its size it is drawn at, each of its
    /// pixels that many device pixels across.
    pub fn picture_scaled(&self, id: u64, with: &mut dyn FnMut(&Fitted, usize)) {
        let laid = match id % PARTS {
            0 => self.head.laid.as_deref(),
            1 => self.page.laid.as_deref(),
            2 => self.band_laid(),
            _ => None,
        };
        if let Some((fitted, factor)) = laid.and_then(|laid| laid.fitted_by(id / PARTS)) {
            with(fitted, factor);
        }
    }
}

/// The parts `Paged::emit` paints, head, page and band, by which it
/// tags each picture's id.
const PARTS: u64 = 3;

/// A view's pages while its body is one, the pages asked of the page
/// thread, and the frame they were last refused for, which is not tried
/// again until the key, the body or the scale changes.
pub struct Held {
    paged: Option<Paged>,
    refused: Option<Tried>,
    asked: Option<Asked>,
    /// The frame whose pictures were refused beside its shown layout:
    /// its pages are made again whole for any more, the old let go first,
    /// rather than laid again to the same refusal.
    beside: Option<Tried>,
    /// How long a frame waits for the pages it asks (`IN_FRAME`).
    in_frame: Duration,
    /// The page shown last is the message's text, not its HTML.
    text: bool,
    /// Pages were made, or laid again, and shown since the view last
    /// took this (`take_shown`), by its own poll or within a frame's wait.
    shown: bool,
}

impl Default for Held {
    fn default() -> Self {
        Self {
            paged: None,
            refused: None,
            asked: None,
            beside: None,
            in_frame: IN_FRAME,
            text: false,
            shown: false,
        }
    }
}

/// A key (and for `tried`, the pictures come) hashed, the body and the
/// scale.
type Tried = (u64, Rect, usize);

/// How long a frame waits for the pages it asked, so a message laid out
/// in less is shown in the frame that asked, not after a blank one.
#[cfg(not(test))]
const IN_FRAME: Duration = Duration::from_millis(40);
/// The tests see every answer come after the frame that asked, as a slow
/// page's does; `pages_come_in_the_frame_that_asked` waits.
#[cfg(test)]
const IN_FRAME: Duration = Duration::ZERO;

struct Asked {
    tried: Tried,
    /// The frame, its key hashed without the pictures come.
    frame: Tried,
    job: Asking,
}

/// Where the pages made again whole for the same frame were read: scroll,
/// focused link, whether a key stepped it, and the pointer.
type Place = (i64, Option<usize>, bool, Option<(i64, i64)>);

enum Asking {
    /// Pages made whole, the old let go, put back where they were read
    /// when they are the same frame's.
    Make(Pending<MakeJob, Option<Paged>>, Option<Place>),
    /// The shown page laid out again with `come` pictures.
    Lay(Pending<LayJob, Result<Relaid, Refusal>>, usize),
}

fn frame(key: &str, rect: Rect, scale: Scale) -> Tried {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish(), rect, scale.value())
}

/// How many of `tree`'s pictures show one of those come among `names`':
/// an `img` naming one, or for the message's page a drawing painted.
fn named(tree: &Tree, come: &Come, names: Names) -> usize {
    tree.pictures()
        .iter()
        .filter(|&&node| come.at(names, tree, node).is_some())
        .count()
}

/// Whether the message's shown page is laid again for the pictures
/// `come`: they show more of its pictures than its layout lays, or paint
/// again drawings it laid measured only, which name no more.
fn page_wants(paged: &Paged, come: &Come) -> bool {
    let tree = &paged.page.tree;
    let drawn = || {
        tree.pictures()
            .iter()
            .any(|&node| come.drawn(node).is_some())
    };
    wants_more(&paged.page, come, Names::Cid) || (come.repainted() > paged.repainted && drawn())
}

/// The attachments `band` names, hashed: pages made with others are made
/// again, as a page's names move one from below it into it.
fn band_hash<'a>(band: impl Iterator<Item = (usize, &'a str)>) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (at, name) in band {
        at.hash(&mut hasher);
        name.hash(&mut hasher);
    }
    hasher.finish()
}

/// Whether the pictures come name more of `page`'s `img`s among
/// `names`' than its layout lays: only then is it laid again, so a
/// picture for the band does not lay the message's page again, nor
/// one for the page the band.
fn wants_more(page: &Page, come: &Come, names: Names) -> bool {
    let laid = page.laid.as_deref().map_or(0, |laid| laid.want.pictures);
    u32::try_from(named(&page.tree, come, names)).map_or(true, |named| named > laid)
}

/// A shown page's parts to lay again, its old layout kept beside.
fn again_of(page: &Page) -> Option<Again> {
    let old = page.laid.as_ref()?.try_clone().ok()?;
    let want = old.want;
    Some(Again {
        tree: page.tree.try_clone().ok()?,
        markup: page
            .markup
            .as_ref()
            .map(BudgetShared::try_clone)
            .transpose()
            .ok()?,
        sheets: page
            .sheets
            .as_ref()
            .map(BudgetShared::try_clone)
            .transpose()
            .ok()?,
        rung: page.rung,
        notes: page.notes,
        budget: page.budget.try_clone().ok()?,
        old: Some(old),
        keep: true,
        want,
        pictures: None,
    })
}

impl Held {
    pub fn get(&self) -> Option<&Paged> {
        self.paged.as_ref()
    }

    pub fn get_mut(&mut self) -> Option<&mut Paged> {
        self.paged.as_mut()
    }

    /// Let go, before a text is rendered or when the body is no page: a
    /// job asked is cancelled.
    pub fn clear(&mut self) {
        self.asked = None;
        self.shown = false;
        self.paged = None;
        self.refused = None;
        self.beside = None;
    }

    /// Whether pages were made, or laid again, and shown since this was
    /// last asked, once: the view's cue to name the pictures they hold,
    /// or paint again the drawings they lay, whichever path shows them.
    pub fn take_shown(&mut self) -> bool {
        std::mem::take(&mut self.shown)
    }

    /// Whether pages are asked of the page thread and not yet come.
    pub fn working(&self) -> bool {
        self.asked.is_some()
    }

    /// Asks the page thread for the pages for `key` at `rect` and `scale`,
    /// unless it holds them, has asked for them, or they were refused
    /// there. Pages for another frame are made whole, the old let go
    /// first; for pictures come since, the shown page or band is laid
    /// out again, shown meanwhile. With `band`, the attachments among
    /// `pictures` are shown below the page; the key names whether.
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        key: &str,
        head: &str,
        content: Content,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        pictures: Option<&Pictures>,
        band: bool,
    ) {
        self.show_within(
            key,
            head,
            content,
            rect,
            scale,
            faces,
            || Budget::with_reservation_limit(BUDGET, usize::MAX).ok(),
            pictures,
            band,
        );
    }

    /// `show` with a budget created only when a fresh page is needed.
    #[allow(clippy::too_many_arguments)]
    fn show_within(
        &mut self,
        key: &str,
        head: &str,
        content: Content,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        make_budget: impl FnOnce() -> Option<Budget>,
        pictures: Option<&Pictures>,
        band: bool,
    ) {
        self.text = matches!(content, Content::Text(_));
        let count = pictures.map_or(0, Pictures::count);
        let below = pictures.filter(|_| band);
        let band_of = band_hash(below.into_iter().flat_map(Pictures::below));
        let same = self.get().filter(|paged| paged.is(key, rect, scale));
        // Pages showing other attachments below are made again whole.
        let fresh = same.filter(|paged| paged.band_of == band_of);
        if fresh.is_some_and(|paged| paged.pictures == count) {
            return;
        }
        let laid = fresh.is_some();
        let frame = frame(key, rect, scale);
        // Where the frame's pages were read: the shown ones', or those a
        // remake of the same frame still asked carries.
        let place = same
            .map(|paged| (paged.y, paged.focus, paged.stepped, paged.pointer))
            .or_else(|| match self.asked.as_ref() {
                Some(Asked {
                    frame: asked,
                    job: Asking::Make(_, place),
                    ..
                }) if *asked == frame => *place,
                _ => None,
            });
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        count.hash(&mut hasher);
        band_of.hash(&mut hasher);
        let tried = (hasher.finish(), rect, scale.value());
        if self.refused == Some(tried) || self.asked.as_ref().is_some_and(|a| a.tried == tried) {
            return;
        }
        self.asked = None;
        let mut come = None;
        if let Some(paged) = self.paged.as_mut().filter(|_| laid) {
            if let Some(pictures) = pictures {
                let Some(snapshot) = pictures.come() else {
                    self.refused = Some(tried);
                    return;
                };
                come = Some(snapshot);
            }
            // Pictures come that no `img` of the shown page or band names
            // beyond those it lays (a background's, a link's, or the page
            // stepped down to its text) change nothing it lays.
            let named = come.as_ref().is_some_and(|come| {
                page_wants(paged, come)
                    || paged
                        .band
                        .as_ref()
                        .is_some_and(|band| wants_more(band, come, Names::Attached))
            });
            if !named {
                // Shown with all come, as laid again would be: the view
                // may paint again the drawings it lays.
                paged.pictures = count;
                self.shown = true;
                return;
            }
        }
        if laid && self.beside != Some(frame) {
            if let Some(pending) = come.take().and_then(|come| self.lay(come, faces, scale)) {
                self.asked = Some(Asked {
                    tried,
                    frame,
                    job: Asking::Lay(pending, count),
                });
                self.wait_in_frame();
                // Refused beside within the frame's wait, the pages are
                // made whole now: no later frame is asked for.
                if self.asked.is_some() || self.beside != Some(frame) {
                    return;
                }
            }
        }
        self.paged = None;
        let job = (|| {
            let budget = make_budget()?;
            let band = match below {
                Some(pictures) => pictures.attachments(&budget)?,
                None => Vec::new(),
            };
            Some(MakeJob {
                key: td_alloc::string_in(&budget, key).ok()?,
                head: td_alloc::string_in(&budget, head).ok()?,
                source: Source::of(&budget, content)?,
                rect,
                scale,
                faces: faces.cloned(),
                budget,
                band,
                pictures: match (come, pictures) {
                    (Some(snapshot), _) => Some(snapshot),
                    (None, Some(pictures)) => Some(pictures.come()?),
                    (None, None) => None,
                },
            })
        })();
        match job.and_then(|job| worker::ask(job, Job::Make)) {
            Some(pending) => {
                self.asked = Some(Asked {
                    tried,
                    frame,
                    job: Asking::Make(pending, place),
                });
                self.wait_in_frame();
            }
            None => self.refused = Some(tried),
        }
    }

    /// Waits `IN_FRAME` at most for the job just asked, and takes its
    /// answer if it came.
    fn wait_in_frame(&mut self) {
        if self.in_frame.is_zero() {
            return;
        }
        match self.asked.as_ref().map(|asked| &asked.job) {
            Some(Asking::Make(pending, _)) => pending.wait_for(self.in_frame),
            Some(Asking::Lay(pending, _)) => pending.wait_for(self.in_frame),
            None => return,
        }
        self.poll();
    }

    /// Asks for the shown page, its band, or both, laid out again with
    /// the pictures `come`: each that names one of them among its own.
    fn lay(
        &self,
        come: Come,
        faces: Option<&Faces>,
        scale: Scale,
    ) -> Option<Pending<LayJob, Result<Relaid, Refusal>>> {
        let paged = self.paged.as_ref()?;
        let page = if page_wants(paged, &come) {
            Some(again_of(&paged.page)?)
        } else {
            None
        };
        let band = match paged.band.as_ref() {
            Some(band) if wants_more(band, &come, Names::Attached) => Some(again_of(band)?),
            _ => None,
        };
        let job = LayJob {
            page,
            band,
            budget: paged.budget.try_clone().ok()?,
            pictures: come,
            faces: faces.cloned(),
            scale,
        };
        worker::ask(job, Job::Lay)
    }

    /// Takes what the page thread has answered: whether the pages shown
    /// changed, or what the status row says of them.
    pub fn poll(&mut self) -> bool {
        let Some(asked) = self.asked.as_ref() else {
            return false;
        };
        let (tried, frame) = (asked.tried, asked.frame);
        match &asked.job {
            Asking::Make(pending, place) => {
                let place = *place;
                let made = match pending.take() {
                    Taken::Waiting => return false,
                    Taken::Done(made) => made,
                    Taken::Lost => None,
                };
                self.asked = None;
                self.refused = made.is_none().then_some(tried);
                self.shown |= made.is_some();
                self.paged = made;
                // Made again whole for the same frame, the pages are put
                // back where they were read: the same HTML, the same links.
                if let Some((paged, (y, focus, stepped, pointer))) = self.paged.as_mut().zip(place)
                {
                    paged.y = y.clamp(0, paged.most());
                    let links = paged
                        .page
                        .laid
                        .as_deref()
                        .map_or(0, |laid| laid.links().len());
                    paged.focus = focus.filter(|&at| at < links);
                    paged.stepped = stepped && paged.focus.is_some();
                    paged.pointer = pointer;
                }
                true
            }
            Asking::Lay(pending, come) => {
                let come = *come;
                let laid = match pending.take() {
                    Taken::Waiting => return false,
                    Taken::Done(laid) => laid,
                    Taken::Lost => Err(Refusal::Limit("lost")),
                };
                self.asked = None;
                // Laid again from the pages still shown: each part's tree
                // the shown one's.
                let same = |new: &Option<Page>, old: Option<&Page>| match (new, old) {
                    (None, _) => true,
                    (Some(new), Some(old)) => BudgetShared::ptr_eq(&new.tree, &old.tree),
                    (Some(_), None) => false,
                };
                let shown = self.paged.as_mut().filter(|paged| {
                    laid.as_ref().is_ok_and(|relaid| {
                        same(&relaid.page, Some(&paged.page))
                            && same(&relaid.band, paged.band.as_ref())
                    })
                });
                match (shown, laid) {
                    (Some(paged), Ok(relaid)) => {
                        if let Some(page) = relaid.page {
                            paged.page = page;
                            paged.repainted = relaid.repainted;
                        }
                        if let Some(band) = relaid.band {
                            paged.band = Some(band);
                        }
                        paged.pictures = come;
                        paged.y = paged.y.clamp(0, paged.most());
                        self.shown = true;
                    }
                    // Refused beside the shown layout, the pages are made
                    // again whole at the next frame, and for any picture
                    // after.
                    _ => self.beside = Some(frame),
                }
                true
            }
        }
    }

    /// `show` for `html`, no attachments shown: the tests'.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn show_html(
        &mut self,
        key: &str,
        head: &str,
        html: &str,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        pictures: Option<&Pictures>,
    ) {
        self.show(
            key,
            head,
            Content::Html(html),
            rect,
            scale,
            faces,
            pictures,
            false,
        );
    }

    /// `show_within` for `html`, no attachments shown: the tests'.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn show_html_within(
        &mut self,
        key: &str,
        head: &str,
        html: &str,
        rect: Rect,
        scale: Scale,
        faces: Option<&Faces>,
        limit: usize,
        pictures: Option<&Pictures>,
    ) {
        self.show_within(
            key,
            head,
            Content::Html(html),
            rect,
            scale,
            faces,
            || Budget::with_reservation_limit(limit, usize::MAX).ok(),
            pictures,
            false,
        );
    }

    /// Waits until the job asked, if one is, has answered, taking nothing.
    #[cfg(test)]
    pub fn wait_ready(&self) {
        match self.asked.as_ref().map(|asked| &asked.job) {
            Some(Asking::Make(pending, _)) => pending.wait_ready(),
            Some(Asking::Lay(pending, _)) => pending.wait_ready(),
            None => {}
        }
    }

    /// Waits `wait` at most for the pages a frame asks, as the window does
    /// (`IN_FRAME`), rather than the tests' none.
    #[cfg(test)]
    pub fn wait_in_frames(&mut self, wait: Duration) {
        self.in_frame = wait;
    }

    /// `poll`, waited for: the tests'.
    #[cfg(test)]
    pub fn settle(&mut self) {
        while let Some(asked) = self.asked.as_ref() {
            match &asked.job {
                Asking::Make(pending, _) => pending.wait_ready(),
                Asking::Lay(pending, _) => pending.wait_ready(),
            }
            self.poll();
        }
    }

    /// What the status row says of the pages.
    pub fn note(&self) -> Option<std::borrow::Cow<'static, str>> {
        use std::borrow::Cow;
        match &self.paged {
            Some(paged) => paged.note(),
            None if self.asked.is_some() && self.text => {
                Some(Cow::Borrowed("Laying out the message"))
            }
            None if self.asked.is_some() => Some(Cow::Borrowed("Laying out the HTML")),
            None if self.refused.is_some() && self.text => {
                Some(Cow::Borrowed("Message could not be laid out; i: text"))
            }
            None if self.refused.is_some() => {
                Some(Cow::Borrowed("HTML could not be laid out; h: text"))
            }
            None => None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use td_ui::raster::{Composition, Surface};

    const BODY: Rect = Rect {
        x: 0,
        y: 24,
        width: 640,
        height: 400,
    };

    /// The pages painted over a surface, read back as td-ui reads a frame.
    struct Shown<'a>(&'a Paged);

    impl Composition for Shown<'_> {
        fn surface(&self) -> Surface {
            Surface::new(
                640,
                480,
                Scale::new(self.0.scale.try_into().unwrap()).unwrap(),
            )
            .unwrap()
        }
        fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
            self.0.emit(damage, sink);
        }
        fn picture_scaled(&self, id: u64, with: &mut dyn FnMut(&Fitted, usize)) {
            self.0.picture_scaled(id, with);
        }
    }

    fn text(paged: &Paged) -> String {
        td_ui::driven::text(&Shown(paged)).unwrap().2
    }

    fn made(head: &str, html: &str) -> Paged {
        Paged::make("m", head, html, BODY, Scale::default(), None, BUDGET, None).expect("made")
    }

    /// The head is td-mail's text above the page and the page is the
    /// message's HTML styled by its own sheet: what it hides is not shown,
    /// and its styles do not reach the head, another document.
    #[test]
    fn the_head_and_the_styled_page_are_shown_apart() {
        let html = "<style>.gone{display:none} *{color:red}</style>\
                    <p>Seen words<span class=gone>hidden words</span>\
                    <style>body{display:none}</style>";
        let paged = made("From: a@example.org\nSubject: Hi", html);
        let shown = text(&paged);
        assert!(shown.contains("From: a@example.org"), "{shown}");
        assert!(shown.contains("Subject: Hi"), "{shown}");
        assert!(!shown.contains("hidden words"), "{shown}");
        // The message's `body{display:none}` hid its own page.
        assert!(!shown.contains("Seen words"), "{shown}");
        assert_eq!(paged.note(), None);
        assert!(paged.head_height > 0);
        assert!(paged.page_top > paged.head_height);
        // Without the rule the page shows.
        let plain = made("Subject: Hi", "<p>Seen words");
        assert!(text(&plain).contains("Seen words"));
    }

    #[test]
    fn the_body_alone_is_highlighted_and_copied_across_scrolls() {
        let mut paged = made("Subject: Hi", &"<p>words</p>".repeat(100));
        assert!(paged.selection_key("C-a"));
        let mut highlights = 0;
        paged.emit(BODY, &mut |draw| {
            if let Primitive::Fill {
                rect,
                color: td_ui::raster::SELECTED,
            } = draw.primitive
            {
                assert!(rect.y >= paged.page_y());
                highlights += 1;
            }
        });
        assert!(highlights > 0);
        assert!(paged.scroll_to(true));
        let text = paged.selected_text().unwrap().unwrap();
        assert_eq!(text.lines().count(), 100);
        assert!(text.lines().all(|line| line == "words"));
        assert!(paged.scroll_to(false));
        paged.begin(BODY.x + 5, BODY.y + 2, false);
        assert!(!paged.held());
        assert!(paged.selected_text().unwrap().is_none());
    }

    /// Between the head and the page td-mail draws its rule, and nothing
    /// the message lays out, however far up it places it, is drawn over
    /// the head or the rule.
    #[test]
    fn the_message_draws_below_the_rule_alone() {
        let html = "<p style='margin-top:-200px'>over the head</p>\
                    <p style='margin-top:200px'>in its place";
        let paged = made("Subject: Hi", html);
        let shown = text(&paged);
        assert!(shown.contains("Subject: Hi"), "{shown}");
        assert!(!shown.contains("over the head"), "{shown}");
        assert!(shown.contains("in its place"), "{shown}");
        let mut rules = Vec::new();
        let mut lowest_page_draw = i64::MAX;
        paged.emit(BODY, &mut |draw| match draw.primitive {
            Primitive::Fill { rect, color } if color == BORDER => rules.push(rect),
            _ if draw.clip.y > BODY.y => {
                lowest_page_draw = lowest_page_draw.min(draw.clip.y);
            }
            _ => {}
        });
        let [rule] = rules[..] else {
            panic!("one rule: {rules:?}");
        };
        assert_eq!(rule.y, BODY.y + paged.head_height + GAP);
        assert_eq!(rule.height, RULE as u32);
        assert!(lowest_page_draw > rule.y, "{lowest_page_draw}");
    }

    /// A message's attachments are laid below its page, under a second
    /// rule, as td-mail's own page: each named, its picture within the
    /// body's width and 20 em, whether the page is the message's HTML or
    /// its text. The message's HTML names none of them, and draws nothing
    /// past its own end over them.
    #[test]
    fn a_messages_attachments_are_laid_below_its_page() {
        use crate::ui::pictures::tests::{attached_come, png};
        let one = Scale::default();
        let come = attached_come(&[("tall.png", &png(40, 3000)), ("wide.png", &png(3000, 40))]);
        let band = come
            .attachments(&td_alloc::Alloc::UNLIMITED)
            .expect("names");
        let make = |content, band: &[(usize, String)], pictures| {
            Paged::make_with(
                "m",
                "Subject: Hi",
                content,
                BODY,
                one,
                None,
                BUDGET,
                band,
                pictures,
            )
            .expect("made")
        };
        let texted = make(Content::Text("hello\nworld"), &band, Some(&come));
        assert!(texted.text);
        let height = |paged: &Paged| paged.band_laid().map(|laid| bottom(laid, 1));
        let laid = height(&texted).expect("a band");
        // The tall picture 320 CSS px high, the wide one the body's width.
        assert!((320..600).contains(&laid), "{laid}");
        let bare = height(&make(Content::Text("hello\nworld"), &band, None)).expect("a band");
        assert!(bare + 300 < laid, "{bare} {laid}");
        assert!(make(Content::Text("hello"), &[], Some(&come))
            .band
            .is_none());
        let shown = text(&texted);
        assert!(shown.contains("hello"), "{shown}");
        assert!(shown.contains("tall.png"), "{shown}");
        let mut rules = Vec::new();
        texted.emit(BODY, &mut |draw| {
            if let Primitive::Fill { rect, color } = draw.primitive {
                if color == BORDER {
                    rules.push(rect);
                }
            }
        });
        assert_eq!(rules.len(), 2, "{rules:?}");
        assert_eq!(
            rules.get(1).map(|rule| rule.y),
            Some(BODY.y + texted.band_top() - GAP - RULE)
        );

        // HTML naming td-mail's own `src` lays no picture for it.
        let src = "td-attachment:0";
        let html = format!("<p>a<img src='{src}'>");
        let page_end = |paged: &Paged| paged.band_top();
        assert_eq!(
            page_end(&make(Content::Html(&html), &band, Some(&come))),
            page_end(&make(Content::Html(&html), &band, None))
        );
        // What the HTML lays past its own box is above the band, which
        // begins below the page's overflow.
        let over = "<div style='height:4px'><p style='margin-top:40px'>past its box</p></div>";
        let paged = make(Content::Html(over), &band, Some(&come));
        let shown = text(&paged);
        assert!(shown.contains("past its box"), "{shown}");
        assert!(shown.contains("tall.png"), "{shown}");
        assert!(
            paged.band_top() - paged.page_top > 40 + 2 * GAP + RULE,
            "{} {}",
            paged.band_top(),
            paged.page_top
        );
    }

    /// A press is on an attachment's picture where its pixels are drawn,
    /// each picture's place its own, and on none at its name, below the
    /// pictures or on the message's text; scrolled, as drawn.
    #[test]
    fn a_band_picture_is_found_where_it_is_drawn() {
        use crate::ui::pictures::tests::attached_come;
        let one = Scale::default();
        let red = td_png::encode_rgb8(60, 40, &[200, 20, 20].repeat(60 * 40)).unwrap();
        let blue = td_png::encode_rgb8(60, 40, &[20, 20, 200].repeat(60 * 40)).unwrap();
        let pictures = attached_come(&[("red.png", &red), ("blue.png", &blue)]);
        let band = pictures
            .attachments(&td_alloc::Alloc::UNLIMITED)
            .expect("names");
        let text = "a line of the message\n".repeat(14);
        let mut paged = Paged::make_with(
            "m",
            "Subject: Hi",
            Content::Text(&text),
            BODY,
            one,
            None,
            BUDGET,
            &band,
            Some(&pictures),
        )
        .expect("made");
        // Where a picture's colour is first drawn, a few pixels in.
        let found = |paged: &Paged, colour: [u8; 3]| {
            let frame = td_ui::driven::paint(&Shown(paged)).expect("painted");
            let (rgb, _) = frame.rgb.as_chunks::<3>();
            let first = rgb.iter().position(|pixel| *pixel == colour)?;
            let (x, y) = ((first % 640) as i64 + 3, (first / 640) as i64 + 3);
            Some(paged.band_picture_at(x, y))
        };
        // The message's text is no picture.
        assert_eq!(paged.band_picture_at(BODY.x + 20, BODY.y + 40), None);
        // Scrolled to its end, both are in view, each found as its own.
        assert!(paged.scroll_to(true));
        assert_eq!(found(&paged, [200, 20, 20]), Some(Some(0)));
        assert_eq!(found(&paged, [20, 20, 200]), Some(Some(1)));
        // At a name, beside a picture or below the pictures, none.
        let top = BODY.y - paged.y + paged.band_top();
        assert_eq!(paged.band_picture_at(BODY.x + 20, top + 4), None);
        let frame = td_ui::driven::paint(&Shown(&paged)).expect("painted");
        let (rgb, _) = frame.rgb.as_chunks::<3>();
        let first = rgb
            .iter()
            .position(|pixel| *pixel == [20, 20, 200])
            .unwrap();
        let (x, y) = ((first % 640) as i64, (first / 640) as i64);
        assert_eq!(paged.band_picture_at(x + 100, y + 3), None);
        assert_eq!(paged.band_picture_at(x + 3, y + 45), None);
    }

    /// Laid under the user agent's style alone, as when td-page steps the
    /// band down its ladder, the pictures are inline in lines, not boxes,
    /// and a press is found on each where it is drawn as well.
    #[test]
    fn an_inline_band_picture_is_found_where_it_is_drawn() {
        use crate::ui::pictures::tests::attached_come;
        let one = Scale::default();
        let red = td_png::encode_rgb8(60, 40, &[200, 20, 20].repeat(60 * 40)).unwrap();
        let blue = td_png::encode_rgb8(60, 40, &[20, 20, 200].repeat(60 * 40)).unwrap();
        let pictures = attached_come(&[("red.png", &red), ("blue.png", &blue)]);
        let band = pictures
            .attachments(&td_alloc::Alloc::UNLIMITED)
            .expect("names");
        let mut paged = Paged::make_with(
            "m",
            "Subject: Hi",
            Content::Text("hello"),
            BODY,
            one,
            None,
            BUDGET,
            &band,
            Some(&pictures),
        )
        .expect("made");
        let markup = format!(
            "<!doctype html><body><p>red.png</p><img alt=\"\" src=\"{}\">\
             <p>blue.png</p><img alt=\"\" src=\"{}\">",
            "td-attachment:0", "td-attachment:1"
        );
        let budget = Budget::new(BUDGET).unwrap();
        let wanted = want(BODY, 1).unwrap();
        let mut measure = Measure::new(Metrics::new(None, one), TextFamily::Sans);
        let cancel = AtomicBool::new(false);
        let markup = BudgetShared::new(&budget, BudgetString::copy(&budget, &markup).unwrap());
        let page =
            pipeline::markup_page(markup.unwrap(), wanted, &mut measure, &cancel, &budget).unwrap();
        let page = with_pictures(
            page,
            pictures.come().as_ref(),
            Names::Attached,
            wanted,
            &mut measure,
            &cancel,
        )
        .unwrap();
        paged.band = Some(page);
        let laid = paged.band_laid().unwrap();
        assert!(!laid.layout.boxes.iter().any(|geometry| geometry.replaced));
        let inline = laid
            .layout
            .lines
            .iter()
            .flat_map(|line| line.replaced.iter());
        assert_eq!(inline.filter(|r| !r.atomic).count(), 2);
        let frame = td_ui::driven::paint(&Shown(&paged)).expect("painted");
        let (rgb, _) = frame.rgb.as_chunks::<3>();
        for (colour, place) in [([200, 20, 20], 0), ([20, 20, 200], 1)] {
            let first = rgb.iter().position(|pixel| *pixel == colour).unwrap();
            let (x, y) = ((first % 640) as i64, (first / 640) as i64);
            assert_eq!(paged.band_picture_at(x, y), Some(place));
            assert_eq!(paged.band_picture_at(x + 59, y + 39), Some(place));
            assert_eq!(paged.band_picture_at(x + 60, y + 3), None);
            assert_eq!(paged.band_picture_at(x - 1, y + 3), None);
        }
    }

    /// How many pixels of a painted `paged` are the test PNG's colour.
    fn painted_picture(paged: &Paged) -> usize {
        let frame = td_ui::driven::paint(&Shown(paged)).expect("painted");
        frame
            .rgb
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|pixel| **pixel == [40, 90, 160])
            .count()
    }

    /// The band's pictures are painted, as a `cid:` picture on the page
    /// is.
    #[test]
    fn the_bands_pictures_are_painted() {
        use crate::ui::pictures::tests::{attached_come, come, png};
        let one = Scale::default();
        let cid = Paged::make(
            "m",
            "Subject: Hi",
            "<p>see <img src='cid:a@x'>",
            BODY,
            one,
            None,
            BUDGET,
            Some(&come("a@x", &png(160, 120))),
        )
        .expect("made");
        assert!(
            painted_picture(&cid) > 160 * 100,
            "{}",
            painted_picture(&cid)
        );
        let pictures = attached_come(&[("photo.png", &png(160, 120))]);
        let band = pictures
            .attachments(&td_alloc::Alloc::UNLIMITED)
            .expect("names");
        let paged = Paged::make_with(
            "m",
            "Subject: Hi",
            Content::Text("A photo from the trip."),
            BODY,
            one,
            None,
            BUDGET,
            &band,
            Some(&pictures),
        )
        .expect("made");
        assert_eq!(paged.band_pictures(), Some(1));
        assert!(
            painted_picture(&paged) > 160 * 100,
            "{}",
            painted_picture(&paged)
        );
    }

    /// At a scale of 2 a picture laid at twice its pixels is drawn so,
    /// filling its box in the recorded frame too: more
    /// than its own pixels' worth of the window is its colour.
    #[test]
    fn a_picture_is_drawn_at_the_multiple_it_is_laid_at() {
        use crate::ui::pictures::tests::{attached_come, png};
        let two = Scale::new(2).expect("scale");
        let pictures = attached_come(&[("photo.png", &png(160, 120))]);
        let band = pictures
            .attachments(&td_alloc::Alloc::UNLIMITED)
            .expect("names");
        let paged = Paged::make_with(
            "m",
            "Subject: Hi",
            Content::Text("hi"),
            BODY,
            two,
            None,
            BUDGET,
            &band,
            Some(&pictures),
        )
        .expect("made");
        let drawn = painted_picture(&paged);
        assert!(drawn > 2 * 160 * 120, "{drawn}");
    }

    /// An attachment's name is td-mail's text: markup in it is escaped
    /// and laid as text, a control character a space, so a name cannot
    /// name a picture or add markup.
    #[test]
    fn an_attachments_name_is_escaped() {
        let budget = Budget::new(1 << 20).expect("budget");
        let hostile = "</p><img src=\"cid:a@x\">&amp;\u{7}.png".to_string();
        let markup = band_markup(&[(0, hostile)], &budget).expect("markup");
        let markup = markup.as_str();
        let names = markup.strip_prefix(BAND_STYLE).expect("the style first");
        assert_eq!(
            names,
            "<p>&lt;/p&gt;&lt;img src=\"cid:a@x\"&gt;&amp;amp; .png</p>\
             <img alt=\"\" src=\"td-attachment:0\">"
        );
    }

    /// The page's links are found on the page alone: none under the
    /// band, though the page's last line is a link.
    #[test]
    fn no_page_link_is_found_over_the_band() {
        use crate::ui::pictures::tests::{attached_come, png};
        let come = attached_come(&[("a.png", &png(40, 40))]);
        let band = come
            .attachments(&td_alloc::Alloc::UNLIMITED)
            .expect("names");
        let html = "<p><a href='https://e.example/1'>one</a>";
        let paged = Paged::make_with(
            "m",
            "Subject: Hi",
            Content::Html(html),
            BODY,
            Scale::default(),
            None,
            BUDGET,
            &band,
            Some(&come),
        )
        .expect("made");
        assert!(point_on(&paged, 0).is_some());
        let top = BODY.y + paged.band_top();
        let bottom = BODY.y + i64::from(BODY.height);
        for y in (top..bottom).step_by(2) {
            for x in (BODY.x..BODY.x + i64::from(BODY.width)).step_by(4) {
                assert_eq!(paged.link_at(x, y), None, "{x} {y}");
            }
        }
    }

    /// A picture for the band lays the band again, not the message's
    /// HTML page; one for the page lays the page again, not the band.
    #[test]
    fn a_picture_lays_again_only_what_names_it() {
        use crate::ui::pictures::tests::{answer, attaching, come, png};
        let one = Scale::default();
        // The page's `cid:` picture has come and is laid.
        let mut pictures = attaching(come("logo@x", &png(40, 40)), &["a.png"]);
        let html = "<p>see <img src='cid:logo@x'></p>";
        let laid_of = |held: &Held| {
            let paged = held.get().expect("shown");
            (
                paged.page.laid.as_deref().map(|laid| laid as *const Laid),
                paged.band_laid().map(|laid| laid as *const Laid),
            )
        };
        let mut held = Held::default();
        let content = Content::Html(html);
        held.show(
            "m",
            "Subject: Hi",
            content,
            BODY,
            one,
            None,
            Some(&pictures),
            true,
        );
        held.settle();
        let (page, band) = laid_of(&held);
        let blob = pictures.next_ask().expect("asked").blob_id.clone();
        assert_eq!(
            answer(&mut pictures, &blob, Some(&png(40, 200))),
            Some(true)
        );
        held.show(
            "m",
            "Subject: Hi",
            content,
            BODY,
            one,
            None,
            Some(&pictures),
            true,
        );
        held.settle();
        let (page_again, band_again) = laid_of(&held);
        assert_eq!(page_again, page);
        assert_ne!(band_again, band);
        assert!(!wants_more(
            &held.get().expect("shown").page,
            &pictures.come().expect("come"),
            Names::Cid
        ));
    }

    /// An attachment the page names by `cid:` is the page's to show: the
    /// pages made before the page was read for its names show it below,
    /// and are made again without it once it is.
    #[test]
    fn an_attachment_the_page_names_leaves_the_band() {
        let (message, mut pictures) = crate::ui::pictures::tests::logo_and_photo();
        let html = Content::Html("<p>see <img src='cid:logo@x'></p>");
        pictures.show_html(true);
        let show = |held: &mut Held, pictures: &Pictures| {
            let one = Scale::default();
            held.show(
                "m",
                "Subject: Hi",
                html,
                BODY,
                one,
                None,
                Some(pictures),
                true,
            );
            held.settle();
        };
        let mut held = Held::default();
        show(&mut held, &pictures);
        let shown = text(held.get().expect("shown"));
        assert!(shown.contains("logo.png"), "{shown}");
        assert!(shown.contains("photo.png"), "{shown}");
        let tree = &held.get().expect("shown").page.tree;
        pictures.name(&message, Some(tree)).expect("named");
        show(&mut held, &pictures);
        let shown = text(held.get().expect("shown"));
        assert!(!shown.contains("logo.png"), "{shown}");
        assert!(shown.contains("photo.png"), "{shown}");
    }

    /// A drawing painted again lays again a page with drawings, and not
    /// one with none to lay, as a page stepped down to its text.
    #[test]
    fn a_repaint_lays_again_only_a_page_with_drawings() {
        let html = "<body style=margin:0><svg><rect width=99 height=99 fill=red /></svg>";
        let sized = "<body style=margin:0><svg width=40 height=20>\
                     <rect width=99 height=99 fill=red /></svg>";
        let pictures = crate::ui::pictures::tests::repainted(html, sized);
        let come = pictures.come().expect("come");
        assert!(come.repainted() > 0);
        assert!(page_wants(&made("Subject: Hi", html), &come));
        assert!(!page_wants(&made("Subject: Hi", "<p>no drawing"), &come));
    }

    /// Pictures come that the shown page lays none of still cue the
    /// view that it is shown with them all: drawings waiting for such a
    /// page are painted again.
    #[test]
    fn pictures_the_page_lays_none_of_still_cue_the_view() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = "<p>no picture</p>";
        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", html, BODY, one, None, None);
        held.settle();
        assert!(held.take_shown());
        let pictures = come("logo@x", &png(4, 4));
        held.show_html("m", "Subject: Hi", html, BODY, one, None, Some(&pictures));
        assert!(!held.working());
        assert_eq!(held.get().expect("shown").pictures_come(), pictures.count());
        assert!(held.take_shown());
    }

    /// A `cid:` picture that comes after the band's lays the message's
    /// page again, not the band.
    #[test]
    fn a_cid_picture_lays_the_page_and_not_the_band_again() {
        use crate::ui::pictures::tests::{answer, cid_and_attached, png};
        let one = Scale::default();
        let mut pictures = cid_and_attached("logo@x", &["a.png"]);
        let content = Content::Html("<p>see <img src='cid:logo@x'></p>");
        let laid_of = |held: &Held| {
            let paged = held.get().expect("shown");
            (
                paged.page.laid.as_deref().map(|laid| laid as *const Laid),
                paged.band_laid().map(|laid| laid as *const Laid),
            )
        };
        // The attachment first, with the page not shown; then the page's.
        pictures.show_html(false);
        let blob = pictures.next_ask().expect("asked").blob_id.clone();
        assert_eq!(
            answer(&mut pictures, &blob, Some(&png(40, 200))),
            Some(true)
        );
        pictures.show_html(true);
        let mut held = Held::default();
        held.show(
            "m",
            "Subject: Hi",
            content,
            BODY,
            one,
            None,
            Some(&pictures),
            true,
        );
        held.settle();
        let (page, band) = laid_of(&held);
        let blob = pictures.next_ask().expect("asked").blob_id.clone();
        assert_eq!(blob, "b1");
        assert_eq!(answer(&mut pictures, &blob, Some(&png(40, 40))), Some(true));
        held.show(
            "m",
            "Subject: Hi",
            content,
            BODY,
            one,
            None,
            Some(&pictures),
            true,
        );
        held.settle();
        let (page_again, band_again) = laid_of(&held);
        assert_ne!(page_again, page);
        assert_eq!(band_again, band);
    }

    /// A text page says when its text was cut at td-mail's input limit,
    /// and that i shows it whole; one shown whole says nothing; one being
    /// made says it is the message's, not HTML.
    #[test]
    fn a_text_page_says_when_its_text_is_cut() {
        let one = Scale::default();
        let make = |text| {
            Paged::make_with(
                "m",
                "Subject: Hi",
                Content::Text(text),
                BODY,
                one,
                None,
                BUDGET,
                &[],
                None,
            )
            .expect("made")
        };
        let long = "words of a long message ".repeat(30_000);
        assert!(long.len() > crate::compose::HTML_LIMITS.input);
        assert_eq!(
            make(&long).note().as_deref(),
            Some("Message past 512 KiB not shown; i: text")
        );
        // Lines past td-page's within 512 KiB pass the page's budget
        // before td-page cuts them: refused, the text is in the pane.
        let lines = "\n".repeat(2 * td_page::pipeline::MAX_TEXT_LINES + 2);
        assert!(lines.len() > crate::compose::HTML_LIMITS.input);
        assert_eq!(
            make(&lines).note().as_deref(),
            Some("Message past td-mail's limits (memory); i: text")
        );
        assert_eq!(make("short").note(), None);
        let mut held = Held::default();
        held.show(
            "m",
            "Subject: Hi",
            Content::Text("short"),
            BODY,
            one,
            None,
            None,
            false,
        );
        assert_eq!(held.note().as_deref(), Some("Laying out the message"));
        held.settle();
        assert_eq!(held.note(), None);
    }

    /// Attachments' pictures that come while the band is shown lay the
    /// band out again, the pages and their place kept.
    #[test]
    fn attachments_come_lay_the_band_again() {
        use crate::ui::pictures::tests::{answer, attached_asking, png};
        let one = Scale::default();
        let mut pictures = attached_asking(&["a.png", "b.png"]);
        let content = Content::Text("hello\nworld");
        let mut held = Held::default();
        held.show(
            "m",
            "Subject: Hi",
            content,
            BODY,
            one,
            None,
            Some(&pictures),
            true,
        );
        held.settle();
        let first: *const Paged = held.get().expect("made");
        let bare = held
            .get()
            .and_then(Paged::band_laid)
            .map(|laid| bottom(laid, 1));
        let blob = pictures.next_ask().expect("asked").blob_id.clone();
        assert_eq!(
            answer(&mut pictures, &blob, Some(&png(40, 200))),
            Some(true)
        );
        held.show(
            "m",
            "Subject: Hi",
            content,
            BODY,
            one,
            None,
            Some(&pictures),
            true,
        );
        held.settle();
        let paged = held.get().expect("laid again");
        assert_eq!(paged as *const Paged, first);
        assert_eq!(paged.pictures, 1);
        let laid = paged.band_laid().map(|laid| bottom(laid, 1));
        assert!(laid > bare, "{laid:?} {bare:?}");
    }

    /// A head of any length scrolls away with the page, so all of it can
    /// be read, and the page keys and the ends move through both.
    #[test]
    fn a_long_head_scrolls_away_with_the_page() {
        let head: Vec<String> = (0..200).map(|n| format!("To: n{n}@example.org")).collect();
        let mut paged = made(&head.join("\n"), "<p>the body words");
        let top = text(&paged);
        assert!(top.contains("To: n0@example.org"), "{top}");
        assert!(!top.contains("the body words"), "{top}");
        assert!(paged.scroll_to(true));
        let end = text(&paged);
        assert!(end.contains("To: n199@example.org"), "{end}");
        assert!(end.contains("the body words"), "{end}");
        assert!(!end.contains("To: n0@example.org"), "{end}");
        assert!(paged.scroll_to(false));
        assert!(text(&paged).contains("To: n0@example.org"));
    }

    /// The page scrolls by lines, by bodies and to its ends, within its
    /// extent; a short message does not move.
    #[test]
    fn the_pages_scroll_within_their_extent() {
        let long: String = (0..300).map(|n| format!("<p>line {n}")).collect();
        let mut paged = made("Subject: long", &long);
        let line = paged.line;
        assert!(paged.scroll_lines(3));
        assert_eq!(paged.y, 3 * line);
        assert!(paged.scroll_pages(1));
        assert_eq!(paged.y, 3 * line + i64::from(BODY.height) - line);
        assert!(paged.scroll_to(true));
        let bottom = paged.y;
        assert_eq!(bottom, paged.most());
        assert!(!paged.scroll_lines(1), "already at the bottom");
        let end = text(&paged);
        assert!(end.contains("line 299"), "{end}");
        assert!(!end.contains("Subject: long"), "{end}");
        assert!(paged.scroll_lines(-1));
        assert!(paged.scroll_to(false));
        assert_eq!(paged.y, 0);
        assert!(!paged.scroll_lines(-1));
        assert!(paged.rows() > 1);
        let mut short = made("Subject: short", "<p>one line");
        assert!(!short.scroll_lines(1));
        assert!(!short.scroll_to(true));
    }

    /// The pages are the message's for its key, its body and its scale.
    #[test]
    fn the_pages_are_made_for_their_key_body_and_scale() {
        let paged = made("Subject: Hi", "<p>a");
        let one = Scale::default();
        assert!(paged.is("m", BODY, one));
        assert!(!paged.is("n", BODY, one));
        assert!(!paged.is("m", Rect { width: 600, ..BODY }, one));
        assert!(!paged.is("m", BODY, Scale::new(2).unwrap()));
    }

    /// A message too large for its budget steps down td-page's ladder and
    /// says so in the status row; at the least budget the pages are made
    /// in, every rung was refused and td-mail's notice is in its place.
    #[test]
    fn a_page_past_its_budget_steps_down_and_says_so() {
        let html: String = (0..400)
            .map(|n| format!("<div style='margin:{}px'><p>w{n}</div>", n % 9))
            .collect();
        let laid = |limit: usize| {
            Paged::make(
                "m",
                "Subject: big",
                &html,
                BODY,
                Scale::default(),
                None,
                limit,
                None,
            )
        };
        assert_eq!(laid(BUDGET).expect("made").note(), None);
        // The least budget that makes the pages at all, by halving.
        let (mut low, mut high) = (0, BUDGET);
        while high - low > 1024 {
            let mid = low + (high - low) / 2;
            if laid(mid).is_some() {
                high = mid;
            } else {
                low = mid;
            }
        }
        let least = laid(high).expect("made at the least");
        assert!(least.refused.is_some());
        let note = least.note().expect("a note");
        assert!(note.starts_with("HTML past td-mail's limits ("), "{note}");
        assert!(note.ends_with("; h: text"), "{note}");
        assert!(text(&least).contains("past what td-mail lays out"));
    }

    /// HTML past the input limit is cut at it, and the status row says so.
    #[test]
    fn html_past_the_input_limit_is_cut_and_says_so() {
        let most = crate::compose::HTML_LIMITS.input;
        let mut html = String::from("<p>");
        html.push_str(&"a ".repeat(most / 2));
        let whole = made("Subject: Hi", &html[..most]);
        assert_eq!(whole.note(), None);
        html.push_str("past the limit");
        let paged = made("Subject: Hi", &html);
        assert!(paged.cut);
        assert_eq!(
            paged.note().as_deref(),
            Some("HTML past 512 KiB not shown; h: text")
        );
    }

    /// A picture come for an `img`'s `cid:` URL is laid at its size, and
    /// one for a URL no `img` names lays nothing; the pages made again for
    /// a picture come keep their place and their focused link, which a
    /// pointer at rest over another link does not take back, and are
    /// made again for none else.
    #[test]
    fn a_cid_picture_come_is_laid_and_the_place_kept() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = format!(
            "{}<img src='cid:a%40x'><p><a href='https://e.example/1'>one</a> \
             <a href='https://e.example/2'>two</a> <a href='https://e.example/3'>three</a></p>\
             <img src='cid:b%40x'>",
            "<p>above</p>".repeat(40)
        );
        let make = |pictures| {
            Paged::make("m", "Subject: Hi", &html, BODY, one, None, BUDGET, pictures).expect("made")
        };
        let bare = make(None);
        let tall = come("a@x", &png(40, 3000));
        let laid = make(Some(&tall));
        assert!(
            laid.most() >= bare.most() + 2900,
            "{} {}",
            laid.most(),
            bare.most()
        );
        assert_eq!(laid.pictures, 1);
        let elsewhere = come("c@x", &png(40, 3000));
        assert_eq!(make(Some(&elsewhere)).most(), bare.most());

        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, None);
        held.settle();
        assert!(held.get_mut().expect("made").step_link(true));
        assert!(held.get_mut().expect("made").scroll_lines(-1));
        let y = held.get().expect("made").y;
        assert!(y > 0);
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, Some(&tall));
        held.settle();
        let first: *const Paged = held.get().expect("made again");
        assert_eq!(
            held.get().map(|paged| (paged.y, paged.pictures)),
            Some((y, 1))
        );
        assert_eq!(held.get().and_then(Paged::shown_link), Some(0));
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, Some(&tall));
        held.settle();
        assert_eq!(held.get().map(|p| p as *const Paged), Some(first));

        let paged = held.get_mut().expect("made");
        assert!(paged.step_link(true));
        let at = point_on(paged, 1).expect("link two shown");
        paged.hover(Some(at));
        assert_eq!(paged.shown_link(), Some(1));
        assert!(paged.step_link(true));
        assert_eq!(paged.shown_link(), Some(2));
        let both =
            crate::ui::pictures::tests::all_come(&[("a@x", &png(40, 3000)), ("b@x", &png(4, 4))]);
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, Some(&both));
        held.settle();
        let paged = held.get_mut().expect("made again");
        assert_eq!(paged.pictures, 2);
        paged.hover(Some(at));
        assert_eq!(paged.shown_link(), Some(2));
    }

    /// An SVG part come for an `img`'s `cid:` URL is laid at its natural
    /// size, as a raster is: 3000 CSS px tall here.
    #[test]
    fn an_svg_cid_picture_is_laid() {
        use crate::ui::pictures::tests::come_as;
        let one = Scale::default();
        let html = format!("{}<img src='cid:a%40x'>", "<p>above</p>".repeat(40));
        let make = |pictures| {
            Paged::make("m", "Subject: Hi", &html, BODY, one, None, BUDGET, pictures).expect("made")
        };
        let bare = make(None);
        let tall = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='3000'>\
                     <rect width='40' height='3000' fill='blue'/></svg>";
        let shown = come_as("a@x", tall, "image/svg+xml");
        let laid = make(Some(&shown));
        assert_eq!(laid.pictures, 1);
        assert!(
            laid.most() >= bare.most() + 2900,
            "{} {}",
            laid.most(),
            bare.most()
        );
    }

    /// Pages whose pictures do not fit beside them are laid without them
    /// at the rung they were made at, not stepped down the ladder: at the
    /// least budget a styled page is laid whole in, a picture come leaves
    /// it styled.
    #[test]
    fn a_page_refused_its_pictures_keeps_its_rung() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = format!(
            "{}<img src='cid:a%40x'>",
            "<div style='color:#123'>a</div>".repeat(400)
        );
        let tall = come("a@x", &png(40, 3000));
        let make = |limit, pictures| {
            Paged::make("m", "Subject: Hi", &html, BODY, one, None, limit, pictures)
        };
        let styled = |limit| make(limit, None).is_some_and(|paged| paged.note().is_none());
        let (mut low, mut high) = (1usize << 16, BUDGET);
        assert!(styled(high) && !styled(low));
        while high - low > 64 {
            let mid = low + (high - low) / 2;
            if styled(mid) {
                high = mid;
            } else {
                low = mid;
            }
        }
        let least = make(high, Some(&tall)).expect("made");
        assert_eq!(least.note(), None);
        let roomy = make(BUDGET, Some(&tall)).expect("made");
        assert!(roomy.most() > least.most());
    }

    #[test]
    fn the_window_admits_a_page_before_sending_it_to_the_worker() {
        let mut held = Held::default();
        held.show_within(
            "refused",
            "Subject: Hi",
            Content::Html("<p>hello"),
            BODY,
            Scale::default(),
            None,
            || None,
            None,
            false,
        );
        assert!(!held.working());
        assert!(held.get().is_none());
        held.show_html(
            "m",
            "Subject: Hi",
            "<p>hello",
            BODY,
            Scale::default(),
            None,
            None,
        );
        assert!(held.working());
        held.settle();
        assert!(held.get().is_some_and(|page| page.refused.is_none()));
    }

    #[test]
    fn page_input_copies_and_worker_layout_spend_the_same_allowance() {
        for attempts in [0, 1, 2, 3, usize::MAX] {
            let root = Budget::with_reservation_limit(BUDGET, attempts).unwrap();
            let mut held = Held::default();
            held.show_within(
                "m",
                "Subject: Hi",
                Content::Html("<p>hello"),
                BODY,
                Scale::default(),
                None,
                || root.try_clone().ok(),
                None,
                false,
            );
            // The key, head and source are copied before enqueueing.
            assert_eq!(held.working(), attempts >= 3);
            held.settle();
            match held.get() {
                Some(page) => {
                    assert_eq!(attempts, usize::MAX);
                    assert!(root.ptr_eq(&page.budget));
                }
                None => {
                    assert_ne!(attempts, usize::MAX);
                    assert_eq!(root.used(), Budget::metadata_bytes());
                }
            }
        }
    }

    #[test]
    fn the_attachment_band_uses_the_page_allowance_on_both_threads() {
        use crate::ui::pictures::tests::{answer, attached_asking, png};
        let mut pictures = attached_asking(&["logo.png"]);
        let show = |held: &mut Held, pictures: &Pictures, budget: &dyn Fn() -> Option<Budget>| {
            held.show_within(
                "m",
                "Subject",
                Content::Text("body"),
                BODY,
                Scale::default(),
                None,
                budget,
                Some(pictures),
                true,
            )
        };
        let supply = |attempts| Budget::with_reservation_limit(BUDGET, attempts).ok();
        let mut tight = Held::default();
        show(&mut tight, &pictures, &|| supply(1));
        assert!(!tight.working());
        assert!(tight.get().is_none());
        let root = supply(8192).unwrap();
        let mut held = Held::default();
        show(&mut held, &pictures, &|| root.try_clone().ok());
        held.settle();
        assert!(held.get().unwrap().band_laid().is_some());
        let no_new_root = || panic!("the displayed frame already owns a budget");
        show(&mut held, &pictures, &no_new_root);
        assert!(!held.working());
        let blob = pictures.next_ask().unwrap().blob_id.clone();
        assert_eq!(answer(&mut pictures, &blob, Some(&png(32, 16))), Some(true));
        show(&mut held, &pictures, &no_new_root);
        held.settle();
        let shown = held.get().unwrap();
        assert!(root.ptr_eq(&shown.budget));
        assert_eq!(shown.pictures_come(), 1);
    }

    /// Pages are made on the page thread: asked, the window holds none
    /// and says they are being laid out until the answer is taken; let go
    /// before it comes, as before a text renders, none is shown; and pages
    /// asked for another message take the place of those asked before.
    #[test]
    fn pages_are_made_on_the_page_thread_and_let_go_unseen() {
        let one = Scale::default();
        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", "<p>a", BODY, one, None, None);
        assert!(held.get().is_none());
        assert!(held.working());
        assert_eq!(held.note().as_deref(), Some("Laying out the HTML"));
        held.settle();
        assert!(!held.working());
        assert!(held.get().is_some_and(|paged| paged.is("m", BODY, one)));
        assert_eq!(
            held.get().and_then(|paged| paged.made_on.as_deref()),
            Some("td-mail page")
        );
        assert_eq!(held.note(), None);

        held.clear();
        held.show_html("n", "Subject: Hi", "<p>b", BODY, one, None, None);
        held.clear();
        assert!(!held.working());
        assert!(!held.poll());
        assert!(held.get().is_none());

        held.show_html("n", "Subject: Hi", "<p>b", BODY, one, None, None);
        held.show_html("o", "Subject: Hi", "<p>c", BODY, one, None, None);
        held.settle();
        assert!(held.get().is_some_and(|paged| paged.is("o", BODY, one)));
    }

    /// Pictures come for the shown page lay it out again on the page
    /// thread while it is shown: the old layout stays until the new comes.
    /// Refused beside it, the pages are made again whole, the old let go
    /// first, rather than laid again and again.
    #[test]
    fn pictures_come_lay_the_shown_page_again_beside_it() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = format!(
            "<p><a href='https://e.example/'>top</a>{}<img src='cid:a%40x'>\
             <img src='cid:b%40x'>",
            "<div style='color:#123'>a</div>".repeat(400)
        );
        let tall = come("a@x", &png(40, 3000));
        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, None);
        held.settle();
        let bare = held.get().expect("made").most();
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, Some(&tall));
        assert!(held.working());
        assert_eq!(held.get().map(|paged| paged.pictures), Some(0));
        held.settle();
        let laid = held.get().expect("laid again");
        assert_eq!(laid.pictures, 1);
        assert!(laid.most() >= bare + 2900);

        // At the least budget the page is made whole in, there is no room
        // for a second layout beside it.
        let styled = |limit| {
            Paged::make("m", "Subject: Hi", &html, BODY, one, None, limit, None)
                .is_some_and(|paged| paged.note().is_none())
        };
        let (mut low, mut high) = (1usize << 16, BUDGET);
        while high - low > 64 {
            let mid = low + (high - low) / 2;
            if styled(mid) {
                high = mid;
            } else {
                low = mid;
            }
        }
        let show = |held: &mut Held, pictures: Option<&Pictures>| {
            held.show_html_within("m", "Subject: Hi", &html, BODY, one, None, high, pictures);
        };
        let mut held = Held::default();
        show(&mut held, None);
        held.settle();
        // Read part way down, its link focused.
        let paged = held.get_mut().expect("made");
        assert!(paged.step_link(true));
        assert!(paged.scroll_lines(4));
        let place = (paged.y, paged.shown_link());
        assert!(place.0 > 0 && place.1.is_some());
        show(&mut held, Some(&tall));
        assert!(held.working());
        held.settle();
        assert_eq!(held.get().map(|paged| paged.pictures), Some(0));
        assert!(held.beside.is_some());
        show(&mut held, Some(&tall));
        assert!(held.get().is_none(), "made again whole, the old let go");
        held.settle();
        let made = held.get().expect("made again");
        assert_eq!((made.pictures, made.note()), (1, None));
        assert_eq!(
            (made.y, made.shown_link()),
            place,
            "put back where it was read"
        );
        show(&mut held, Some(&tall));
        assert!(!held.working());
        // Another picture: made whole at once, not laid again to the same
        // refusal.
        let both = crate::ui::pictures::tests::all_come(&[
            ("a@x", &png(40, 3000)),
            ("b@x", &png(40, 3000)),
        ]);
        show(&mut held, Some(&both));
        assert!(held.get().is_none(), "made whole, no lay asked");
        held.settle();
        assert_eq!(held.get().map(|paged| paged.pictures), Some(2));

        // A newer picture overtaking a remake still asked keeps the place
        // it carried.
        let mut held = Held::default();
        show(&mut held, None);
        held.settle();
        let paged = held.get_mut().expect("made");
        assert!(paged.step_link(true));
        assert!(paged.scroll_lines(4));
        let place = (paged.y, paged.shown_link());
        show(&mut held, Some(&tall));
        held.settle();
        show(&mut held, Some(&tall));
        assert!(held.get().is_none() && held.working(), "remade whole");
        show(&mut held, Some(&both));
        held.settle();
        let made = held.get().expect("made again");
        assert_eq!(made.pictures, 2);
        assert_eq!((made.y, made.shown_link()), place, "the place carried");

        // Refused beside within the frame's wait, the pages are made whole
        // in the same frame: none later is asked for.
        let mut held = Held {
            in_frame: Duration::from_secs(60),
            shown: false,
            ..Held::default()
        };
        show(&mut held, None);
        assert!(held.get_mut().expect("made").scroll_lines(4));
        let y = held.get().expect("made").y;
        show(&mut held, Some(&tall));
        assert!(!held.working());
        assert!(held.beside.is_some());
        assert_eq!(
            held.get().map(|paged| (paged.pictures, paged.y)),
            Some((1, y))
        );
    }

    /// Pages laid with pictures whose drawing was painted again are laid
    /// with all of them: their count is the pictures' own, so a page made
    /// with them, for a new frame or whole after a layout beside it was
    /// refused, is neither laid nor made again for the same frame.
    #[test]
    fn a_page_made_with_a_drawing_painted_again_is_laid_no_more() {
        let one = Scale::default();
        let html = format!(
            "<body style=margin:0><svg><rect width=10 height=10 fill=red /></svg>{}",
            "<div style='color:#123'>a</div>".repeat(400)
        );
        let sized = html.replace("<svg>", "<svg width=300 height=150>");
        let pictures = crate::ui::pictures::tests::repainted(&html, &sized);
        // Made for a new frame with them, as after a resize.
        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, Some(&pictures));
        held.settle();
        assert_eq!(held.get().map(|paged| paged.pictures), Some(2));
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, Some(&pictures));
        assert!(!held.working(), "laid again for the frame it was made for");

        // Made whole after its layout beside was refused, at the least
        // budget the page is made whole in.
        let styled = |limit| {
            Paged::make("m", "Subject: Hi", &html, BODY, one, None, limit, None)
                .is_some_and(|paged| paged.note().is_none())
        };
        let (mut low, mut high) = (1usize << 16, BUDGET);
        while high - low > 64 {
            let mid = low + (high - low) / 2;
            if styled(mid) {
                high = mid;
            } else {
                low = mid;
            }
        }
        let show = |held: &mut Held, pictures: Option<&Pictures>| {
            held.show_html_within("m", "Subject: Hi", &html, BODY, one, None, high, pictures);
        };
        let mut held = Held::default();
        show(&mut held, None);
        held.settle();
        show(&mut held, Some(&pictures));
        assert!(held.working());
        held.settle();
        assert!(held.beside.is_some());
        let mut jobs = 0;
        for _ in 0..4 {
            show(&mut held, Some(&pictures));
            if held.working() {
                jobs += 1;
                held.settle();
            }
        }
        assert_eq!(jobs, 1, "made whole once");
        let made = held.get().expect("made whole");
        assert_eq!((made.pictures, made.note()), (2, None));
    }

    /// td-mail takes an `img`'s `src` alone: one with only a `srcset` is
    /// laid with no picture, though its `srcset` names one come, and
    /// names none of them.
    #[test]
    fn a_srcset_alone_lays_no_picture() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = "<p>above</p><img srcset='cid:a%40x 1x, https://e.example/a.png 2x' alt=x>\
                    <p>below</p>";
        let make = |pictures| {
            Paged::make("m", "Subject: Hi", html, BODY, one, None, BUDGET, pictures).expect("made")
        };
        let bare = make(None);
        let tall = come("a@x", &png(40, 3000));
        let laid = make(Some(&tall));
        assert_eq!(laid.most(), bare.most());
        let come = tall.come().expect("come");
        assert_eq!(named(&laid.page.tree, &come, Names::Cid), 0);
        assert!(set_of(&laid.page.tree, &laid.page.budget, &come, Names::Cid).is_none());
    }

    /// A `picture`'s sources are not td-mail's: one naming a remote
    /// picture is passed over, and its `img`'s `cid:` picture is laid.
    #[test]
    fn a_pictures_remote_source_is_passed_over_for_its_cid_src() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = "<picture><source srcset='https://e.example/a.png'>\
                    <img src='cid:a%40x' alt=x></picture>";
        let make = |pictures| {
            Paged::make("m", "Subject: Hi", html, BODY, one, None, BUDGET, pictures).expect("made")
        };
        let bare = make(None);
        let tall = come("a@x", &png(40, 3000));
        let laid = make(Some(&tall));
        // A 3000 px tall picture laid makes the page scroll.
        assert!(laid.most() > bare.most());
        let come = tall.come().expect("come");
        assert_eq!(named(&laid.page.tree, &come, Names::Cid), 1);
    }

    /// td-page's `MAX_PICTURES` counts an `img` with only a `srcset`, so
    /// that many of them before a `cid:` picture leave it unlaid, as that
    /// many `src`s would; one fewer, and it is laid.
    #[test]
    fn srcset_images_take_the_picture_slots() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let most = td_page::inline::MAX_PICTURES;
        let page = |before: usize| {
            format!(
                "{}<img src='cid:a%40x'>",
                "<img srcset='https://e.example/x 2x'>".repeat(before)
            )
        };
        let tall = come("a@x", &png(40, 3000));
        let laid = |before: usize| {
            let html = page(before);
            let bare = Paged::make("m", "Subject: Hi", &html, BODY, one, None, BUDGET, None)
                .expect("made");
            let with = Paged::make(
                "m",
                "Subject: Hi",
                &html,
                BODY,
                one,
                None,
                BUDGET,
                Some(&tall),
            )
            .expect("made");
            // A 3000 px tall picture laid makes the page scroll.
            with.most() > bare.most()
        };
        assert!(laid(most - 1));
        assert!(!laid(most));
    }

    /// Pictures come that no `img` of the shown page names, as a table's
    /// background's, ask the page thread for nothing: the page stays as it
    /// is, where it is read.
    #[test]
    fn a_picture_no_img_names_lays_nothing() {
        use crate::ui::pictures::tests::{come, png};
        let one = Scale::default();
        let html = format!(
            "{}<table background='cid:a%40x'><tr><td>cell</table>",
            "<p>words</p>".repeat(300)
        );
        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", &html, BODY, one, None, None);
        held.settle();
        assert!(held.get_mut().expect("made").scroll_lines(5));
        let shown: *const Paged = held.get().expect("made");
        let y = held.get().expect("made").y;
        let background = come("a@x", &png(4, 4));
        held.show_html(
            "m",
            "Subject: Hi",
            &html,
            BODY,
            one,
            None,
            Some(&background),
        );
        assert!(!held.working());
        assert_eq!(held.get().map(|paged| paged as *const Paged), Some(shown));
        assert_eq!(
            held.get().map(|paged| (paged.y, paged.pictures)),
            Some((y, 1))
        );
    }

    #[test]
    fn a_refused_snapshot_keeps_the_shown_page_until_the_frame_changes() {
        use crate::ui::pictures::tests::decoded_attachment;
        use td_alloc::Reservations;

        let one = Scale::default();
        let mut held = Held::default();
        let show = |held: &mut Held, rect, pictures| {
            held.show_html("m", "Subject: Hi", "<p>hello", rect, one, None, pictures);
            held.settle();
        };
        let denied = decoded_attachment(64);
        for _ in 0..64 {
            if denied.term().admit_allocation().is_err() {
                break;
            }
        }
        let admitted = decoded_attachment(usize::MAX);
        show(&mut held, BODY, None);
        let shown = held.get().unwrap().budget.try_clone().unwrap();
        for pictures in [&denied, &admitted] {
            show(&mut held, BODY, Some(pictures));
            let page = held.get().unwrap();
            assert!(shown.ptr_eq(&page.budget));
            assert_eq!(page.pictures, 0);
        }
        show(
            &mut held,
            Rect {
                width: BODY.width + 1,
                ..BODY
            },
            Some(&admitted),
        );
        let page = held.get().unwrap();
        assert!(!shown.ptr_eq(&page.budget));
        assert_eq!(page.pictures, 1);
    }

    /// A frame waits a little for the pages it asked: a message laid out
    /// in less is shown in the frame that asked, not after a blank one.
    #[test]
    fn pages_come_in_the_frame_that_asked() {
        let one = Scale::default();
        let mut held = Held {
            in_frame: Duration::from_secs(60),
            shown: false,
            ..Held::default()
        };
        held.show_html("m", "Subject: Hi", "<p>a", BODY, one, None, None);
        assert!(!held.working());
        assert!(held.get().is_some_and(|paged| paged.is("m", BODY, one)));
    }

    /// A view's pages are kept for the same key, body and scale, made
    /// again for another, and let go; pages refused are said, and not
    /// tried again for the same frame.
    #[test]
    fn held_pages_are_kept_remade_refused_and_let_go() {
        let one = Scale::default();
        let mut held = Held::default();
        held.show_html("m", "Subject: Hi", "<p>a", BODY, one, None, None);
        held.settle();
        let first: *const Paged = held.get().expect("made");
        held.show_html("m", "Subject: Hi", "<p>a", BODY, one, None, None);
        held.settle();
        assert_eq!(held.get().map(|p| p as *const Paged), Some(first));
        let wider = Rect { width: 600, ..BODY };
        held.show_html("m", "Subject: Hi", "<p>a", wider, one, None, None);
        held.settle();
        assert!(held.get().is_some_and(|paged| paged.is("m", wider, one)));
        held.clear();
        assert!(held.get().is_none());
        assert_eq!(held.note(), None);
        held.show_html_within("m", "Subject: Hi", "<p>a", BODY, one, None, 1024, None);
        held.settle();
        assert!(held.get().is_none());
        assert_eq!(
            held.note().as_deref(),
            Some("HTML could not be laid out; h: text")
        );
        // The same frame is not tried again, even with the room for it.
        held.show_html("m", "Subject: Hi", "<p>a", BODY, one, None, None);
        held.settle();
        assert!(held.get().is_none());
        held.show_html("m", "Subject: Hi", "<p>a", wider, one, None, None);
        held.settle();
        assert!(held.get().is_some());
        assert_eq!(held.note(), None);
    }

    /// The first window point over link `at`, scanning the body.
    fn point_on(paged: &Paged, at: usize) -> Option<(i64, i64)> {
        let bottom = BODY.y + i64::from(BODY.height);
        (BODY.y..bottom).step_by(2).find_map(|y| {
            (BODY.x..BODY.x + i64::from(BODY.width))
                .step_by(4)
                .find(|&x| paged.link_at(x, y) == Some(at))
                .map(|x| (x, y))
        })
    }

    /// A link is found under the pointer on the page alone, never on the
    /// head: a header that names a link is td-mail's text.
    #[test]
    fn a_link_is_found_on_the_page_and_not_the_head() {
        let paged = made(
            "Subject: see https://e.example/head",
            "<p>before <a href='https://e.example/one'>the first</a> after",
        );
        let (x, y) = point_on(&paged, 0).expect("the link is under some point");
        assert!(y >= BODY.y + paged.page_top);
        assert_eq!(paged.target(0).as_deref(), Ok("https://e.example/one"));
        for y in BODY.y..BODY.y + paged.page_top {
            assert_eq!(paged.link_at(x, y), None, "{x},{y}");
        }
        assert_eq!(paged.link_at(BODY.x - 1, y), None);
        // A link the message lays out over the head, clipped from view,
        // is not under the pointer there either.
        let over = made(
            "Subject: Hi",
            "<a href='https://e.example/up' style='display:block;margin-top:-40px'>up</a>",
        );
        assert!(over.target(0).is_ok());
        for y in BODY.y..BODY.y + over.page_top {
            for x in (BODY.x..BODY.x + 200).step_by(2) {
                assert_eq!(over.link_at(x, y), None, "{x},{y}");
            }
        }
    }

    /// Where a link goes is td-url's reading of its `href`: an absolute
    /// `http` or `https` URL, its fragment kept; a relative one against the
    /// message's absolute `<base href>` alone; any other scheme, a
    /// relative link with no base, or one td-url refuses, not opened.
    #[test]
    fn a_links_target_is_td_urls_reading_of_its_href() {
        let target = |html: &str| made("Subject: Hi", html).target(0);
        assert_eq!(
            target("<a href=' HTTPS://E.example/a b#part '>x</a>").as_deref(),
            Ok("https://e.example/a%20b#part")
        );
        assert_eq!(
            target("<base href='https://e.example/dir/'><a href='page'>x</a>").as_deref(),
            Ok("https://e.example/dir/page")
        );
        let relative = target("<a href='/page'>x</a>").unwrap_err();
        assert!(relative.contains("relative"), "{relative}");
        let relative = target("<base href='/dir/'><a href='page'>x</a>").unwrap_err();
        assert!(relative.contains("relative"), "{relative}");
        assert_eq!(
            target("<a href='mailto:me@e.example'>x</a>").unwrap_err(),
            "a mailto link"
        );
        assert_eq!(
            target("<a href='javascript:alert(1)'>x</a>").unwrap_err(),
            "a javascript link"
        );
        assert!(target("<a href='https://\u{e9}.example/'>x</a>").is_err());
        assert!(target("<a>no target</a>").is_err());
    }

    #[test]
    fn naming_a_page_link_uses_its_page_allowance() {
        let root = Budget::with_reservation_limit(BUDGET, 4096).unwrap();
        let mut held = Held::default();
        {
            held.show_within(
                "m",
                "Subject: preview",
                Content::Html("<a href='https://example.test/a#part'>one</a><p><a href='mailto:m@example.test'>mail</a>"),
                BODY,
                Scale::default(),
                None,
                || root.try_clone().ok(),
                None,
                false,
            );
            held.settle();
            let page = held.get_mut().unwrap();
            assert!(page.budget.ptr_eq(&root));
            assert!(page.step_link(true));
            assert_eq!(
                page.link_note().as_deref(),
                Some("https://example.test/a#part")
            );
            while td_alloc::Reservations::admit_allocation(&root).is_ok() {}
            assert_eq!(page.target(0).unwrap_err(), "no memory for the link");
            assert_eq!(page.link_note().as_deref(), Some("no memory for the link"));
            let at = point_on(page, 1).unwrap();
            page.begin(at.0, at.1, false);
            assert_eq!(page.release(at.0, at.1), Some(LinkClick::Name));
            assert_eq!(page.target(1).unwrap_err(), "no memory for the link");
            page.begin(at.0, at.1, false);
            assert_eq!(page.release(at.0, at.1), Some(LinkClick::Open));
            assert_eq!(
                page.open_shown(None).as_deref(),
                Some("no memory for the link")
            );
            page.cut = true;
            assert!(page.note().unwrap().contains("HTML cut"));
        }
    }

    /// l and L step the focus through the page's links in order and round,
    /// scrolling the focused one into the body; the link focused or under
    /// the pointer is named in the status row and drawn as selected.
    #[test]
    fn the_focus_steps_through_the_links_and_shows_them() {
        let mut html = String::from("<p><a href='https://e.example/0'>zero</a>");
        for n in 1..200 {
            html.push_str(&format!("<p>line {n}"));
        }
        html.push_str("<p><a href='https://e.example/1'>one</a>");
        let mut paged = made("Subject: Hi", &html);
        let plain = draws(&paged);
        assert_eq!(paged.link_note(), None);
        assert!(paged.step_link(true));
        assert_eq!(paged.focus, Some(0));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/0"));
        assert_ne!(
            draws(&paged),
            plain,
            "the focused link is drawn as selected"
        );
        assert!(paged.step_link(true));
        assert_eq!(paged.focus, Some(1));
        assert!(paged.y > 0, "scrolled to the second link");
        assert!(text(&paged).contains("one"));
        assert!(paged.step_link(true));
        assert_eq!(paged.focus, Some(0));
        assert!(text(&paged).contains("zero"), "and back to the first");
        assert!(paged.step_link(false));
        assert_eq!(paged.focus, Some(1));
        assert!(paged.unfocus());
        assert!(!paged.unfocus());
        // With none focused, back from the bottom is the last link shown.
        assert!(paged.step_link(false));
        assert_eq!(paged.focus, Some(1));
        // The pointer's link is named before the focused one.
        paged.scroll_to(false);
        let (x, y) = point_on(&paged, 0).unwrap();
        assert!(paged.hover(Some((x, y))));
        assert!(!paged.hover(Some((x, y))));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/0"));
        assert!(paged.hover(None));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/1"));
        let mut none = made("Subject: Hi", "<p>no link");
        assert!(!none.step_link(true));
        assert_eq!(none.focus, None);
    }

    /// The link under a point is the one painted there as the page is
    /// scrolled: scrolled down, it is found as far up; scrolled away, at
    /// no point of the body.
    #[test]
    fn a_link_is_found_where_the_page_is_scrolled_to() {
        let mut html = String::from("<p>above<p><a href='https://e.example/x'>there</a>");
        for n in 0..200 {
            html.push_str(&format!("<p>line {n}"));
        }
        let mut paged = made("Subject: Hi", &html);
        let (x, y) = point_on(&paged, 0).unwrap();
        assert!(paged.scroll_by(37));
        assert_eq!(paged.link_at(x, y - 37), Some(0));
        paged.scroll_to(true);
        assert_eq!(point_on(&paged, 0), None);
    }

    /// A message's fixed box scrolls with it, as `emit` paints it: its
    /// link is found as far up as the page is scrolled.
    #[test]
    fn a_fixed_boxs_link_is_found_where_it_is_painted_scrolled() {
        let mut html = String::from(
            "<div style='position:fixed;top:0;left:0;background:#fff'>\
             <a href='https://e.example/x'>fixed</a></div><p>above",
        );
        for n in 0..200 {
            html.push_str(&format!("<p>line {n}"));
        }
        let mut paged = made("Subject: Hi", &html);
        let (x, y) = point_on(&paged, 0).unwrap();
        assert!(paged.scroll_by(37));
        assert_eq!(paged.link_at(x, y - 37), Some(0));
    }

    /// With no link focused, l starts at the first link whose line begins
    /// in the body or below, and L at the last ending in it or above, from
    /// wherever the body is scrolled.
    #[test]
    fn a_step_with_none_focused_starts_from_the_body() {
        let mut html = String::new();
        for at in 0..3 {
            html.push_str(&format!(
                "<p><a href='https://e.example/{at}'>link {at}</a>"
            ));
            for n in 0..100 {
                html.push_str(&format!("<p>line {n}"));
            }
        }
        let mut paged = made("Subject: Hi", &html);
        assert!(paged.step_link(true) && paged.step_link(true));
        assert_eq!(paged.focus, Some(1));
        let y = paged.y;
        assert!(y > 0);
        assert!(paged.unfocus());
        assert!(paged.step_link(true));
        assert_eq!(paged.focus, Some(1), "forward from a body showing link 1");
        assert!(paged.unfocus());
        assert!(paged.step_link(false));
        assert_eq!(paged.focus, Some(1), "back from a body showing link 1");
        assert_eq!(paged.y, y, "already shown, nothing scrolls");
    }

    /// After a key step the status row and Return speak of the focused
    /// link, not the one under a pointer at rest, until the pointer
    /// moves; a press on a link the row does not name names it, and the
    /// next press opens it.
    #[test]
    fn the_row_names_what_return_and_a_press_open() {
        let mut paged = made(
            "Subject: Hi",
            "<p><a href='https://e.example/first'>first</a>\
             <p><a href='https://e.example/big' style='display:block;height:300px'>big</a>",
        );
        let at = point_on(&paged, 1).unwrap();
        assert!(paged.hover(Some(at)));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/big"));
        assert!(paged.step_link(true));
        assert_eq!(paged.focus, Some(0));
        paged.hover(Some(at));
        assert_eq!(
            paged.link_note().as_deref(),
            Some("https://e.example/first")
        );
        assert_eq!(
            paged.open_shown(Some("true")).as_deref(),
            Some("opened https://e.example/first with true")
        );
        // A press on the link under the pointer, not the one named.
        paged.begin(at.0, at.1, false);
        assert_eq!(paged.release(at.0, at.1), Some(LinkClick::Name));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/big"));
        // Its button held, td-ui reports no pointer; the link stays named,
        // and is under the pointer again at the release.
        assert!(!paged.hover(None));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/big"));
        paged.hover(Some(at));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/big"));
        paged.begin(at.0, at.1, false);
        assert_eq!(paged.release(at.0, at.1), Some(LinkClick::Open));
        assert_eq!(
            paged.open_shown(Some("true")).as_deref(),
            Some("opened https://e.example/big with true")
        );
        paged.begin(BODY.x - 1, at.1, false);
        assert_eq!(paged.release(BODY.x - 1, at.1), None);
        // A moved pointer is followed again.
        assert!(paged.unfocus());
        assert!(paged.step_link(true));
        assert_eq!(paged.focus, Some(0));
        paged.hover(Some(at));
        assert_eq!(
            paged.link_note().as_deref(),
            Some("https://e.example/first")
        );
        paged.hover(Some((at.0 + 1, at.1)));
        assert_eq!(paged.link_note().as_deref(), Some("https://e.example/big"));
        assert_eq!(paged.hover, Some(1));
    }

    /// A host too long for the status row keeps only its end, where the
    /// name it is registered under is.
    #[test]
    fn a_long_host_keeps_its_end_in_the_row() {
        let host = format!("www.bank.example.{}.evil.example", "a".repeat(60));
        let mut paged = made(
            "Subject: Hi",
            &format!("<a href='https://{host}:8443/path'>x</a>"),
        );
        assert!(paged.step_link(true));
        let note = paged.link_note().unwrap();
        assert_eq!(
            paged.target(0).unwrap(),
            format!("https://{host}:8443/path")
        );
        assert!(note.starts_with("https://\u{2026}"), "{note}");
        assert!(!note.contains("bank"), "{note}");
        assert!(note.ends_with(".evil.example:8443/path"), "{note}");
        assert_eq!(
            note.chars().count(),
            "https://".len() + HOST_SHOWN + "/path".len()
        );
        let mut short = made("Subject: Hi", "<a href='https://e.example/p'>x</a>");
        assert!(short.step_link(true));
        assert_eq!(short.link_note().as_deref(), Some("https://e.example/p"));
    }

    /// A `//host` link takes its scheme from the base: with none it is
    /// relative and refused, as a path is; with one it is that scheme. An
    /// absolute link to the placeholder's name is no relative one; a
    /// fragment with a backslash, which the opener refuses, is dropped.
    #[test]
    fn a_scheme_relative_link_needs_a_base() {
        let target = |html: &str| made("Subject: Hi", html).target(0);
        for href in [
            "//evil.example/x",
            "\\\\evil.example\\x",
            "/\\evil.example/x",
        ] {
            let why = target(&format!("<a href='{href}'>x</a>")).unwrap_err();
            assert!(why.contains("relative"), "{href}: {why}");
        }
        assert_eq!(
            target("<base href='http://e.example/'><a href='//evil.example/x'>x</a>").as_deref(),
            Ok("http://evil.example/x")
        );
        assert_eq!(
            target("<a href='https://relative.invalid/x'>x</a>").as_deref(),
            Ok("https://relative.invalid/x")
        );
        assert_eq!(
            target("<a href='https://e.example/#a\\b'>x</a>").as_deref(),
            Ok("https://e.example/")
        );
    }

    /// A link not opened says why in the status row's words.
    #[test]
    fn a_link_not_opened_says_why() {
        let paged = made("Subject: Hi", "<a href='mailto:me@e.example'>x</a>");
        assert_eq!(
            paged.open(0, Some("/nonexistent/browser")).as_deref(),
            Some("link not opened: a mailto link")
        );
        let paged = made("Subject: Hi", "<a href='https://e.example/'>x</a>");
        let said = paged.open(0, Some("/nonexistent/browser")).unwrap();
        assert!(said.starts_with("link not opened: "), "{said}");
        assert_eq!(paged.open_shown(None), None, "no link named");
    }

    /// Every draw the pages make, as text to compare.
    fn draws(paged: &Paged) -> String {
        let mut out = String::new();
        paged.emit(BODY, &mut |draw| out.push_str(&format!("{draw:?}\n")));
        out
    }

    /// Host measurement (README.md, "Memory"), release build: each hostile
    /// shape as a message whose body is HTML alone, opened in its view,
    /// which keeps its text, lines and links, made into its pages for a
    /// body at 2880x1800 (scale two), and then quoted for a reply, the
    /// view letting its pages go first: the pages' budget use and the
    /// resident peak over the whole, reset before each. `TD_MAIL_SHAPE`
    /// picks one shape a run, so none reuses another's freed heap, and
    /// `TD_MAIL_SANS` and `TD_MAIL_SERIF` name the prose faces' folders.
    #[test]
    #[ignore = "host measurement, release build"]
    fn measure_pages() {
        use crate::backend::BackendResponse;
        use crate::jmap::types::{BodyPart, BodyValue, Email};
        use crate::ui::input::Key;
        use crate::ui::views::{email_view::EmailView, View};
        use std::collections::HashMap;

        fn resident() -> usize {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
            line.split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<usize>()
                .unwrap()
                * 1024
        }
        let most = crate::compose::HTML_LIMITS.input;
        let fill_to = |most: usize, head: &str, unit: &str| {
            let mut out = String::from(head);
            while out.len() + unit.len() <= most {
                out.push_str(unit);
            }
            out
        };
        let fill = |head: &str, unit: &str| fill_to(most, head, unit);
        let email = |html: &str| {
            let part = BodyPart {
                part_id: "1".to_string(),
                blob_id: None,
                r#type: Some("text/html".to_string()),
                name: None,
                size: None,
                cid: None,
            };
            let mut values = HashMap::new();
            values.insert(
                "1".to_string(),
                BodyValue {
                    value: html.to_string(),
                    is_encoding_problem: false,
                    is_truncated: false,
                },
            );
            Email {
                id: "e1".to_string(),
                thread_id: None,
                from: None,
                to: None,
                cc: None,
                reply_to: None,
                subject: Some("shape".to_string()),
                received_at: None,
                sent_at: None,
                preview: None,
                text_body: Some(vec![part.clone()]),
                html_body: Some(vec![part]),
                body_values: values,
                keywords: HashMap::new(),
                mailbox_ids: HashMap::new(),
                message_id: None,
                references: None,
                attachments: None,
                extra: HashMap::new(),
            }
        };
        // Ordinary mail: a sheet, and articles laid out by nested tables
        // and inline styles, as newsletters are.
        let mut newsletter = String::from(
            "<html><head><style>body{margin:0;background:#eee}.btn{color:#fff;\
             background:#36c;padding:8px 16px;border-radius:4px}h2{font-size:20px}\
             </style></head><body><table width=100% cellpadding=0 cellspacing=0>\
             <tr><td align=center><table width=600 style='background:#fff'>",
        );
        let mut n = 0;
        while newsletter.len() < 100 << 10 {
            newsletter.push_str(&format!(
                "<tr><td style='padding:16px 24px;font-family:Arial,sans-serif;\
                 font-size:15px;line-height:22px;color:#333'><h2>Article {n}</h2>\
                 <table width=100%><tr><td width=120><img src='https://e.example/{n}.png' \
                 width=120 height=80 alt='picture {n}'></td><td style='padding-left:12px'>\
                 Some words about the article, a sentence or two of it, with \
                 <a href='https://e.example/a/{n}' style='color:#36c'>a link</a>.</td>\
                 </tr></table><p><a class=btn href='https://e.example/r/{n}'>Read more</a>\
                 </td></tr>"
            ));
            n += 1;
        }
        newsletter.push_str("</table></td></tr></table></body></html>");
        let link = format!("<a href=\"https://e.example/{}\">", "x".repeat(16 << 10));
        let quoted = format!("{link}{}", "<blockquote>".repeat(62));
        let nested_tables = format!(
            "{}w{}",
            "<table><tr><td>".repeat(12),
            "</td></tr></table>".repeat(12)
        );
        let nested_blocks = format!(
            "{}w{}",
            "<span style='display:inline-block'>".repeat(40),
            "</span>".repeat(40)
        );
        let shapes = [
            ("quoted letters in a link", fill(&quoted, "<p>x</p>")),
            ("open quoted letters in a link", fill(&quoted, "<p>x")),
            (
                "floats",
                fill("", "<div style='float:left;width:3px'>w</div>"),
            ),
            (
                "inline blocks",
                fill("", "<span style='display:inline-block'>w</span>"),
            ),
            ("pictures' alt", fill("", "<img alt=x>")),
            ("empty paragraphs", fill("", "<p>")),
            (
                "class floats",
                fill(
                    "<style>.f{float:left;width:3px}</style>",
                    "<div class=f>w</div>",
                ),
            ),
            ("nested tables", fill("", &nested_tables)),
            ("nested inline blocks", fill("", &nested_blocks)),
            (
                "styled divs",
                fill(
                    "<style>div{margin:1px;border:1px solid}</style>",
                    "<div>w</div>",
                ),
            ),
            ("nested divs", fill("", "<div>")),
            ("a table", fill("<table>", "<tr><td>a<td>b<td>c")),
            ("prose", fill("<p>", "lorem ipsum dolor sit amet ")),
            (
                "inline styles",
                fill("", "<span style='color:red;margin:1px'>w</span>"),
            ),
            ("a 100 KiB newsletter", newsletter),
            // The costliest that still fit the budget.
            (
                "styled divs within the budget",
                fill_to(
                    300 << 10,
                    "<style>div{margin:1px;border:1px solid}</style>",
                    "<div>w</div>",
                ),
            ),
            (
                "quoted letters within the budget",
                fill_to(220 << 10, &quoted, "<p>x</p>"),
            ),
        ];
        let body = Rect {
            x: 0,
            y: 48,
            width: 2880,
            height: 1800 - 96,
        };
        let scale = Scale::new(2).unwrap();
        // The prose faces from `TD_MAIL_SANS` and `TD_MAIL_SERIF`, two
        // directories, when they are set: what they hold, read.
        let faces = std::env::var_os("TD_MAIL_SANS").map(|sans| {
            let serif = std::env::var_os("TD_MAIL_SERIF").unwrap();
            let _ = std::fs::write("/proc/self/clear_refs", "5");
            let before = resident();
            let faces = td_ui::pinned_face::prose_from(sans.as_ref(), serif.as_ref()).unwrap();
            println!(
                "the prose faces: {:.1} MB",
                resident().saturating_sub(before) as f64 / 1e6
            );
            faces
        });
        // One shape a process, `TD_MAIL_SHAPE` its index, so none reuses
        // another's freed heap.
        let only: Option<usize> = std::env::var("TD_MAIL_SHAPE")
            .ok()
            .map(|v| v.parse().unwrap());
        for (index, (name, html)) in shapes.iter().enumerate() {
            if only.is_some_and(|only| only != index) {
                continue;
            }
            let message = email(html);
            let _ = std::fs::write("/proc/self/clear_refs", "5");
            let before = resident();
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
            let mut view = EmailView::new(
                cmd_tx,
                "me@example.com".to_string(),
                "e1".to_string(),
                Vec::new(),
                0,
                false,
                Vec::new(),
                "Archive".to_string(),
                "Trash".to_string(),
                None,
            );
            view.on_response(&BackendResponse::EmailBody {
                id: "e1".to_string(),
                result: Box::new(Ok(message.clone())),
            });
            let viewed = resident();
            let making = std::time::Instant::now();
            view.lay_out_page(Some(body), scale, faces.as_ref());
            view.settle_work();
            let paged = view.page().and_then(Held::get).expect("pages");
            let (used, note) = (paged.budget.used(), paged.note());
            let made = resident();
            let laid = making.elapsed();
            let started = std::time::Instant::now();
            view.handle_key(Key::Char('r'), 10);
            view.on_response(&BackendResponse::EmailForReply {
                id: "e1".to_string(),
                result: Box::new(Ok(message.clone())),
            });
            assert!(view.page().and_then(Held::get).is_none());
            let reply = view.take_pending_action().expect("a draft");
            let took = started.elapsed();
            let peak = resident();
            println!(
                "{name}: view {:.1} MB, then the pages {:.1} MB ({:.1} MiB of the budget, \
                 {laid:.0?}), then the reply {:.1} MB ({took:.0?}): {:.1} MB in all, {:?}",
                viewed.saturating_sub(before) as f64 / 1e6,
                made.saturating_sub(viewed) as f64 / 1e6,
                used as f64 / 1048576.0,
                peak.saturating_sub(made) as f64 / 1e6,
                peak.saturating_sub(before) as f64 / 1e6,
                note,
            );
            drop((reply, view));
        }
    }
}
