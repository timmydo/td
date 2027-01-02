//! A page's inline pictures (DESIGN.md §10, "Subresources" and "Slots"):
//! each `img` with a `src`, a `srcset` or a `picture`'s `source`, and
//! each inline drawing, painted from the page's tree with no fetch
//! ("Inline drawings"), in tree order, within the pictures term, an
//! `img`'s candidate chosen for the page's
//! environment, and again for a relayout at another width, height or
//! scale, fetched once the page is shown within the window's
//! subresource slots, each on a thread of its own that hands its body
//! to the render thread; decoded there under the page's pictures term;
//! and taken by the window, which lays the page out again for those
//! come, at most once every `PICTURE_SETTLE`. A decoded picture's last
//! drop is the render thread's, as a page's is. Its background pictures
//! ("Background pictures"), named by its boxes' styles, are fetched,
//! decoded and laid alike, after its inline pictures. On long pages
//! `viewport` keeps decoded rasters near the displayed part.

mod events;
mod viewport;
use events::Pending;
pub(crate) mod icon;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::blocking::{self, Blocking, Screen, Tally};
use crate::cookies::{self, Site};
use crate::document::{Dropped, Lane, Renderer};
use crate::fetch::{self, Ask, Failure, Loaded, RequestPolicy};
use crate::picture::{self, DrawingStyle, Format};
use crate::subresource::{self, fetch_thread, Slot, Slots};
use td_adblock::Kind;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_html::document::NodeId;
use td_page::gather::Sheets;
use td_page::inline::{
    spend, url_key, Backdrop as Laying, Inline, Set, Shown, Witness, MAX_URL_WORK, URL_READ,
};
use td_page::page::Laid;
use td_page::sources::{self, Attribute, Chosen, Environment};
use td_page::tree::{Past, Tree};
use td_url::{Reference, Url};
/// How often, at most, pictures that came lay the page out again, in ms.
pub const PICTURE_SETTLE: u64 = 250;
/// How long a picture's fetch is given, each hop asked within it, so a
/// page's pictures hold the subresource slots no longer.
pub const PICTURE_WAIT: Duration = Duration::from_secs(30);
/// The most of the window's `MAX_SUBRESOURCES` slots pictures take at
/// once: the rest stay free for the next page's sheets, which hold it
/// back from being shown.
pub const PICTURE_SLOTS: usize = 6;
/// The most overlap steps one layout's fitted copies take
/// (`Fitted::fit_exact_cost`): a copy past them keeps its placeholder,
/// so a layout's fitting is bounded whatever its pictures and boxes.
pub const FIT_WORK: u64 = 32 << 20;
/// The most bytes of a picture's body, asked of the service as its limit.
pub const MAX_PICTURE_BODY: u64 = 4 << 20;
/// The same of the one picture in the window that is past it at a time: a
/// photograph or a screenshot at its full size, which a page seldom has
/// many of.
pub const MAX_LARGE_PICTURE: u64 = 16 << 20;
/// The most refusals by td's own bounds a picture takes after its first,
/// a page's life long, first asks and replacements alike, each of which
/// may have fetched a body; past them it asks nothing more, not even
/// another holder's candidate that would fit.
pub const MAX_FALLBACKS: u8 = 4;
/// Above this, even a page of tiny backgrounds loads by proximity.
const EAGER_BACKGROUNDS: usize = 64;
/// Limit the shared source text re-read by a gallery to one document's
/// worth before extending past the eager list.
const MAX_SHARED_SOURCES: usize = 16 << 20;
/// Styles' original URL spellings. Resolved URLs have a separate allowance.
const BACKGROUND_NAMES: usize = 4 << 20;
/// The longest `data:` background picture's URL: td-css's longest token,
/// `MAX_TOKEN_BYTES`, which a style's URL is (a test holds them equal).
pub const MAX_DATA_URL: usize = 16 << 10;
/// Shared by the resolved network URLs, data and any tab icon. A long
/// base must not raise what a page can retain.
const MAX_BACKGROUND_BYTES: usize = 1 << 20;

// A `data:` URL is an attribute, so its bytes never pass a body: no
// `data:` candidate is refused for its size, to fall from.
const _: () = assert!(td_html::html5::MAX_ATTRIBUTE_BYTES as u64 <= MAX_PICTURE_BODY);
/// What a picture asks for: the formats td-web decodes, AVIF unnamed while
/// its coverage is partial (DESIGN.md §5), SVG after the rasters it is
/// painted with no better than, else anything, sniffed.
pub const ACCEPT: &str = "image/png,image/jpeg,image/gif,image/webp,image/svg+xml,*/*;q=0.1";
/// The most work one attempt at painting an SVG picture spends (td-page's
/// units, td-page/DESIGN.md §5, "Work"), about a third of a second at
/// their slowest 5 ns: past it the picture is painted again smaller. The
/// corpus's median drawing at 4096 pixels spends 36 million.
pub const PICTURE_PAINT_WORK: u64 = 64 << 20;
/// The most all of one SVG picture's attempts spend: one at full size
/// and the halvings after it, so no picture spends its page's work.
pub const PICTURE_PAINT_TOTAL: u64 = 128 << 20;
/// The most work a page's SVG pictures spend painting, all together, its
/// life long: about a second at 5 ns a unit. Past it each is refused.
pub const PAGE_PAINT_WORK: u64 = 192 << 20;
/// The largest SVG body a picture keeps to paint again at the box a layout
/// lays it in; one past it is not painted again, its pixels fitted to the
/// box as a raster's are.
pub const REPAINT_BODY: usize = 256 << 10;
/// The most a page's kept SVG bodies hold together, charged to its
/// pictures term; a body past what is left is not kept.
pub const REPAINT_BODIES: usize = 4 << 20;
/// What a page's SVG pictures may spend painting again at their laid
/// boxes, in td-page's units: apart from `PAGE_PAINT_WORK`, so painting
/// again never leaves a picture to come unpainted, and filled again for
/// each width, height and scale the page is laid at.
pub const PAGE_REPAINT_WORK: u64 = 192 << 20;
/// The most SVG body bytes a page's pictures have td-svg read on the
/// render thread, fetched or `data:`, all together, its life long: it
/// bounds the shapes whose units of td-svg's work cost more than a
/// unit is meant to, such as unknown character references and runs of
/// `<`, and is enough for a page of several large diagrams. Past it an
/// SVG is not read. Painting again reads from as much again, given
/// again with `PAGE_REPAINT_WORK`.
pub const PAGE_SVG_READ: u64 = 4 << 20;
/// The most of td-svg's work (`td_svg::Options::max_work`'s units,
/// td-html's parse steps among them) a page's SVG pictures spend
/// reading, all together, its life long, each read within what is left
/// and at most td-svg's own `MAX_WORK`. A unit is meant to cost about a
/// tokenizer step, about 5 to 10 ns on this host; the costliest measured,
/// elements visited, 6.6 ns (`measure_svg_reading`). SVG files spend
/// about 3.6 units a byte, so it holds `PAGE_SVG_READ` of them about
/// four times over. Painting again reads from as much again, given
/// again with `PAGE_REPAINT_WORK`.
pub const PAGE_SVG_WORK: u64 = 64 << 20;
/// How long, in ms, the page is laid at one width, height and scale
/// before its SVG pictures are painted again at their boxes: a resize or
/// zoom in steps paints them once, at the size it ends at.
pub const REPAINT_SETTLE: u64 = PICTURE_SETTLE;
/// How long, in ms, a settle waits while its pictures are painted again
/// one after another, so they are laid by one relayout, not one each.
pub const REPAINT_BATCH: u64 = 1000;
/// What a picture asks: `public` whatever its page's reach; its deadline
/// is set as it is asked.
const PICTURE: Ask = Ask {
    public: true,
    accept: ACCEPT,
    limit: MAX_PICTURE_BODY,
    deadline: None,
};

const _: () = assert!(PICTURE_SLOTS <= crate::subresource::MAX_SUBRESOURCES);

/// Tells, in tests, what of a page's pictures was dropped and whether on
/// the render thread.
#[cfg(test)]
pub(crate) type Told = std::sync::mpsc::Sender<(&'static str, bool)>;

#[cfg(test)]
fn tell(told: Option<&Told>, what: &'static str) {
    if let Some(told) = told {
        let render = std::thread::current().name() == Some("td-web render");
        let _ = told.send((what, render));
    }
}

/// Why a picture is not shown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Why {
    /// Its fetch failed or was refused: an answer other than `2xx`, mixed
    /// content, too many redirects, past
    /// `PICTURE_WAIT`; or what came is no picture td-web decodes, or an
    /// SVG its work could not paint even at its least scale, or past what
    /// is left of its page's `PAGE_SVG_READ`.
    Failed,
    /// The pictures term had not the room to decode or keep it.
    Room,
    /// Outside the band's fetch window. A later view can ask again.
    Away,
    /// Not fetched: a URL td-web does not take, a `data:` URL that does
    /// not decode.
    Skipped,
    /// `Escape` stopped it before it came.
    Stopped,
    /// Its body is past `MAX_LARGE_PICTURE`, or past `MAX_PICTURE_BODY`
    /// while others held the place for a large one.
    Large,
    /// An answer only: td-ui's pixel bound refused its size, one of td's
    /// own bounds, which a lower candidate may pass; shown as `Large`.
    Size,
}

/// Whether `why` is one of td's own bounds refusing what came, a room or
/// a size a lower candidate may fit.
fn bound(why: Why) -> bool {
    matches!(why, Why::Room | Why::Size | Why::Large)
}

/// The refusal an entry shows for `why`.
fn shown(why: Why) -> Why {
    match why {
        Why::Size => Why::Large,
        why => why,
    }
}

/// What became of a picture asked for.
pub enum Outcome {
    Shown(BudgetShared<Inline>),
    Refused(Why),
}

/// A picture's place in its page's inbox: each picture has its own, so
/// no answer waits for another's to be taken.
enum Place {
    Empty,
    /// An answer, and for a drawing the box in CSS px it was read and
    /// painted for (`td_picture::Painted::object`), its look's viewport.
    Ready(Outcome, Option<(f32, f32)>),
    Taken,
}

// Closing the page detaches all answers before dropping their pixels.
struct Places(Option<BudgetVec<Place>>);

impl std::ops::Deref for Places {
    type Target = [Place];
    fn deref(&self) -> &[Place] {
        self.0.as_deref().unwrap_or_default()
    }
}

impl std::ops::DerefMut for Places {
    fn deref_mut(&mut self) -> &mut [Place] {
        self.0.as_deref_mut().unwrap_or_default()
    }
}

/// Where a page's picture fetches and decodings answer, and whether the
/// page has gone, which each reads before each hop and before it puts.
pub struct Inbox {
    /// Present only when the first background slot belongs to the tab.
    icon_origin: Option<BudgetString>,
    access: Option<subresource::assets::Access>,
    places: Mutex<Places>,
    /// The background places follow the inline ones.
    inline: usize,
    gone: AtomicBool,
    /// What is left of `PAGE_PAINT_WORK` for its SVG pictures, spent on
    /// the render thread.
    paint: AtomicU64,
    /// What is left of `PAGE_REPAINT_WORK` for painting them again.
    repaint: AtomicU64,
    /// What is left of `PAGE_SVG_READ` for reading its SVG pictures'
    /// bodies, and of `PAGE_SVG_WORK` for td-svg's work reading them.
    read: AtomicU64,
    svg_work: AtomicU64,
    /// What is left of as much again for reading them to paint again,
    /// given again with `repaint`.
    reread: AtomicU64,
    svg_rework: AtomicU64,
    /// The bodies its SVG pictures keep, `REPAINT_BODIES` of its term.
    bodies: Budget,
    /// The picture painted again, or refused, waiting to be taken: one at
    /// a time.
    repainted: Mutex<Option<Repainted>>,
    /// How many paintings again have begun, in tests.
    #[cfg(test)]
    repaints: std::sync::atomic::AtomicUsize,
    /// How many batches of drawings have been painted, in tests.
    #[cfg(test)]
    batches: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    told: Option<Told>,
    #[cfg(test)]
    witness: Option<Witness>,
}

impl Inbox {
    fn icon_origin(&self, at: usize) -> Option<&str> {
        self.icon_origin
            .as_ref()
            .filter(|_| at == self.inline)
            .map(|s| s.as_str())
    }

    fn stopped(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
            || self.access.as_ref().is_some_and(|access| access.stopped())
    }

    /// An empty inbox, its pictures' bodies kept in `bodies`.
    fn new(
        bodies: Budget,
        term: &Budget,
        inline: usize,
        extra: usize,
    ) -> Result<Self, BudgetError> {
        let total = inline.checked_add(extra).ok_or(BudgetError::Overflow)?;
        let mut places = td_alloc::BudgetVec::with_capacity(term, total)?;
        for _ in 0..total {
            places.try_push(Place::Empty)?;
        }
        Ok(Self {
            icon_origin: None,
            inline,
            places: Mutex::new(Places(Some(places))),
            access: None,
            gone: AtomicBool::new(false),
            paint: AtomicU64::new(PAGE_PAINT_WORK),
            repaint: AtomicU64::new(PAGE_REPAINT_WORK),
            read: AtomicU64::new(PAGE_SVG_READ),
            svg_work: AtomicU64::new(PAGE_SVG_WORK),
            reread: AtomicU64::new(PAGE_SVG_READ),
            svg_rework: AtomicU64::new(PAGE_SVG_WORK),
            bodies,
            repainted: Mutex::new(None),
            #[cfg(test)]
            repaints: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            batches: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            told: None,
            #[cfg(test)]
            witness: None,
        })
    }

    fn add_background(&self) -> Result<(), BudgetError> {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if self.gone.load(Ordering::SeqCst) {
            return Err(BudgetError::Limit);
        }
        places
            .0
            .as_mut()
            .ok_or(BudgetError::Limit)?
            .try_push(Place::Empty)
    }

    /// `repainted` put for the window, given back when the page has gone,
    /// for the caller to let go.
    fn put_repainted(&self, repainted: Repainted) -> Option<Repainted> {
        let mut slot = self
            .repainted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.gone.load(Ordering::SeqCst) || slot.is_some() {
            return Some(repainted);
        }
        *slot = Some(repainted);
        None
    }

    /// Told where a page's decoded pictures and their copies drop, in
    /// tests.
    fn witness(&self) -> Option<Witness> {
        #[cfg(test)]
        return self.witness;
        #[cfg(not(test))]
        None
    }

    /// `outcome` for picture `at`, given back when the page has gone or
    /// the picture was answered already, for the caller to let go.
    fn put(&self, at: usize, outcome: Outcome) -> Option<Outcome> {
        self.put_read(at, outcome, None)
    }

    /// `put`, a drawing's answer with the box it was `read` for.
    fn put_read(&self, at: usize, outcome: Outcome, read: Option<(f32, f32)>) -> Option<Outcome> {
        #[cfg(test)]
        tests::PUTS.with(|puts| puts.set(puts.get() + 1));
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if self.gone.load(Ordering::SeqCst) {
            return Some(outcome);
        }
        match places.get_mut(at) {
            Some(place @ Place::Empty) => {
                *place = Place::Ready(outcome, read);
                None
            }
            _ => Some(outcome),
        }
    }

    /// Picture `at`'s place emptied to be asked again: what it holds is
    /// an answer taken, or a refusal put as a thread failed to start.
    /// False when it holds a picture not taken, which is not let go here.
    fn rearm(&self, at: usize) -> bool {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        match places.get_mut(at) {
            Some(Place::Ready(Outcome::Shown(_), _)) | None => false,
            Some(place) => {
                *place = Place::Empty;
                true
            }
        }
    }

    /// Marks the page gone, under the lock `put` reads it under: no
    /// answer is put after it. What it holds stays, for `clear`.
    fn close(&self) {
        let _places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        self.gone.store(true, Ordering::SeqCst);
    }

    /// Closes it and lets go of the answers it still holds, here: on the
    /// render thread, as its page's pictures are let go.
    fn clear(&self) {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        self.gone.store(true, Ordering::SeqCst);
        let left = places.0.take();
        drop(places);
        drop(left);
        let repainted = self
            .repainted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(repainted);
    }
}

/// A picture painted again at its laid box (`Pictures::repaint`), for its
/// entry, or refused.
struct Repainted {
    at: usize,
    /// The `came` of the picture it paints again: one since replaced is
    /// let go.
    came: u32,
    /// The box, in device pixels, it was painted for.
    laid: (usize, usize),
    /// An inline drawing's color and scale it was painted at.
    look: Option<Look>,
    /// None: refused, for work or room, or a body that no longer reads.
    inline: Option<BudgetShared<Inline>>,
    /// Painted lower than asked for its room (`Painted::short_of_room`),
    /// or refused for it.
    short: bool,
    /// Refused for its work.
    work: bool,
}

/// What an inline drawing is painted for beside its box in device pixels:
/// its box's color and any variable context, the window's scale and the
/// exact CSS size of its box (`Laid::laid_size`), its viewport and what its media
/// queries read, none for one painted at its natural size. Its device
/// pixels round that size, so a painting for them alone may read
/// another.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    variables: [u64; 2],
    color: [u8; 4],
    scale: f64,
    viewport: Option<(f32, f32)>,
}

/// What a painting again is for: a box in device pixels, and an inline
/// drawing's look.
type For = ((usize, usize), Option<Look>);

/// Each entry's painting again at its laid box, of the picture it shows.
#[derive(Default)]
struct Again {
    /// The box, and an inline drawing's look, last painted for, or
    /// refused: not asked again.
    done: Option<For>,
    /// `done` is for want of work: asked again once the page's repaint
    /// work is given again.
    for_work: bool,
    /// The box and look a painting short of room was asked again for,
    /// once its old pixels and their copy were let go: not asked a third
    /// time.
    reasked: Option<For>,
    /// Refused for its room while those come waited to be laid, or were
    /// laid while it was out: asked again once a relayout laying them all
    /// has let their old pixels and copies go.
    after_settle: bool,
    /// Painted again, numbered as it came: shown from the next settle.
    arrived: Option<(BudgetShared<Inline>, u32)>,
    /// The look an inline drawing `arrived` was painted for.
    look: Option<Look>,
}

/// Moves the answers ready in `places` into `entries`, those shown
/// numbered from `came` in the order taken; whether any was. A
/// replacement come is kept in its `choices` entry until the next
/// settle; one refused leaves the picture shown. A choice made again
/// while one was out is wanted now, `next` lowered to it.
fn take_into(
    places: &mut [Place],
    entries: &mut [Entry],
    choices: &mut [Choice],
    came: &mut u32,
    next: &mut usize,
) -> bool {
    let mut any = false;
    for (at, (place, entry)) in places.iter_mut().zip(entries.iter_mut()).enumerate() {
        if matches!(entry.state, State::Asked) || choices.get(at).is_some_and(|c| c.asked) {
            if let Some(pending) = &entry.pending {
                pending.transfer(place);
            }
        }
        if !matches!(place, Place::Ready(..)) {
            continue;
        }
        let Place::Ready(outcome, read) = std::mem::replace(place, Place::Taken) else {
            continue;
        };
        any = true;
        let choice = choices.get_mut(at);
        if let Some(choice) = choice.filter(|choice| choice.asked) {
            choice.asked = false;
            match outcome {
                Outcome::Shown(inline) => {
                    *came = came.saturating_add(1);
                    choice.arrived = Some((inline, *came));
                    choice.instead = None;
                    entry.finish(true);
                }
                Outcome::Refused(why) => {
                    let refused = choice.next.take();
                    choice.next = choice.instead.take();
                    choice.then = None;
                    // Refused by td's bound: the picture shown kept, the
                    // one below the ceiling chosen again as it is asked,
                    // not what was chosen against a choice now refused.
                    if bound(why) && refused.is_some() {
                        choice.next = None;
                        choice.lower = choice.refused(refused);
                    }
                    if choice.next.is_some() || choice.lower {
                        *next = (*next).min(at);
                    } else {
                        entry.finish(false);
                    }
                }
            }
            continue;
        }
        // A refusal no ask is out for says nothing of the picture: one is
        // put only for an ask, and its state is the ask's own.
        if !matches!(entry.state, State::Asked) && matches!(outcome, Outcome::Refused(_)) {
            continue;
        }
        entry.state = match outcome {
            Outcome::Shown(inline) => {
                *came = came.saturating_add(1);
                // A drawing's look is of the box it was read at, which
                // its ratio may have given a zero side of the one asked.
                if let (Some(read), Some(look)) = (read, entry.look.as_mut()) {
                    look.viewport = Some(read);
                }
                State::Shown {
                    inline,
                    came: *came,
                }
            }
            Outcome::Refused(why) => match choices.get_mut(at) {
                Some(choice) if bound(why) && choice.is.is_some() => {
                    if choice.refused(choice.is) {
                        choice.fall = Some(shown(why));
                        *next = (*next).min(at);
                        State::Wanted
                    } else {
                        State::Refused(shown(why))
                    }
                }
                _ => State::Refused(shown(why)),
            },
        };
        if matches!(entry.state, State::Wanted) {
            continue;
        }
        let Some((choice, then)) = choices
            .get_mut(at)
            .and_then(|choice| choice.then.take().map(|then| (choice, then)))
        else {
            entry.finish_request(matches!(entry.state, State::Shown { .. }));
            continue;
        };
        match entry.state {
            State::Shown { .. } => choice.next = Some(then),
            _ => {
                entry.state = State::Wanted;
                if entry.size.take().is_some() {
                    *came = came.saturating_add(1);
                }
                choice.is = Some(then);
            }
        }
        *next = (*next).min(at);
    }
    any
}

/// The background pictures come into `places`, after the inline
/// pictures', taken into `backdrops`, each shown numbered as it came or
/// refused; a refusal no ask is out for is let go, as an inline
/// picture's is. Whether any had come.
fn take_backdrops(
    places: &mut [Place],
    backdrops: &mut [Backdrop],
    came: &mut u32,
    has_icon: bool,
    pending: Option<&Pending>,
) -> bool {
    let mut any = false;

    if let (Some(icon), Some(place)) = (pending, places.first_mut()) {
        icon.transfer(place);
    }
    for (at, (place, backdrop)) in places.iter_mut().zip(backdrops.iter_mut()).enumerate() {
        if !matches!(place, Place::Ready(..)) {
            continue;
        }
        let Place::Ready(outcome, _) = std::mem::replace(place, Place::Taken) else {
            continue;
        };
        any = true;
        if !matches!(backdrop.state, State::Asked) {
            continue;
        }
        backdrop.state = match outcome {
            // A tab icon repaints the strip without scheduling page layout.
            Outcome::Shown(inline) if at == 0 && has_icon => State::Shown { inline, came: 0 },
            Outcome::Shown(inline) => {
                *came = came.saturating_add(1);
                State::Shown {
                    inline,
                    came: *came,
                }
            }
            Outcome::Refused(why) => State::Refused(shown(why)),
        };
    }
    any
}

/// What a page whose `img`s have candidates keeps of each picture's
/// choice, beside its entry (DESIGN.md §10, "Choosing again").
struct Choice {
    /// The candidate its entry's state is of: wanted, asked, shown or
    /// refused.
    is: Option<Chosen>,
    /// One chosen again to replace the picture shown, and whether it is
    /// asked for.
    next: Option<Chosen>,
    asked: bool,
    /// That replacement come, numbered as it came, shown from the next
    /// settle on.
    arrived: Option<(BudgetShared<Inline>, u32)>,
    /// Chosen again while `is` or `next` was out or come: wanted once it
    /// is shown, judged against it.
    then: Option<Chosen>,
    /// Chosen again while `next` was out, judged against the picture
    /// shown: wanted if `next` is refused.
    instead: Option<Chosen>,
    /// The candidate td's own bounds last refused once it came, which it
    /// is not chosen at or above again in its holder's set.
    ceiling: Option<Chosen>,
    /// Refused so as it was first asked for, it falls: wanted below the
    /// ceiling, this the refusal it shows if nothing is.
    fall: Option<Why>,
    /// A replacement refused so: one below the ceiling is chosen again,
    /// against the picture shown, as the asking comes to it.
    lower: bool,
    /// How many candidates td's own bounds have refused it, first asks
    /// and replacements alike; past `MAX_FALLBACKS` it asks nothing more.
    refusals: u8,
}

impl Choice {
    fn new(is: Option<Chosen>) -> Self {
        Self {
            is,
            next: None,
            asked: false,
            arrived: None,
            then: None,
            instead: None,
            ceiling: None,
            fall: None,
            lower: false,
            refusals: 0,
        }
    }

    /// `refused`, come, refused by td's own bounds: it is the ceiling,
    /// what was chosen again while it was out let go, and it counts;
    /// whether one below it may yet be asked, at most `MAX_FALLBACKS`
    /// times.
    fn refused(&mut self, refused: Option<Chosen>) -> bool {
        self.ceiling = refused;
        self.then = None;
        self.refusals = self.refusals.saturating_add(1);
        !self.spent()
    }

    /// Whether td's own bounds have refused it past `MAX_FALLBACKS`: it
    /// is chosen again no more.
    fn spent(&self) -> bool {
        self.refusals > MAX_FALLBACKS
    }

    /// A replacement chosen and not yet asked for.
    fn wanted(&self) -> Option<Chosen> {
        self.next.filter(|_| !self.asked && self.arrived.is_none())
    }

    /// A replacement asked for or to be, or to be chosen below one
    /// refused.
    fn out(&self) -> bool {
        (self.next.is_some() && self.arrived.is_none()) || self.lower
    }
}

/// Whether `new`, chosen again for `img` in `env`, is worth asking for
/// over `was`: another holder's, a `source` whose `media` or `type` now
/// chooses otherwise; or of the same set, another candidate denser than
/// `was` is now. A picture shown denser stays.
fn worth(
    tree: &Tree,
    img: NodeId,
    was: Chosen,
    new: Chosen,
    env: &Environment,
    memory: &Budget,
) -> bool {
    if was.holder != new.holder {
        return true;
    }
    if was.attribute == new.attribute && was.span == new.span {
        return false;
    }
    new.density > sources::density_in(tree, img, was, env, memory)
}

/// A picture of the page, by its place in the tree's list.
enum State {
    Wanted,
    Asked,
    /// Come: taken in this order, so a relayout lays those come by its
    /// settle.
    Shown {
        inline: BudgetShared<Inline>,
        came: u32,
    },
    Refused(Why),
}

struct Entry {
    node: NodeId,
    /// None if the current layout gives the element no box.
    near: Option<bool>,
    size: Option<td_page::inline::NaturalSize>,
    /// An inline drawing (`Tree::drawing`), not an `img`.
    drawing: bool,
    state: State,
    pending: Option<BudgetShared<Pending>>,
    event: Option<bool>,
    /// An inline drawing's: the look the picture it shows, or the one
    /// asked, was painted for.
    look: Option<Look>,
}

impl Entry {
    /// An inline drawing still to be asked for.
    fn drawing_wanted(&self) -> bool {
        self.drawing && matches!(self.state, State::Wanted)
    }
}

/// A background picture of the page, by the URL it is fetched from and
/// whether it is of the page's site and a foreign sheet named it, which
/// fetches it as another site's (DESIGN.md §6, "Cookies").
struct Backdrop {
    near: bool,
    url: BudgetString,
    foreign: bool,
    state: State,
}

/// A way a page's styles name a background picture: the sheet and the
/// text as written (td-css's `Images::sheet` and `Images::url`), and
/// the picture's index, none past the URL allowance or for a URL td-web
/// does not fetch; kept in order of the key td-page finds it by
/// (`url_key`).
struct Key {
    sheet: Option<u16>,
    text: BudgetString,
    at: Option<usize>,
    hash: u64,
}

/// Whether the styles named a URL before (`Pictures::named`); one not,
/// with its key.
enum Named {
    Before(Option<usize>),
    New(u64),
}

// The binary expansion of len describes sorted runs, largest first.
// An append joins only the trailing runs. Keys and URLs stay movable
// without sorting their entire indices on every insertion.
fn index_last<T>(items: &mut [T], key: fn(&T) -> u64) {
    let len = items.len();
    let run = len.isolate_lowest_one();
    if let Some(last) = items.get_mut(len - run..) {
        last.sort_unstable_by_key(key);
    }
}

fn matching<T>(mut items: &[T], hash: u64, key: fn(&T) -> u64) -> impl Iterator<Item = &T> {
    std::iter::from_fn(move || {
        let size = 1usize.checked_shl(items.len().checked_ilog2()?)?;
        let (run, rest) = items.split_at_checked(size)?;
        items = rest;
        Some(run)
    })
    .flat_map(move |run| {
        let at = run.partition_point(|item| key(item) < hash);
        run.get(at..)
            .unwrap_or_default()
            .iter()
            .take_while(move |item| key(item) == hash)
    })
}

/// The window's pictures of the page it shows.
pub struct Pictures {
    entries: BudgetVec<Entry>,
    window: viewport::Window,
    event_next: usize,
    icon_pending: Option<BudgetShared<Pending>>,
    /// Its background pictures, in the order its layouts first named
    /// them, and the ways its styles name them.
    backdrops: BudgetVec<Backdrop>,
    keys: BudgetVec<Key>,
    resolved: BudgetVec<(u64, usize)>,
    key_bytes: usize,
    url_bytes: usize,
    /// The next background picture to ask for.
    backdrop_next: usize,
    /// The `data:` background picture last handed to the render thread.
    backdrop_data_at: Option<usize>,
    /// Each entry's choice, made as the pictures are made and again as a
    /// relayout for another width or scale comes; empty when no `img` has
    /// a `srcset` or a `picture`'s `source` with one, each then its `src`,
    /// so such a page's pictures hold what they held before `srcset` was
    /// read.
    choices: BudgetVec<Choice>,
    /// The environment the choices were last made for, and a fallback's
    /// is chosen in.
    environment: Environment,
    inbox: BudgetShared<Inbox>,
    /// The pictures term: pixels, fitted copies, decoding's peak, and
    /// this bookkeeping.
    term: Budget,
    /// The page's site: a picture's `http` hop under an `https` page is
    /// mixed content, and only its own site's pictures have cookies.
    site: Site,
    /// The page's URL, its pictures checked against the filter lists for
    /// (DESIGN.md, "Blocking").
    page: BudgetString,
    /// The overlap steps a layout's copies may take.
    work: u64,
    /// The next entry to ask for.
    next: usize,
    /// How many have come; how many of them were laid by the last
    /// settle; and when the last relayout came, by the window's clock.
    came: u32,
    settled: u32,
    laid_at: Option<u64>,
    /// `img`s with a `src`, a `srcset` or a `picture`'s `source`, and
    /// drawings, past the bookkeeping allowance.
    past: Past,
    /// Background pictures not taken: past the URL allowance, or a URL
    /// past its bound. One written two ways can count twice.
    over: usize,
    /// Of the layout last gathered from, one more whose text the term had no
    /// room to note: it is counted anew at the next.
    unkept: usize,
    /// The `data:` picture last handed to the render thread.
    data_at: Option<usize>,
    /// The last drawing of the batch last handed to it.
    drawings_at: Option<usize>,
    /// Each entry's painting again at its laid box.
    agains: BudgetVec<Again>,
    /// The picture whose painting again is out.
    repaint_at: Option<usize>,
    /// The width, height and scale the page is laid at, and when it was
    /// first seen: `PAGE_REPAINT_WORK` is given again for each.
    sized: Option<((f64, f64, f64), u64)>,
    /// When the first painting again since the last settle came.
    batch_from: Option<u64>,
    /// One was refused for its room beside those come: none is posted
    /// until a relayout laying them all lets their old pixels go.
    room_wait: bool,
    /// How many had come by the last settle when the one out was posted.
    posted_settled: u32,
    /// A picture's box wants it painted again, once its layout settles.
    repaint_wanted: bool,
    /// What `PAGE_REPAINT_WORK` is given as, in tests.
    #[cfg(test)]
    repaint_work: u64,
    /// What `PAGE_SVG_READ` is given as for painting again, in tests.
    #[cfg(test)]
    reread_bytes: u64,
    /// What `PAGE_SVG_WORK` is given as for painting again, in tests.
    #[cfg(test)]
    rework: u64,
}

/// The least share of its scale a picture of `pixels` is painted again
/// at for `target` pixels: more than a pixel past those it has on each
/// side, the least a box is painted again for, so no halving paints it
/// in no more than it has; 1 where that is all of them, a single attempt.
fn repaint_least(pixels: (usize, usize), target: (usize, usize)) -> f64 {
    let share =
        |pixels: usize, target: usize| pixels.saturating_add(2) as f64 / target.max(1) as f64;
    share(pixels.0, target.0)
        .max(share(pixels.1, target.1))
        .min(1.0)
}

/// A picture to paint again: its index, its laid box in device pixels,
/// the factor `copy_factor` holds it to, the pixels it is painted in, and
/// the least share of them (`repaint_least`).
struct Next {
    at: usize,
    laid: (usize, usize),
    /// An inline drawing's look in the layout.
    look: Option<Look>,
    factor: usize,
    target: (usize, usize),
    least: f64,
}

impl Next {
    /// The work clearing its least attempt's pixels takes, the last
    /// halving at or above its least (`td_picture::last_halving`): a page
    /// with less left refuses it unpainted.
    fn least_work(&self) -> u64 {
        let halving = td_picture::last_halving(self.least);
        let side = |target: usize| target.div_ceil(halving) as u64;
        side(self.target.0)
            .saturating_mul(side(self.target.1))
            .saturating_mul(td_page::vector::PIXEL_WORK)
    }
}

/// What painting a page's pictures again at their boxes needs of the
/// window.
pub struct Repainter<'a> {
    pub renderer: &'a Renderer,
    /// The page's tree, which a `data:` picture is read from again.
    pub tree: &'a BudgetShared<Tree>,
    /// The layout shown, whose boxes they are painted for.
    pub laid: &'a Laid,
}

/// What a picture's fetch is given and asks with.
pub struct Asker<'a> {
    pub fetcher: &'a fetch::Shared,
    /// The jar the page's own site's pictures send and keep cookies in.
    pub cookies: &'a cookies::Shared,
    pub renderer: &'a Renderer,
    pub slots: &'a Slots,
    /// The page's tree, which a `data:` picture is decoded from.
    pub tree: &'a BudgetShared<Tree>,
    /// The layout shown, if any: an inline drawing waits for it, its
    /// color its box's.
    pub laid: Option<&'a Laid>,
    /// What the page's links and pictures are joined against.
    pub base: &'a Url,
    /// The most slots pictures take at once: `PICTURE_SLOTS`.
    pub most: usize,
    /// The window's blocking, and what the page had blocked, which a
    /// picture blocked adds to.
    pub blocking: &'a Blocking,
    pub tally: Option<&'a Tally>,
    /// How long each picture's fetch is given: `PICTURE_WAIT`.
    pub wait: Duration,
}

/// How many of a page's pictures are shown, of how many, and whether any
/// is still to come.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Count {
    pub shown: usize,
    pub of: usize,
    pub not: usize,
    pub out: bool,
    /// Of `not`, those td-web had no room for, too large for a page, but for
    /// a drawing in the page: it is nowhere else to be seen.
    pub large: usize,
    /// Of `large`, those a click opens alone.
    pub alone: usize,
    /// `Escape` stopped some: a reload asks for them again.
    pub stopped: bool,
}

impl Pictures {
    /// `new_with` for a page whose styles name no background picture: the
    /// tests'.
    #[cfg(test)]
    pub fn new(
        tree: &Tree,
        url: &Url,
        page: &Budget,
        term: usize,
        work: u64,
        environment: &Environment,
    ) -> Result<Option<Self>, BudgetError> {
        Self::new_with(tree, url, page, term, work, environment, false, None)
    }

    /// The pictures `tree` names, a page from `url` made in `page`, its
    /// term a child of it of `term` bytes, each candidate chosen for
    /// `environment`; none when it names none and its styles name no
    /// background picture (`backgrounds`, td-page's `sheets::names_url`),
    /// which its layouts' boxes give (`gather`).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with(
        tree: &Tree,
        url: &Url,
        page: &Budget,
        term: usize,
        work: u64,
        environment: &Environment,
        backgrounds: bool,
        access: Option<subresource::assets::Access>,
    ) -> Result<Option<Self>, BudgetError> {
        let nodes = tree.all_pictures();
        let icon = icon::find(tree, url, page, |url| match &access {
            Some(access) => access.asked(url),
            None => url,
        });
        if nodes.is_empty() && !backgrounds && icon.is_none() {
            return Ok(None);
        }
        let bytes = term.saturating_add(Budget::metadata_bytes());
        let term = match &access {
            Some(limit) => limit.picture_term(page, bytes)?,
            None => page.child(bytes)?,
        };
        let prefix = if nodes.len() > td_page::inline::MAX_PICTURES {
            tree.picture_source_prefix(MAX_SHARED_SOURCES)
                .max(td_page::inline::MAX_PICTURES)
        } else {
            nodes.len()
        };
        let mut walk = tree.source_walk();
        let any = nodes
            .iter()
            .take(prefix)
            .any(|&node| sources::has_candidates(tree, &mut walk, node));
        // On exceptionally large trees leave room for pixels and the
        // other page resources sharing their parent. Include the shared
        // pending answer and its charge on a scripted page.
        let each = size_of::<Entry>()
            + size_of::<Again>()
            + size_of::<Place>()
            + usize::from(any) * size_of::<Choice>()
            + usize::from(access.is_some()) * (size_of::<Pending>() + 64);
        let count = (term.limit().saturating_sub(term.used()) / 4 / each)
            .max(td_page::inline::MAX_PICTURES)
            .min(prefix);
        let (nodes, excess) = nodes.split_at_checked(count).ok_or(BudgetError::Limit)?;
        let mut past = Past::default();
        for &node in excess {
            if tree.listed_drawing(node) {
                past.drawings += 1;
            } else if tree.link(node).is_some() {
                past.linked += 1;
            } else {
                past.images += 1;
            }
        }
        let mut entries = td_alloc::BudgetVec::with_capacity(&term, nodes.len())?;
        for &node in nodes {
            let drawing = tree.listed_drawing(node);
            entries.try_push(Entry {
                node,
                size: None,
                near: None,
                drawing,
                event: None,
                pending: (access.is_some() && !drawing)
                    .then(|| BudgetShared::new(&term, Pending::default()))
                    .transpose()?,
                state: State::Wanted,
                look: None,
            })?;
        }
        let mut choices =
            td_alloc::BudgetVec::with_capacity(&term, if any { nodes.len() } else { 0 })?;
        if any {
            let mut walk = tree.source_walk();
            for entry in entries.iter() {
                // A drawing in a `picture` takes none of its sources.
                let chosen = match entry.drawing {
                    true => None,
                    false => sources::select(
                        tree,
                        &mut walk,
                        entry.node,
                        environment,
                        &term,
                        source_type,
                    ),
                };
                choices.try_push(Choice::new(chosen))?;
            }
        }
        let bodies = term.child(REPAINT_BODIES.saturating_add(Budget::metadata_bytes()))?;
        let mut agains = td_alloc::BudgetVec::with_capacity(&term, nodes.len())?;
        for _ in nodes {
            agains.try_push(Again::default())?;
        }
        let mut backdrops = BudgetVec::new(&term)?;
        let icon_origin = icon.and_then(|target| {
            let origin = BudgetString::copy(&term, url.origin()).ok()?;
            backdrops
                .try_push(Backdrop {
                    near: true,
                    url: blocking::page_text(&target, &term).ok()?,
                    foreign: true,
                    state: State::Wanted,
                })
                .ok()?;
            Some(origin)
        });
        let inbox = Inbox {
            icon_origin,
            access,
            #[cfg(test)]
            told: tests::named(url),
            #[cfg(test)]
            witness: tests::witness(url),
            ..Inbox::new(bodies, &term, entries.len(), backdrops.len())?
        };
        let made = Self {
            entries,
            window: viewport::Window::default(),
            event_next: 0,
            icon_pending: (inbox.access.is_some() && inbox.icon_origin.is_some())
                .then(|| BudgetShared::new(&term, Pending::default()))
                .transpose()?,
            url_bytes: backdrops.first().map_or(0, |icon| icon.url.len()),
            backdrops,
            resolved: BudgetVec::new(&term)?,
            key_bytes: 0,
            keys: BudgetVec::new(&term)?,
            backdrop_next: 0,
            backdrop_data_at: None,
            choices,
            environment: *environment,
            inbox: BudgetShared::new(&term, inbox)?,
            site: Site::of(url, &term)?,
            page: blocking::page_text(url, &term)?,
            term,
            work,
            next: 0,
            came: 0,
            settled: 0,
            laid_at: None,
            past,
            over: 0,
            unkept: 0,
            data_at: None,
            drawings_at: None,
            agains,
            repaint_at: None,
            sized: None,
            batch_from: None,
            room_wait: false,
            posted_settled: 0,
            repaint_wanted: false,
            #[cfg(test)]
            repaint_work: PAGE_REPAINT_WORK,
            #[cfg(test)]
            reread_bytes: PAGE_SVG_READ,
            #[cfg(test)]
            rework: PAGE_SVG_WORK,
        };
        if made.inbox.access.as_ref().is_some_and(|a| !a.collected()) {
            return Ok(None);
        }
        Ok(Some(made))
    }

    /// Picture `at`'s candidate, the one its state is of: its `src` when
    /// none has a `srcset`.
    fn chosen(&self, at: usize) -> Option<Chosen> {
        if self.choices.as_slice().is_empty() {
            return self.entries.get(at).map(|entry| Chosen::src(entry.node));
        }
        self.choices.get(at).and_then(|choice| choice.is)
    }

    /// Each picture chosen again for `env`, `tree` the page's, when a
    /// relayout for another width, height, scheme or resolution than the last
    /// choice's has come; nothing for a page with no candidates, or
    /// stopped. What `worth` takes is wanted, to replace the picture
    /// shown once it comes; one out or come is chosen again against it.
    /// A picture short of memory for a `media` or `sizes` stays as it is,
    /// the others chosen; all are chosen again by the next call.
    pub fn rechoose(&mut self, tree: &Tree, env: &Environment) {
        let was = &self.environment;
        if self.choices.as_slice().is_empty()
            || self.inbox.gone.load(Ordering::SeqCst)
            || was == env
        {
            return;
        }
        let term = &self.term;
        let mut walk = tree.source_walk();
        let mut lowest = self.next;
        let mut whole = true;
        let pairs = self.entries.iter_mut().zip(self.choices.iter_mut());
        for (at, (entry, choice)) in pairs.enumerate() {
            let img = entry.node;
            if entry.drawing {
                continue;
            }
            // Refused memory to answer a `media` or `sizes`: this choice
            // stays as it is, all of them chosen again by the next
            // relayout that comes. The walk starts again, so a later
            // `img` of the same picture is not chosen past a `source`
            // left unanswered.
            // Below a candidate td's own bounds refused, if any.
            let new = match choice.ceiling {
                Some(ceiling) => {
                    sources::select_below(tree, &mut walk, img, env, term, source_type, ceiling)
                }
                None => sources::reselect(tree, &mut walk, img, env, term, source_type),
            };
            let Ok(new) = new else {
                whole = false;
                walk = tree.source_walk();
                continue;
            };
            if choice.spent() {
                continue;
            }
            let over = |was: Option<Chosen>| {
                new.filter(|&new| was.is_none_or(|was| worth(tree, img, was, new, env, term)))
            };
            match entry.state {
                State::Wanted | State::Refused(Why::Away) => {
                    let same = choice.is.zip(new).is_some_and(|(old, new)| {
                        old.holder == new.holder
                            && old.attribute == new.attribute
                            && old.span == new.span
                    });
                    if !same && entry.size.take().is_some() {
                        self.came = self.came.saturating_add(1);
                    }
                    choice.is = new;
                }
                State::Asked => choice.then = over(choice.is),
                // A replacement out or come: chosen again against it, and,
                // out, against the picture shown should it be refused.
                State::Shown { .. } if choice.asked || choice.arrived.is_some() => {
                    choice.then = over(choice.next);
                    choice.instead = if choice.asked { over(choice.is) } else { None };
                }
                State::Shown { .. } => {
                    choice.next = over(choice.is);
                    if choice.next.is_some() {
                        lowest = lowest.min(at);
                    }
                }
                State::Refused(Why::Stopped) => {}
                State::Refused(_) => {
                    if let Some(new) = over(choice.is) {
                        entry.state = State::Wanted;
                        if entry.size.take().is_some() {
                            self.came = self.came.saturating_add(1);
                        }
                        choice.is = Some(new);
                        lowest = lowest.min(at);
                    }
                }
            }
        }
        self.window.changed();
        self.next = lowest;
        if whole {
            self.environment = *env;
        }
    }

    /// The candidate chosen for `img`, if it is one of the pictures.
    pub fn chosen_for(&self, img: NodeId) -> Option<Chosen> {
        let at = self.entries.iter().position(|entry| entry.node == img)?;
        self.chosen(at)
    }

    pub fn for_layout(&self) -> bool {
        self.inbox.icon_origin.is_none() || !self.entries.is_empty() || self.backdrops.len() > 1
    }

    /// A parked tab takes only its icon. Page images wait for activation.
    pub fn take_icon(&mut self) -> bool {
        if self.inbox.icon_origin.is_none() {
            return false;
        }
        let Some(icon) = self
            .backdrops
            .first_mut()
            .filter(|b| matches!(b.state, State::Asked))
        else {
            return false;
        };
        let mut places = self
            .inbox
            .places
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        take_backdrops(
            places.get_mut(self.inbox.inline..).unwrap_or_default(),
            std::slice::from_mut(icon),
            &mut self.came,
            true,
            self.icon_pending.as_deref(),
        )
    }

    pub fn icon(&self) -> Option<&Inline> {
        self.inbox.icon_origin.as_ref()?;
        match &self.backdrops.first()?.state {
            State::Shown { inline, .. } => Some(inline),
            _ => None,
        }
    }

    /// Takes what has come into the inbox; whether anything had.
    pub fn take(&mut self) -> bool {
        let mut places = self
            .inbox
            .places
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let pictures = take_into(
            &mut places,
            &mut self.entries,
            &mut self.choices,
            &mut self.came,
            &mut self.next,
        );
        let backdrops = take_backdrops(
            places.get_mut(self.inbox.inline..).unwrap_or_default(),
            &mut self.backdrops,
            &mut self.came,
            self.inbox.icon_origin.is_some(),
            self.icon_pending.as_deref(),
        );
        if pictures || backdrops {
            self.window.changed();
        }
        pictures || backdrops
    }

    /// Asks for the pictures wanted, and the replacements chosen, in tree
    /// order, while slots last; the inline drawings wanted, wherever they
    /// stand, in one batch apart.
    pub fn ask(&mut self, asker: &Asker<'_>) {
        // An inline drawing: painted on the render thread from the tree,
        // taking no slot, once a layout gives its box and color, with
        // every other drawing wanted, so they come together. Neither a
        // slot nor the `data:` lane an image waits on holds them back.
        let gone = self.inbox.stopped();
        if !gone && asker.laid.is_none() && self.needs_viewport() {
            return;
        }
        if gone {
            for entry in self
                .entries
                .iter_mut()
                .filter(|entry| entry.drawing_wanted())
            {
                entry.state = State::Refused(Why::Stopped);
            }
        }
        if let Some(laid) = asker.laid.filter(|_| !gone && !self.drawings_out()) {
            let first = self.entries.iter().position(Entry::drawing_wanted);
            if let Some(first) = first {
                self.drawings(asker, laid, first);
            }
        }
        while let Some(entry) = self.entries.get(self.next) {
            let at = self.next;
            let node = entry.node;
            let drawing = entry.drawing;
            let wanted = matches!(entry.state, State::Wanted);
            let shown = matches!(entry.state, State::Shown { .. });
            if shown {
                self.lower(asker.tree, at, node);
            }
            // Asked for above.
            if wanted && drawing {
                self.next += 1;
                continue;
            }
            let replacement = self.choices.get(at).and_then(Choice::wanted);
            let (chosen, replacing) = if wanted {
                if !self.fall_below(asker.tree, at, node) {
                    continue;
                }
                (self.chosen(at), false)
            } else if shown && replacement.is_some() {
                (replacement, true)
            } else {
                self.next += 1;
                continue;
            };
            let Some((chosen, src)) =
                chosen.and_then(|chosen| Some((chosen, asker.tree.candidate(chosen)?)))
            else {
                self.refuse_ask(at, replacing, Why::Skipped);
                continue;
            };
            // A `data:` picture before it is joined, whatever its length;
            // one on the lane at a time.
            if is_data(src) {
                if self.inbox.access.is_some() {
                    self.refuse_ask(at, replacing, Why::Skipped);
                    continue;
                }
                if self.data_out() || !self.data(asker, at, chosen, replacing) {
                    return;
                }
                continue;
            }
            // No slot: nothing joined or copied until one frees.
            if asker.slots.out() >= asker.most {
                return;
            }
            let (url, _room) = match crate::address::resolve(&self.term, asker.base, src)
                .map(crate::address::Held::into_charged)
            {
                Ok((Reference::Fetch { url, .. }, room)) => (url, room),
                Err(td_url::AddressError::Storage) => {
                    self.refuse_ask(at, replacing, Why::Room);
                    continue;
                }
                Ok((Reference::Other { .. }, _)) | Err(_) => {
                    self.refuse_ask(at, replacing, Why::Skipped);
                    continue;
                }
            };
            let url = match self.inbox.access.as_ref() {
                Some(limit) => {
                    let url = limit.asked(url);
                    if url.origin() != limit.origin() {
                        if let Some(pending) = self.entries.get(at).and_then(|e| e.pending.as_ref())
                        {
                            pending.opaque.store(true, Ordering::SeqCst);
                        }
                    }
                    url
                }
                None => url,
            };
            if self
                .inbox
                .access
                .as_ref()
                .is_some_and(|limit| limit.stopped() || !limit.admits(&url, false))
            {
                self.refuse_ask(at, replacing, Why::Skipped);
                continue;
            }
            if fetch::check_address(&url, None).is_err() {
                self.refuse_ask(at, replacing, Why::Skipped);
                continue;
            }
            let Some(slot) = asker.slots.take_within(asker.most) else {
                return;
            };
            if self
                .inbox
                .access
                .as_ref()
                .is_some_and(|limit| !limit.take())
            {
                self.refuse_ask(at, replacing, Why::Skipped);
                continue;
            }
            let Some(deadline) = Instant::now().checked_add(asker.wait) else {
                self.refuse_ask(at, replacing, Why::Failed);
                continue;
            };
            if !self.inbox.rearm(at) {
                self.refuse_ask(at, replacing, Why::Failed);
                continue;
            }
            // Not armed until its thread runs: an ask never started puts
            // nothing, its picture's state its own.
            let asked = (|| {
                Ok::<_, BudgetError>(Asked {
                    owed: self.owed(at)?,
                    url: blocking::page_text(&url, &self.term)?,
                    density: chosen.density,
                    scale: self.environment.resolution_dppx,
                    site: self.site.copy(&self.term)?,
                    // An `img` is the page's own, never foreign.
                    foreign: false,
                    page: BudgetString::copy(&self.term, self.page.as_str())?,
                    blocking: asker.blocking.try_clone()?,
                    tally: asker.tally.map(Tally::try_clone).transpose()?,
                    cookies: asker.cookies.try_clone()?,
                    deadline,
                    term: self.term.try_clone()?,
                    renderer: asker.renderer.try_clone()?,
                })
            })();
            drop(url);
            let spawned = match asked {
                Ok(asked) => spawn(asker.fetcher, asked, slot),
                Err(_) => Err(()),
            };
            match spawned {
                Ok(()) => self.asked(at, replacing),
                Err(()) => self.refuse_ask(at, replacing, Why::Room),
            }
        }
        // Its inline pictures all asked: its background pictures.
        self.ask_backdrops(asker);
    }

    /// The background pictures wanted asked for, in the order the
    /// layouts named them, while slots last, as an `img`'s are: each a
    /// picture of density 1, its place in the inbox after the inline
    /// pictures'. One that must wait, for a slot or the lane, holds back
    /// none after it that need not.
    fn ask_backdrops(&mut self, asker: &Asker<'_>) {
        let mut next = self.backdrop_next;
        while let Some(backdrop) = self.backdrops.get(next) {
            let at = next;
            next += 1;
            if !matches!(backdrop.state, State::Wanted) {
                continue;
            }
            // A `data:` one decoded on the render thread with no request,
            // taking no slot, one on its lane at a time.
            if is_data(backdrop.url.as_str()) {
                if !self.backdrop_data_out() {
                    self.backdrop_data(asker, at);
                }
                continue;
            }
            if asker.slots.out() >= asker.most {
                continue;
            }
            let place = self.inbox.inline + at;
            if !self.inbox.rearm(place) {
                self.mark_backdrop(at, State::Refused(Why::Failed));
                continue;
            }
            let Some(slot) = asker.slots.take_within(asker.most) else {
                continue;
            };
            if self.inbox.access.as_ref().is_some_and(|access| {
                let admitted =
                    crate::address::parse(&self.term, backdrop.url.as_str()).is_ok_and(|url| {
                        let (url, _room) = url.into_charged();
                        access.admits(&access.asked(url), false)
                    });
                self.inbox.icon_origin(place) != Some(access.origin())
                    || !admitted
                    || !access.take()
            }) {
                self.mark_backdrop(at, State::Refused(Why::Skipped));
                continue;
            }
            let Some(deadline) = Instant::now().checked_add(asker.wait) else {
                self.mark_backdrop(at, State::Refused(Why::Failed));
                continue;
            };
            let asked = (|| {
                Ok::<_, BudgetError>(Asked {
                    owed: self.owed(place)?,
                    url: BudgetString::copy(&self.term, backdrop.url.as_str())?,
                    density: 1.0,
                    scale: self.environment.resolution_dppx,
                    site: self.site.copy(&self.term)?,
                    foreign: backdrop.foreign,
                    page: BudgetString::copy(&self.term, self.page.as_str())?,
                    blocking: asker.blocking.try_clone()?,
                    tally: asker.tally.map(Tally::try_clone).transpose()?,
                    cookies: asker.cookies.try_clone()?,
                    deadline,
                    term: self.term.try_clone()?,
                    renderer: asker.renderer.try_clone()?,
                })
            })();
            let spawned = match asked {
                Ok(asked) => spawn(asker.fetcher, asked, slot),
                Err(_) => Err(()),
            };
            let state = match spawned {
                Ok(()) => State::Asked,
                Err(()) => State::Refused(Why::Room),
            };
            self.mark_backdrop(at, state);
        }
        // Past those no longer wanted.
        while self
            .backdrops
            .get(self.backdrop_next)
            .is_some_and(|b| !matches!(b.state, State::Wanted))
        {
            self.backdrop_next += 1;
        }
    }

    /// Whether a `data:` background picture is on the lane or being
    /// decoded.
    fn backdrop_data_out(&self) -> bool {
        self.backdrop_data_at
            .and_then(|at| self.backdrops.get(at))
            .is_some_and(|b| matches!(b.state, State::Asked))
    }

    /// `data:` background picture `at` handed to the render thread to
    /// decode from its URL; left wanted when the lane is full, to be
    /// handed again.
    fn backdrop_data(&mut self, asker: &Asker<'_>, at: usize) {
        let place = self.inbox.inline + at;
        if !self.inbox.rearm(place) {
            self.mark_backdrop(at, State::Refused(Why::Failed));
            return;
        }
        let data = (|| {
            let url = self.backdrops.get(at).ok_or(BudgetError::Limit)?;
            Ok::<_, BudgetError>(Data {
                owed: Owed {
                    pending: None,
                    at: place,
                    inbox: self.inbox.try_clone()?,
                    armed: true,
                },
                source: DataSource::Background(BudgetString::copy(&self.term, url.url.as_str())?),
                scale: self.environment.resolution_dppx,
                term: self.term.try_clone()?,
            })
        })();
        let Ok(data) = data else {
            self.mark_backdrop(at, State::Refused(Why::Room));
            return;
        };
        match asker.renderer.post(Lane::Picture(data)) {
            Ok(()) => {
                self.mark_backdrop(at, State::Asked);
                self.backdrop_data_at = Some(at);
            }
            Err(Lane::Picture(data)) => {
                data.owed.disarm();
            }
            Err(_) => {}
        }
    }

    /// Background picture `at` in `state`.
    fn mark_backdrop(&mut self, at: usize, state: State) {
        if let Some(backdrop) = self.backdrops.get_mut(at) {
            backdrop.state = state;
        }
    }

    /// The background pictures the boxes of `laid`, the layout shown,
    /// name and none named before, each URL resolved against its sheet's
    /// (`sheets`, the page's gathered sheets) or the page's `base`, those
    /// td-web fetches wanted: an `http` or `https` URL, each once,
    /// one of the page's site once for each
    /// way it is named, as its own or as another site's, which a foreign
    /// sheet's is (`Sheets::is_foreign`; DESIGN.md §6, "Cookies"). A box
    /// laid but not shown (`visibility: hidden`), or with no area, names
    /// none; one `display: none` lays no box. The URL text read is held
    /// to `MAX_URL_WORK` a layout (`named`). Refused memory, those left
    /// are named by the next layout shown; past the work, the boxes after
    /// name none, and as each layout is read from its first box, they
    /// stay unnamed while the page's layouts name the same values in the
    /// same order.
    pub fn gather(&mut self, laid: &Laid, sheets: Option<&Sheets>, base: &Url) {
        if self.inbox.gone.load(Ordering::SeqCst) {
            return;
        }
        self.window.changed();
        self.unkept = 0;
        let mut work = MAX_URL_WORK;
        laid.background_urls(|sheet, from, text| {
            let Ok(sheet) = sheet.map(u16::try_from).transpose() else {
                return true;
            };
            let hash = match self.named(sheet, text, &mut work) {
                Some(Named::Before(_)) => return true,
                Some(Named::New(hash)) => hash,
                None => {
                    self.unkept = 1;
                    return false;
                }
            };
            let bytes = self
                .key_bytes
                .saturating_add(text.len())
                .saturating_add(size_of::<Key>());
            if bytes > BACKGROUND_NAMES {
                self.unkept = 1;
                return false;
            }
            let data = is_data(text);
            if !data {
                // A short CSS token may repeatedly copy a very long base.
                let cost = match from {
                    td_page::sheets::SheetBase::Document => {
                        base.origin().len() + base.path_and_query().len()
                    }
                    td_page::sheets::SheetBase::Gathered(at) => sheets
                        .and_then(|s| s.answered(at as usize))
                        .map_or(0, str::len),
                };
                if !spend(&mut work, cost) {
                    self.unkept = 1;
                    return false;
                }
            }
            // Secure the name before adding a request and its reply slot.
            let record = td_alloc::BudgetVec::try_reserve(&mut self.keys, 1)
                .and_then(|_| BudgetString::copy(&self.term, text));
            let Ok(record) = record else {
                self.unkept = 1;
                return false;
            };
            // A `data:` URL is its own, whatever its base, not joined,
            // and asks nothing.
            let at = if data {
                self.backdrop_of(text, false, &mut work)
            } else {
                let foreign = subresource::sheet_foreign(from, sheets);
                (|| {
                    let joined_against = subresource::sheet_url(from, sheets, base, &self.term)?;
                    let Some(url) =
                        subresource::join_in_sheet(&self.term, joined_against.as_deref(), text)?
                    else {
                        return Ok(None);
                    };
                    // Foreign sheets never attach the page's cookies.
                    let foreign = foreign && self.site.holds(&url);
                    let text = blocking::page_text(&url, &self.term)?;
                    self.backdrop_of(&text, foreign, &mut work)
                })()
            };
            let Ok(at) = at else {
                self.unkept = 1;
                return false;
            };
            if self
                .keys
                .push_within_capacity(Key {
                    sheet,
                    text: record,
                    at,
                    hash,
                })
                .is_err()
            {
                return false;
            }
            self.key_bytes = bytes;
            index_last(&mut self.keys, |k| k.hash);
            true
        });
    }

    /// Whether the styles named `text` in `sheet` before, found by its
    /// key, each text of that key compared: the text's bytes taken from
    /// `work` to hash it, with `URL_READ`, a unit for each entry of that
    /// key walked past, and its bytes again for each text compared. None
    /// once `work` is spent.
    fn named(&self, sheet: Option<u16>, text: &str, work: &mut usize) -> Option<Named> {
        if !spend(work, text.len().saturating_add(URL_READ)) {
            return None;
        }
        let hash = url_key(sheet, text);
        for key in matching(&self.keys, hash, |k| k.hash) {
            if !spend(work, 1) {
                return None;
            }
            if key.sheet != sheet || key.text.as_str().len() != text.len() {
                continue;
            }
            if !spend(work, text.len()) {
                return None;
            }
            if key.text.as_str() == text {
                return Some(Named::Before(key.at));
            }
        }
        Some(Named::New(hash))
    }

    /// The background picture fetched from `url`, as another site's when
    /// `foreign`, or decoded from it, a `data:` one, wanted if it is new;
    /// none past the URL allowance, or a URL past `MAX_URL`, or a `data:`
    /// one past `MAX_DATA_URL`. Each URL of its length compared is taken
    /// from `work`, refused `Limit` once it is spent.
    fn backdrop_of(
        &mut self,
        url: &str,
        foreign: bool,
        work: &mut usize,
    ) -> Result<Option<usize>, BudgetError> {
        if !spend(work, url.len().saturating_add(URL_READ)) {
            return Err(BudgetError::Limit);
        }
        let hash = url_key(Some(u16::from(foreign)), url);
        for &(_, at) in matching(&self.resolved, hash, |pair| pair.0) {
            if !spend(work, 1) {
                return Err(BudgetError::Limit);
            }
            let b = self.backdrops.get(at).ok_or(BudgetError::Limit)?;
            if b.foreign != foreign || b.url.len() != url.len() {
                continue;
            }
            if !spend(work, url.len()) {
                return Err(BudgetError::Limit);
            }
            if b.url.as_str() == url {
                return Ok(Some(at));
            }
        }
        let most = match is_data(url) {
            true => MAX_DATA_URL,
            false => crate::address::MAX_URL,
        };
        let left = MAX_BACKGROUND_BYTES.saturating_sub(self.url_bytes);
        if url.len() > most.min(left) {
            self.over = self.over.saturating_add(1);
            return Ok(None);
        }
        td_alloc::BudgetVec::try_reserve(&mut self.backdrops, 1)?;
        td_alloc::BudgetVec::try_reserve(&mut self.resolved, 1)?;
        let at = self.backdrops.len();
        let bytes = url.len();
        let url = BudgetString::copy(&self.term, url)?;
        self.inbox.add_background()?;
        self.backdrops
            .push_within_capacity(Backdrop {
                near: true,
                url,
                foreign,
                state: State::Wanted,
            })
            .map_err(|_| BudgetError::Limit)?;
        self.resolved
            .push_within_capacity((hash, at))
            .map_err(|_| BudgetError::Limit)?;
        self.url_bytes += bytes;
        index_last(&mut self.resolved, |pair| pair.0);
        Ok(Some(at))
    }

    /// Whether any is still to be asked for, or a replacement.
    pub fn wanted(&self) -> bool {
        self.entries.iter().any(Entry::drawing_wanted)
            || self
                .backdrops
                .get(self.backdrop_next..)
                .is_some_and(|rest| rest.iter().any(|b| matches!(b.state, State::Wanted)))
            || self
                .entries
                .get(self.next..)
                .is_some_and(|rest| rest.iter().any(|e| matches!(e.state, State::Wanted)))
            || self.choices.get(self.next..).is_some_and(|rest| {
                rest.iter()
                    .any(|choice| choice.wanted().is_some() || choice.lower)
            })
    }

    /// Whether picture `at`, or its replacement, is asked for.
    fn asked_at(&self, at: usize) -> bool {
        self.entries
            .get(at)
            .is_some_and(|entry| matches!(entry.state, State::Asked))
            || self.choices.get(at).is_some_and(|choice| choice.asked)
    }

    /// Whether a `data:` picture is on the lane or being decoded.
    fn data_out(&self) -> bool {
        self.data_at.is_some_and(|at| self.asked_at(at))
    }

    /// A `data:` picture handed to the render thread to decode, taking no
    /// slot; false when the lane is full, to be handed again.
    fn data(&mut self, asker: &Asker<'_>, at: usize, chosen: Chosen, replacing: bool) -> bool {
        if !self.inbox.rearm(at) {
            self.refuse_ask(at, replacing, Why::Failed);
            return true;
        }
        // Its answer owed last, once nothing can fail before it is posted.
        let data = (|| {
            let tree = asker.tree.try_clone()?;
            let term = self.term.try_clone()?;
            let inbox = self.inbox.try_clone()?;
            Ok::<_, BudgetError>(Data {
                owed: Owed {
                    pending: None,
                    at,
                    inbox,
                    armed: true,
                },
                source: DataSource::Candidate { tree, chosen },
                scale: self.environment.resolution_dppx,
                term,
            })
        })();
        let Ok(data) = data else {
            self.refuse_ask(at, replacing, Why::Room);
            return true;
        };
        match asker.renderer.post(Lane::Picture(data)) {
            Ok(()) => {
                self.asked(at, replacing);
                self.data_at = Some(at);
                true
            }
            Err(Lane::Picture(data)) => {
                data.owed.disarm();
                false
            }
            Err(_) => false,
        }
    }

    /// Whether a batch of drawings is on the lane or being painted: its
    /// last is not yet answered and taken.
    fn drawings_out(&self) -> bool {
        self.drawings_at.is_some_and(|at| self.asked_at(at))
    }

    /// The drawings wanted from `from` on handed to the render thread as
    /// one batch, painted one after another, taking no slot, each in its
    /// box's color in `laid`; one with no box refused `Skipped`. Their
    /// states are set where they stand, `next` left for the images. Left
    /// wanted when the lane is full, to be handed again.
    fn drawings(&mut self, asker: &Asker<'_>, laid: &Laid, from: usize) {
        let wanted = Entry::drawing_wanted;
        let Some((job, last)) = self.batch(asker.tree, laid, from) else {
            return;
        };
        match asker.renderer.post(Lane::Drawings(job)) {
            Ok(()) => {
                for at in from..=last {
                    let batched = self.entries.get_mut(at).filter(|entry| wanted(entry));
                    if let Some(entry) = batched {
                        entry.state = State::Asked;
                    }
                }
                self.drawings_at = Some(last);
            }
            Err(Lane::Drawings(job)) => {
                for drawn in job.each {
                    drawn.owed.disarm();
                }
            }
            Err(_) => {}
        }
    }

    /// The batch of the drawings wanted from `from` on, of `tree` laid in
    /// `laid`, and the last of them; none when none is, or when the batch,
    /// or its index of their boxes, is short of room, `from` then refused
    /// for it.
    fn batch(
        &mut self,
        tree: &BudgetShared<Tree>,
        laid: &Laid,
        from: usize,
    ) -> Option<(Drawings, usize)> {
        let wanted = Entry::drawing_wanted;
        let count = self
            .entries
            .get(from..)
            .map_or(0, |rest| rest.iter().filter(|entry| wanted(entry)).count());
        let job = (|| {
            Ok::<_, BudgetError>(Drawings {
                tree: tree.try_clone()?,
                each: td_alloc::BudgetVec::with_capacity(&self.term, count)?,
                scale: laid.want.density(),
                term: self.term.try_clone()?,
            })
        })();
        let Ok(mut job) = job else {
            if let Some(entry) = self.entries.get_mut(from) {
                entry.state = State::Refused(Why::Room);
            }
            return None;
        };
        // Each painted first at the box its layout gives it, so its own
        // media queries and its viewport are that box's; its index short
        // of room refuses the batch as the batch's own would.
        let Ok(boxes) = laid_boxes(laid, &self.entries, &self.term) else {
            if let Some(entry) = self.entries.get_mut(from) {
                entry.state = State::Refused(Why::Room);
            }
            return None;
        };
        let mut last = None;
        for at in from..self.entries.len() {
            let Some(entry) = self.entries.get_mut(at).filter(|entry| wanted(entry)) else {
                continue;
            };
            // A box with no area is one too: td-picture paints it as a
            // clear pixel and gives its intrinsic size, no more. One with
            // one zero side, a width alone before its ratio came, it
            // paints at the box that ratio gives, and answers with it.
            let object = boxes.get(at).copied().flatten();
            let viewport = object.map(|(width, height)| (width as f32, height as f32));
            let Some(color) = laid.color(entry.node) else {
                entry.state = State::Refused(Why::Skipped);
                continue;
            };
            let Ok(style) = DrawingStyle::new(laid, entry.node, color) else {
                entry.state = State::Refused(Why::Room);
                continue;
            };
            let Ok(inbox) = self.inbox.try_clone() else {
                entry.state = State::Refused(Why::Room);
                continue;
            };
            if !self.inbox.rearm(at) {
                entry.state = State::Refused(Why::Failed);
                continue;
            }
            entry.look = Some(Look {
                variables: laid.drawing_revision(entry.node),
                color,
                scale: laid.want.density(),
                viewport,
            });
            let drawn = Drawn {
                owed: Owed {
                    pending: None,
                    at,
                    inbox,
                    armed: true,
                },
                node: entry.node,
                style,
                object,
            };
            if let Err(drawn) = job.each.push_within_capacity(drawn) {
                drawn.owed.disarm();
                continue;
            }
            last = Some(at);
        }
        Some((job, last?))
    }

    fn mark(&mut self, at: usize, state: State) {
        if let Some(entry) = self.entries.get_mut(at) {
            entry.state = state;
        }
        self.next = self.next.max(at + 1);
    }

    fn refuse(&mut self, at: usize, why: Why) {
        self.mark(at, State::Refused(why));
        if let Some(entry) = self.entries.get_mut(at) {
            entry.finish_request(false);
        }
    }

    /// Picture `at`, or its replacement, asked for; `data_at` is a
    /// `data:` ask's alone, and `data` sets it after.
    fn asked(&mut self, at: usize, replacing: bool) {
        if let Some(entry) = self.entries.get_mut(at) {
            entry.event = None;
        }
        if self.data_at == Some(at) {
            self.data_at = None;
        }
        match self.choices.get_mut(at).filter(|_| replacing) {
            Some(choice) => {
                choice.asked = true;
                self.next = self.next.max(at + 1);
            }
            None => self.mark(at, State::Asked),
        }
    }

    /// Picture `at` refused before it is asked for; a replacement so is
    /// let go, the picture shown kept. Nothing was learned of the
    /// candidate, so nothing falls: one refused here for room is asked
    /// again by a choice worth it once there is room.
    fn refuse_ask(&mut self, at: usize, replacing: bool, why: Why) {
        match self.choices.get_mut(at).filter(|_| replacing) {
            Some(choice) => {
                choice.next = None;
                if let Some(entry) = self.entries.get_mut(at) {
                    entry.finish(false);
                }
                choice.then = None;
                self.next = self.next.max(at + 1);
            }
            None => self.refuse(at, why),
        }
    }

    /// Picture `at`, shown, its replacement refused by td's own bounds:
    /// the one below the ceiling in the environment the pictures were
    /// chosen in, if worth asking over the picture shown, is its
    /// replacement.
    fn lower(&mut self, tree: &Tree, at: usize, img: NodeId) {
        let Some(choice) = self.choices.get_mut(at) else {
            return;
        };
        if !std::mem::take(&mut choice.lower) {
            return;
        }
        let (Some(ceiling), Some(is)) = (choice.ceiling, choice.is) else {
            return;
        };
        let mut walk = tree.source_walk();
        let (env, term) = (&self.environment, &self.term);
        let below = sources::select_below(tree, &mut walk, img, env, term, source_type, ceiling);
        choice.next = below
            .ok()
            .flatten()
            .filter(|&below| worth(tree, img, is, below, env, term));
        if choice.next.is_none() {
            if let Some(entry) = self.entries.get_mut(at) {
                entry.finish(false);
            }
        }
    }

    /// Picture `at`, wanted: when it fell below a candidate refused, the
    /// one below it in the environment the pictures were chosen in
    /// (`sources::select_below`) is its choice; false, it refused for
    /// what it fell from, when there is none or td-css was refused memory
    /// to choose it.
    fn fall_below(&mut self, tree: &Tree, at: usize, img: NodeId) -> bool {
        let Some(choice) = self.choices.get_mut(at) else {
            return true;
        };
        let (Some(why), Some(ceiling)) = (choice.fall.take(), choice.ceiling) else {
            return true;
        };
        let mut walk = tree.source_walk();
        let below = sources::select_below(
            tree,
            &mut walk,
            img,
            &self.environment,
            &self.term,
            source_type,
            ceiling,
        );
        match below {
            Ok(Some(below)) => {
                if self
                    .entries
                    .get_mut(at)
                    .and_then(|e| e.size.take())
                    .is_some()
                {
                    self.came = self.came.saturating_add(1);
                }
                choice.is = Some(below);
                true
            }
            Ok(None) | Err(_) => {
                self.refuse(at, why);
                false
            }
        }
    }

    /// Whether pictures have come since the last settle and the last
    /// relayout came at least `PICTURE_SETTLE` before `now`: the render
    /// thread is left that long between them, however long each takes.
    ///
    /// While a painting again is out it waits for it, up to
    /// `REPAINT_BATCH` from the first painting again come since the last
    /// settle (else the last relayout), so pictures painted again one
    /// after another are laid together.
    pub fn due(&self, now: u64) -> bool {
        let since = |at: u64| now.saturating_sub(at);
        self.came > self.settled
            && self.laid_at.is_none_or(|at| since(at) >= PICTURE_SETTLE)
            && (self.repaint_at.is_none()
                || self.inbox.gone.load(Ordering::SeqCst)
                || self
                    .batch_from
                    .or(self.laid_at)
                    .is_none_or(|at| since(at) >= REPAINT_BATCH))
    }

    /// Those come so far laid by the next relayout: a replacement come
    /// takes its picture's place, the one it replaces handed to
    /// `let_go`, and a choice made again while it was out is wanted. A
    /// painting again for a box other than the one `laid`, the layout
    /// shown, lays its picture in is handed to `let_go` instead, so one
    /// laid is drawn with no copy, and the box it is laid in is asked for.
    ///
    /// Those replaced go to `let_go` together, one `Dropped::Inlines`, so
    /// a page's worth takes one place in the render thread's lane; each
    /// alone only if the term refuses their list.
    pub fn settle(&mut self, laid: Option<&Laid>, mut let_go: impl FnMut(Dropped)) {
        self.window.changed();
        self.settled = self.came;
        self.batch_from = None;
        let replaced = self
            .choices
            .iter()
            .filter(|choice| choice.arrived.is_some())
            .count()
            + self
                .agains
                .iter()
                .filter(|again| again.arrived.is_some())
                .count();
        let mut all = match replaced {
            0 => None,
            _ => td_alloc::BudgetVec::with_capacity(&self.term, replaced).ok(),
        };
        // Those replaced go together, each alone only past the list.
        fn gone(
            inline: BudgetShared<Inline>,
            all: &mut Option<BudgetVec<BudgetShared<Inline>>>,
            let_go: &mut impl FnMut(Dropped),
        ) {
            let alone = match all.as_mut() {
                Some(all) => all.push_within_capacity(inline).err(),
                None => Some(inline),
            };
            if let Some(inline) = alone {
                let_go(Dropped::Inline(inline));
            }
        }
        // A picture painted again takes its place, the same picture at
        // its box; a replacement come in the same settle takes it after.
        for (entry, again) in self.entries.iter_mut().zip(self.agains.iter_mut()) {
            if matches!(entry.state, State::Shown { .. }) {
                entry.size = None;
            }
            let Some((inline, came)) = again.arrived.take() else {
                continue;
            };
            // A drawing's painting is for the box and look the layout
            // gives it, and none once it has neither, hidden meanwhile.
            let left = laid.is_some_and(|laid| match entry.drawing {
                true => {
                    laid.laid_box(entry.node) != inline.painted_for()
                        || look_of(laid, entry.node) != again.look
                }
                false => laid
                    .laid_box(entry.node)
                    .is_some_and(|laid| inline.painted_for() != Some(laid)),
            });
            if left {
                // Its box is asked for again, should the page come back
                // to it.
                let painted = inline.painted_for().map(|laid| (laid, again.look));
                if again.done == painted {
                    again.done = None;
                }
                gone(inline, &mut all, &mut let_go);
                continue;
            }
            match &mut entry.state {
                State::Shown {
                    inline: shown,
                    came: was,
                } => {
                    *was = came;
                    entry.look = again.look;
                    let old = std::mem::replace(shown, inline);
                    gone(old, &mut all, &mut let_go);
                }
                _ => gone(inline, &mut all, &mut let_go),
            }
        }
        let mut lowest = self.next;
        let pairs = self.entries.iter_mut().zip(self.choices.iter_mut());
        for (at, (entry, choice)) in pairs.enumerate() {
            let Some((inline, came)) = choice.arrived.take() else {
                continue;
            };
            // Another picture: its painting again starts anew.
            if let Some(again) = self.agains.get_mut(at) {
                *again = Again::default();
            }
            let old = std::mem::replace(&mut entry.state, State::Shown { inline, came });
            if let State::Shown { inline, .. } = old {
                gone(inline, &mut all, &mut let_go);
            }
            choice.is = choice.next.take();
            choice.next = choice.then.take();
            choice.instead = None;
            if choice.next.is_some() {
                lowest = lowest.min(at);
            }
        }
        if let Some(all) = all.filter(|all| !all.as_slice().is_empty()) {
            let_go(Dropped::Inlines(all));
        }
        self.next = lowest;
    }

    /// Its SVG pictures painted again at the boxes `with.laid` lays them
    /// in, one at a time, once that layout has been shown
    /// `REPAINT_SETTLE` (none running, the window's to see): the first,
    /// in tree order, whose box's pixels (over `copy_factor` past td-ui's
    /// bounds) are more than a pixel from its own on a side, that keeps
    /// its body or is a `data:` one, and was not painted or refused for
    /// that box already. `PAGE_REPAINT_WORK` is given again for each
    /// width, height and scale it is laid at. Whether one is wanted is
    /// kept for `busy`, so the window polls until it is posted.
    pub fn repaint(&mut self, with: &Repainter<'_>, now: u64) {
        self.repaint_wanted = false;
        if self.repaint_at.is_some() || self.inbox.stopped() {
            return;
        }
        // Run with no relayout running or owed: with all come laid, the
        // last relayout let their old pixels go, or was refused, and a
        // picture asked again then is refused with nothing freed, for good.
        if self.came == self.settled {
            self.end_room_wait();
        }
        if self.room_wait {
            return;
        }
        let want = with.laid.want;
        let size = (want.width, want.height, want.density());
        if self.sized.is_none_or(|(was, _)| was != size) {
            self.sized = Some((size, now));
            #[cfg(not(test))]
            let work = PAGE_REPAINT_WORK;
            #[cfg(test)]
            let work = self.repaint_work;
            self.inbox.repaint.store(work, Ordering::SeqCst);
            #[cfg(not(test))]
            let bytes = PAGE_SVG_READ;
            #[cfg(test)]
            let bytes = self.reread_bytes;
            self.inbox.reread.store(bytes, Ordering::SeqCst);
            #[cfg(not(test))]
            let rework = PAGE_SVG_WORK;
            #[cfg(test)]
            let rework = self.rework;
            self.inbox.svg_rework.store(rework, Ordering::SeqCst);
            for again in self.agains.iter_mut().filter(|again| again.for_work) {
                again.done = None;
                again.for_work = false;
            }
        }
        let Some(next) = self.repaint_next(with.laid) else {
            return;
        };
        if self
            .sized
            .is_some_and(|(_, at)| now.saturating_sub(at) < REPAINT_SETTLE)
        {
            self.repaint_wanted = true;
            return;
        }
        // The next is looked for by the next `repaint` whatever this one
        // comes to.
        self.repaint_wanted = true;
        let left = self.inbox.repaint.load(Ordering::SeqCst);
        let worked = left >= next.least_work()
            && self.rereadable(&self.inbox.reread, &self.inbox.svg_rework, next.at);
        let job = worked
            .then(|| self.repaint_job(with.laid, with.tree, &next))
            .flatten();
        let Some(job) = job else {
            // Its work or reading spent, or no room to ask: not asked for
            // this box again, unless its work and reading are given again.
            if let Some(again) = self.agains.get_mut(next.at) {
                again.done = Some((next.laid, next.look));
                again.for_work = !worked;
            }
            return;
        };
        match with.renderer.post(Lane::Repaint(job)) {
            Ok(()) => {
                self.repaint_at = Some(next.at);
                self.posted_settled = self.settled;
                self.repaint_wanted = false;
            }
            Err(Lane::Repaint(job)) => job.owed.disarm(),
            Err(_) => {}
        }
    }

    /// Whether reading picture `at`'s SVG again, as much as its kept body
    /// (a `data:` one's is not known), fits what is left in `bytes` and
    /// `work`.
    fn rereadable(&self, bytes: &AtomicU64, work: &AtomicU64, at: usize) -> bool {
        let body = match self.entries.get(at).map(|e| &e.state) {
            Some(State::Shown { inline, .. }) => inline.source().map_or(0, |body| body.len()),
            _ => 0,
        };
        work.load(Ordering::SeqCst) > 0
            && u64::try_from(body).is_ok_and(|body| body <= bytes.load(Ordering::SeqCst))
    }

    /// The job painting `next` again.
    fn repaint_job(&self, laid: &Laid, tree: &BudgetShared<Tree>, next: &Next) -> Option<Repaint> {
        let Some(State::Shown { inline, came }) = self.entries.get(next.at).map(|e| &e.state)
        else {
            return None;
        };
        let entry = self.entries.get(next.at)?;
        let source = match inline.source() {
            Some(body) => Source::Body(body.try_clone().ok()?),
            None if entry.drawing => Source::Drawing(
                tree.try_clone().ok()?,
                entry.node,
                DrawingStyle::new(laid, entry.node, next.look?.color).ok()?,
            ),
            None => {
                let chosen = self.chosen(next.at)?;
                Source::Data(tree.try_clone().ok()?, chosen)
            }
        };
        let term = self.term.try_clone().ok()?;
        let inbox = self.inbox.try_clone().ok()?;
        let scale = laid.want.density();
        let (width, height) = next.laid;
        // A drawing reads the very CSS size its look holds, not one its
        // device pixels round to.
        let object = match next.look.and_then(|look| look.viewport) {
            Some((width, height)) if entry.drawing => (f64::from(width), f64::from(height)),
            _ => (width as f64 / scale, height as f64 / scale),
        };
        Some(Repaint {
            owed: Reowed {
                inbox,
                at: next.at,
                came: *came,
                laid: next.laid,
                look: next.look,
                armed: true,
            },
            source,
            object,
            scale: scale / next.factor as f64,
            pixels: next.target,
            least: next.least,
            density: inline.density(),
            term,
        })
    }

    /// Those refused for room beside others come asked again.
    fn end_room_wait(&mut self) {
        self.room_wait = false;
        for again in self.agains.iter_mut() {
            again.after_settle = false;
        }
    }

    /// The first picture to paint again for `laid`.
    fn repaint_next(&self, laid: &Laid) -> Option<Next> {
        for (at, (entry, again)) in self.entries.iter().zip(self.agains.iter()).enumerate() {
            let State::Shown { inline, came } = &entry.state else {
                continue;
            };
            let replacing = self
                .choices
                .get(at)
                .is_some_and(|choice| choice.asked || choice.arrived.is_some());
            let waits = again.arrived.is_some() || again.after_settle;
            if *came > self.settled || waits || replacing || !inline.is_painted() {
                continue;
            }
            // Clear at any box, it has nothing to paint again for one.
            if inline.blank() == Some(td_page::inline::Blank::Empty) {
                continue;
            }
            let data = inline.source().is_none();
            if data
                && !entry.drawing
                && !self
                    .chosen(at)
                    .is_some_and(|chosen| self.is_data_candidate(laid, chosen))
            {
                continue;
            }
            // A box whose copy was refused too, or one measured only,
            // its clear pixel no detail: painted for it, it is drawn with
            // none, and at any halving sharper than its placeholder.
            let refused = laid.refused(entry.node) || laid.measured(entry.node);
            let Some(box_) = laid.laid_box(entry.node) else {
                continue;
            };
            // A drawing is painted again for its box's color, the scale
            // and its exact CSS size as well as its device pixels: one
            // across a breakpoint or a change of scale may change any,
            // and pixels within one of its box's are near only for the
            // viewport it was read at.
            let look = match entry.drawing {
                true => match look_of(laid, entry.node) {
                    Some(look) => Some(look),
                    None => continue,
                },
                false => None,
            };
            if again.done == Some((box_, look)) {
                continue;
            }
            let relooked = entry.look != look;
            let factor = td_page::page::copy_factor(box_.0, box_.1, &self.term);
            let target = (box_.0.div_ceil(factor), box_.1.div_ceil(factor));
            let picture = inline.picture();
            let near =
                target.0.abs_diff(picture.width) <= 1 && target.1.abs_diff(picture.height) <= 1;
            if near && !refused && !relooked {
                continue;
            }
            let least = if refused {
                td_picture::LEAST_SHARE
            } else {
                repaint_least((picture.width, picture.height), target)
            };
            return Some(Next {
                at,
                laid: box_,
                look,
                factor,
                target,
                least,
            });
        }
        None
    }

    /// Whether `chosen` is a `data:` URL in `laid`'s tree.
    fn is_data_candidate(&self, laid: &Laid, chosen: Chosen) -> bool {
        laid.tree().candidate(chosen).is_some_and(is_data)
    }

    /// A picture painted again, or refused, taken from the inbox at
    /// `now`: one for the picture still shown kept to replace it at the
    /// next settle, counted as come; one for a picture since replaced
    /// handed to `let_go`. Its box is not asked for again, but once more
    /// for one painted lower for its room, which its old pixels and their
    /// copy, let go by then, may have held; and, once its work is given
    /// again, for one refused for its work. Whether one was taken.
    pub fn repainted(&mut self, now: u64, mut let_go: impl FnMut(Dropped)) -> bool {
        let taken = self
            .inbox
            .repainted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(Repainted {
            at,
            came,
            laid,
            look,
            inline,
            short,
            work,
        }) = taken
        else {
            return false;
        };
        self.window.changed();
        self.repaint_at = None;
        // The next is looked for by the next `repaint`.
        self.repaint_wanted = true;
        let shown = self.entries.get(at).is_some_and(
            |entry| matches!(entry.state, State::Shown { came: now, .. } if now == came),
        );
        let again = self.agains.get_mut(at).filter(|_| shown);
        let laid = (laid, look);
        match (again, inline) {
            (Some(again), Some(inline)) => {
                let reask = short && again.reasked != Some(laid);
                again.done = (!reask).then_some(laid);
                again.for_work = false;
                if reask {
                    again.reasked = Some(laid);
                }
                self.came = self.came.saturating_add(1);
                again.arrived = Some((inline, self.came));
                again.look = look;
                self.batch_from.get_or_insert(now);
            }
            (Some(again), None) => {
                // Refused for its room beside those come, held with their
                // old pixels and copies until a settle lays them, or laid
                // while it was out: asked again once that settle's
                // relayout lets them go, and none posted meanwhile. Each
                // time one more is laid, so this ends.
                let freed = self.came > self.settled || self.settled > self.posted_settled;
                let reask = short && freed;
                again.done = (!reask).then_some(laid);
                again.for_work = work;
                again.after_settle = reask;
                self.room_wait |= reask;
            }
            (None, inline) => {
                if let Some(inline) = inline {
                    let_go(Dropped::Inline(inline));
                }
            }
        }
        true
    }

    /// A relayout of the page came at `now`.
    pub fn laid(&mut self, now: u64) {
        self.laid_at = Some(now);
    }

    /// `laid` shown: whether a picture of it is to be painted again, for
    /// `busy`, so the window polls until `repaint` posts it.
    ///
    /// Laid at a new width, height or scale, one refused for want of work
    /// is to be asked again once `repaint` gives the work again.
    pub fn looked(&mut self, laid: &Laid) {
        self.window
            .laid(self.needs_viewport() || self.term.used() > self.term.limit() / 2);
        // A drawing skipped for want of a box, as a media rule hid it, is
        // wanted again once this layout gives it one; stopped, if Escape
        // stopped the pictures meanwhile, its inbox closed to it.
        let gone = self.inbox.stopped();
        for entry in self.entries.iter_mut() {
            let skipped = matches!(entry.state, State::Refused(Why::Skipped));
            if entry.drawing && skipped && laid.color(entry.node).is_some() {
                entry.state = match gone {
                    true => State::Refused(Why::Stopped),
                    false => State::Wanted,
                };
            }
        }
        // Laying all come, it let their old pixels and copies go: those
        // refused for room meanwhile are asked again.
        if self.came == self.settled {
            self.end_room_wait();
        }
        let want = laid.want;
        let resized = self
            .sized
            .is_none_or(|(was, _)| was != (want.width, want.height, want.density()));
        let refused = resized && self.agains.iter().any(|again| again.for_work);
        self.repaint_wanted =
            self.repaint_at.is_none() && !gone && (refused || self.repaint_next(laid).is_some());
    }

    /// How many have come by the last settle: what a layout is made for.
    pub fn settled(&self) -> u32 {
        self.settled
    }

    /// The pictures a relayout for `env` lays: those come by the last
    /// settle, by node, in `memory`, a `srcset` candidate at its density
    /// in `env` (`sources::density_in`), `tree` the page's.
    pub fn set(&self, tree: &Tree, env: &Environment, memory: &Budget) -> Result<Set, BudgetError> {
        let mut shown = BudgetVec::new(memory)?;
        let mut sizes = BudgetVec::new(memory)?;
        for (at, entry) in self.entries.iter().enumerate() {
            let density = || {
                self.choices
                    .get(at)
                    .and_then(|choice| choice.is)
                    .filter(|is| is.attribute == Attribute::Srcset)
                    .map(|is| sources::density_in(tree, entry.node, is, env, &self.term))
            };
            if let State::Shown { inline, came } = &entry.state {
                if *came <= self.settled {
                    let laid = Shown::new(entry.node, inline.try_clone()?);
                    shown.try_push(match density() {
                        Some(density) => laid.at(density),
                        None => laid,
                    })?;
                    continue;
                }
            }
            if let Some(size) = entry.size {
                sizes.try_push((entry.node, density().map_or(size, |d| size.at(d))))?;
            }
        }
        // Each way the styles name a background picture come by then.
        let mut backdrops = BudgetVec::new(memory)?;
        for key in self.keys.iter() {
            let backdrop = key.at.and_then(|at| self.backdrops.get(at));
            if let Some(State::Shown { inline, came }) = backdrop.map(|b| &b.state) {
                if *came <= self.settled {
                    backdrops.try_push(Laying::new(
                        key.sheet,
                        BudgetString::copy(memory, key.text.as_str())?,
                        inline.try_clone()?,
                    ))?;
                }
            }
        }
        Ok(Set::new(shown, &self.term, self.work)?
            .with_sizes(sizes)
            .with_backdrops(backdrops))
    }

    /// Whether a picture, or a replacement, is still to be asked for or
    /// to come.
    pub fn out(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.state, State::Wanted | State::Asked))
            || self.choices.iter().any(Choice::out)
            || self
                .backdrops
                .iter()
                .any(|b| matches!(b.state, State::Wanted | State::Asked))
    }

    /// Whether the window has pictures to ask for, take or lay, or to
    /// paint again: none once its inbox is closed, a painting again out
    /// then let go where it is put.
    pub fn busy(&self) -> bool {
        let again = (self.repaint_at.is_some() || self.repaint_wanted)
            && !self.inbox.gone.load(Ordering::SeqCst);
        self.out()
            || self.came > self.settled
            || again
            || (self.window.scan && !self.inbox.stopped())
    }

    /// `Escape`: those not come are let go, their fetches asking no
    /// further hop and what they answer let go where it is put; those
    /// come, taken under the same lock, are kept, so none is let go
    /// here. Whether any was still out.
    pub fn stop(&mut self) -> bool {
        if !self.out() {
            return false;
        }
        self.discard_events();
        self.window.cancel();
        let mut places = self
            .inbox
            .places
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.inbox.gone.store(true, Ordering::SeqCst);
        self.close_pending(false);
        take_into(
            &mut places,
            &mut self.entries,
            &mut self.choices,
            &mut self.came,
            &mut self.next,
        );
        take_backdrops(
            places.get_mut(self.inbox.inline..).unwrap_or_default(),
            &mut self.backdrops,
            &mut self.came,
            self.inbox.icon_origin.is_some(),
            self.icon_pending.as_deref(),
        );
        drop(places);
        let mut any = false;
        let states = self.entries.iter_mut().map(|entry| &mut entry.state);
        let backdrops = self.backdrops.iter_mut().map(|b| &mut b.state);
        for state in states.chain(backdrops) {
            if matches!(state, State::Wanted | State::Asked) {
                *state = State::Refused(Why::Stopped);
                any = true;
            }
        }
        // A replacement not come is let go; the picture shown stays.
        for choice in self.choices.iter_mut() {
            if choice.out() {
                choice.next = None;
                choice.asked = false;
                any = true;
            }
            // Nothing chosen below one refused: stopped.
            choice.then = None;
            choice.lower = false;
        }
        any
    }

    /// The page let go: its fetches ask no further hop and what they
    /// answer is let go where it is put. What has come stays until the
    /// pictures are dropped, on the render thread.
    pub fn leave(&self) {
        self.close_pending(false);
        self.inbox.close();
    }

    /// What the status row says of them. A picture settled is shown
    /// unless the layout shown did not draw it (`drawn` false): its box's
    /// copy was refused. One with no box, `display: none`, counts as
    /// shown, a drawing refused for having none too. `opens` says whether a
    /// click on a node opens its picture alone, and of none, on an unlinked
    /// `img` past the bookkeeping allowance, which has no entry here.
    pub fn count(
        &self,
        drawn: impl Fn(NodeId) -> bool,
        opens: impl Fn(Option<NodeId>) -> bool,
    ) -> Count {
        let Past {
            drawings,
            linked,
            images,
        } = self.past;
        // A drawing past the bound is only not shown, as one refused.
        let large = [linked, images, self.over, self.unkept]
            .iter()
            .fold(0usize, |all, n| all.saturating_add(*n));
        let past = large.saturating_add(drawings);
        let mut count = Count {
            of: self.entries.len().saturating_add(past),
            not: past,
            large,
            alone: if opens(None) { images } else { 0 },
            ..Count::default()
        };
        for entry in self.entries.iter() {
            let mut large = false;
            match &entry.state {
                State::Shown { came, .. } if *came <= self.settled => {
                    if drawn(entry.node) {
                        count.shown += 1;
                    } else {
                        count.not += 1;
                        large = true;
                    }
                }
                State::Shown { .. } | State::Wanted | State::Asked => count.out = true,
                // A drawing with no box, as a sprite sheet is, shows
                // nothing to miss: shown, as a picture with none is.
                State::Refused(Why::Skipped) if entry.drawing => count.shown += 1,
                State::Refused(Why::Away) if entry.near.is_none() => count.shown += 1,
                State::Refused(why) => {
                    count.not += 1;
                    count.stopped |= *why == Why::Stopped;
                    large = matches!(why, Why::Room | Why::Large);
                }
            }
            if large && !entry.drawing {
                count.large += 1;
                count.alone += usize::from(opens(Some(entry.node)));
            }
        }
        // Background pictures count as pictures: shown once laid, which
        // the layout's copies bound as an inline picture's.
        let skip = usize::from(self.inbox.icon_origin.is_some());
        count.of = count
            .of
            .saturating_add(self.backdrops.len().saturating_sub(skip));
        for backdrop in self.backdrops.iter().skip(skip) {
            match &backdrop.state {
                State::Shown { came, .. } if *came <= self.settled => count.shown += 1,
                State::Shown { .. } | State::Wanted | State::Asked => count.out = true,
                State::Refused(why) => {
                    count.not += 1;
                    count.stopped |= *why == Why::Stopped;
                    count.large += usize::from(matches!(why, Why::Room | Why::Large));
                }
            }
        }
        count
    }

    /// Why picture `at` of the tree's list is not shown, if it is not.
    #[cfg(test)]
    pub fn refused(&self, at: usize) -> Option<Why> {
        match self.entries.get(at)?.state {
            State::Refused(why) => Some(why),
            _ => None,
        }
    }

    /// The pictures term.
    #[cfg(test)]
    pub fn term(&self) -> &Budget {
        &self.term
    }

    /// The pixels picture `at` shows, if it is shown.
    #[cfg(test)]
    pub fn shown_pixels(&self, at: usize) -> Option<(usize, usize)> {
        match &self.entries.get(at)?.state {
            State::Shown { inline, .. } => Some((inline.picture().width, inline.picture().height)),
            _ => None,
        }
    }

    /// Whether a painting again is out.
    #[cfg(test)]
    pub fn repainting(&self) -> bool {
        self.repaint_at.is_some()
    }

    /// How many paintings again have begun.
    #[cfg(test)]
    pub fn repaints(&self) -> usize {
        self.inbox.repaints.load(Ordering::SeqCst)
    }

    /// How many batches of drawings have been painted.
    #[cfg(test)]
    pub fn batches(&self) -> usize {
        self.inbox.batches.load(Ordering::SeqCst)
    }

    /// The job `repaint` would post for `laid`: its object, scale and
    /// least; the job let go unanswered.
    #[cfg(test)]
    pub fn next_repaint(
        &self,
        laid: &Laid,
        tree: &BudgetShared<Tree>,
    ) -> Option<((f64, f64), f64, f64)> {
        let next = self.repaint_next(laid)?;
        let job = self.repaint_job(laid, tree, &next)?;
        let got = (job.object, job.scale, job.least);
        job.owed.disarm();
        Some(got)
    }

    /// What is left of the page's paint work and of its repaint work.
    #[cfg(test)]
    pub fn paint_left(&self) -> (u64, u64) {
        (
            self.inbox.paint.load(Ordering::SeqCst),
            self.inbox.repaint.load(Ordering::SeqCst),
        )
    }

    /// What the page has left of `PAGE_SVG_READ` and `PAGE_SVG_WORK` for
    /// its first paintings.
    #[cfg(test)]
    pub fn reading_left(&self) -> (u64, u64) {
        (
            self.inbox.read.load(Ordering::SeqCst),
            self.inbox.svg_work.load(Ordering::SeqCst),
        )
    }

    /// `PAGE_SVG_READ` given as `bytes` for painting again, now and from
    /// now on.
    #[cfg(test)]
    pub fn give_reread(&mut self, bytes: u64) {
        self.reread_bytes = bytes;
        self.inbox.reread.store(bytes, Ordering::SeqCst);
    }

    /// `PAGE_PAINT_WORK` left as `work` for its first paintings.
    #[cfg(test)]
    pub fn give_paint(&self, work: u64) {
        self.inbox.paint.store(work, Ordering::SeqCst);
    }

    /// The page's reading for its first paintings spent.
    #[cfg(test)]
    pub fn spend_reading(&self) {
        self.inbox.read.store(0, Ordering::SeqCst);
        self.inbox.svg_work.store(0, Ordering::SeqCst);
    }

    /// The page's repaint work and reading spent, as many paintings again
    /// would.
    #[cfg(test)]
    pub fn spend_repaint(&self) {
        self.inbox.repaint.store(0, Ordering::SeqCst);
        self.inbox.reread.store(0, Ordering::SeqCst);
        self.inbox.svg_rework.store(0, Ordering::SeqCst);
    }

    /// `PAGE_REPAINT_WORK` given as `work` from its next giving.
    #[cfg(test)]
    pub fn refill_with(&mut self, work: u64) {
        self.repaint_work = work;
    }

    /// `PAGE_REPAINT_WORK` given as `work`, now and from now on.
    #[cfg(test)]
    pub fn give_repaint(&mut self, work: u64) {
        self.repaint_work = work;
        self.inbox.repaint.store(work, Ordering::SeqCst);
    }

    /// `PAGE_SVG_WORK` given as `work` for painting again, now and from
    /// now on.
    #[cfg(test)]
    pub fn give_rework(&mut self, work: u64) {
        self.rework = work;
        self.inbox.svg_rework.store(work, Ordering::SeqCst);
    }

    /// The page's td-svg work for its first paintings set to `work`,
    /// returning what it had: as a decode under way once held it.
    #[cfg(test)]
    pub fn set_svg_work(&self, work: u64) -> u64 {
        self.inbox.svg_work.swap(work, Ordering::SeqCst)
    }
}

impl Drop for Pictures {
    /// What the inbox still holds goes with the page, here: the render
    /// thread's, as the window lets its pictures go.
    fn drop(&mut self) {
        self.inbox.clear();
        self.close_pending(true);
        #[cfg(test)]
        tell(self.inbox.told.as_ref(), "pictures");
    }
}

/// Whether a `<source>`'s `type` is one td-web takes: PNG, JPEG, GIF or
/// WebP, with the `image/jpg` and `image/x-png` pages write for them; not
/// AVIF or SVG, whose coverage is partial (DESIGN.md §5, §10, "SVG
/// pictures"), so a page's raster `img` is not given up for one. A source is
/// chosen before it is fetched and no other is tried once it fails, so
/// a type td-web might not decode would show nothing where a later
/// source or the `img` would have shown; of these, td-jpeg still
/// refuses arithmetic-coded, lossless and CMYK or YCCK pictures, and an
/// animated WebP shows its first frame.
fn source_type(essence: &str) -> bool {
    matches!(essence, "image/jpg" | "image/x-png")
        || matches!(
            Format::from_mime(essence),
            Some(Format::Png | Format::Jpeg | Format::Gif | Format::Webp)
        )
}

/// What a picture's fetch thread is given.
struct Asked {
    owed: Owed,
    url: BudgetString,
    /// The chosen candidate's density, which it is laid at.
    density: f64,
    /// The window's device pixels to a CSS px, an SVG's painted at.
    scale: f64,
    /// The page's site, and the jar its own site's pictures use.
    site: Site,
    /// Named by a foreign sheet: fetched as another site's, with none
    /// of the jar's cookies, of the page's site though it is.
    foreign: bool,
    /// The page's URL, the window's blocking and the page's tally the
    /// picture is checked with.
    page: BudgetString,
    blocking: Blocking,
    tally: Option<Tally>,
    cookies: cookies::Shared,
    deadline: Instant,
    term: Budget,
    renderer: Renderer,
}

/// Picture `at`'s answer, owed to its inbox: put `Failed` as it drops,
/// unless it was answered first, so no picture stays out, whatever ends
/// its fetch or decoding, a panic among them.
struct Owed {
    at: usize,
    inbox: BudgetShared<Inbox>,
    pending: Option<BudgetShared<Pending>>,
    armed: bool,
}

impl Owed {
    /// Owed no more: its picture is to be asked again.
    fn disarm(mut self) {
        self.armed = false;
    }

    fn gone(&self) -> bool {
        match &self.pending {
            Some(pending) => {
                pending.gone.load(Ordering::SeqCst)
                    || self.inbox.access.as_ref().is_some_and(|a| a.stopped())
            }
            None => self.inbox.stopped(),
        }
    }

    /// `outcome` put, and owed no more: each picture asked is put once,
    /// so its place can be emptied and asked again once it is taken. One
    /// given back, the page gone or the picture answered, is let go here.
    fn answer(self, outcome: Outcome) {
        self.answer_read(outcome, None);
    }

    /// `answer`, a drawing's with the box in CSS px it was `read` for.
    fn answer_read(mut self, outcome: Outcome, read: Option<(f64, f64)>) {
        self.armed = false;
        let read = read.map(|(width, height)| (width as f32, height as f32));
        match &self.pending {
            Some(pending) => pending.put(outcome),
            None => drop(self.inbox.put_read(self.at, outcome, read)),
        }
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if self.armed {
            let failure = Outcome::Refused(Why::Failed);
            match &self.pending {
                Some(pending) => pending.put(failure),
                None => drop(self.inbox.put(self.at, failure)),
            }
        }
    }
}

/// Fetches a picture on a thread of its own, holding `slot` until the
/// render thread has decoded it and let its body go, or it was refused.
fn spawn(fetcher: &fetch::Shared, asked: Asked, slot: Slot) -> Result<(), ()> {
    let fetcher = fetch::Shared::clone(fetcher);
    fetch_thread(&asked.term, "td-web picture")
        .spawn(move || {
            let Asked {
                mut owed,
                url,
                density,
                scale,
                site,
                foreign,
                page,
                blocking,
                tally,
                cookies,
                deadline,
                term,
                renderer,
            } = asked;
            owed.armed = true;
            let icon = owed.inbox.icon_origin(owed.at);
            let ask = Ask {
                deadline: Some(deadline),
                ..if icon.is_some() {
                    icon::REQUEST
                } else {
                    PICTURE
                }
            };
            let access = owed.inbox.access.as_ref();
            let gone = || owed.gone();
            let screen = Screen::subresource(
                &blocking,
                tally.as_ref(),
                Kind::Image,
                page.as_str(),
                site.host(),
            );
            let judge = |url: &Url, redirected| access.is_none_or(|a| a.admits(url, redirected));
            let request = |ask: Ask| {
                let url = crate::address::parse(owed.inbox.budget(), url.as_str())
                    .map_err(|_| Failure::Fetch)?;
                let fetcher = fetcher.as_ref();
                let policy = match icon {
                    Some(origin) => Some(
                        RequestPolicy::local(origin, true)
                            .judged(&judge)
                            .upgrading(access.is_some_and(|a| a.upgrades())),
                    ),
                    None => access.map(|a| {
                        let policy =
                            RequestPolicy::passive(a.origin(), &judge).upgrading(a.upgrades());
                        match &owed.pending {
                            Some(pending) => policy.tracking(&pending.opaque),
                            None => policy,
                        }
                    }),
                };
                fetch::subresource_request(
                    &screen,
                    fetcher,
                    &cookies,
                    &site,
                    foreign,
                    url.into_charged(),
                    ask,
                    &gone,
                    policy,
                )
                .map(|(loaded, _)| loaded)
            };
            let mut fetched = request(ask);
            // Asked again as large, one in the window at a time.
            let mut large = None;
            if icon.is_none() && matches!(fetched, Err(Failure::Large)) {
                large = slot.large(deadline, &gone);
                if large.is_some() {
                    fetched = request(Ask {
                        limit: MAX_LARGE_PICTURE,
                        deadline: Some(Instant::now() + PICTURE_WAIT),
                        ..PICTURE
                    });
                }
            }
            // Let go before it is decoded into the same term.
            drop((url, site, page, blocking, tally, cookies));
            // Its page gone, past its wait, or anything else but `2xx`: failed,
            // as `owed` drops.
            if matches!(fetched, Err(Failure::Large)) {
                owed.answer(Outcome::Refused(Why::Large));
            } else if let Ok(loaded) = fetched {
                const TYPES: &[&str] = &[
                    "image/jpeg",
                    "image/png",
                    "image/gif",
                    "image/webp",
                    "image/avif",
                ];
                let accepted = if icon.is_some() {
                    icon::accepts(&loaded) && !gone()
                } else {
                    (200..300).contains(&loaded.reply.status)
                        && (access.is_none() || subresource::complete(&loaded, TYPES) && !gone())
                };
                if accepted {
                    renderer.picture(Decode {
                        owed,
                        reply: loaded.reply,
                        density,
                        scale,
                        term,
                    });
                }
            }
            drop((slot, large));
        })
        .map(drop)
        .map_err(drop)
}

/// A fetched picture for the render thread to decode.
pub struct Decode {
    owed: Owed,
    reply: fetch::Reply,
    density: f64,
    scale: f64,
    term: Budget,
}

/// A `data:` picture for the render thread to decode: from its page's
/// tree, the candidate chosen, its `src` or one of its `srcset`'s; or a
/// background picture's URL, as its style wrote it.
pub struct Data {
    owed: Owed,
    source: DataSource,
    scale: f64,
    term: Budget,
}

/// Where a `data:` picture's URL is read from.
enum DataSource {
    Candidate {
        tree: BudgetShared<Tree>,
        chosen: Chosen,
    },
    /// A background picture's, laid at density 1, kept in the pictures
    /// term.
    Background(BudgetString),
}

/// A page's inline drawings for the render thread to paint, one after
/// another, from its tree: those wanted as the batch was made, so they
/// come together and one settle lays them.
pub struct Drawings {
    tree: BudgetShared<Tree>,
    each: BudgetVec<Drawn>,
    scale: f64,
    term: Budget,
}

impl DrawingStyle {
    fn new(laid: &Laid, node: NodeId, color: [u8; 4]) -> Result<Self, BudgetError> {
        Ok(Self {
            color,
            properties: laid.drawing_properties(node)?,
        })
    }
}

/// One drawing of a batch: its answer owed, its node, its box's style
/// and the box, in CSS px, it is painted for, if its layout gave one a
/// size.
struct Drawn {
    owed: Owed,
    node: NodeId,
    style: DrawingStyle,
    object: Option<(f64, f64)>,
}

/// The box in CSS px `laid` lays each of the drawings of
/// `entries` still to be asked in, by place in `entries`, found in one
/// pass over what it replaced; refused past `term`'s room.
fn laid_boxes(
    laid: &Laid,
    entries: &[Entry],
    term: &Budget,
) -> Result<BudgetVec<Option<(f64, f64)>>, BudgetError> {
    let mut nodes = td_alloc::BudgetVec::with_capacity(term, entries.len())?;
    for (at, entry) in entries.iter().enumerate() {
        if entry.drawing_wanted() {
            // Within the capacity of one per entry.
            if nodes
                .push_within_capacity((entry.node.index(), at))
                .is_err()
            {
                return Err(BudgetError::Limit);
            }
        }
    }
    let mut boxes = BudgetVec::filled(term, entries.len(), None)?;
    laid.replaced_boxes(&mut nodes, &mut boxes);
    Ok(boxes)
}

/// What drawing `node` is painted for in `laid` beside its box: its
/// box's color and variables, the layout's scale and its box's CSS size, none
/// with no box.
fn look_of(laid: &Laid, node: NodeId) -> Option<Look> {
    Some(Look {
        variables: laid.drawing_revision(node),
        color: laid.color(node)?,
        scale: laid.want.density(),
        viewport: laid.laid_size(node),
    })
}

/// Drawing `node` of `tree` written out for td-svg in `term`, within what
/// td-svg reads (`td_picture::MAX_SVG_BODY`).
fn drawing_markup(
    tree: &Tree,
    node: NodeId,
    term: &Budget,
) -> Result<BudgetString, td_page::tree::MarkupRefused> {
    let mut markup = BudgetString::new(term)?;
    tree.svg_markup(node, &mut markup, td_picture::MAX_SVG_BODY)?;
    Ok(markup)
}

/// Whether `src` is a `data:` URL, as `gather` reads one, before it is
/// joined: a long one can exceed the bound on network addresses.
fn is_data(src: &str) -> bool {
    let src = src.trim_start_matches(|c: char| c.is_ascii() && (c as u8) <= b' ');
    src.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}

/// `body` decoded under `term` into what picture `at` comes to, laid at
/// `density` pixels to a CSS px; an SVG painted at its natural size at
/// `scale`, within what is left of its page's paint work, stopped as its
/// page goes, and its body kept to paint it again at its laid box
/// (`kept`) unless `keep` is false: a `data:` one is read from its page's
/// tree again.
fn decoded(
    body: &[u8],
    content_type: Option<&str>,
    (density, scale): (f64, f64),
    term: &Budget,
    told: &Inbox,
    keep: bool,
) -> Outcome {
    let Some(format) = td_picture::declared_format(content_type, body) else {
        return Outcome::Refused(Why::Failed);
    };
    let decoded = if format == Format::Svg {
        let Some((painted, _)) = painted_svg(body, (scale, None), term, told, None) else {
            return Outcome::Refused(Why::Failed);
        };
        painted.map(
            |inline| match keep.then(|| kept(body, &told.bodies)).flatten() {
                Some(source) => inline.with_source(source),
                None => inline,
            },
        )
    } else {
        picture::decode_inline(format, body, term)
            .map(|(picture, natural)| Inline::new(picture, natural, told.witness()))
    };
    come(decoded, density, term)
}

/// An SVG `body` painted under `term` at its natural size at `scale`, an
/// inline drawing in color `drawn` if it is one, charged to its page's
/// `PAGE_SVG_READ`, `PAGE_SVG_WORK` and paint work as every SVG is, and
/// the box in CSS px it was read for, if any; none, uncharged, for one
/// td-svg refuses unread or past what is left to read.
#[allow(clippy::type_complexity)]
fn painted_svg(
    body: &[u8],
    (scale, object): (f64, Option<(f64, f64)>),
    term: &Budget,
    told: &Inbox,
    drawn: Option<&DrawingStyle>,
) -> Option<(Result<Inline, picture::Error>, Option<(f64, f64)>)> {
    // One td-svg refuses unread costs nothing to read: not charged.
    if !readable(body) || !spend_read(&told.read, body.len()) {
        return None;
    }
    let mut work = Spending::of(&told.paint);
    let mut reading = Spending::of(&told.svg_work);
    // A drawing read again at the box its ratio gives reads its bytes
    // again, from what is left of the page's.
    let mut bytes = Spending::of(&told.read);
    let painted = picture::paint_inline_into(
        body,
        term,
        (scale, object, td_picture::LEAST_SHARE),
        (
            PICTURE_PAINT_WORK,
            PICTURE_PAINT_TOTAL,
            &mut work.left,
            &mut reading.left,
        ),
        &told.gone,
        drawn,
        (Some(&mut bytes.left), None),
    );
    drop(bytes);
    drop(reading);
    drop(work);
    let read = painted.as_ref().ok().and_then(|painted| painted.object);
    Some((
        painted.map(|painted| Inline::from_painted(painted, told.witness())),
        read,
    ))
}

/// What a picture decoded, or refused, comes to, laid at `density`.
fn come(decoded: Result<Inline, picture::Error>, density: f64, term: &Budget) -> Outcome {
    match decoded {
        Ok(inline) => {
            let inline = inline.with_density(density);
            match BudgetShared::new(term, inline) {
                Ok(inline) => Outcome::Shown(inline),
                Err(_) => Outcome::Refused(Why::Room),
            }
        }
        Err(why) if why.resources() => Outcome::Refused(Why::Room),
        Err(picture::Error::Size(..)) => Outcome::Refused(Why::Size),
        Err(_) => Outcome::Refused(Why::Failed),
    }
}

/// An SVG picture's body kept to paint it again, charged to `bodies`;
/// none past `REPAINT_BODY` or what `bodies` has left.
fn kept(body: &[u8], bodies: &Budget) -> Option<BudgetShared<BudgetVec<u8>>> {
    if body.len() > REPAINT_BODY {
        return None;
    }
    let mut kept = td_alloc::BudgetVec::with_capacity(bodies, body.len()).ok()?;
    kept.try_extend_from_slice(body).ok()?;
    BudgetShared::new(bodies, kept).ok()
}

/// Whether td-svg would read `body`: UTF-8 within its `MAX_INPUT`, less
/// a leading byte-order mark, as `td_picture::paint_inline` drops one.
fn readable(body: &[u8]) -> bool {
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    body.len() <= td_picture::MAX_SVG_BODY && core::str::from_utf8(body).is_ok()
}

/// Whether `bytes` of SVG body are read, charged to what is left in
/// `from`: not when they are past it.
fn spend_read(from: &AtomicU64, bytes: usize) -> bool {
    let Ok(bytes) = u64::try_from(bytes) else {
        return false;
    };
    from.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(bytes)
    })
    .is_ok()
}

/// What a page has left of one of its budgets, spent from by one
/// painting and charged what it spent as it drops: on return, or as a
/// panic unwinds past it. Only the render thread spends a page's
/// budgets, one painting at a time, so none is spent meanwhile; the
/// window thread sees what is left, never none for a painting under
/// way, and gives one again only with no painting again under way.
struct Spending<'a> {
    from: &'a AtomicU64,
    had: u64,
    left: u64,
}

impl<'a> Spending<'a> {
    fn of(from: &'a AtomicU64) -> Self {
        let had = from.load(Ordering::SeqCst);
        Self {
            from,
            had,
            left: had,
        }
    }
}

impl Drop for Spending<'_> {
    fn drop(&mut self) {
        let spent = self.had.saturating_sub(self.left);
        let _ = self
            .from
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                Some(left.saturating_sub(spent))
            });
    }
}

/// On the render thread: a fetched picture decoded, its body let go,
/// and put in its page's inbox, or let go here when the page has gone.
pub(crate) fn decode(job: Decode) {
    let Decode {
        owed,
        reply,
        density,
        scale,
        term,
    } = job;
    if owed.gone() {
        return;
    }
    if owed.inbox.icon_origin(owed.at).is_some() {
        let result = match icon::decode(&reply, &term) {
            Ok(inline) => come(Ok(inline), 1.0, &term),
            Err(why) => Outcome::Refused(why),
        };
        drop(reply);
        owed.answer(result);
        return;
    }
    let outcome = decoded(
        &reply.body,
        reply.header("content-type"),
        (density, scale),
        &term,
        &owed.inbox,
        true,
    );
    drop(reply);
    owed.answer(outcome);
}

/// On the render thread: a `data:` picture decoded from its chosen
/// candidate, with no request, its decoding's scratch and bytes in the
/// pictures term.
pub(crate) fn decode_data(job: Data) {
    let Data {
        owed,
        source,
        scale,
        term,
    } = job;
    if owed.gone() {
        return;
    }
    let (src, density) = match &source {
        DataSource::Candidate { tree, chosen } => (tree.candidate(*chosen), chosen.density),
        DataSource::Background(url) => (Some(url.as_str()), 1.0),
    };
    let outcome = match src.and_then(|src| td_page::gather::data(src, &term)) {
        Some(Ok(Some((essence, bytes)))) if bytes.len() as u64 <= MAX_PICTURE_BODY => decoded(
            &bytes,
            Some(essence),
            (density, scale),
            &term,
            &owed.inbox,
            false,
        ),
        // Never: no attribute is past it (the assertion beside
        // `MAX_PICTURE_BODY`); refused as a fetched body past it is.
        Some(Ok(Some(_))) => Outcome::Refused(Why::Failed),
        Some(Err(_)) => Outcome::Refused(Why::Room),
        Some(Ok(None)) | None => Outcome::Refused(Why::Skipped),
    };
    drop(source);
    owed.answer(outcome);
}
/// On the render thread: a batch of inline drawings, each written out
/// from its page's tree into the pictures term, painted in its box's
/// color and answered before the next; those left once the page has
/// gone are let go unpainted.
pub(crate) fn decode_drawings(job: Drawings) {
    let Drawings {
        tree,
        each,
        scale,
        term,
    } = job;
    #[cfg(test)]
    if let Some(first) = each.as_slice().first() {
        first.owed.inbox.batches.fetch_add(1, Ordering::SeqCst);
    }
    for Drawn {
        owed,
        node,
        style,
        object,
    } in each
    {
        if owed.gone() {
            continue;
        }
        let (outcome, read) = drawn(&tree, node, (&style, object), scale, &term, &owed.inbox);
        owed.answer_read(outcome, read);
    }
    drop(tree);
}

/// Drawing `node` of `tree` written out into `term` and painted in
/// `style` at `scale`, for `object`, its box in CSS px, if any, charged
/// as an SVG picture is, and the box it was read for; one written past
/// what td-svg reads is refused uncharged.
fn drawn(
    tree: &Tree,
    node: NodeId,
    (style, object): (&DrawingStyle, Option<(f64, f64)>),
    scale: f64,
    term: &Budget,
    told: &Inbox,
) -> (Outcome, Option<(f64, f64)>) {
    let at = (scale, object);
    match drawing_markup(tree, node, term) {
        Ok(markup) => match painted_svg(markup.as_bytes(), at, term, told, Some(style)) {
            Some((painted, read)) => {
                drop(markup);
                (come(painted, 1.0, term), read)
            }
            None => (Outcome::Refused(Why::Failed), None),
        },
        Err(td_page::tree::MarkupRefused::Memory) => (Outcome::Refused(Why::Room), None),
        Err(_) => (Outcome::Refused(Why::Failed), None),
    }
}

/// Where a picture painted again reads its body: the one it kept, its
/// page's tree for a `data:` one, or for an inline drawing, written out
/// and painted in its box's color.
enum Source {
    Body(BudgetShared<BudgetVec<u8>>),
    Data(BudgetShared<Tree>, Chosen),
    Drawing(BudgetShared<Tree>, NodeId, DrawingStyle),
}

/// A picture to paint again at its laid box, on the render thread.
pub struct Repaint {
    owed: Reowed,
    source: Source,
    /// The box in CSS px it is painted for, and its device pixels to a
    /// CSS px there: the window's scale over the copy's factor.
    object: (f64, f64),
    scale: f64,
    /// The pixels it is painted in at `scale`, its laid box's device
    /// pixels over that factor, rounded up (`td_picture::Paint::pixels`):
    /// what the layout draws with no copy, whatever `object` rounds to.
    pixels: (usize, usize),
    /// No lower than the pixels it has (`td_picture::Paint::least`).
    least: f64,
    density: f64,
    term: Budget,
}

/// A painting again's answer, owed to its inbox as `Owed` is: refused as
/// it drops unless answered, so the window is not left waiting for it.
struct Reowed {
    inbox: BudgetShared<Inbox>,
    at: usize,
    came: u32,
    laid: (usize, usize),
    look: Option<Look>,
    armed: bool,
}

impl Reowed {
    fn disarm(mut self) {
        self.armed = false;
    }

    fn answer(mut self, inline: Option<BudgetShared<Inline>>, (short, work): (bool, bool)) {
        self.armed = false;
        let repainted = Repainted {
            at: self.at,
            came: self.came,
            laid: self.laid,
            look: self.look,
            inline,
            short,
            work,
        };
        drop(self.inbox.put_repainted(repainted));
    }
}

impl Drop for Reowed {
    fn drop(&mut self) {
        if self.armed {
            let refused = Repainted {
                at: self.at,
                came: self.came,
                laid: self.laid,
                look: self.look,
                inline: None,
                short: false,
                work: false,
            };
            drop(self.inbox.put_repainted(refused));
        }
    }
}

/// On the render thread: a picture painted again at its laid box, from
/// what is left of its page's `PAGE_REPAINT_WORK`, each attempt and all
/// of them held as a first painting's are, stopped as its page goes; put
/// in its page's inbox, or let go here.
pub(crate) fn repaint(job: Repaint) {
    let Repaint {
        owed,
        source,
        object,
        scale,
        pixels,
        least,
        density,
        term,
    } = job;
    if owed.inbox.stopped() {
        return;
    }
    let read;
    let written;
    let body: &[u8] = match &source {
        Source::Body(body) => body.as_slice(),
        Source::Drawing(tree, node, _) => match drawing_markup(tree, *node, &term) {
            Ok(markup) => {
                written = markup;
                written.as_bytes()
            }
            Err(td_page::tree::MarkupRefused::Memory) => return owed.answer(None, (true, false)),
            Err(_) => return owed.answer(None, (false, false)),
        },
        Source::Data(tree, chosen) => {
            match tree
                .candidate(*chosen)
                .and_then(|src| td_page::gather::data(src, &term))
            {
                Some(Ok(Some((essence, bytes))))
                    if td_picture::declared_format(Some(essence), &bytes) == Some(Format::Svg) =>
                {
                    read = bytes;
                    read.as_slice()
                }
                _ => return owed.answer(None, (false, false)),
            }
        }
    };
    let inbox = &owed.inbox;
    let laid = owed.laid;
    #[cfg(test)]
    inbox.repaints.fetch_add(1, Ordering::SeqCst);
    // Past what is left to read: asked again once it is given again, as
    // one refused for its work is.
    if !spend_read(&inbox.reread, body.len()) {
        return owed.answer(None, (false, true));
    }
    let mut work = Spending::of(&inbox.repaint);
    let mut reading = Spending::of(&inbox.svg_rework);
    let drawn = match &source {
        Source::Drawing(_, _, style) => Some(style),
        Source::Body(_) | Source::Data(..) => None,
    };
    let painted = picture::paint_inline_into(
        body,
        &term,
        (scale, Some(object), least),
        (
            PICTURE_PAINT_WORK,
            PICTURE_PAINT_TOTAL,
            &mut work.left,
            &mut reading.left,
        ),
        &inbox.gone,
        drawn,
        (None, Some(pixels)),
    );
    // Refused for the page's work, not td-svg's own bound: asked again
    // once it is given again.
    let short_of_reading = reading.had < td_picture::MAX_SVG_WORK;
    drop(reading);
    drop(work);
    let work = match &painted {
        Err(picture::Error::Paint(td_page::vector::Error::Work)) => true,
        Err(why) => why.reading_work() && short_of_reading,
        Ok(_) => false,
    };
    let short = match &painted {
        Ok(painted) => painted.short_of_room,
        Err(why) => why.resources(),
    };
    let inline = painted.ok().and_then(|painted| {
        let inline = Inline::from_painted(painted, inbox.witness())
            .with_density(density)
            .with_box(laid);
        let inline = match &source {
            Source::Body(body) => inline.with_source(body.try_clone().ok()?),
            Source::Data(..) | Source::Drawing(..) => inline,
        };
        BudgetShared::new(&term, inline).ok()
    });
    owed.answer(inline, (short, work));
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use td_page::inline::MAX_PICTURES;

    #[test]
    fn icon_storage_failure_does_not_choose_the_next_link() {
        let memory = Budget::new(4 << 20).unwrap();
        let page = Url::parse("https://example.org/").unwrap();
        let path = format!("/{}", "a".repeat(16000));
        let markup = format!("<link rel=icon href='{path}'><link rel=icon href='/next'>");
        let tree = Tree::parse(&markup, td_page::tree::Source::Markup, &memory).unwrap();
        let tight = Budget::new(4096).unwrap();
        assert_eq!(
            icon::find(&tree, &page, &memory, |url| url)
                .unwrap()
                .path_and_query(),
            path
        );
        assert!(icon::find(&tree, &page, &tight, |url| url).is_none());
    }

    thread_local! {
        /// How many answers this thread has put into an inbox.
        pub(crate) static PUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The pages watched, by URL: each one's pictures, decoded pictures
    /// and fitted copies tell where they are dropped.
    static WATCHED: Mutex<Vec<(String, Told)>> = Mutex::new(Vec::new());

    /// Watches the pictures of pages at `url` made from now on.
    pub(crate) fn watch(url: &str) -> std::sync::mpsc::Receiver<(&'static str, bool)> {
        let (tell, told) = std::sync::mpsc::channel();
        WATCHED.lock().unwrap().push((url.to_string(), tell));
        told
    }

    /// How many of `pictures` have come, laid or not.
    pub(crate) fn came(pictures: &Pictures) -> u32 {
        pictures.came
    }

    /// How many of picture `at`'s candidates td's own bounds refused.
    pub(crate) fn refusals(pictures: &Pictures, at: usize) -> u8 {
        pictures.choices.get(at).map_or(0, |choice| choice.refusals)
    }

    /// The replacement chosen for picture `at`, asked for or not.
    pub(crate) fn replacement(pictures: &Pictures, at: usize) -> Option<Chosen> {
        pictures.choices.get(at).and_then(|choice| choice.next)
    }

    /// A handle on `pictures`' inbox, as a fetch thread holds one.
    pub(crate) fn inbox(pictures: &Pictures) -> BudgetShared<Inbox> {
        pictures.inbox.try_clone().unwrap()
    }

    /// How many answers wait in `pictures`' inbox, not yet taken.
    pub(crate) fn ready(pictures: &Pictures) -> usize {
        let places = pictures.inbox.places.lock().unwrap();
        places
            .iter()
            .filter(|place| matches!(place, Place::Ready(..)))
            .count()
            + pictures.pending().filter(|p| p.ready()).count()
    }

    /// How many of `pictures` are asked for and not yet answered.
    pub(crate) fn asked(pictures: &Pictures) -> usize {
        pictures
            .entries
            .iter()
            .filter(|entry| matches!(entry.state, State::Asked))
            .count()
    }

    /// How many background pictures whose URL `which` takes are asked.
    pub(crate) fn backdrops_asked_where(
        pictures: &Pictures,
        which: impl Fn(&str) -> bool,
    ) -> usize {
        pictures
            .backdrops
            .iter()
            .filter(|b| matches!(b.state, State::Asked) && which(b.url.as_str()))
            .count()
    }

    /// Whether the pictures whose inbox this is have been let go.
    pub(crate) fn gone(inbox: &Inbox) -> bool {
        inbox.gone.load(Ordering::SeqCst)
    }

    /// The witness of the pictures of a page at `url`, if watched: told
    /// what of them dropped and whether on the render thread.
    pub(super) fn witness(url: &Url) -> Option<Witness> {
        named(url)
            .map(|told| -> Witness { Box::leak(Box::new(move |what| tell(Some(&told), what))) })
    }

    pub(super) fn named(url: &Url) -> Option<Told> {
        let text = url.text();
        let watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        watched
            .iter()
            .find(|(watched, _)| *watched == text)
            .map(|(_, tell)| tell.clone())
    }

    fn png(width: usize, height: usize) -> Vec<u8> {
        td_png::encode_rgb8(width, height, &[200, 100, 50].repeat(width * height)).unwrap()
    }

    /// An inline picture's decoding is charged its whole work before it
    /// begins, refused one byte short of it, then holds exactly its
    /// pixels; a fitted copy holds exactly its own, refused one byte
    /// short.
    #[test]
    fn an_inline_picture_is_charged_its_work_then_its_pixels_exactly() {
        let body = png(7, 5);
        let plan = picture::plan(Format::Png, &body).unwrap();
        let work = picture::work(&plan, body.len());
        assert!(work > 7 * 5 * 4);
        let base = Budget::new(1 << 30).unwrap().used();
        let short = Budget::new(base + work - 1).unwrap();
        let refused = picture::decode_inline(Format::Png, &body, &short)
            .err()
            .unwrap();
        assert!(refused.resources());
        assert_eq!(short.used(), base);
        let term = Budget::new(base + work).unwrap();
        let (picture, natural) = picture::decode_inline(Format::Png, &body, &term).unwrap();
        assert_eq!(term.used(), base + 7 * 5 * 4);
        assert_eq!(natural, (7, 5));
        let inline = Inline::new(picture, natural, None);
        // Its pixels and its scratch, both held while it is made; its
        // steps from the layout's work.
        let cost = inline.picture().fit_exact_cost(9, 4).unwrap();
        assert!(cost.scratch > 0 && cost.steps > 0);
        let (idle, cancel) = (AtomicBool::new(false), AtomicBool::new(true));
        let fits = Budget::new(base + 9 * 4 * 4 + cost.scratch).unwrap();
        let mut work = cost.steps;
        let copy = inline.fit(9, 4, &fits, &mut work, &idle).unwrap();
        assert_eq!((fits.used(), work), (base + 9 * 4 * 4, 0));
        assert_eq!((copy.fitted().width, copy.fitted().height), (9, 4));
        drop(copy);
        assert_eq!(fits.used(), base);
        let mut work = cost.steps - 1;
        assert!(inline.fit(9, 4, &fits, &mut work, &idle).is_none());
        assert_eq!((fits.used(), work), (base, cost.steps - 1));
        let short = Budget::new(base + 9 * 4 * 4 + cost.scratch - 1).unwrap();
        let mut work = cost.steps;
        assert!(inline.fit(9, 4, &short, &mut work, &idle).is_none());
        // Refused for room: none of the layout's work spent.
        assert_eq!((short.used(), work), (base, cost.steps));
        let mut work = cost.steps;
        assert!(inline.fit(9, 4, &fits, &mut work, &cancel).is_none());
        assert_eq!(fits.used(), base);
        drop(inline);
        assert_eq!(term.used(), base);
    }

    /// What is not a picture, or not one td-web decodes, is refused as
    /// failed; one past the term's room as wanting room.
    #[test]
    fn a_body_decodes_to_what_it_is() {
        let inbox = empty_inbox();
        let term = Budget::new(64 << 20).unwrap();
        let why = |outcome: Outcome| match outcome {
            Outcome::Shown(_) => None,
            Outcome::Refused(why) => Some(why),
        };
        let body = png(3, 3);
        let at = (1.0, 1.0);
        assert_eq!(
            why(decoded(&body, Some("image/gif"), at, &term, &inbox, true)),
            None
        );
        assert_eq!(
            why(decoded(
                &body,
                Some("image/svg+xml"),
                at,
                &term,
                &inbox,
                true
            )),
            Some(Why::Failed)
        );
        assert_eq!(
            why(decoded(
                &body[..body.len() - 8],
                None,
                at,
                &term,
                &inbox,
                true
            )),
            Some(Why::Failed)
        );
        let small = Budget::new(1 << 20).unwrap();
        assert_eq!(
            why(decoded(&body, None, at, &small, &inbox, true)),
            Some(Why::Room)
        );
    }

    /// An SVG 24 by 12 CSS px with a red square at its left.
    const SVG: &[u8] = b"<svg xmlns='http://www.w3.org/2000/svg' width='24' height='12' \
        viewBox='0 0 2 1'><rect width='1' height='1' fill='red'/></svg>";

    fn empty_inbox() -> Inbox {
        Inbox::new(
            Budget::new(REPAINT_BODIES).unwrap(),
            &Budget::new(1 << 20).unwrap(),
            MAX_PICTURES,
            0,
        )
        .unwrap()
    }

    #[test]
    fn picture_worker_names_use_the_pictures_term() {
        let url = Url::parse("https://example.org/a.png").unwrap();
        let renderer = Renderer::start(None).unwrap();
        let fixture = renderer.budget();
        let slots = Slots::new(fixture).unwrap();
        for (attempts, name) in [(1, Some("td-web picture")), (0, None)] {
            let inbox = BudgetShared::new(fixture, empty_inbox()).unwrap();
            let asked = Asked {
                owed: Owed {
                    pending: None,
                    at: 0,
                    inbox: inbox.try_clone().unwrap(),
                    armed: false,
                },
                url: BudgetString::copy(fixture, &url.text()).unwrap(),
                density: 1.0,
                scale: 1.0,
                site: Site::of(&url, fixture).unwrap(),
                foreign: false,
                page: BudgetString::copy(fixture, "https://example.org/").unwrap(),
                blocking: Blocking::new(blocking::Lists::None, fixture).unwrap(),
                tally: None,
                cookies: fetch::tests::jar(),
                deadline: Instant::now() + Duration::from_secs(60),
                term: Budget::with_reservation_limit(1 << 20, attempts).unwrap(),
                renderer: renderer.try_clone().unwrap(),
            };
            let worker = fetch::tests::observe_worker(404, |fetcher| {
                spawn(fetcher, asked, slots.take_within(1).unwrap()).unwrap();
            });
            assert_eq!(worker.name(), name);
            assert_eq!(slots.out(), 0);
            assert!(matches!(
                inbox.places.lock().unwrap().first(),
                Some(Place::Ready(Outcome::Refused(Why::Failed), _))
            ));
        }
    }

    /// A job painting `SVG` again at `laid` device pixels at scale 1, its
    /// body charged to `term`, for `inbox`'s picture 0.
    fn repaint_job(inbox: &BudgetShared<Inbox>, term: &Budget, laid: (usize, usize)) -> Repaint {
        let mut body = BudgetVec::new(term).unwrap();
        body.try_extend_from_slice(SVG).unwrap();
        Repaint {
            owed: Reowed {
                inbox: inbox.try_clone().unwrap(),
                at: 0,
                came: 1,
                laid,
                look: None,
                armed: true,
            },
            source: Source::Body(BudgetShared::new(term, body).unwrap()),
            object: (laid.0 as f64, laid.1 as f64),
            scale: 1.0,
            pixels: laid,
            least: 1.0,
            density: 2.0,
            term: term.try_clone().unwrap(),
        }
    }

    fn taken(inbox: &Inbox) -> Option<Repainted> {
        inbox.repainted.lock().unwrap().take()
    }

    /// Painted again, a picture is charged its new pixels while the old
    /// are still held, each returned as it drops; refused, for its work,
    /// every charge but its body's is returned and the work it did not
    /// spend given back.
    #[test]
    fn a_painting_again_is_charged_its_pixels_and_returns_the_rest() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        let held = term.used();
        repaint(repaint_job(&inbox, &term, (96, 48)));
        let done = taken(&inbox).unwrap();
        assert_eq!((done.at, done.came, done.laid), (0, 1, (96, 48)));
        let inline = done.inline.unwrap();
        assert_eq!((inline.picture().width, inline.picture().height), (96, 48));
        assert!(inline.source().is_some());
        // Laid at its density, as before.
        assert_eq!(inline.density(), 2.0);
        let charged = term.used() - held;
        assert!(
            (96 * 48 * 4..96 * 48 * 4 + 1024).contains(&charged),
            "{charged}"
        );
        drop(inline);
        assert_eq!(term.used(), held);
        // Its work spent: refused, its unspent work given back.
        inbox.repaint.store(1000, Ordering::SeqCst);
        repaint(repaint_job(&inbox, &term, (96, 48)));
        let refused = taken(&inbox).unwrap();
        assert!(refused.inline.is_none());
        assert_eq!(term.used(), held);
        assert!(inbox.repaint.load(Ordering::SeqCst) <= 1000);
        assert_eq!(inbox.repaints.load(Ordering::SeqCst), 2);
    }

    /// A page's SVG pictures are read to `PAGE_SVG_READ` bytes, each
    /// charged its body's own length: one of just what is left is read,
    /// one past it is not, and a raster is still shown, charged nothing.
    #[test]
    fn a_pages_svg_pictures_are_read_to_its_bytes() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let svg = |extra: &str| {
            let body = String::from_utf8(SVG.to_vec()).unwrap();
            body.replace("</svg>", &format!("{extra}</svg>"))
                .into_bytes()
        };
        let decode =
            |body: &[u8], kind: &str| decoded(body, Some(kind), (1.0, 1.0), &term, &inbox, false);
        let first = svg(&" ".repeat(100));
        let second = svg("");
        let left = (first.len() + second.len()) as u64;
        inbox.read.store(left, Ordering::SeqCst);
        assert!(matches!(decode(&first, "image/svg+xml"), Outcome::Shown(_)));
        // td-svg's work reading it is charged too.
        let work = inbox.svg_work.load(Ordering::SeqCst);
        assert!(PAGE_SVG_WORK - work >= first.len() as u64, "{work}");
        assert_eq!(inbox.read.load(Ordering::SeqCst), left - first.len() as u64);
        // Just what is left: read, leaving none.
        assert!(matches!(
            decode(&second, "image/svg+xml"),
            Outcome::Shown(_)
        ));
        assert_eq!(inbox.read.load(Ordering::SeqCst), 0);
        // Past it: not read, a raster still shown. Refused before td-svg
        // reads it, it spends no paint work nor td-svg's.
        let work = (
            inbox.paint.load(Ordering::SeqCst),
            inbox.svg_work.load(Ordering::SeqCst),
        );
        assert!(matches!(
            decode(&second, "image/svg+xml"),
            Outcome::Refused(Why::Failed)
        ));
        assert_eq!(
            (
                inbox.paint.load(Ordering::SeqCst),
                inbox.svg_work.load(Ordering::SeqCst)
            ),
            work
        );
        assert!(matches!(decode(&png(4, 4), "image/png"), Outcome::Shown(_)));
        assert_eq!(inbox.read.load(Ordering::SeqCst), 0);
        // A painting again reads from its own, refused past it for now,
        // to be asked again once it is given again.
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        inbox.reread.store(SVG.len() as u64 - 1, Ordering::SeqCst);
        repaint(repaint_job(&inbox, &term, (96, 48)));
        let refused = taken(&inbox).unwrap();
        assert!(refused.inline.is_none() && refused.work);
        inbox.reread.store(SVG.len() as u64, Ordering::SeqCst);
        repaint(repaint_job(&inbox, &term, (96, 48)));
        assert!(taken(&inbox).unwrap().inline.is_some());
        assert_eq!(inbox.reread.load(Ordering::SeqCst), 0);
        assert!(inbox.svg_rework.load(Ordering::SeqCst) < PAGE_SVG_WORK);
        assert_eq!(inbox.read.load(Ordering::SeqCst), PAGE_SVG_READ);
    }

    /// A body td-svg refuses unread costs nothing to read, so is charged
    /// nothing: one past its `MAX_INPUT`, a leading byte-order mark aside,
    /// or one not UTF-8. One of just `MAX_INPUT` after a mark is read.
    #[test]
    fn a_body_td_svg_refuses_unread_is_not_charged() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let decode = |body: &[u8]| {
            decoded(
                body,
                Some("image/svg+xml"),
                (1.0, 1.0),
                &term,
                &inbox,
                false,
            )
        };
        let svg = |pad: usize| {
            let body = String::from_utf8(SVG.to_vec()).unwrap();
            let pad = " ".repeat(pad - body.len());
            body.replace("</svg>", &format!("{pad}</svg>")).into_bytes()
        };
        let past = svg(td_picture::MAX_SVG_BODY + 1);
        assert!(matches!(decode(&past), Outcome::Refused(Why::Failed)));
        let mut broken = SVG.to_vec();
        broken.insert(10, 0xff);
        assert!(matches!(decode(&broken), Outcome::Refused(Why::Failed)));
        let whole = (PAGE_SVG_READ, PAGE_SVG_WORK);
        let left = || {
            (
                inbox.read.load(Ordering::SeqCst),
                inbox.svg_work.load(Ordering::SeqCst),
            )
        };
        assert_eq!(left(), whole);
        let mut marked = b"\xef\xbb\xbf".to_vec();
        marked.extend(svg(td_picture::MAX_SVG_BODY));
        assert!(matches!(decode(&marked), Outcome::Shown(_)));
        assert_eq!(left().0, PAGE_SVG_READ - marked.len() as u64);
    }

    /// A body td-svg refuses is charged the work reading it spent, not
    /// all it was lent: a page of five broken SVG pictures still shows
    /// the next, though four lent `MAX_WORK` each would spend the page's.
    #[test]
    fn a_page_of_broken_svg_pictures_still_shows_the_next() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let decode = |body: &[u8]| {
            decoded(
                body,
                Some("image/svg+xml"),
                (1.0, 1.0),
                &term,
                &inbox,
                false,
            )
        };
        let broken = format!("<html><p>{}</p></html>", "x".repeat(4000));
        for _ in 0..5 {
            assert!(matches!(
                decode(broken.as_bytes()),
                Outcome::Refused(Why::Failed)
            ));
        }
        let spent = PAGE_SVG_WORK - inbox.svg_work.load(Ordering::SeqCst);
        assert!(
            spent >= 5 * broken.len() as u64 && spent < 5 * 4 * broken.len() as u64,
            "{spent}"
        );
        assert!(matches!(decode(SVG), Outcome::Shown(_)));
    }

    /// A page of several large diagrams still shows them all: five SVG
    /// pictures of 256 KiB each, past 1 MiB together, are read.
    #[test]
    fn a_page_of_five_256_kib_svg_pictures_reads_them_all() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let padded = String::from_utf8(SVG.to_vec())
            .unwrap()
            .replace("</svg>", &format!("<!--{}--></svg>", " ".repeat(256 << 10)))
            .into_bytes();
        for _ in 0..5 {
            let shown = decoded(
                &padded,
                Some("image/svg+xml"),
                (1.0, 1.0),
                &term,
                &inbox,
                false,
            );
            assert!(matches!(shown, Outcome::Shown(_)));
        }
        assert_eq!(
            inbox.read.load(Ordering::SeqCst),
            PAGE_SVG_READ - 5 * padded.len() as u64
        );
    }

    /// A page gone, nothing is painted again or put, and its charges
    /// return; a job dropped unrun is answered refused, so the window is
    /// not left waiting.
    #[test]
    fn a_painting_again_ends_with_its_page() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        let held = term.used();
        let job = repaint_job(&inbox, &term, (96, 48));
        drop(job);
        let refused = taken(&inbox).unwrap();
        assert!(refused.inline.is_none());
        inbox.gone.store(true, Ordering::SeqCst);
        repaint(repaint_job(&inbox, &term, (96, 48)));
        assert!(taken(&inbox).is_none());
        assert_eq!(inbox.repaints.load(Ordering::SeqCst), 0);
        assert_eq!(term.used(), held);
    }

    /// Painted again, a picture goes no lower than more than a pixel past
    /// those it has on each side, the larger share of the two: a fifth of
    /// the box for one a fifth less two each way, all of it, one attempt,
    /// for a box two pixels wider or taller, or a smaller one.
    #[test]
    fn a_painting_again_goes_no_lower_than_the_pixels_it_has() {
        assert_eq!(repaint_least((20, 10), (80, 40)), 12.0 / 40.0);
        assert_eq!(repaint_least((20, 5), (80, 40)), 22.0 / 80.0);
        assert_eq!(repaint_least((78, 38), (400, 200)), 0.2);
        // A thin one's height holds it higher than its width would.
        assert_eq!(repaint_least((20, 18), (80, 40)), 0.5);
        assert_eq!(repaint_least((38, 10), (40, 400)), 1.0);
        assert_eq!(repaint_least((20, 10), (22, 12)), 1.0);
        assert_eq!(repaint_least((800, 200), (500, 125)), 1.0);
        assert_eq!(repaint_least((usize::MAX, 1), (0, 0)), 1.0);
    }

    #[test]
    fn admitting_a_background_never_leaves_a_request_without_a_key() {
        let url = Url::parse("https://bg.example/p").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let laid = crate::made::laid(
            "<div style='height:12px;background:url(data:image/png;base64,eA==)'></div>",
        );
        let mut admitted = false;
        for free in (0..2048).step_by(16) {
            let mut pictures = Pictures::new_with(
                laid.tree(),
                &url,
                &page,
                1 << 20,
                FIT_WORK,
                &Environment::default(),
                true,
                None,
            )
            .unwrap()
            .unwrap();
            let term = pictures.term.try_clone().unwrap();
            let _held = term.charge(term.limit() - term.used() - free).unwrap();
            pictures.gather(&laid, None, &url);
            assert_eq!(pictures.backdrops.len(), pictures.keys.len(), "{free}");
            assert_eq!(
                pictures.inbox.places.lock().unwrap().len(),
                pictures.inbox.inline + pictures.backdrops.len(),
                "{free}"
            );
            if !pictures.keys.is_empty() {
                admitted = true;
                break;
            }
            assert!(!pictures.wanted());
            assert_eq!(pictures.count(|_| true, |_| false).not, 1);
        }
        assert!(admitted);
    }

    #[test]
    fn inline_and_appended_slots_keep_their_answers_through_growth() {
        let term = Budget::new(1 << 20).unwrap();
        let inbox = Inbox::new(term.child(1 << 16).unwrap(), &term, 3, 0).unwrap();
        assert!(inbox.put(2, Outcome::Refused(Why::Failed)).is_none());
        assert!(inbox.put(3, Outcome::Refused(Why::Failed)).is_some());
        for at in 3..1003 {
            inbox.add_background().unwrap();
            assert!(inbox.put(at, Outcome::Refused(Why::Room)).is_none());
        }
        let slots = inbox.places.lock().unwrap();
        assert_eq!(slots.len(), 1003);
        assert!(matches!(
            slots[2],
            Place::Ready(Outcome::Refused(Why::Failed), _)
        ));
        assert!(slots[3..]
            .iter()
            .all(|p| matches!(p, Place::Ready(Outcome::Refused(Why::Room), _))));
        drop(slots);
        inbox.close();
        assert!(inbox.add_background().is_err());
        assert_eq!(inbox.places.lock().unwrap().len(), 1003);
        inbox.clear();
        assert!(inbox.add_background().is_err());
    }

    /// A page's background pictures are wanted from its layout, each URL
    /// once however its boxes write it, a layout shown again naming
    /// nothing new, even above the eager count. `Escape` stops those out,
    /// counted not shown.
    #[test]
    fn background_pictures_are_gathered_once_and_stopped() {
        let url = Url::parse("https://bg.example/p").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let mut markup = String::from("<body>");
        for n in 0..EAGER_BACKGROUNDS + 2 {
            markup.push_str(&format!(
                "<div style='height:1px;background:url(/{n}.png)'></div>\
                 <div style='height:1px;background:url(https://bg.example/{n}.png)'></div>"
            ));
        }
        let laid = crate::made::laid(&markup);
        let env = Environment::default();
        let mut pictures = Pictures::new_with(
            laid.tree(),
            &url,
            &page,
            16 << 20,
            FIT_WORK,
            &env,
            true,
            None,
        )
        .unwrap()
        .unwrap();
        pictures.gather(&laid, None, &url);
        assert_eq!(pictures.backdrops.len(), EAGER_BACKGROUNDS + 2);
        assert_eq!(pictures.keys.len(), 2 * (EAGER_BACKGROUNDS + 2));
        assert!(pictures.wanted());
        pictures.gather(&laid, None, &url);
        assert_eq!(pictures.keys.len(), 2 * (EAGER_BACKGROUNDS + 2));
        // One whose text finds no room to be noted is counted once, however
        // often a layout names it.
        let term = pictures.term.try_clone().unwrap();
        let full = term.charge(term.limit() - term.used()).unwrap();
        let one = crate::made::laid("<div style='height:1px;background:url(/x.png)'></div>");
        for _ in 0..3 {
            pictures.gather(&one, None, &url);
            assert_eq!(pictures.count(|_| true, |_| true).large, 1);
        }
        drop(full);
        pictures.gather(&laid, None, &url);
        assert!(pictures.stop());
        let count = pictures.count(|_| true, |_| true);
        assert_eq!(count.alone, 0, "a click opens no background");
        assert_eq!(
            (count.of, count.not, count.large, count.stopped, count.out),
            (EAGER_BACKGROUNDS + 2, EAGER_BACKGROUNDS + 2, 0, true, false)
        );
        assert!(!pictures.out());
    }

    /// Of the pictures past the bound, a drawing is only not shown, and a
    /// click opens an image alone, but not one in a link.
    #[test]
    fn pictures_past_the_bound_are_said_by_what_a_click_does() {
        let url = Url::parse("https://bg.example/p").unwrap();
        for (beyond, large, alone) in [
            ("<svg width=4 height=4></svg>", 0, 0),
            ("<a href=/x><img src=/a.png></a>", 1, 0),
            ("<img src=/a.png>", 1, 1),
        ] {
            let page = Budget::new(64 << 20).unwrap();
            let within = "<svg width=4 height=4></svg>".repeat(MAX_PICTURES);
            let laid = crate::made::laid(&format!("{within}{beyond}"));
            let env = Environment::default();
            let pictures = Pictures::new(laid.tree(), &url, &page, 96 << 10, FIT_WORK, &env)
                .unwrap()
                .unwrap();
            assert_eq!(pictures.entries.len(), MAX_PICTURES);
            let count = pictures.count(|_| true, |_| true);
            assert_eq!((count.of, count.not), (MAX_PICTURES + 1, 1), "{beyond}");
            assert_eq!((count.large, count.alone), (large, alone), "{beyond}");
            assert_eq!(pictures.count(|_| true, |_| false).alone, 0, "{beyond}");
        }
    }

    fn windowed(laid: &Laid) -> Pictures {
        Pictures::new(
            laid.tree(),
            &Url::parse("https://example.org/t").unwrap(),
            &Budget::new(64 << 20).unwrap(),
            12 << 20,
            FIT_WORK,
            &Environment::default(),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_pending_viewport_scan_survives_a_choice_change() {
        let laid = crate::made::laid("<img srcset='a 1x, b 2x'>");
        let mut pictures = windowed(&laid);
        pictures.looked(&laid);
        assert!(!pictures.window.scan);
        let _pressure = pictures.term.charge(pictures.term.limit() / 2).unwrap();
        pictures.looked(&laid);
        pictures.rechoose(
            laid.tree(),
            &Environment {
                width: 421.,
                ..Environment::default()
            },
        );
        assert!(pictures.window.scan);
    }

    #[test]
    fn a_release_batch_leaves_out_pictures_awaiting_a_replacement() {
        let laid = crate::made::laid(
            "<img srcset='a 1x, b 2x'><img src=c><img src=d><div style='height:5000px'></div>",
        );
        let mut pictures = windowed(&laid);
        pictures.window.inherit();
        pictures.choices[0].lower = true;
        let body = png(2, 2);
        for entry in pictures.entries.iter_mut() {
            let Outcome::Shown(inline) =
                decoded(&body, None, (1., 1.), &pictures.term, &pictures.inbox, true)
            else {
                panic!("small PNG");
            };
            entry.state = State::Shown { inline, came: 0 };
        }
        let mut sizes = None;
        pictures.viewport(&laid, 2000, |old| {
            if let Dropped::Inlines(batch) = old {
                sizes = Some((batch.len(), batch.capacity()));
            }
        });
        assert_eq!(sizes, Some((2, 2)));
        assert!(matches!(pictures.entries[0].state, State::Shown { .. }));
    }

    #[test]
    fn extended_galleries_bound_repeated_source_input() {
        let laid = crate::made::laid(&format!(
            "<picture><source srcset=x sizes='{}'>{}</picture>",
            "s".repeat((MAX_SHARED_SOURCES / 256) - 1),
            "<img src=y>".repeat(280)
        ));
        let pictures = windowed(&laid);
        assert_eq!(pictures.entries.len(), 256);
        assert_eq!(pictures.past.images, 24);
    }

    #[test]
    fn picture_eviction_batches_the_lane_and_a_refused_layout_goes_idle() {
        let laid = crate::made::laid(&format!(
            "<style>img{{width:2px;height:2px}}</style>{}<div style='height:5000px'></div>",
            "<img src=/x>".repeat(140)
        ));
        let mut pictures = windowed(&laid);
        let body = png(2, 2);
        for entry in pictures.entries.iter_mut() {
            let Outcome::Shown(inline) =
                decoded(&body, None, (1., 1.), &pictures.term, &pictures.inbox, true)
            else {
                panic!("small PNG");
            };
            entry.state = State::Shown { inline, came: 0 };
        }
        let mut released = Vec::new();
        pictures.viewport(&laid, 2000, |old| released.push(old));
        assert_eq!(released.len(), 1);
        assert!(matches!(released.first(),Some(Dropped::Inlines(list)) if list.len() == 140));
        assert!(pictures.busy());
        pictures.settle(Some(&laid), drop);
        assert!(!pictures.stop());
        assert!(pictures.busy());
        // The old layout stays on screen when its successor is refused.
        pictures.viewport(&laid, 2000, drop);
        assert!(!pictures.busy());
        assert!(!pictures.stop());
        assert!(!pictures.busy());
    }

    #[test]
    fn a_picture_size_follows_sizes_until_a_different_source_is_chosen() {
        let laid = crate::made::laid("<img sizes='50vw' srcset='a.png 640w, b.png 1600w'>");
        let mut pictures = windowed(&laid);
        let node = laid.tree().all_pictures()[0];
        let body = png(100, 50);
        let Outcome::Shown(inline) =
            decoded(&body, None, (1., 1.), &pictures.term, &pictures.inbox, true)
        else {
            panic!("small PNG");
        };
        pictures.entries[0].state = State::Shown { inline, came: 0 };
        let term = pictures.term.try_clone().unwrap();
        let hold = term.charge(term.limit() / 2).unwrap();
        pictures.viewport(&laid, 2000, drop);
        drop(hold);
        let page = Budget::new(1 << 20).unwrap();
        for (width, natural) in [(1280., 100), (640., 50)] {
            let env = Environment {
                width,
                ..Environment::default()
            };
            pictures.rechoose(laid.tree(), &env);
            let set = pictures.set(laid.tree(), &env, &page).unwrap();
            assert!(set.get(node).is_none());
            assert_eq!(set.intrinsic(node).unwrap().width, Some(natural * 64));
        }
        let env = Environment {
            width: 1600.,
            ..Environment::default()
        };
        pictures.rechoose(laid.tree(), &env);
        let set = pictures.set(laid.tree(), &env, &page).unwrap();
        assert!(set.intrinsic(node).is_none());
    }

    #[test]
    fn after_a_relayout_a_scroll_resumes_lookahead_and_hidden_images_count_as_shown() {
        let laid = crate::made::laid(&format!(
            "<style>body{{margin:0}} img{{display:block}}</style><div style='height:530px'></div>\
             <img src=y><div style='display:none'>{}</div>",
            "<img src=x>".repeat(MAX_PICTURES)
        ));
        let mut p = windowed(&laid);
        let term = p.term.try_clone().unwrap();
        let hold = term.charge(term.limit() / 2).unwrap();
        p.viewport(&laid, 1, drop);
        let count = p.count(|_| true, |_| true);
        assert_eq!(
            (count.shown, count.not, count.large, count.out),
            (MAX_PICTURES, 1, 0, false)
        );
        drop(hold);
        p.looked(&laid);
        p.viewport(&laid, 2, drop);
        assert!(matches!(p.entries[0].state, State::Wanted));
        assert!(p.wanted());
    }

    /// A drawing in the page that found no room is not said to be too large
    /// to show here, as an image that did not is: there is no other place.
    #[test]
    fn a_drawing_refused_for_room_is_only_not_shown() {
        let url = Url::parse("https://bg.example/p").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let laid = crate::made::laid("<svg width=4 height=4></svg><img src=/a.png>");
        let env = Environment::default();
        let mut pictures = Pictures::new(laid.tree(), &url, &page, 16 << 20, FIT_WORK, &env)
            .unwrap()
            .unwrap();
        for why in [Why::Room, Why::Large] {
            for entry in pictures.entries.iter_mut() {
                entry.state = State::Refused(why);
            }
            let count = pictures.count(|_| true, |_| true);
            assert_eq!((count.of, count.not), (2, 2));
            assert_eq!((count.large, count.alone), (1, 1), "{why:?}");
            let count = pictures.count(|_| true, |_| false);
            assert_eq!((count.large, count.alone), (1, 0), "{why:?}");
        }
    }

    /// A URL is found among those named by its key, each lookup charged
    /// its bytes and `URL_READ`, a unit each entry of its key walked past
    /// and its bytes again for each text of its length compared; none
    /// once `MAX_URL_WORK` is spent, so a layout naming many long URLs,
    /// distinct, alike or colliding, reads at most that much.
    #[test]
    fn naming_is_found_by_key_within_its_work() {
        let url = Url::parse("https://bg.example/p").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let laid = crate::made::laid("<p>x");
        let env = Environment::default();
        let mut pictures = Pictures::new_with(
            laid.tree(),
            &url,
            &page,
            16 << 20,
            FIT_WORK,
            &env,
            true,
            None,
        )
        .unwrap()
        .unwrap();
        let long = "z".repeat(16 << 10);
        // Keys sharing its long prefix and length, its own among them.
        for n in 0..256 {
            let text = format!("{}{n:03}", &long[3..]);
            let hash = url_key(None, &text);
            pictures
                .keys
                .try_push(Key {
                    sheet: None,
                    text: BudgetString::copy(&pictures.term, &text).unwrap(),
                    at: None,
                    hash,
                })
                .unwrap();
        }
        pictures.keys.sort_unstable_by_key(|key| key.hash);
        let held = format!("{}{:03}", &long[3..], 7);
        let mut work = MAX_URL_WORK;
        assert!(matches!(
            pictures.named(None, &held, &mut work),
            Some(Named::Before(_))
        ));
        assert_eq!(MAX_URL_WORK - work, 2 * held.len() + URL_READ + 1);
        let mut work = MAX_URL_WORK;
        assert!(matches!(
            pictures.named(Some(0), &held, &mut work),
            Some(Named::New(_))
        ));
        assert_eq!(MAX_URL_WORK - work, held.len() + URL_READ);
        // Named again and again, as a layout of many boxes of distinct
        // values naming one URL would: within the work, then none.
        let mut work = MAX_URL_WORK;
        let mut found = 0;
        while pictures.named(None, &held, &mut work).is_some() {
            found += 1;
        }
        assert_eq!(found, MAX_URL_WORK / (2 * held.len() + URL_READ + 1));
        assert_eq!(work, 0);
        // Keys colliding with a text's, of other lengths: a unit each
        // walked past, no text compared.
        let absent = "absent.png";
        for n in 0..100 {
            let text = "q".repeat(n + 11);
            pictures
                .keys
                .try_push(Key {
                    sheet: None,
                    text: BudgetString::copy(&pictures.term, &text).unwrap(),
                    at: None,
                    hash: url_key(None, absent),
                })
                .unwrap();
        }
        pictures.keys.sort_unstable_by_key(|key| key.hash);
        let mut work = MAX_URL_WORK;
        assert!(matches!(
            pictures.named(None, absent, &mut work),
            Some(Named::New(_))
        ));
        assert_eq!(MAX_URL_WORK - work, absent.len() + URL_READ + 100);
    }

    /// A painting again taken for the picture still shown is kept to
    /// replace it at the next settle, counted as come, and its box is not
    /// asked for again; one for a picture since replaced is let go, its
    /// box asked for again for the picture now shown.
    #[test]
    fn a_stale_painting_again_is_let_go() {
        let url = Url::parse("https://again.example/").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let laid = crate::made::laid("<img src=/a.svg>");
        let env = Environment::default();
        let mut pictures = Pictures::new(laid.tree(), &url, &page, 16 << 20, FIT_WORK, &env)
            .unwrap()
            .unwrap();
        let shown = |pictures: &Pictures| match decoded(
            SVG,
            Some("image/svg+xml"),
            (1.0, 1.0),
            &pictures.term,
            &pictures.inbox,
            true,
        ) {
            Outcome::Shown(inline) => inline,
            Outcome::Refused(_) => panic!("refused"),
        };
        let first = shown(&pictures);
        pictures.entries[0].state = State::Shown {
            inline: first,
            came: 5,
        };
        pictures.came = 5;
        pictures.settled = 5;
        let put = |pictures: &Pictures, came, (inline, short, work): (bool, bool, bool)| {
            let repainted = Repainted {
                at: 0,
                came,
                laid: (96, 48),
                look: None,
                inline: inline.then(|| shown(pictures)),
                short,
                work,
            };
            assert!(pictures.inbox.put_repainted(repainted).is_none());
        };
        put(&pictures, 4, (true, false, false));
        pictures.repaint_at = Some(0);
        let mut gone = 0;
        assert!(pictures.repainted(10, |_| gone += 1));
        assert_eq!((gone, pictures.came), (1, 5));
        assert!(pictures.agains[0].arrived.is_none());
        assert_eq!(pictures.agains[0].done, None);
        assert_eq!(pictures.repaint_at, None);
        assert_eq!(pictures.batch_from, None);
        put(&pictures, 5, (true, false, false));
        assert!(pictures.repainted(10, |_| gone += 1));
        assert_eq!((gone, pictures.came), (1, 6));
        assert_eq!(pictures.agains[0].done, Some(((96, 48), None)));
        assert!(pictures.agains[0].arrived.is_some());
        assert_eq!(pictures.batch_from, Some(10));
        assert!(!pictures.repainted(10, |_| gone += 1));
        pictures.settle(None, |_| gone += 1);
        assert_eq!(gone, 2);
        assert_eq!(pictures.batch_from, None);
        assert!(matches!(
            pictures.entries[0].state,
            State::Shown { came: 6, .. }
        ));
        // Painted lower for its room: asked again once for that box, then
        // done however it comes.
        pictures.agains[0].done = None;
        put(&pictures, 6, (true, true, false));
        assert!(pictures.repainted(20, |_| gone += 1));
        assert_eq!(pictures.agains[0].done, None);
        assert_eq!(pictures.agains[0].reasked, Some(((96, 48), None)));
        pictures.settle(None, |_| gone += 1);
        put(&pictures, 7, (true, true, false));
        assert!(pictures.repainted(30, |_| gone += 1));
        assert_eq!(pictures.agains[0].done, Some(((96, 48), None)));
        pictures.settle(None, |_| gone += 1);
        // Refused for its work, done until its work is given again; for
        // anything else, done.
        pictures.agains[0].done = None;
        put(&pictures, 8, (false, false, true));
        assert!(pictures.repainted(40, |_| gone += 1));
        assert_eq!(pictures.agains[0].done, Some(((96, 48), None)));
        assert!(pictures.agains[0].for_work);
        put(&pictures, 8, (false, false, false));
        assert!(pictures.repainted(40, |_| gone += 1));
        assert!(!pictures.agains[0].for_work);
        assert_eq!(pictures.came, 8);
    }

    /// A painting again come for another box than the one the layout
    /// shown lays its picture in, though that box's copy was refused, is
    /// let go at the settle, the picture shown kept, and its box asked for
    /// again should the page come back to it.
    #[test]
    fn a_painting_again_for_another_box_than_a_refused_ones_is_let_go() {
        let url = Url::parse("https://again.example/").unwrap();
        let page = Budget::new(256 << 20).unwrap();
        let made = td_page::pipeline::markup_page(
            crate::made::markup(&page, "<img src=/a.svg width=50 height=30>"),
            crate::made::WANT,
            &mut crate::made::measure(crate::made::WANT),
            &AtomicBool::new(false),
            &page,
        )
        .unwrap();
        let node = made.tree.pictures()[0];
        let env = Environment::default();
        // No work for a copy: its box's is refused.
        let mut pictures = Pictures::new(&made.tree, &url, &page, 16 << 20, 0, &env)
            .unwrap()
            .unwrap();
        let first = match decoded(
            SVG,
            Some("image/svg+xml"),
            (1.0, 1.0),
            &pictures.term,
            &pictures.inbox,
            true,
        ) {
            Outcome::Shown(inline) => inline,
            Outcome::Refused(_) => panic!("refused"),
        };
        pictures.entries[0].state = State::Shown {
            inline: first,
            came: 1,
        };
        pictures.came = 1;
        pictures.settled = 1;
        let want = td_page::page::Want {
            pictures: 1,
            ..crate::made::WANT
        };
        let set = pictures.set(&made.tree, &env, &page).unwrap();
        let laid = td_page::pipeline::again(
            td_page::pipeline::Again {
                pictures: Some(set),
                ..crate::document::tests::again_of(&made, want)
            },
            &mut crate::made::measure(want),
            &AtomicBool::new(false),
        )
        .unwrap()
        .laid
        .unwrap();
        assert!(laid.refused(node));
        assert_eq!(laid.laid_box(node), Some((50, 30)));
        repaint(repaint_job(&pictures.inbox, &pictures.term, (96, 48)));
        pictures.repaint_at = Some(0);
        assert!(pictures.repainted(10, |_| {}));
        assert_eq!(pictures.agains[0].done, Some(((96, 48), None)));
        let mut gone = 0;
        pictures.settle(Some(&laid), |_| gone += 1);
        assert_eq!(gone, 1);
        assert!(pictures.agains[0].arrived.is_none());
        assert_eq!(pictures.shown_pixels(0), Some((24, 12)));
        assert_eq!(pictures.agains[0].done, None);
    }

    /// A drawing painted again for its box in another color, for another
    /// scale, or for another CSS size its device pixels round alike, than
    /// the layout shown gives it is let go at the settle, the picture
    /// shown kept; one for that look takes its place.
    #[test]
    fn a_drawing_painted_again_for_another_look_is_let_go() {
        const BLUE: [u8; 4] = [0, 0, 255, 255];
        const RED: [u8; 4] = [255, 0, 0, 255];
        let url = Url::parse("https://color.example/").unwrap();
        let page = Budget::new(256 << 20).unwrap();
        let made = td_page::pipeline::markup_page(
            crate::made::markup(
                &page,
                "<body style=margin:0><p style='margin:0;color:#0000ff'>\
                 <svg width=4 height=4><rect width=4 height=4 fill=currentColor /></svg>",
            ),
            crate::made::WANT,
            &mut crate::made::measure(crate::made::WANT),
            &AtomicBool::new(false),
            &page,
        )
        .unwrap();
        let node = made.tree.pictures()[0];
        let env = Environment::default();
        let shown_blue = || {
            let mut pictures = Pictures::new(&made.tree, &url, &page, 16 << 20, 0, &env)
                .unwrap()
                .unwrap();
            let (Outcome::Shown(first), _) = drawn(
                &made.tree,
                node,
                (&DrawingStyle::plain(BLUE), None),
                1.0,
                &pictures.term,
                &pictures.inbox,
            ) else {
                panic!("refused");
            };
            pictures.entries[0].state = State::Shown {
                inline: first,
                came: 1,
            };
            pictures.entries[0].look = Some(Look {
                variables: [0; 2],
                color: BLUE,
                scale: 1.0,
                viewport: Some((4.0, 4.0)),
            });
            pictures.came = 1;
            pictures.settled = 1;
            pictures
        };
        let want = td_page::page::Want {
            pictures: 1,
            ..crate::made::WANT
        };
        let set = shown_blue().set(&made.tree, &env, &page).unwrap();
        let laid = td_page::pipeline::again(
            td_page::pipeline::Again {
                pictures: Some(set),
                ..crate::document::tests::again_of(&made, want)
            },
            &mut crate::made::measure(want),
            &AtomicBool::new(false),
        )
        .unwrap()
        .laid
        .unwrap();
        assert_eq!(laid.laid_box(node), Some((4, 4)));
        assert_eq!(laid.color(node), Some(BLUE));
        assert_eq!(laid.laid_size(node), Some((4.0, 4.0)));
        // Painted in red, for scale 2, or for 4.25 CSS px, its box's
        // pixels the same: let go. In blue for scale 1 at 4, the
        // layout's look: taken.
        for (color, scale, viewport, came) in [
            (RED, 1, (4.0, 4.0), 1),
            (BLUE, 2, (4.0, 4.0), 1),
            (BLUE, 1, (4.25, 4.0), 1),
            (BLUE, 1, (4.0, 4.0), 2),
        ] {
            let viewport = Some(viewport);
            let mut pictures = shown_blue();
            repaint(Repaint {
                owed: Reowed {
                    inbox: pictures.inbox.try_clone().unwrap(),
                    at: 0,
                    came: 1,
                    laid: (4, 4),
                    look: Some(Look {
                        variables: [0; 2],
                        color,
                        scale: f64::from(scale),
                        viewport,
                    }),
                    armed: true,
                },
                source: Source::Drawing(
                    made.tree.try_clone().unwrap(),
                    node,
                    DrawingStyle::plain(color),
                ),
                object: (4.0, 4.0),
                scale: 1.0,
                pixels: (4, 4),
                least: td_picture::LEAST_SHARE,
                density: 1.0,
                term: pictures.term.try_clone().unwrap(),
            });
            pictures.repaint_at = Some(0);
            assert!(pictures.repainted(10, |_| {}));
            let mut gone = 0;
            pictures.settle(Some(&laid), |_| gone += 1);
            assert_eq!(gone, 1);
            let State::Shown { came: now, .. } = &pictures.entries[0].state else {
                panic!("not shown");
            };
            let blue = Look {
                variables: [0; 2],
                color: BLUE,
                scale: 1.0,
                viewport: Some((4.0, 4.0)),
            };
            assert_eq!((pictures.entries[0].look, *now), (Some(blue), came));
        }
    }

    /// `markup`'s one drawing laid, and its pictures made with a term of
    /// 16 MiB, each anew; `page` holds the tree.
    fn drawing_page(markup: &str, page: &Budget) -> td_page::pipeline::Page {
        td_page::pipeline::markup_page(
            crate::made::markup(page, markup),
            crate::made::WANT,
            &mut crate::made::measure(crate::made::WANT),
            &AtomicBool::new(false),
            page,
        )
        .unwrap()
    }

    /// The first drawing of `made` painted on this thread as its batch
    /// would be, from `pictures`: its answer and the box it was read for.
    fn batched(
        pictures: &mut Pictures,
        made: &td_page::pipeline::Page,
    ) -> (Outcome, Option<(f32, f32)>) {
        let laid = made.laid.as_ref().unwrap();
        let (job, last) = pictures.batch(&made.tree, laid, 0).unwrap();
        assert_eq!(last, 0);
        decode_drawings(job);
        let mut places = pictures.inbox.places.lock().unwrap();
        match std::mem::replace(&mut places[0], Place::Taken) {
            Place::Ready(outcome, read) => (outcome, read),
            _ => panic!("not answered"),
        }
    }

    /// A drawing laid with a width alone whose reading read its box, by a
    /// `<style media>`, is read again at the box its ratio gives only
    /// with its bytes left to read again: with exactly one reading's
    /// left, it is measured, a clear pixel and its ratio, for the box it
    /// was asked, and painted again once laid; with two, painted there.
    #[test]
    fn a_drawing_read_again_at_its_ratios_box_reads_its_bytes_again() {
        let url = Url::parse("https://bytes.example/").unwrap();
        let page = Budget::new(256 << 20).unwrap();
        let made = drawing_page(
            "<body style=margin:0><svg viewBox='0 0 10 10' style=width:150px>\
             <style media='(max-width: 20px)'>rect { fill: #ff0000 }</style>\
             <rect width=10 height=10 fill=#0000ff /></svg>",
            &page,
        );
        let node = made.tree.pictures()[0];
        let env = Environment::default();
        let fresh = || {
            Pictures::new(&made.tree, &url, &page, 16 << 20, 0, &env)
                .unwrap()
                .unwrap()
        };
        let length = drawing_markup(&made.tree, node, &fresh().term)
            .unwrap()
            .len() as u64;
        for (left, pixels, read) in [
            (length, (1, 1), (150.0, 0.0)),
            (2 * length, (150, 150), (150.0, 150.0)),
        ] {
            let mut pictures = fresh();
            pictures.inbox.read.store(left, Ordering::SeqCst);
            let (Outcome::Shown(inline), got) = batched(&mut pictures, &made) else {
                panic!("refused at {left}");
            };
            let picture = inline.picture();
            assert_eq!((picture.width, picture.height), pixels, "{left}");
            assert_eq!(got, Some(read), "{left}");
            assert!(inline.intrinsic().ratio.is_some(), "{left}");
            assert_eq!(pictures.inbox.read.load(Ordering::SeqCst), 0, "{left}");
        }
    }

    /// A drawing laid with a width alone, its ratio's box past what is
    /// left of the page's paint work at every halving, still comes with
    /// its ratio, a clear pixel for the box it was asked, so its layout
    /// lays it at its own box, 2000 by 10 under its `max-height`, painted
    /// again for that.
    #[test]
    fn a_drawing_its_ratios_box_refused_comes_with_its_ratio() {
        let url = Url::parse("https://ratio.example/").unwrap();
        let page = Budget::new(256 << 20).unwrap();
        let made = drawing_page(
            "<body style=margin:0><svg viewBox='0 0 10 10' style='width:2000px;max-height:10px'>\
             <rect width=10 height=10 fill=#0000ff /></svg>",
            &page,
        );
        let laid = made.laid.as_ref().unwrap();
        let node = made.tree.pictures()[0];
        assert_eq!(
            laid.replaced()
                .find(|&(n, ..)| n == node)
                .map(|(_, w, h)| (w, h)),
            Some((2000.0, 0.0))
        );
        let env = Environment::default();
        let mut pictures = Pictures::new(&made.tree, &url, &page, 16 << 20, 0, &env)
            .unwrap()
            .unwrap();
        pictures.inbox.paint.store(1000, Ordering::SeqCst);
        let (Outcome::Shown(inline), read) = batched(&mut pictures, &made) else {
            panic!("refused");
        };
        let picture = inline.picture();
        assert_eq!((picture.width, picture.height), (1, 1));
        assert_eq!(read, Some((2000.0, 0.0)));
        assert_eq!(
            inline
                .intrinsic()
                .ratio
                .and_then(td_layout::block::ratio_of),
            Some(1.0)
        );
    }

    /// A drawing measured only, its painting at its ratio's box refused
    /// for the page's paint work, is laid at 3000 by 4000 with no copy of
    /// its clear pixel, which would hold 48 MB of its 64 MiB term, and is
    /// painted again down to `LEAST_SHARE`: whole, in that term's room.
    #[test]
    fn a_measured_drawing_is_laid_with_no_copy_and_painted_whole() {
        let url = Url::parse("https://measured.example/").unwrap();
        let page = Budget::new(512 << 20).unwrap();
        let made = drawing_page(
            "<body style=margin:0><svg viewBox='0 0 3 4' style=width:3000px>\
             <rect width=3 height=4 fill=#0000ff /></svg>",
            &page,
        );
        let node = made.tree.pictures()[0];
        let env = Environment::default();
        let mut pictures = Pictures::new(&made.tree, &url, &page, 64 << 20, FIT_WORK, &env)
            .unwrap()
            .unwrap();
        pictures.inbox.paint.store(1000, Ordering::SeqCst);
        let first = made.laid.as_ref().unwrap();
        let (job, _) = pictures.batch(&made.tree, first, 0).unwrap();
        decode_drawings(job);
        assert!(pictures.take());
        pictures.settled = pictures.came;
        let State::Shown { inline, .. } = &pictures.entries[0].state else {
            panic!("not shown");
        };
        assert_eq!(inline.blank(), Some(td_page::inline::Blank::Measured));
        let want = td_page::page::Want {
            pictures: 1,
            ..crate::made::WANT
        };
        let set = pictures.set(&made.tree, &env, &page).unwrap();
        let laid = td_page::pipeline::again(
            td_page::pipeline::Again {
                pictures: Some(set),
                ..crate::document::tests::again_of(&made, want)
            },
            &mut crate::made::measure(want),
            &AtomicBool::new(false),
        )
        .unwrap()
        .laid
        .unwrap();
        assert_eq!(laid.laid_box(node), Some((3000, 4000)));
        assert!(laid.measured(node) && laid.fitted(node).is_none());
        assert_eq!(laid.copies(), 0);
        let next = pictures.repaint_next(&laid).unwrap();
        assert_eq!(next.least, td_picture::LEAST_SHARE);
        repaint(pictures.repaint_job(&laid, &made.tree, &next).unwrap());
        pictures.repaint_at = Some(0);
        assert!(pictures.repainted(10, |_| {}));
        let (inline, _) = pictures.agains[0].arrived.as_ref().unwrap();
        let picture = inline.picture();
        assert_eq!((picture.width, picture.height), (3000, 4000));
        assert_eq!(inline.blank(), None);
    }

    /// A narrow drawing measured only is painted again down to
    /// `LEAST_SHARE`, as one refused a copy is, not to the least its clear
    /// pixel's share of its 8 by 128 box would give, 3/8: given work
    /// enough only for an eighth of that box, it is painted there, at 1 by
    /// 16, not refused for want of the work a half would take.
    #[test]
    fn a_narrow_measured_drawing_is_painted_again_at_an_eighth() {
        let url = Url::parse("https://narrow.example/").unwrap();
        let page = Budget::new(512 << 20).unwrap();
        let made = drawing_page(
            "<body style=margin:0><svg viewBox='0 0 1 16' style=width:8px>\
             <rect width=1 height=16 fill=#0000ff /></svg>",
            &page,
        );
        let node = made.tree.pictures()[0];
        let env = Environment::default();
        let mut pictures = Pictures::new(&made.tree, &url, &page, 64 << 20, FIT_WORK, &env)
            .unwrap()
            .unwrap();
        pictures.inbox.paint.store(0, Ordering::SeqCst);
        let first = made.laid.as_ref().unwrap();
        let (job, _) = pictures.batch(&made.tree, first, 0).unwrap();
        decode_drawings(job);
        assert!(pictures.take());
        pictures.settled = pictures.came;
        let want = td_page::page::Want {
            pictures: 1,
            ..crate::made::WANT
        };
        let set = pictures.set(&made.tree, &env, &page).unwrap();
        let laid = td_page::pipeline::again(
            td_page::pipeline::Again {
                pictures: Some(set),
                ..crate::document::tests::again_of(&made, want)
            },
            &mut crate::made::measure(want),
            &AtomicBool::new(false),
        )
        .unwrap()
        .laid
        .unwrap();
        assert_eq!(laid.laid_box(node), Some((8, 128)));
        assert!(laid.measured(node));
        // Enough for an eighth's 16 pixels, short of a quarter's 64 on
        // the half of it a quarter is lent and of a half's 256 on all.
        pictures.inbox.repaint.store(512, Ordering::SeqCst);
        let next = pictures.repaint_next(&laid).unwrap();
        assert_eq!(next.least, td_picture::LEAST_SHARE);
        repaint(pictures.repaint_job(&laid, &made.tree, &next).unwrap());
        pictures.repaint_at = Some(0);
        assert!(pictures.repainted(10, |_| {}));
        let (inline, _) = pictures.agains[0].arrived.as_ref().unwrap();
        let picture = inline.picture();
        assert_eq!((picture.width, picture.height), (1, 16));
    }

    /// A batch of drawings short of room for the index of their boxes is
    /// refused for its room, as one short of room for itself is, at each
    /// step of the pictures' room: never handed on with drawings left
    /// with no box, to be painted at their natural sizes.
    #[test]
    fn a_drawing_batch_short_of_room_for_its_boxes_is_refused() {
        let url = Url::parse("https://boxes.example/").unwrap();
        let page = Budget::new(256 << 20).unwrap();
        let made = td_page::pipeline::markup_page(
            crate::made::markup(
                &page,
                "<body style=margin:0><svg width=4 height=4></svg>\
                 <svg width=5 height=5></svg><svg width=6 height=6></svg>",
            ),
            crate::made::WANT,
            &mut crate::made::measure(crate::made::WANT),
            &AtomicBool::new(false),
            &page,
        )
        .unwrap();
        let laid = made.laid.as_ref().unwrap();
        let env = Environment::default();
        let base = (0..)
            .map(|shift| 1usize << shift)
            .find(|&term| Pictures::new(&made.tree, &url, &page, term, 0, &env).is_ok())
            .unwrap()
            / 2;
        let (mut refused, mut handed) = (0, 0);
        for term in base..base + (64 << 10) {
            let Ok(Some(mut pictures)) = Pictures::new(&made.tree, &url, &page, term, 0, &env)
            else {
                continue;
            };
            match pictures.batch(&made.tree, laid, 0) {
                Some((job, last)) => {
                    assert_eq!(last, 2);
                    assert!(
                        job.each.iter().all(|drawn| drawn.object.is_some()),
                        "{term}"
                    );
                    handed += 1;
                    for drawn in job.each {
                        drawn.owed.disarm();
                    }
                    if handed > 8 {
                        break;
                    }
                }
                None => {
                    let state = &pictures.entries[0].state;
                    assert!(matches!(state, State::Refused(Why::Room)), "{term}");
                    refused += 1;
                }
            }
        }
        assert!(refused > 0 && handed > 0, "{refused} {handed}");
    }

    /// Refused for its room beside those come, a picture waits for the
    /// relayout laying them all: one landing while some are still to be
    /// laid does not end the wait.
    #[test]
    fn a_wait_for_room_ends_with_a_relayout_laying_all_come() {
        let url = Url::parse("https://room.example/").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let laid = crate::made::laid("<img src=/a.svg>");
        let env = Environment::default();
        let mut pictures = Pictures::new(laid.tree(), &url, &page, 16 << 20, FIT_WORK, &env)
            .unwrap()
            .unwrap();
        pictures.came = 2;
        pictures.settled = 1;
        pictures.room_wait = true;
        pictures.agains[0].after_settle = true;
        pictures.looked(&laid);
        assert!(pictures.room_wait);
        assert!(pictures.agains[0].after_settle);
        pictures.settled = 2;
        pictures.looked(&laid);
        assert!(!pictures.room_wait);
        assert!(!pictures.agains[0].after_settle);
    }

    /// A refusal for room taken after the settle made while it was out,
    /// and after that settle's relayout landed, or with that relayout
    /// refused so none lands: the next `repaint`, with all come laid,
    /// ends the wait, though no `looked` does.
    #[test]
    fn a_wait_for_room_ends_at_the_next_repaint_with_all_laid() {
        let url = Url::parse("https://room.example/").unwrap();
        let page = Budget::new(256 << 20).unwrap();
        let made = td_page::pipeline::markup_page(
            crate::made::markup(&page, "<img src=/a.svg>"),
            crate::made::WANT,
            &mut crate::made::measure(crate::made::WANT),
            &AtomicBool::new(false),
            &page,
        )
        .unwrap();
        let laid = made.laid.as_ref().unwrap();
        let env = Environment::default();
        let mut pictures = Pictures::new(laid.tree(), &url, &page, 16 << 20, FIT_WORK, &env)
            .unwrap()
            .unwrap();
        let first = match decoded(
            SVG,
            Some("image/svg+xml"),
            (1.0, 1.0),
            &pictures.term,
            &pictures.inbox,
            true,
        ) {
            Outcome::Shown(inline) => inline,
            Outcome::Refused(_) => panic!("refused"),
        };
        pictures.entries[0].state = State::Shown {
            inline: first,
            came: 1,
        };
        // Posted at 1 laid; 2 laid while it was out; its relayout landed.
        pictures.came = 2;
        pictures.settled = 2;
        pictures.posted_settled = 1;
        pictures.repaint_at = Some(0);
        pictures.looked(laid);
        let refused = Repainted {
            at: 0,
            came: 1,
            laid: (96, 48),
            look: None,
            inline: None,
            short: true,
            work: false,
        };
        assert!(pictures.inbox.put_repainted(refused).is_none());
        assert!(pictures.repainted(10, |_| {}));
        assert!(pictures.room_wait);
        assert!(pictures.agains[0].after_settle);
        let root = Budget::new(64 << 20).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        let with = Repainter {
            renderer: &renderer,
            tree: &made.tree,
            laid,
        };
        pictures.repaint(&with, 20);
        assert!(!pictures.room_wait);
        assert!(!pictures.agains[0].after_settle);
        // With one come still to be laid, it waits for that settle.
        pictures.room_wait = true;
        pictures.came = 3;
        pictures.repaint(&with, 30);
        assert!(pictures.room_wait);
    }

    /// A fetched SVG keeps its body to paint again, charged to the page's
    /// bodies: none past `REPAINT_BODY`, none past what `REPAINT_BODIES`
    /// has left, and a `data:` one none.
    #[test]
    fn an_svg_keeps_its_body_within_its_limits() {
        let bodies = Budget::new(REPAINT_BODIES).unwrap();
        let most = vec![b'x'; REPAINT_BODY];
        assert!(kept(&most, &bodies).is_some());
        assert!(kept(&most[..REPAINT_BODY - 1], &bodies).is_some());
        let past = vec![b'x'; REPAINT_BODY + 1];
        assert!(kept(&past, &bodies).is_none());
        // The page's bodies nearly full: one more is not kept.
        let small = Budget::new(REPAINT_BODY + REPAINT_BODY / 2).unwrap();
        let first = kept(&most, &small).unwrap();
        assert!(kept(&most, &small).is_none());
        drop(first);
        assert!(kept(&most, &small).is_some());
        // Through a decoding: kept, charged to the inbox's bodies.
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let Outcome::Shown(inline) =
            decoded(SVG, Some("image/svg+xml"), (1.0, 1.0), &term, &inbox, true)
        else {
            panic!("refused");
        };
        assert_eq!(inline.source().unwrap().as_slice(), SVG);
        assert!(inbox.bodies.used() >= SVG.len());
        let Outcome::Shown(data) =
            decoded(SVG, Some("image/svg+xml"), (1.0, 1.0), &term, &inbox, false)
        else {
            panic!("refused");
        };
        assert!(data.source().is_none());
        let long = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'><!--{}--></svg>",
            "x".repeat(REPAINT_BODY)
        );
        let Outcome::Shown(long) = decoded(
            long.as_bytes(),
            Some("image/svg+xml"),
            (1.0, 1.0),
            &term,
            &inbox,
            true,
        ) else {
            panic!("refused");
        };
        assert!(long.source().is_none());
    }

    /// A declared SVG is painted at its natural size at the window's
    /// scale, and laid at its natural size in CSS px, halved for a `2x`
    /// candidate's; markup declared anything else is refused.
    #[test]
    fn a_declared_svg_is_painted_at_the_windows_scale() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        for ((density, scale), size, laid) in [
            ((1.0, 1.0), (24, 12), (24, 12)),
            ((1.0, 2.0), (48, 24), (24, 12)),
            ((2.0, 2.0), (48, 24), (12, 6)),
        ] {
            let Outcome::Shown(inline) = decoded(
                SVG,
                Some("image/svg+xml"),
                (density, scale),
                &term,
                &inbox,
                true,
            ) else {
                panic!("refused at {scale}");
            };
            let picture = inline.picture();
            assert_eq!((picture.width, picture.height), size);
            assert_eq!(picture.bgra[..4], [0, 0, 255, 255]);
            let intrinsic = inline.intrinsic();
            let laid = td_layout::block::IntrinsicSize::picture_px(laid.0, laid.1);
            assert_eq!(
                (intrinsic.width, intrinsic.height),
                (laid.width, laid.height)
            );
        }
        // A fractional size is laid as it is, not as its pixels.
        let fractional = b"<svg xmlns='http://www.w3.org/2000/svg' width='7.5' height='12'/>";
        let Outcome::Shown(inline) = decoded(
            fractional,
            Some("image/svg+xml"),
            (1.0, 1.0),
            &term,
            &inbox,
            true,
        ) else {
            panic!("refused");
        };
        let laid = inline.intrinsic();
        assert_eq!((laid.width, laid.height), (Some(480), Some(768)));
        for kind in [None, Some("text/xml"), Some("image/png")] {
            assert!(matches!(
                decoded(SVG, kind, (1.0, 1.0), &term, &inbox, true),
                Outcome::Refused(Why::Failed)
            ));
        }
    }

    /// A `data:` SVG, percent-encoded or base64, is painted as a fetched
    /// one; one declared anything else is no picture.
    #[test]
    fn a_data_svg_is_painted_in_either_encoding() {
        let term = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let percent = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20\
                       width='4'%20height='4'%3E%3Crect%20width='4'%20height='4'/%3E%3C/svg%3E";
        let base64 = "data:image/svg+xml;base64,PHN2ZyB4bWxucz0naHR0cDovL3d3dy53My5vcmcv\
                      MjAwMC9zdmcnIHdpZHRoPSc0JyBoZWlnaHQ9JzQnPjxyZWN0IHdpZHRoPSc0JyBoZWln\
                      aHQ9JzQnLz48L3N2Zz4=";
        let xml = percent.replacen("image/svg+xml", "text/xml", 1);
        for (url, shown) in [(percent, true), (base64, true), (xml.as_str(), false)] {
            let (essence, bytes) = td_page::gather::data(url, &term).unwrap().unwrap().unwrap();
            let outcome = decoded(&bytes, Some(essence), (1.0, 1.0), &term, &inbox, true);
            match outcome {
                Outcome::Shown(inline) => {
                    assert!(shown, "{url}");
                    assert_eq!(inline.picture().width, 4);
                    assert!(inline.picture().bgra.chunks(4).all(|p| p[3] == 255));
                }
                Outcome::Refused(why) => assert!(!shown && why == Why::Failed, "{url}"),
            }
        }
    }

    /// Each SVG spends from its page's paint work, each attempt at most
    /// `PICTURE_PAINT_WORK` and all of them `PICTURE_PAINT_TOTAL`. One past
    /// an attempt's work is painted at a lower scale, laid at its natural
    /// size all the same; with too little left even at its least it is
    /// refused as failed, every charge returned; and one whose page has
    /// gone is stopped there.
    #[test]
    fn an_svgs_painting_is_bounded_by_its_pages_work_and_stopped_as_it_goes() {
        let term = Budget::new(64 << 20).unwrap();
        let base = term.used();
        let inbox = empty_inbox();
        let left = |inbox: &Inbox| inbox.paint.load(Ordering::SeqCst);
        let shown = |inbox: &Inbox| {
            matches!(
                decoded(SVG, Some("image/svg+xml"), (1.0, 1.0), &term, inbox, true),
                Outcome::Shown(_)
            )
        };
        assert!(shown(&inbox));
        let one = PAGE_PAINT_WORK - left(&inbox);
        assert!(one > 0 && one < PICTURE_PAINT_WORK);
        assert!(shown(&inbox));
        assert_eq!(left(&inbox), PAGE_PAINT_WORK - 2 * one);
        // Too little left to clear its least share: refused unpainted.
        inbox.paint.store(2, Ordering::SeqCst);
        assert!(!shown(&inbox));
        assert_eq!(left(&inbox), 2);
        assert_eq!(term.used(), base);
        // Past one attempt's work at scale two, and at one: painted lower,
        // laid at its natural size, within its total.
        let costly = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024'>{}</svg>",
            "<rect width='1024' height='1024' fill-opacity='0.5'/>".repeat(64)
        );
        let pictures = Budget::new(64 << 20).unwrap();
        let inbox = empty_inbox();
        let Outcome::Shown(inline) = decoded(
            costly.as_bytes(),
            Some("image/svg+xml"),
            (1.0, 2.0),
            &pictures,
            &inbox,
            true,
        ) else {
            panic!("refused");
        };
        assert!(inline.picture().width < 1024, "{}", inline.picture().width);
        let laid = inline.intrinsic();
        assert_eq!(
            (laid.width, laid.height),
            (Some(1024 * 64), Some(1024 * 64))
        );
        let spent = PAGE_PAINT_WORK - left(&inbox);
        assert!(
            spent > PICTURE_PAINT_WORK && spent <= PICTURE_PAINT_TOTAL,
            "{spent}"
        );
        drop(inline);
        assert_eq!(pictures.used(), base);
        let gone = empty_inbox();
        gone.close();
        assert!(!shown(&gone));
        assert_eq!(term.used(), base);
    }

    /// An SVG of 200 stroked boxes, 800 by 600 CSS px.
    fn diagram() -> String {
        let mut boxes = String::new();
        for at in 0..200 {
            let (x, y) = ((at % 20) * 40, (at / 20) * 60);
            boxes.push_str(&format!(
                "<rect x='{x}' y='{y}' width='36' height='50' fill='#dbe7f5' \
                 stroke='#1c71d8' stroke-width='2'/>"
            ));
        }
        format!("<svg xmlns='http://www.w3.org/2000/svg' width='800' height='600'>{boxes}</svg>")
    }

    /// A page with less left than a picture costs at its full scale has it
    /// painted lower, not refused having spent the rest: an attempt that
    /// may be halved after is lent half of what is left.
    #[test]
    fn a_nearly_spent_page_paints_its_svg_lower() {
        let term = Budget::new(64 << 20).unwrap();
        let diagram = diagram();
        let paint = |inbox: &Inbox| {
            decoded(
                diagram.as_bytes(),
                Some("image/svg+xml"),
                (1.0, 2.0),
                &term,
                inbox,
                true,
            )
        };
        let inbox = empty_inbox();
        let Outcome::Shown(full) = paint(&inbox) else {
            panic!("refused");
        };
        assert_eq!(full.picture().width, 1600);
        let cost = PAGE_PAINT_WORK - inbox.paint.load(Ordering::SeqCst);
        drop(full);
        let spent = empty_inbox();
        spent.paint.store(cost * 2 / 3, Ordering::SeqCst);
        let Outcome::Shown(lower) = paint(&spent) else {
            panic!("refused");
        };
        assert!(lower.picture().width < 1600);
        let laid = lower.intrinsic();
        assert_eq!((laid.width, laid.height), (Some(800 * 64), Some(600 * 64)));
    }

    /// `PICTURE_PAINT_TOTAL` funds a full-window gradient at scale two at
    /// scale one: refused at two, its one op reckoned past what it is lent,
    /// and lent half of what is left of its total at one, which must pass
    /// that painting's 49 Mi. Of 96 Mi, half would not.
    #[test]
    fn a_full_window_gradient_falls_to_scale_one_within_its_total() {
        let term = Budget::new(crate::memory::PICTURES).unwrap();
        let gradient = "<svg xmlns='http://www.w3.org/2000/svg' width='1920' height='1080'>\
                        <defs><linearGradient id='g'><stop offset='0' stop-color='#1a5fb4'/>\
                        <stop offset='1' stop-color='#c061cb'/></linearGradient></defs>\
                        <rect width='1920' height='1080' fill='url(#g)'/></svg>";
        let inbox = empty_inbox();
        let Outcome::Shown(inline) = decoded(
            gradient.as_bytes(),
            Some("image/svg+xml"),
            (1.0, 2.0),
            &term,
            &inbox,
            true,
        ) else {
            panic!("refused");
        };
        assert_eq!(inline.picture().width, 1920);
        let spent = PAGE_PAINT_WORK - inbox.paint.load(Ordering::SeqCst);
        assert!(spent > 49 << 20 && spent <= PICTURE_PAINT_TOTAL, "{spent}");
    }

    /// A picture too costly at every scale stops within
    /// `PICTURE_PAINT_TOTAL`, and a mid-size one after it still shows.
    #[test]
    fn one_svg_spends_at_most_its_total_of_its_pages_work() {
        let term = Budget::new(64 << 20).unwrap();
        let hostile = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024'>{}</svg>",
            "<rect width='2048' height='2048' fill-opacity='0.5'/>".repeat(1024)
        );
        let inbox = empty_inbox();
        assert!(matches!(
            decoded(
                hostile.as_bytes(),
                Some("image/svg+xml"),
                (1.0, 2.0),
                &term,
                &inbox,
                true
            ),
            Outcome::Refused(Why::Failed)
        ));
        let spent = PAGE_PAINT_WORK - inbox.paint.load(Ordering::SeqCst);
        assert!(spent <= PICTURE_PAINT_TOTAL, "{spent}");
        let Outcome::Shown(after) = decoded(
            diagram().as_bytes(),
            Some("image/svg+xml"),
            (1.0, 2.0),
            &term,
            &inbox,
            true,
        ) else {
            panic!("refused");
        };
        assert_eq!(after.intrinsic().width, Some(800 * 64));
    }

    /// A painting spends from its page's budget without taking it: the
    /// window thread sees all of it while the painting is under way, and
    /// what it spent is charged as the spending drops, a panic's
    /// unwinding among the ways; one given again meanwhile is charged,
    /// never below none.
    #[test]
    fn a_painting_spends_its_pages_work_as_it_ends() {
        let page = AtomicU64::new(1000);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut spending = Spending::of(&page);
            assert_eq!(page.load(Ordering::SeqCst), 1000);
            spending.left -= 300;
            panic!("in the painter");
        }));
        assert!(unwound.is_err());
        assert_eq!(page.load(Ordering::SeqCst), 700);
        drop(Spending::of(&page));
        assert_eq!(page.load(Ordering::SeqCst), 700);
        let mut spending = Spending::of(&page);
        spending.left -= 100;
        page.store(PAGE_SVG_WORK, Ordering::SeqCst);
        drop(spending);
        assert_eq!(page.load(Ordering::SeqCst), PAGE_SVG_WORK - 100);
        let mut spending = Spending::of(&page);
        spending.left = 0;
        page.store(5, Ordering::SeqCst);
        drop(spending);
        assert_eq!(page.load(Ordering::SeqCst), 0);
    }

    /// A full-window SVG, 3840 by 2160 pixels at scale two, is painted
    /// within a page's pictures term: its pixels, 31.6 MiB, and the
    /// painter's scratch fit. One that needs a layer as large again is
    /// painted at scale one, laid the same; charges returned once let go.
    #[test]
    fn a_full_window_svg_fits_the_pictures_term_and_its_layer_at_a_lower_scale() {
        let term = Budget::new(crate::memory::PICTURES).unwrap();
        let base = term.used();
        let inbox = empty_inbox();
        let body = |inner: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='1920' height='1080'>{inner}</svg>"
            )
        };
        let plain = body("<rect width='1920' height='1080' fill='red'/>");
        let layered = body(
            "<g opacity='0.5'><rect width='1920' height='1080' fill='red'/>\
             <rect width='960' height='1080' fill='blue'/></g>",
        );
        for (body, pixels) in [(plain, (3840, 2160)), (layered, (1920, 1080))] {
            let Outcome::Shown(inline) = decoded(
                body.as_bytes(),
                Some("image/svg+xml"),
                (1.0, 2.0),
                &term,
                &inbox,
                true,
            ) else {
                panic!("refused");
            };
            assert_eq!((inline.picture().width, inline.picture().height), pixels);
            let laid = inline.intrinsic();
            assert_eq!(
                (laid.width, laid.height),
                (Some(1920 * 64), Some(1080 * 64))
            );
            drop(inline);
            assert_eq!(term.used(), base);
        }
    }

    /// The SVG pictures DESIGN.md §10's budget table is measured over.
    fn typical_svgs() -> Vec<(&'static str, String)> {
        let svg = |root: &str, inner: &str| {
            format!("<svg xmlns='http://www.w3.org/2000/svg' {root}>{inner}</svg>")
        };
        let icon = svg(
            "width='48' height='48' viewBox='0 0 48 48'",
            "<defs><linearGradient id='g' x1='0' y1='0' x2='0' y2='1'>\
             <stop offset='0' stop-color='#8ff0a4'/><stop offset='1' stop-color='#26a269'/>\
             </linearGradient></defs>\
             <circle cx='24' cy='24' r='20' fill='url(#g)' stroke='#1c71d8' stroke-width='2'/>\
             <rect x='14' y='14' width='20' height='20' rx='3' fill='#fff' opacity='0.8'/>\
             <path d='M16 24 L22 30 L33 18' fill='none' stroke='#000' stroke-width='3'/>",
        );
        let mut small = String::new();
        for at in 0..40 {
            let (x, y) = ((at % 8) * 72 + 10, (at / 8) * 76 + 10);
            small.push_str(&format!(
                "<rect x='{x}' y='{y}' width='60' height='40' rx='4' fill='#dbe7f5' \
                 stroke='#1c71d8' stroke-width='1.5'/>"
            ));
        }
        for at in 0..30 {
            let (x, y) = ((at % 6) * 100 + 40, (at / 6) * 76 + 50);
            small.push_str(&format!(
                "<path d='M{x} {y} C{} {} {} {} {} {}' fill='none' stroke='#555'/>",
                x + 20,
                y + 20,
                x + 40,
                y + 10,
                x + 60,
                y + 26
            ));
        }
        for at in 0..10 {
            small.push_str(&format!(
                "<circle cx='{}' cy='380' r='8' fill='#e01b24'/>",
                at * 60 + 30
            ));
        }
        let ground = "<defs><linearGradient id='g'><stop offset='0' stop-color='#1a5fb4'/>\
                      <stop offset='1' stop-color='#c061cb'/></linearGradient></defs>";
        let hero = svg(
            "width='1200' height='600'",
            &format!(
                "{ground}<rect width='1200' height='600' fill='url(#g)'/>\
                 <circle cx='300' cy='300' r='200' fill='#fff' opacity='0.3'/>\
                 <circle cx='800' cy='200' r='150' fill='#fff' opacity='0.2'/>\
                 <path d='M0 500 C300 400 600 600 1200 450 L1200 600 L0 600 Z' \
                 fill='#241f31' opacity='0.6'/>"
            ),
        );
        let full = svg(
            "width='1920' height='1080'",
            &format!("{ground}<rect width='1920' height='1080' fill='url(#g)'/>"),
        );
        let hostile = svg(
            "width='1024' height='1024'",
            &"<rect width='2048' height='2048' fill-opacity='0.5'/>".repeat(1024),
        );
        vec![
            ("a 48 px icon", icon),
            ("a 600x400 diagram", svg("width='600' height='400'", &small)),
            ("an 800x600 diagram of 200 boxes", diagram()),
            ("a 1200x600 hero", hero),
            ("a 1920x1080 gradient", full),
            ("1024 translucent 2048 px squares", hostile),
        ]
    }

    /// What reading a page's SVG pictures costs the render thread before
    /// any is painted, each read as one picture of a page is, with one
    /// unit of paint work, as many as `MAX_PICTURES`, `PAGE_SVG_READ` and
    /// `PAGE_SVG_WORK` let a page have read: children stepped over, the
    /// costliest of td-svg's work for the unit; attributes and depth,
    /// which its work does not count; a diagram as a tool exports one;
    /// sheets of universal rules over rects; unknown character
    /// references, which td-html reads as text; half references and half
    /// a sheet. Each page's time, td-svg's work it spent, and how its
    /// first picture's reading ended. Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_svg_reading() {
        let fit = |unit: &str, bytes: usize| unit.repeat(bytes / unit.len());
        let rects = |bytes: usize| fit("<rect width='1' height='1'/>", bytes);
        let rules = |count: usize, bytes: usize| {
            let sheet = format!("<style>{}</style>", "*{fill:red}".repeat(count));
            format!("{sheet}{}", rects(bytes.saturating_sub(sheet.len())))
        };
        let references =
            |unit: &str, bytes: usize| format!("<desc>{}</desc>", fit(unit, bytes - 20));
        let half = |bytes: usize| {
            let text = references("&CounterClockwiseContourIntegra ", bytes / 2);
            format!("{text}{}", rules(500, bytes / 2))
        };
        let most = td_picture::MAX_SVG_BODY - 200;
        // Each child stepped over is a unit of td-svg's work, its
        // costliest for its bytes: a group of empty comments used 24 by
        // 24 by 24 times.
        let stepped = {
            let mut defs = format!("<defs><g id='l0'>{}</g>", "<!>".repeat(1100));
            for n in 1..=3 {
                let uses = format!("<use href='#l{}'/>", n - 1).repeat(24);
                defs.push_str(&format!("<g id='l{n}'>{uses}</g>"));
            }
            format!("{defs}</defs><use href='#l3'/>")
        };
        let attributes = |bytes: usize| {
            let tag: String = (0..255).map(|n| format!(" a{n}='0'")).collect();
            fit(&format!("<rect{tag}/>"), bytes)
        };
        let deep = |bytes: usize| format!("{}{}", "<g>".repeat(58), fit("</x>", bytes - 200));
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
        // A drawing as a diagram tool exports one: groups, styled paths
        // of curves, and text.
        let diagram = |bytes: usize| {
            let unit = "<g transform='translate(10 20)'><path style='fill:#dbe7f5;stroke:#1c71d8;\
                        stroke-width:1.5' d='M10 10 C20 20 40 5 60 26 S90 40 120 10 L130 60 \
                        Q140 70 150 60 Z'/><text x='12' y='30' font-size='12'>label</text></g>";
            fit(unit, bytes)
        };
        for (name, inner) in [
            ("stepped children", stepped),
            ("element visits", visits),
            ("formatting clones, 18 KiB", clones),
            ("runs of <, 1 MiB", fit("<", most)),
            ("255 short attributes a tag, 32 KiB", short(32 << 10)),
            ("255 short attributes a tag, 1 MiB", short(most)),
            ("<body> of 255 short attributes, 32 KiB", bodies(32 << 10)),
            ("<body> of 255 short attributes, 1 MiB", bodies(most)),
            ("255 attributes a tag, 1 MiB", attributes(most)),
            ("255 attributes a tag, 32 KiB", attributes(32 << 10)),
            ("58 deep and end tags, 1 MiB", deep(most)),
            ("diagram, 256 KiB", diagram(256 << 10)),
            ("rules over rects, 16 KiB", rules((16 << 10) / 22, 16 << 10)),
            ("rules over rects, 24 KiB", rules((24 << 10) / 22, 24 << 10)),
            ("rules over rects, 32 KiB", rules((32 << 10) / 22, 32 << 10)),
            ("rules over rects, 48 KiB", rules((48 << 10) / 22, 48 << 10)),
            ("rules reaching td-svg's work, 64 KiB", rules(500, 64 << 10)),
            (
                "unknown references, 8 KiB",
                references("&CounterClockwiseContourIntegra ", 8 << 10),
            ),
            (
                "unknown references, 32 KiB",
                references("&CounterClockwiseContourIntegra ", 32 << 10),
            ),
            (
                "unknown references, 1 MiB",
                references("&notanentity;", most),
            ),
            ("half references, 24 KiB", half(24 << 10)),
            ("half references, 32 KiB", half(32 << 10)),
            ("half references, 1 MiB", half(most)),
        ] {
            let body = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'>{inner}</svg>"
            );
            assert!(body.len() <= td_picture::MAX_SVG_BODY, "{name}");
            let ended = {
                let term = Budget::new(crate::memory::PICTURES).unwrap();
                let mut work = 1;
                match picture::paint_inline(
                    body.as_bytes(),
                    &term,
                    (1.0, None, td_picture::LEAST_SHARE),
                    (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL, &mut work, &mut {
                        u64::MAX
                    }),
                    &AtomicBool::new(false),
                    None,
                ) {
                    Ok(_) => "painted".to_string(),
                    Err(e) => format!("{e:?}"),
                }
            };
            let inbox = empty_inbox();
            let term = Budget::new(crate::memory::PICTURES).unwrap();
            let mut read = 0;
            let started = std::time::Instant::now();
            for _ in 0..MAX_PICTURES {
                if inbox.read.load(Ordering::SeqCst) < body.len() as u64
                    || inbox.svg_work.load(Ordering::SeqCst) == 0
                {
                    break;
                }
                inbox.paint.store(1, Ordering::SeqCst);
                drop(decoded(
                    body.as_bytes(),
                    Some("image/svg+xml"),
                    (1.0, 1.0),
                    &term,
                    &inbox,
                    false,
                ));
                read += 1;
            }
            let took = started.elapsed();
            let work = PAGE_SVG_WORK - inbox.svg_work.load(Ordering::SeqCst);
            println!(
                "{name}: {read} x {} KiB, {took:.2?}, {:.1} Mi of td-svg's work ({ended})",
                body.len() >> 10,
                work as f64 / f64::from(1u32 << 20),
            );
        }
    }

    /// The host measurement behind DESIGN.md §10's SVG budget table: each
    /// typical picture's work and time painted once at scales 1 and 2,
    /// unbounded, and how many of it one page shows under td-web's terms,
    /// at its full scale and lower, before one is refused. Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_svg_pages() {
        for (name, body) in typical_svgs() {
            for scale in [1.0, 2.0] {
                let term = Budget::new(256 << 20).unwrap();
                let mut work = u64::MAX;
                let started = std::time::Instant::now();
                let painted = picture::paint_inline(
                    body.as_bytes(),
                    &term,
                    (scale, None, td_picture::LEAST_SHARE),
                    (u64::MAX, u64::MAX, &mut work, &mut { u64::MAX }),
                    &AtomicBool::new(false),
                    None,
                );
                let took = started.elapsed();
                let cost = (u64::MAX - work) as f64 / f64::from(1u32 << 20);
                let inbox = empty_inbox();
                let pictures = Budget::new(crate::memory::PICTURES).unwrap();
                let (mut whole, mut lower) = (0, 0);
                while whole + lower < MAX_PICTURES {
                    match decoded(
                        body.as_bytes(),
                        Some("image/svg+xml"),
                        (1.0, scale),
                        &pictures,
                        &inbox,
                        true,
                    ) {
                        Outcome::Shown(inline) => {
                            let full = (inline.picture().width as f64)
                                >= (painted.as_ref().map_or(0, |p| p.picture.width) as f64);
                            if full {
                                whole += 1;
                            } else {
                                lower += 1;
                            }
                        }
                        Outcome::Refused(_) => break,
                    }
                }
                println!(
                    "{name}\tscale {scale}\t{cost:.2} Mi\t{took:.1?}\t{:.2} ns/unit\tpage: {whole} whole, {lower} lower",
                    took.as_nanos() as f64 / (cost * f64::from(1u32 << 20)),
                );
            }
        }
    }

    /// The host measurement behind DESIGN.md §10's painting again: each
    /// typical picture, first painted at its natural size, painted again
    /// as the window would at a 1600 by 900 CSS px box at scale 1 and 2,
    /// under the pictures term, the layout shown holding the old pixels'
    /// copy fitted to the box (none where the box is a whole multiple of
    /// them): the work spent of `PAGE_REPAINT_WORK`, the time, the pixels
    /// it comes in, the term held before it and with the new beside, and,
    /// for one painted lower for its room, the same once more with the old
    /// and its copy let go. Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_repaints() {
        let mib = |bytes: usize| bytes as f64 / f64::from(1u32 << 20);
        for (name, body) in typical_svgs() {
            for scale in [1usize, 2] {
                let term = Budget::new(crate::memory::PICTURES).unwrap();
                let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
                let Outcome::Shown(mut old) = decoded(
                    body.as_bytes(),
                    Some("image/svg+xml"),
                    (1.0, scale as f64),
                    &term,
                    &inbox,
                    true,
                ) else {
                    println!("{name}\tscale {scale}\trefused at first");
                    continue;
                };
                let laid = (1600 * scale, 900 * scale);
                let factor = td_page::page::copy_factor(laid.0, laid.1, &term);
                let target = (laid.0.div_ceil(factor), laid.1.div_ceil(factor));
                let mut line = format!("{name}\tscale {scale}");
                for round in 0..2 {
                    let pixels = (old.picture().width, old.picture().height);
                    let whole = old.factor(laid.0, laid.1).is_some()
                        || old.painted_for() == Some(laid)
                            && [1, 2, 4, 8].iter().any(|&k| {
                                let k = factor * k;
                                pixels == (laid.0.div_ceil(k), laid.1.div_ceil(k))
                            });
                    let copy = (!whole).then(|| term.charge(target.0 * target.1 * 4).unwrap());
                    let held = term.used();
                    let mut job = repaint_job(&inbox, &term, laid);
                    job.source = Source::Body(old.source().unwrap().try_clone().unwrap());
                    job.object = ((1600) as f64, 900.0);
                    job.scale = scale as f64 / factor as f64;
                    job.least = repaint_least(pixels, target);
                    inbox.repaint.store(PAGE_REPAINT_WORK, Ordering::SeqCst);
                    let started = std::time::Instant::now();
                    repaint(job);
                    let took = started.elapsed();
                    let spent = PAGE_REPAINT_WORK - inbox.repaint.load(Ordering::SeqCst);
                    let done = taken(&inbox).unwrap();
                    let both = term.used();
                    let work = spent as f64 / f64::from(1u32 << 20);
                    let Some(new) = done.inline else {
                        line.push_str(&format!("\trefused, {work:.2} Mi, {took:.1?}"));
                        break;
                    };
                    line.push_str(&format!(
                        "\t{}x{}{}, {work:.2} Mi, {took:.1?}, {:.1} MiB held, {:.1} with it",
                        new.picture().width,
                        new.picture().height,
                        if done.short { " short" } else { "" },
                        mib(held),
                        mib(both),
                    ));
                    drop(copy);
                    old = new;
                    if !done.short || round == 1 {
                        break;
                    }
                }
                println!("{line}");
            }
        }
    }

    /// The host measurement of decoding (DESIGN.md §10, "Memory"): each
    /// picture file in `TD_WEB_CORPUS` decoded as an inline picture is,
    /// under a term with room: its size, the work charged for it and the
    /// resident peak's growth decoding it, the peak reset first. A
    /// process a picture: `TD_WEB_ONLY` names its file. Release build.
    #[test]
    #[ignore = "host measurement: TD_WEB_CORPUS, release build"]
    fn measure_decoding() {
        let dir = std::path::PathBuf::from(std::env::var_os("TD_WEB_CORPUS").unwrap());
        let only = std::env::var("TD_WEB_ONLY").unwrap();
        let kib = |name: &str| -> usize {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with(name)).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        let body = std::fs::read(dir.join(&only)).unwrap();
        let format = td_picture::declared_format(None, &body).unwrap();
        let plan = picture::plan(format, &body).unwrap();
        let work = picture::work(&plan, body.len());
        let term = Budget::new(1 << 30).unwrap();
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
        let before = kib("VmRSS:");
        let started = std::time::Instant::now();
        let decoded = picture::decode_inline(format, &body, &term);
        let took = started.elapsed();
        let peak = kib("VmHWM:").saturating_sub(before) * 1024;
        match decoded {
            Ok((picture, _)) => println!(
                "{only}\t{}x{}\tbody {}\twork {}\tpeak {}\tratio {:.2}\t{took:.1?}",
                picture.width,
                picture.height,
                body.len(),
                work,
                peak,
                peak as f64 / work as f64,
            ),
            Err(why) => println!("{only}\trefused {why}"),
        }
    }

    /// Each picture has its own place: an answer is never lost, and one
    /// put twice, or after the page has gone, is given back.
    #[test]
    fn each_picture_is_answered_once_and_none_after_its_page_has_gone() {
        let inbox = empty_inbox();
        for at in 0..MAX_PICTURES {
            assert!(inbox.put(at, Outcome::Refused(Why::Failed)).is_none());
        }
        assert!(inbox.put(3, Outcome::Refused(Why::Room)).is_some());
        assert!(inbox
            .put(MAX_PICTURES, Outcome::Refused(Why::Room))
            .is_some());
        inbox.clear();
        assert!(inbox.gone.load(Ordering::SeqCst));
        let places = inbox.places.lock().unwrap();
        assert!(places.0.is_none());
        drop(places);
        assert!(inbox.put(0, Outcome::Refused(Why::Failed)).is_some());
    }

    /// A refusal put for a picture no ask is out for, as a thread that
    /// failed to start once put, is let go: a picture shown stays shown
    /// and one wanted again stays wanted.
    #[test]
    fn a_refusal_no_ask_is_out_for_is_let_go() {
        let laid = crate::made::laid("<img src=/a.png srcset='/b.png 2x'><img src=/c.png>");
        let url = Url::parse("https://stale.example/").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let mut pictures = Pictures::new(
            laid.tree(),
            &url,
            &page,
            16 << 20,
            FIT_WORK,
            &Environment::default(),
        )
        .unwrap()
        .unwrap();
        let held = inbox(&pictures);
        let shown = decoded(&png(2, 2), None, (1.0, 1.0), &pictures.term, &held, true);
        pictures.entries[0].state = State::Asked;
        assert!(held.put(0, shown).is_none());
        assert!(pictures.take());
        assert!(held.rearm(0));
        assert!(held.put(0, Outcome::Refused(Why::Failed)).is_none());
        assert!(held.put(1, Outcome::Refused(Why::Failed)).is_none());
        assert!(pictures.take());
        assert!(matches!(pictures.entries[0].state, State::Shown { .. }));
        assert!(matches!(pictures.entries[1].state, State::Wanted));
        assert_eq!(pictures.refused(0), None);
        assert_eq!(pictures.refused(1), None);
        let renderer = crate::document::Renderer::start(None).unwrap();
        renderer.let_go(crate::document::Dropped::Pictures(pictures));
    }

    /// An answer owed is put once: answered, it is owed no more, so its
    /// drop puts no `Failed` after it, which an answer taken and its
    /// place emptied to be asked again would take. Dropped unanswered,
    /// it puts `Failed`, once. Before, an answer's drop put again.
    #[test]
    fn an_answer_owed_is_put_once() {
        let inbox = BudgetShared::new(&Budget::new(1 << 20).unwrap(), empty_inbox()).unwrap();
        let owed = |at| Owed {
            pending: None,
            at,
            inbox: inbox.try_clone().unwrap(),
            armed: true,
        };
        PUTS.with(|puts| puts.set(0));
        owed(0).answer(Outcome::Refused(Why::Room));
        assert_eq!(PUTS.with(std::cell::Cell::get), 1);
        drop(owed(1));
        assert_eq!(PUTS.with(std::cell::Cell::get), 2);
        let places = inbox.places.lock().unwrap();
        assert!(matches!(
            places[0],
            Place::Ready(Outcome::Refused(Why::Room), None)
        ));
        assert!(matches!(
            places[1],
            Place::Ready(Outcome::Refused(Why::Failed), None)
        ));
        drop(places);
        // Emptied to be asked again, it holds what the new ask puts.
        assert!(inbox.rearm(0));
        owed(0).answer(Outcome::Refused(Why::Skipped));
        let places = inbox.places.lock().unwrap();
        assert!(matches!(
            places[0],
            Place::Ready(Outcome::Refused(Why::Skipped), None)
        ));
    }

    /// A picture with a pixel not opaque is blended, and charged so; an
    /// opaque one is copied.
    #[test]
    fn a_picture_knows_whether_it_is_opaque() {
        let inbox = empty_inbox();
        let term = Budget::new(64 << 20).unwrap();
        for (body, opaque) in [(png(3, 2), true), (picture::tests::GIF.to_vec(), false)] {
            let Outcome::Shown(inline) = decoded(&body, None, (1.0, 1.0), &term, &inbox, true)
            else {
                panic!("not shown");
            };
            assert_eq!(inline.opaque(), opaque);
            let work = &mut FIT_WORK.clone();
            let copy = inline
                .fit(5, 5, &term, work, &AtomicBool::new(false))
                .unwrap();
            assert_eq!(copy.opaque(), opaque);
        }
    }

    /// A picture come and never taken goes with its pictures, though a
    /// fetch thread still holds their inbox; and an answer owed is put
    /// failed as it drops, unless it was answered or handed back.
    #[test]
    fn what_the_inbox_holds_goes_with_the_pictures() {
        let laid = crate::made::laid("<img src=/a.png><img src=/b.png>");
        let url = Url::parse("https://inbox.example/").unwrap();
        let told = watch("https://inbox.example/");
        let page = Budget::new(64 << 20).unwrap();
        let mut pictures = Pictures::new(
            laid.tree(),
            &url,
            &page,
            16 << 20,
            FIT_WORK,
            &Environment::default(),
        )
        .unwrap()
        .unwrap();
        // Each asked for, as an answer is put only for an ask.
        for entry in pictures.entries.iter_mut() {
            entry.state = State::Asked;
        }
        let held = inbox(&pictures);
        let outcome = decoded(&png(2, 2), None, (1.0, 1.0), &pictures.term, &held, true);
        assert!(matches!(outcome, Outcome::Shown(_)));
        assert!(held.put(0, outcome).is_none());
        // Owed and dropped: failed. Handed back: owed no more.
        drop(Owed {
            pending: None,
            at: 1,
            inbox: inbox(&pictures),
            armed: true,
        });
        assert!(pictures.take());
        assert_eq!(pictures.refused(1), Some(Why::Failed));
        assert_eq!(pictures.refused(0), None);
        drop(pictures);
        let pictures = Pictures::new(
            laid.tree(),
            &url,
            &page,
            16 << 20,
            FIT_WORK,
            &Environment::default(),
        )
        .unwrap()
        .unwrap();
        let held = inbox(&pictures);
        let outcome = decoded(&png(2, 2), None, (1.0, 1.0), &pictures.term, &held, true);
        assert!(held.put(0, outcome).is_none());
        Owed {
            pending: None,
            at: 1,
            inbox: inbox(&pictures),
            armed: true,
        }
        .disarm();
        drop(pictures);
        let drops: Vec<_> = told.try_iter().map(|(what, _)| what).collect();
        // Each `Pictures` tells as its drop begins, then lets its entries
        // go; the second's untaken picture goes as its inbox is cleared.
        assert_eq!(drops, ["pictures", "inline", "inline", "pictures"]);
        assert!(gone(&held));
        assert!(held.put(1, Outcome::Refused(Why::Failed)).is_some());
        drop(held);
    }

    /// A `source`'s type is taken for each format td-web decodes, by its
    /// registered name or the one pages write, and not for AVIF or one it
    /// does not decode.
    #[test]
    fn a_sources_type_names_a_format_decoded() {
        for essence in [
            "image/png",
            "image/x-png",
            "image/jpeg",
            "image/jpg",
            "image/pjpeg",
            "image/gif",
            "image/webp",
        ] {
            assert!(source_type(essence), "{essence}");
        }
        for essence in [
            "image/avif",
            "image/svg+xml",
            "image/jxl",
            "image/x-jpg",
            "",
        ] {
            assert!(!source_type(essence), "{essence}");
        }
    }

    /// A page with no `srcset` keeps no chosen candidates, so its
    /// pictures hold what they held before `srcset` was read, each its
    /// `src`; one `srcset` among them keeps a choice for each.
    #[test]
    fn candidates_are_kept_only_for_a_page_with_a_srcset() {
        let url = Url::parse("https://chosen.example/").unwrap();
        let page = Budget::new(64 << 20).unwrap();
        let env = Environment {
            resolution_dppx: 2.0,
            ..Environment::default()
        };
        let made = |markup: &str| {
            let laid = crate::made::laid(markup);
            let pictures = Pictures::new(laid.tree(), &url, &page, 16 << 20, FIT_WORK, &env)
                .unwrap()
                .unwrap();
            (laid, pictures)
        };
        let (laid, mut bare) = made("<img src=/a.png><img src=/b.svg srcset=' '>");
        assert_eq!(bare.choices.capacity(), 0);
        // A painting again out keeps the window polling until it comes,
        // unless the inbox is closed, by `Escape` or leaving: what it
        // puts is then let go, so it would never come.
        for entry in bare.entries.iter_mut() {
            entry.state = State::Refused(Why::Stopped);
        }
        assert!(!bare.busy());
        bare.repaint_at = Some(1);
        assert!(bare.busy());
        bare.inbox.close();
        assert!(!bare.busy());
        bare.repaint_at = None;
        bare.repaint_wanted = true;
        assert!(!bare.busy());
        // Its bodies kept to paint again are held to `REPAINT_BODIES`
        // of its term, as is each entry's painting again.
        let bodies = REPAINT_BODIES + Budget::metadata_bytes();
        assert_eq!(bare.inbox.bodies.limit(), bodies);
        assert_eq!(bare.agains.as_slice().len(), 2);
        let nodes = laid.tree().pictures();
        assert_eq!(bare.chosen(0), Some(Chosen::src(nodes[0])));
        assert_eq!(bare.chosen_for(nodes[1]), Some(Chosen::src(nodes[1])));
        let (laid, some) = made("<img src=/a.png><img src=/b.png srcset='/c.png 2x, /d.svg 3x'>");
        assert_eq!(some.choices.as_slice().len(), 2);
        let nodes = laid.tree().pictures();
        assert_eq!(some.chosen(0), Some(Chosen::src(nodes[0])));
        let chosen = some.chosen(1).unwrap();
        assert_eq!(laid.tree().candidate(chosen), Some("/c.png"));
        assert_eq!(chosen.density, 2.0);
    }

    /// A page's tree of `markup` in `term`, and its first picture.
    fn drawn_tree(markup: &str, term: &Budget) -> (BudgetShared<Tree>, NodeId) {
        let tree = Tree::parse(markup, td_page::tree::Source::Markup, term).unwrap();
        let node = tree.pictures()[0];
        (BudgetShared::new(term, tree).unwrap(), node)
    }

    /// A job painting drawing `node` of `tree` in `color` at scale 1, for
    /// `inbox`'s picture 0.
    fn drawing_job(
        inbox: &BudgetShared<Inbox>,
        (tree, node): (&BudgetShared<Tree>, NodeId),
        color: [u8; 4],
        term: &Budget,
    ) -> Drawings {
        let mut each = BudgetVec::new(term).unwrap();
        each.try_push(Drawn {
            owed: Owed {
                pending: None,
                at: 0,
                inbox: inbox.try_clone().unwrap(),
                armed: true,
            },
            node,
            style: DrawingStyle::plain(color),
            object: None,
        })
        .map_err(drop)
        .unwrap();
        Drawings {
            tree: tree.try_clone().unwrap(),
            each,
            scale: 1.0,
            term: term.try_clone().unwrap(),
        }
    }

    /// What picture `at` of `inbox` was answered.
    fn answered(inbox: &Inbox, at: usize) -> Outcome {
        let mut places = inbox.places.lock().unwrap();
        match std::mem::replace(&mut places[at], Place::Taken) {
            Place::Ready(outcome, _) => outcome,
            _ => panic!("not answered"),
        }
    }

    /// What `inbox` has left to read, of td-svg's work, and to paint.
    fn first_left(inbox: &Inbox) -> (u64, u64, u64) {
        (
            inbox.read.load(Ordering::SeqCst),
            inbox.svg_work.load(Ordering::SeqCst),
            inbox.paint.load(Ordering::SeqCst),
        )
    }

    const DRAWING: &str = "<p><svg width=4 height=4 viewBox='0 0 4 4'>\
                           <rect width=4 height=4 fill=currentColor /></svg>";

    /// An inline drawing is written out and painted in its box's color,
    /// charged as an SVG picture is: `PAGE_SVG_READ` its markup's length,
    /// `PAGE_SVG_WORK` and the paint work what painting that markup
    /// directly spends of each.
    #[test]
    fn a_drawing_is_charged_its_markups_length_and_td_svgs_work() {
        let term = Budget::new(64 << 20).unwrap();
        let (tree, node) = drawn_tree(DRAWING, &term);
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        let markup = drawing_markup(&tree, node, &term).unwrap();
        decode_drawings(drawing_job(
            &inbox,
            (&tree, node),
            [200, 100, 50, 255],
            &term,
        ));
        let Outcome::Shown(inline) = answered(&inbox, 0) else {
            panic!("refused");
        };
        assert_eq!(inline.picture().bgra[..4], [50, 100, 200, 255]);
        assert_eq!((inline.picture().width, inline.picture().height), (4, 4));
        let (mut paint, mut reading) = (PAGE_PAINT_WORK, PAGE_SVG_WORK);
        picture::paint_inline(
            markup.as_bytes(),
            &term,
            (1.0, None, td_picture::LEAST_SHARE),
            (
                PICTURE_PAINT_WORK,
                PICTURE_PAINT_TOTAL,
                &mut paint,
                &mut reading,
            ),
            &AtomicBool::new(false),
            Some([200, 100, 50, 255]),
        )
        .unwrap();
        assert!(reading < PAGE_SVG_WORK && paint < PAGE_PAINT_WORK);
        let left = first_left(&inbox);
        assert_eq!(left, (PAGE_SVG_READ - markup.len() as u64, reading, paint));
        // Painting again reads from its own, as any SVG's does.
        assert_eq!(inbox.reread.load(Ordering::SeqCst), PAGE_SVG_READ);
        assert_eq!(inbox.svg_rework.load(Ordering::SeqCst), PAGE_SVG_WORK);
    }

    /// An inline drawing painted again at its box is written out again
    /// and painted in its color, charged to painting again's reading
    /// (`reread`, `svg_rework`), keeping no body; the first paintings'
    /// is where it was.
    #[test]
    fn a_drawing_painted_again_charges_its_reading_again() {
        let term = Budget::new(64 << 20).unwrap();
        let (tree, node) = drawn_tree(DRAWING, &term);
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        let markup = drawing_markup(&tree, node, &term).unwrap();
        let job = Repaint {
            source: Source::Drawing(
                tree.try_clone().unwrap(),
                node,
                DrawingStyle::plain([10, 20, 30, 255]),
            ),
            ..repaint_job(&inbox, &term, (8, 8))
        };
        repaint(job);
        let inline = taken(&inbox).unwrap().inline.unwrap();
        assert_eq!((inline.picture().width, inline.picture().height), (8, 8));
        assert!(inline
            .picture()
            .bgra
            .chunks(4)
            .all(|p| p == [30, 20, 10, 255]));
        assert!(inline.source().is_none());
        assert_eq!(
            inbox.reread.load(Ordering::SeqCst),
            PAGE_SVG_READ - markup.len() as u64
        );
        assert!(inbox.svg_rework.load(Ordering::SeqCst) < PAGE_SVG_WORK);
        assert_eq!(
            first_left(&inbox),
            (PAGE_SVG_READ, PAGE_SVG_WORK, PAGE_PAINT_WORK)
        );
        // Inline: one with no viewBox is at its own size in its box's
        // corner, not stretched to it as a picture is.
        let (tree, node) = drawn_tree(
            "<p><svg width=4 height=4><rect width=4 height=4 /></svg>",
            &term,
        );
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        let job = Repaint {
            source: Source::Drawing(
                tree.try_clone().unwrap(),
                node,
                DrawingStyle::plain(td_picture::BLACK),
            ),
            ..repaint_job(&inbox, &term, (8, 8))
        };
        repaint(job);
        let inline = taken(&inbox).unwrap().inline.unwrap();
        let alpha = |x: usize, y: usize| inline.picture().bgra[(y * 8 + x) * 4 + 3];
        assert_eq!((alpha(3, 3), alpha(4, 4), alpha(7, 7)), (255, 0, 0));
    }

    /// With the page's reading short of its markup, or its td-svg work
    /// spent, an inline drawing is refused as an SVG picture is, while a
    /// raster beside it is decoded.
    #[test]
    fn a_drawing_past_the_pages_reading_is_refused() {
        let term = Budget::new(64 << 20).unwrap();
        let (tree, node) = drawn_tree(DRAWING, &term);
        let length = drawing_markup(&tree, node, &term).unwrap().len() as u64;
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        inbox.read.store(length - 1, Ordering::SeqCst);
        decode_drawings(drawing_job(&inbox, (&tree, node), td_picture::BLACK, &term));
        assert!(matches!(answered(&inbox, 0), Outcome::Refused(Why::Failed)));
        assert_eq!(
            first_left(&inbox),
            (length - 1, PAGE_SVG_WORK, PAGE_PAINT_WORK)
        );
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        inbox.svg_work.store(0, Ordering::SeqCst);
        decode_drawings(drawing_job(&inbox, (&tree, node), td_picture::BLACK, &term));
        assert!(matches!(answered(&inbox, 0), Outcome::Refused(Why::Failed)));
        assert_eq!(
            first_left(&inbox),
            (PAGE_SVG_READ - length, 0, PAGE_PAINT_WORK)
        );
        assert!(matches!(
            decoded(
                &png(4, 4),
                Some("image/png"),
                (1.0, 1.0),
                &term,
                &inbox,
                false
            ),
            Outcome::Shown(_)
        ));
    }

    /// A drawing whose markup is past what td-svg reads is not written
    /// past it, and is refused charged nothing: no reading, no td-svg
    /// work, no paint work, and its markup let go.
    #[test]
    fn a_drawing_past_what_td_svg_reads_is_refused_uncharged() {
        let term = Budget::new(64 << 20).unwrap();
        let text = "x".repeat(td_picture::MAX_SVG_BODY);
        let (tree, node) = drawn_tree(&format!("<p><svg><text>{text}</text></svg>"), &term);
        let inbox = BudgetShared::new(&term, empty_inbox()).unwrap();
        assert!(matches!(
            drawing_markup(&tree, node, &term),
            Err(td_page::tree::MarkupRefused::Past)
        ));
        let before = term.used();
        decode_drawings(drawing_job(&inbox, (&tree, node), td_picture::BLACK, &term));
        assert!(matches!(answered(&inbox, 0), Outcome::Refused(Why::Failed)));
        assert_eq!(
            first_left(&inbox),
            (PAGE_SVG_READ, PAGE_SVG_WORK, PAGE_PAINT_WORK)
        );
        assert_eq!(term.used(), before);
    }
}
