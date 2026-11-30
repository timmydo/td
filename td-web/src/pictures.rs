//! A page's inline pictures (DESIGN.md §10, "Subresources" and "Slots"):
//! each `img` with a `src`, a `srcset` or a `picture`'s `source`, in tree
//! order, at most `MAX_PICTURES`, its candidate chosen for the page's
//! environment, and again for a relayout at another width, height or
//! scale, fetched once the page is shown within the window's
//! subresource slots, each on a thread of its own that hands its body
//! to the render thread; decoded there under the page's pictures term;
//! and taken by the window, which lays the page out again for those
//! come, at most once every `PICTURE_SETTLE`. A decoded picture's last
//! drop is the render thread's, as a page's is.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::document::{Dropped, Lane, Renderer};
use crate::fetch::{self, Ask, Failure, Loaded};
use crate::picture::{self, Format};
use crate::subresource::{Slot, Slots};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_html::document::NodeId;
use td_page::inline::{Inline, Set, Shown, Witness, MAX_PICTURES};
use td_page::sources::{self, Attribute, Chosen, Environment};
use td_page::tree::Tree;
use td_url::{Reference, Url};
/// How often, at most, pictures that came lay the page out again, in ms.
pub const PICTURE_SETTLE: u64 = 250;
/// How long a picture's fetch is given, each hop asked within it, so a
/// page's pictures hold the subresource slots no longer.
pub const PICTURE_WAIT: Duration = Duration::from_secs(30);
/// The most of the window's `MAX_SUBRESOURCES` slots pictures take at
/// once: the rest stay free for the next page's sheets, which hold it
/// back from being shown.
pub const PICTURE_SLOTS: usize = 2;
/// The most overlap steps one layout's fitted copies take
/// (`Fitted::fit_exact_cost`): a copy past them keeps its placeholder,
/// so a layout's fitting is bounded whatever its pictures and boxes.
pub const FIT_WORK: u64 = 32 << 20;
/// The most bytes of a picture's body, asked of the service as its limit.
pub const MAX_PICTURE_BODY: u64 = 4 << 20;
/// The most refusals by td's own bounds a picture takes after its first,
/// a page's life long, first asks and replacements alike, each of which
/// may have fetched a body; past them it asks nothing more, not even
/// another holder's candidate that would fit.
pub const MAX_FALLBACKS: u8 = 4;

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
    /// content, too many redirects, a body past `MAX_PICTURE_BODY`, past
    /// `PICTURE_WAIT`; or what came is no picture td-web decodes, or an
    /// SVG its work could not paint even at its least scale.
    Failed,
    /// The pictures term had not the room to decode or keep it.
    Room,
    /// Not fetched: a URL td-web does not take, a `data:` URL that does
    /// not decode.
    Skipped,
    /// `Escape` stopped it before it came.
    Stopped,
    /// An answer only: td-ui's pixel bound refused its size, one of td's
    /// own bounds, which a lower candidate may pass. An entry it leaves
    /// with nothing lower shows `Failed`, as it did before.
    Size,
}

/// Whether `why` is one of td's own bounds refusing what came, a room or
/// a size a lower candidate may fit.
fn bound(why: Why) -> bool {
    matches!(why, Why::Room | Why::Size)
}

/// The refusal an entry shows for `why`.
fn shown(why: Why) -> Why {
    match why {
        Why::Size => Why::Failed,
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
    Ready(Outcome),
    Taken,
}

/// Where a page's picture fetches and decodings answer, and whether the
/// page has gone, which each reads before each hop and before it puts.
pub struct Inbox {
    places: Mutex<[Place; MAX_PICTURES]>,
    gone: AtomicBool,
    /// What is left of `PAGE_PAINT_WORK` for its SVG pictures, spent on
    /// the render thread.
    paint: AtomicU64,
    #[cfg(test)]
    told: Option<Told>,
    #[cfg(test)]
    witness: Option<Witness>,
}

impl Inbox {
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
        #[cfg(test)]
        tests::PUTS.with(|puts| puts.set(puts.get() + 1));
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if self.gone.load(Ordering::SeqCst) {
            return Some(outcome);
        }
        match places.get_mut(at) {
            Some(place @ Place::Empty) => {
                *place = Place::Ready(outcome);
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
            Some(Place::Ready(Outcome::Shown(_))) | None => false,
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
        let left = std::mem::replace(&mut *places, std::array::from_fn(|_| Place::Taken));
        drop(places);
        drop(left);
    }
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
        if !matches!(place, Place::Ready(_)) {
            continue;
        }
        let Place::Ready(outcome) = std::mem::replace(place, Place::Taken) else {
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
            continue;
        };
        match entry.state {
            State::Shown { .. } => choice.next = Some(then),
            _ => {
                entry.state = State::Wanted;
                choice.is = Some(then);
            }
        }
        *next = (*next).min(at);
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
    state: State,
}

/// The window's pictures of the page it shows.
pub struct Pictures {
    entries: BudgetVec<Entry>,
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
    /// The page is `https`: a picture's `http` hop under it is mixed
    /// content.
    https: bool,
    /// The overlap steps a layout's copies may take.
    work: u64,
    /// The next entry to ask for.
    next: usize,
    /// How many have come; how many of them were laid by the last
    /// settle; and when the last relayout came, by the window's clock.
    came: u32,
    settled: u32,
    laid_at: Option<u64>,
    /// `img`s with a `src`, a `srcset` or a `picture`'s `source` past
    /// `MAX_PICTURES`.
    past: usize,
    /// The `data:` picture last handed to the render thread.
    data_at: Option<usize>,
}

/// What a picture's fetch is given and asks with.
pub struct Asker<'a> {
    pub fetcher: &'a fetch::Shared,
    pub renderer: &'a Renderer,
    pub slots: &'a Slots,
    /// The page's tree, which a `data:` picture is decoded from.
    pub tree: &'a BudgetShared<Tree>,
    /// What the page's links and pictures are joined against.
    pub base: &'a Url,
    /// The most slots pictures take at once: `PICTURE_SLOTS`.
    pub most: usize,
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
    /// `Escape` stopped some: a reload asks for them again.
    pub stopped: bool,
}

impl Pictures {
    /// The pictures `tree` names, a page from `url` made in `page`, its
    /// term a child of it of `term` bytes, each candidate chosen for
    /// `environment`; none when it names none.
    pub fn new(
        tree: &Tree,
        url: &Url,
        page: &Budget,
        term: usize,
        work: u64,
        environment: &Environment,
    ) -> Result<Option<Self>, BudgetError> {
        let nodes = tree.pictures();
        if nodes.is_empty() {
            return Ok(None);
        }
        let term = page.child(term.saturating_add(Budget::metadata_bytes()))?;
        let mut entries = td_alloc::BudgetVec::with_capacity(&term, nodes.len())?;
        for &node in nodes {
            entries.try_push(Entry {
                node,
                state: State::Wanted,
            })?;
        }
        let mut walk = tree.source_walk();
        let any = nodes
            .iter()
            .any(|&node| sources::has_candidates(tree, &mut walk, node));
        let mut choices =
            td_alloc::BudgetVec::with_capacity(&term, if any { nodes.len() } else { 0 })?;
        if any {
            let mut walk = tree.source_walk();
            for &node in nodes {
                choices.try_push(Choice::new(sources::select(
                    tree,
                    &mut walk,
                    node,
                    environment,
                    &term,
                    source_type,
                )))?;
            }
        }
        let inbox = Inbox {
            places: Mutex::new(std::array::from_fn(|_| Place::Empty)),
            gone: AtomicBool::new(false),
            paint: AtomicU64::new(PAGE_PAINT_WORK),
            #[cfg(test)]
            told: tests::named(url),
            #[cfg(test)]
            witness: tests::witness(url),
        };
        Ok(Some(Self {
            entries,
            choices,
            environment: *environment,
            inbox: BudgetShared::new(&term, inbox)?,
            term,
            https: url.https,
            work,
            next: 0,
            came: 0,
            settled: 0,
            laid_at: None,
            past: tree.past(),
            data_at: None,
        }))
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
    /// relayout for another width, height or resolution than the last
    /// choice's has come; nothing for a page with no candidates, or
    /// stopped. What `worth` takes is wanted, to replace the picture
    /// shown once it comes; one out or come is chosen again against it.
    /// A picture short of memory for a `media` or `sizes` stays as it is,
    /// the others chosen; all are chosen again by the next call.
    pub fn rechoose(&mut self, tree: &Tree, env: &Environment) {
        let was = &self.environment;
        if self.choices.as_slice().is_empty()
            || self.inbox.gone.load(Ordering::SeqCst)
            || (was.width, was.height, was.resolution_dppx)
                == (env.width, env.height, env.resolution_dppx)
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
                State::Wanted => choice.is = new,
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
                        choice.is = Some(new);
                        lowest = lowest.min(at);
                    }
                }
            }
        }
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

    /// Takes what has come into the inbox; whether anything had.
    pub fn take(&mut self) -> bool {
        let mut places = self
            .inbox
            .places
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        take_into(
            places.as_mut_slice(),
            &mut self.entries,
            &mut self.choices,
            &mut self.came,
            &mut self.next,
        )
    }

    /// Asks for the pictures wanted, and the replacements chosen, in tree
    /// order, while slots last.
    pub fn ask(&mut self, asker: &Asker<'_>) {
        while let Some(entry) = self.entries.get(self.next) {
            let at = self.next;
            let node = entry.node;
            let wanted = matches!(entry.state, State::Wanted);
            let shown = matches!(entry.state, State::Shown { .. });
            if shown {
                self.lower(asker.tree, at, node);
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
                if self.data_out() || !self.data(asker, at, chosen, replacing) {
                    return;
                }
                continue;
            }
            // No slot: nothing joined or copied until one frees.
            if asker.slots.out() >= asker.most {
                return;
            }
            let url = match td_url::resolve(asker.base, src) {
                Ok(Reference::Fetch { url, .. }) => url,
                Ok(Reference::Other { .. }) | Err(_) => {
                    self.refuse_ask(at, replacing, Why::Skipped);
                    continue;
                }
            };
            let text = url.text();
            drop(url);
            let Some(slot) = asker.slots.take_within(asker.most) else {
                return;
            };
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
                    owed: Owed {
                        at,
                        inbox: self.inbox.try_clone()?,
                        armed: false,
                    },
                    url: BudgetString::copy(&self.term, &text)?,
                    density: chosen.density,
                    scale: self.environment.resolution_dppx,
                    https: self.https,
                    deadline,
                    term: self.term.try_clone()?,
                    renderer: asker.renderer.try_clone()?,
                })
            })();
            drop(text);
            let spawned = match asked {
                Ok(asked) => spawn(asker.fetcher, asked, slot),
                Err(_) => Err(()),
            };
            match spawned {
                Ok(()) => self.asked(at, replacing),
                Err(()) => self.refuse_ask(at, replacing, Why::Room),
            }
        }
    }

    /// Whether any is still to be asked for, or a replacement.
    pub fn wanted(&self) -> bool {
        self.entries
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
                    at,
                    inbox,
                    armed: true,
                },
                tree,
                chosen,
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

    fn mark(&mut self, at: usize, state: State) {
        if let Some(entry) = self.entries.get_mut(at) {
            entry.state = state;
        }
        self.next = self.next.max(at + 1);
    }

    fn refuse(&mut self, at: usize, why: Why) {
        self.mark(at, State::Refused(why));
    }

    /// Picture `at`, or its replacement, asked for; `data_at` is a
    /// `data:` ask's alone, and `data` sets it after.
    fn asked(&mut self, at: usize, replacing: bool) {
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
    pub fn due(&self, now: u64) -> bool {
        self.came > self.settled
            && self
                .laid_at
                .is_none_or(|at| now.saturating_sub(at) >= PICTURE_SETTLE)
    }

    /// Those come so far laid by the next relayout: a replacement come
    /// takes its picture's place, the one it replaces handed to
    /// `let_go`, and a choice made again while it was out is wanted.
    ///
    /// Those replaced go to `let_go` together, one `Dropped::Inlines`, so
    /// a page's worth takes one place in the render thread's lane; each
    /// alone only if the term refuses their list.
    pub fn settle(&mut self, mut let_go: impl FnMut(Dropped)) {
        self.settled = self.came;
        let replaced = self
            .choices
            .iter()
            .filter(|choice| choice.arrived.is_some())
            .count();
        let mut all = match replaced {
            0 => None,
            _ => td_alloc::BudgetVec::with_capacity(&self.term, replaced).ok(),
        };
        let mut lowest = self.next;
        let pairs = self.entries.iter_mut().zip(self.choices.iter_mut());
        for (at, (entry, choice)) in pairs.enumerate() {
            let Some((inline, came)) = choice.arrived.take() else {
                continue;
            };
            let old = std::mem::replace(&mut entry.state, State::Shown { inline, came });
            if let State::Shown { inline, .. } = old {
                let alone = match all.as_mut() {
                    Some(all) => all.push_within_capacity(inline).err(),
                    None => Some(inline),
                };
                if let Some(inline) = alone {
                    let_go(Dropped::Inline(inline));
                }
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

    /// A relayout of the page came at `now`.
    pub fn laid(&mut self, now: u64) {
        self.laid_at = Some(now);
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
        for (at, entry) in self.entries.iter().enumerate() {
            if let State::Shown { inline, came } = &entry.state {
                if *came <= self.settled {
                    let laid = Shown::new(entry.node, inline.try_clone()?);
                    let is = self.choices.get(at).and_then(|choice| choice.is);
                    let laid = match is.filter(|is| is.attribute == Attribute::Srcset) {
                        Some(is) => {
                            laid.at(sources::density_in(tree, entry.node, is, env, &self.term))
                        }
                        None => laid,
                    };
                    shown.try_push(laid)?;
                }
            }
        }
        Set::new(shown, &self.term, self.work)
    }

    /// Whether a picture, or a replacement, is still to be asked for or
    /// to come.
    pub fn out(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.state, State::Wanted | State::Asked))
            || self.choices.iter().any(Choice::out)
    }

    /// Whether the window has pictures to ask for, take or lay.
    pub fn busy(&self) -> bool {
        self.out() || self.came > self.settled
    }

    /// `Escape`: those not come are let go, their fetches asking no
    /// further hop and what they answer let go where it is put; those
    /// come, taken under the same lock, are kept, so none is let go
    /// here. Whether any was still out.
    pub fn stop(&mut self) -> bool {
        if !self.out() {
            return false;
        }
        let mut places = self
            .inbox
            .places
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.inbox.gone.store(true, Ordering::SeqCst);
        take_into(
            places.as_mut_slice(),
            &mut self.entries,
            &mut self.choices,
            &mut self.came,
            &mut self.next,
        );
        drop(places);
        let mut any = false;
        for entry in self.entries.iter_mut() {
            if matches!(entry.state, State::Wanted | State::Asked) {
                entry.state = State::Refused(Why::Stopped);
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
        self.inbox.close();
    }

    /// What the status row says of them. A picture settled is shown
    /// unless the layout shown did not draw it (`drawn` false): its box's
    /// copy was refused. One with no box, `display: none`, counts as
    /// shown.
    pub fn count(&self, drawn: impl Fn(NodeId) -> bool) -> Count {
        let mut count = Count {
            of: self.entries.len().saturating_add(self.past),
            not: self.past,
            ..Count::default()
        };
        for entry in self.entries.iter() {
            match &entry.state {
                State::Shown { came, .. } if *came <= self.settled => {
                    if drawn(entry.node) {
                        count.shown += 1;
                    } else {
                        count.not += 1;
                    }
                }
                State::Shown { .. } | State::Wanted | State::Asked => count.out = true,
                State::Refused(why) => {
                    count.not += 1;
                    count.stopped |= *why == Why::Stopped;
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
}

impl Drop for Pictures {
    /// What the inbox still holds goes with the page, here: the render
    /// thread's, as the window lets its pictures go.
    fn drop(&mut self) {
        self.inbox.clear();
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
    https: bool,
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
    armed: bool,
}

impl Owed {
    /// Owed no more: its picture is to be asked again.
    fn disarm(mut self) {
        self.armed = false;
    }

    fn gone(&self) -> bool {
        self.inbox.gone.load(Ordering::SeqCst)
    }

    /// `outcome` put, and owed no more: each picture asked is put once,
    /// so its place can be emptied and asked again once it is taken. One
    /// given back, the page gone or the picture answered, is let go here.
    fn answer(mut self, outcome: Outcome) {
        self.armed = false;
        drop(self.inbox.put(self.at, outcome));
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if self.armed {
            drop(self.inbox.put(self.at, Outcome::Refused(Why::Failed)));
        }
    }
}

/// Fetches a picture on a thread of its own, holding `slot` until the
/// render thread has decoded it and let its body go, or it was refused.
fn spawn(fetcher: &fetch::Shared, asked: Asked, slot: Slot) -> Result<(), ()> {
    let fetcher = fetch::Shared::clone(fetcher);
    let builder = match td_alloc::string("td-web picture") {
        Ok(name) => std::thread::Builder::new().name(name),
        Err(_) => std::thread::Builder::new(),
    };
    builder
        .spawn(move || {
            let Asked {
                mut owed,
                url,
                density,
                scale,
                https,
                deadline,
                term,
                renderer,
            } = asked;
            owed.armed = true;
            let ask = Ask {
                deadline: Some(deadline),
                ..PICTURE
            };
            let fetched = match Url::parse(url.as_str()) {
                Ok(url) => fetch::subresource(fetcher.as_ref(), url, https, ask, &owed.inbox.gone),
                Err(_) => Err(Failure::Fetch),
            };
            drop(url);
            // Its page gone, past its wait, or anything but `2xx`: failed,
            // as `owed` drops.
            if let Ok(loaded) = fetched {
                if (200..300).contains(&loaded.reply.status) {
                    renderer.picture(Decode {
                        owed,
                        loaded,
                        density,
                        scale,
                        term,
                    });
                }
            }
            drop(slot);
        })
        .map(drop)
        .map_err(drop)
}

/// A fetched picture for the render thread to decode.
pub struct Decode {
    owed: Owed,
    loaded: Loaded,
    density: f64,
    scale: f64,
    term: Budget,
}

/// A `data:` picture for the render thread to decode, from its page's
/// tree: the candidate chosen, its `src` or one of its `srcset`'s.
pub struct Data {
    owed: Owed,
    tree: BudgetShared<Tree>,
    chosen: Chosen,
    scale: f64,
    term: Budget,
}

/// Whether `src` is a `data:` URL, as `gather` reads one, before it is
/// joined: a long one is past td-url's `MAX_URL`.
fn is_data(src: &str) -> bool {
    let src = src.trim_start_matches(|c: char| c.is_ascii() && (c as u8) <= b' ');
    src.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}

/// What a picture's body is, sniffed as browsers sniff an image (MIME
/// Sniffing, "Sniffing in an image context"): by its signature, whatever
/// its type says, unless that type is XML's. SVG is never sniffed, only
/// declared: `image/svg+xml` is an SVG whatever its bytes, and markup
/// under any other type is no picture.
fn format(content_type: Option<&str>, body: &[u8]) -> Option<Format> {
    let essence = content_type
        .and_then(|kind| kind.split(';').next())
        .map(|kind| kind.trim_matches(|c: char| c.is_ascii_whitespace()))
        .unwrap_or("");
    if essence.eq_ignore_ascii_case("image/svg+xml") {
        return Some(Format::Svg);
    }
    let xml = essence.len() >= 4
        && essence
            .get(essence.len() - 4..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case("+xml"))
        || essence.eq_ignore_ascii_case("text/xml")
        || essence.eq_ignore_ascii_case("application/xml");
    if xml {
        return None;
    }
    Format::sniff(body)
}

/// `body` decoded under `term` into what picture `at` comes to, laid at
/// `density` pixels to a CSS px; an SVG painted at its natural size at
/// `scale`, within what is left of its page's paint work, stopped as its
/// page goes.
fn decoded(
    body: &[u8],
    content_type: Option<&str>,
    (density, scale): (f64, f64),
    term: &Budget,
    told: &Inbox,
) -> Outcome {
    let Some(format) = format(content_type, body) else {
        return Outcome::Refused(Why::Failed);
    };
    let decoded = if format == Format::Svg {
        let mut lent = Lent::take(&told.paint);
        let painted = picture::paint_inline(
            body,
            term,
            scale,
            (PICTURE_PAINT_WORK, PICTURE_PAINT_TOTAL, &mut lent.left),
            &told.gone,
        );
        drop(lent);
        painted.map(|painted| {
            if painted.ratio_only {
                Inline::ratio(painted.picture, painted.natural, told.witness())
            } else {
                Inline::painted(painted.picture, painted.natural, told.witness())
            }
        })
    } else {
        picture::decode_inline(format, body, term)
            .map(|(picture, natural)| Inline::new(picture, natural, told.witness()))
    };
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

/// What a page has left of its paint work, taken whole for one picture,
/// so no other painting spends it meanwhile, and what is unspent given
/// back as it drops: on return, or as a panic unwinds past it.
struct Lent<'a> {
    from: &'a AtomicU64,
    left: u64,
}

impl<'a> Lent<'a> {
    fn take(from: &'a AtomicU64) -> Self {
        Self {
            left: from.swap(0, Ordering::SeqCst),
            from,
        }
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        self.from.fetch_add(self.left, Ordering::SeqCst);
    }
}

/// On the render thread: a fetched picture decoded, its body let go,
/// and put in its page's inbox, or let go here when the page has gone.
pub(crate) fn decode(job: Decode) {
    let Decode {
        owed,
        loaded,
        density,
        scale,
        term,
    } = job;
    if owed.gone() {
        return;
    }
    let reply = &loaded.reply;
    let outcome = decoded(
        &reply.body,
        reply.header("content-type"),
        (density, scale),
        &term,
        &owed.inbox,
    );
    drop(loaded);
    owed.answer(outcome);
}

/// On the render thread: a `data:` picture decoded from its chosen
/// candidate, with no request, its decoding's scratch and bytes in the
/// pictures term.
pub(crate) fn decode_data(job: Data) {
    let Data {
        owed,
        tree,
        chosen,
        scale,
        term,
    } = job;
    if owed.gone() {
        return;
    }
    let outcome = match tree
        .candidate(chosen)
        .and_then(|src| td_page::gather::data(src, &term))
    {
        Some(Ok(Some((essence, bytes)))) if bytes.len() as u64 <= MAX_PICTURE_BODY => decoded(
            &bytes,
            Some(essence),
            (chosen.density, scale),
            &term,
            &owed.inbox,
        ),
        // Never: no attribute is past it (the assertion beside
        // `MAX_PICTURE_BODY`); refused as a fetched body past it is.
        Some(Ok(Some(_))) => Outcome::Refused(Why::Failed),
        Some(Err(_)) => Outcome::Refused(Why::Room),
        Some(Ok(None)) | None => Outcome::Refused(Why::Skipped),
    };
    drop(tree);
    owed.answer(outcome);
}
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
pub(crate) mod tests {
    use super::*;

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
            .filter(|place| matches!(place, Place::Ready(_)))
            .count()
    }

    /// How many of `pictures` are asked for and not yet answered.
    pub(crate) fn asked(pictures: &Pictures) -> usize {
        pictures
            .entries
            .iter()
            .filter(|entry| matches!(entry.state, State::Asked))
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
        let inbox = Inbox {
            places: Mutex::new(std::array::from_fn(|_| Place::Empty)),
            gone: AtomicBool::new(false),
            paint: AtomicU64::new(PAGE_PAINT_WORK),
            told: None,
            witness: None,
        };
        let term = Budget::new(64 << 20).unwrap();
        let why = |outcome: Outcome| match outcome {
            Outcome::Shown(_) => None,
            Outcome::Refused(why) => Some(why),
        };
        let body = png(3, 3);
        let at = (1.0, 1.0);
        assert_eq!(
            why(decoded(&body, Some("image/gif"), at, &term, &inbox)),
            None
        );
        assert_eq!(
            why(decoded(&body, Some("image/svg+xml"), at, &term, &inbox)),
            Some(Why::Failed)
        );
        assert_eq!(
            why(decoded(&body[..body.len() - 8], None, at, &term, &inbox)),
            Some(Why::Failed)
        );
        let small = Budget::new(1 << 20).unwrap();
        assert_eq!(
            why(decoded(&body, None, at, &small, &inbox)),
            Some(Why::Room)
        );
    }

    /// An SVG 24 by 12 CSS px with a red square at its left.
    const SVG: &[u8] = b"<svg xmlns='http://www.w3.org/2000/svg' width='24' height='12' \
        viewBox='0 0 2 1'><rect width='1' height='1' fill='red'/></svg>";

    fn empty_inbox() -> Inbox {
        Inbox {
            places: Mutex::new(std::array::from_fn(|_| Place::Empty)),
            gone: AtomicBool::new(false),
            paint: AtomicU64::new(PAGE_PAINT_WORK),
            told: None,
            witness: None,
        }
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
            let Outcome::Shown(inline) =
                decoded(SVG, Some("image/svg+xml"), (density, scale), &term, &inbox)
            else {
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
        let Outcome::Shown(inline) =
            decoded(fractional, Some("image/svg+xml"), (1.0, 1.0), &term, &inbox)
        else {
            panic!("refused");
        };
        let laid = inline.intrinsic();
        assert_eq!((laid.width, laid.height), (Some(480), Some(768)));
        for kind in [None, Some("text/xml"), Some("image/png")] {
            assert!(matches!(
                decoded(SVG, kind, (1.0, 1.0), &term, &inbox),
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
            let outcome = decoded(&bytes, Some(essence), (1.0, 1.0), &term, &inbox);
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
                decoded(SVG, Some("image/svg+xml"), (1.0, 1.0), &term, inbox),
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
                &inbox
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
        ) else {
            panic!("refused");
        };
        assert_eq!(after.intrinsic().width, Some(800 * 64));
    }

    /// What a page lends one picture comes back as the lending drops, a
    /// panic's unwinding among the ways: what was left of it, not none.
    #[test]
    fn the_lent_work_comes_back_as_a_panic_unwinds() {
        let page = AtomicU64::new(1000);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut lent = Lent::take(&page);
            assert_eq!(page.load(Ordering::SeqCst), 0);
            lent.left -= 300;
            panic!("in the painter");
        }));
        assert!(unwound.is_err());
        assert_eq!(page.load(Ordering::SeqCst), 700);
        let lent = Lent::take(&page);
        drop(lent);
        assert_eq!(page.load(Ordering::SeqCst), 700);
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
                    scale,
                    (u64::MAX, u64::MAX, &mut work),
                    &AtomicBool::new(false),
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

    /// Increment 9's host measurement (DESIGN.md §10, "Memory"): each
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
        let format = format(None, &body).unwrap();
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

    /// A raster is sniffed whatever its type but XML's; an SVG is only
    /// what is declared one, whatever its bytes, and markup declared
    /// anything else, XML or a raster's type or none, is no picture.
    #[test]
    fn a_picture_is_sniffed_whatever_its_type_but_xml_and_svg_is_declared() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'/>";
        assert_eq!(format(Some("image/jpeg"), png), Some(Format::Png));
        assert_eq!(format(Some("text/plain"), png), Some(Format::Png));
        assert_eq!(format(None, png), Some(Format::Png));
        assert_eq!(format(Some("Text/XML; charset=utf-8"), png), None);
        assert_eq!(format(Some(" image/svg+xml "), png), Some(Format::Svg));
        assert_eq!(
            format(Some("Image/SVG+XML; charset=utf-8"), svg),
            Some(Format::Svg)
        );
        for kind in [
            None,
            Some("text/xml"),
            Some("application/xml"),
            Some("image/png"),
            Some("text/plain"),
        ] {
            assert_eq!(format(kind, svg), None, "{kind:?}");
        }
    }

    /// Each picture has its own place: an answer is never lost, and one
    /// put twice, or after the page has gone, is given back.
    #[test]
    fn each_picture_is_answered_once_and_none_after_its_page_has_gone() {
        let inbox = Inbox {
            places: Mutex::new(std::array::from_fn(|_| Place::Empty)),
            gone: AtomicBool::new(false),
            paint: AtomicU64::new(PAGE_PAINT_WORK),
            told: None,
            witness: None,
        };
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
        assert!(places.iter().all(|place| matches!(place, Place::Taken)));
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
        let shown = decoded(&png(2, 2), None, (1.0, 1.0), &pictures.term, &held);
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
        let inbox = BudgetShared::new(
            &Budget::new(1 << 20).unwrap(),
            Inbox {
                places: Mutex::new(std::array::from_fn(|_| Place::Empty)),
                gone: AtomicBool::new(false),
                paint: AtomicU64::new(PAGE_PAINT_WORK),
                told: None,
                witness: None,
            },
        )
        .unwrap();
        let owed = |at| Owed {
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
            Place::Ready(Outcome::Refused(Why::Room))
        ));
        assert!(matches!(
            places[1],
            Place::Ready(Outcome::Refused(Why::Failed))
        ));
        drop(places);
        // Emptied to be asked again, it holds what the new ask puts.
        assert!(inbox.rearm(0));
        owed(0).answer(Outcome::Refused(Why::Skipped));
        let places = inbox.places.lock().unwrap();
        assert!(matches!(
            places[0],
            Place::Ready(Outcome::Refused(Why::Skipped))
        ));
    }

    /// A picture with a pixel not opaque is blended, and charged so; an
    /// opaque one is copied.
    #[test]
    fn a_picture_knows_whether_it_is_opaque() {
        let inbox = Inbox {
            places: Mutex::new(std::array::from_fn(|_| Place::Empty)),
            gone: AtomicBool::new(false),
            paint: AtomicU64::new(PAGE_PAINT_WORK),
            told: None,
            witness: None,
        };
        let term = Budget::new(64 << 20).unwrap();
        for (body, opaque) in [(png(3, 2), true), (picture::tests::GIF.to_vec(), false)] {
            let Outcome::Shown(inline) = decoded(&body, None, (1.0, 1.0), &term, &inbox) else {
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
        let outcome = decoded(&png(2, 2), None, (1.0, 1.0), &pictures.term, &held);
        assert!(matches!(outcome, Outcome::Shown(_)));
        assert!(held.put(0, outcome).is_none());
        // Owed and dropped: failed. Handed back: owed no more.
        drop(Owed {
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
        let outcome = decoded(&png(2, 2), None, (1.0, 1.0), &pictures.term, &held);
        assert!(held.put(0, outcome).is_none());
        Owed {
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
        let (laid, bare) = made("<img src=/a.png><img src=/b.svg srcset=' '>");
        assert_eq!(bare.choices.capacity(), 0);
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
}
