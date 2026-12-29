//! A page's own fonts fetched as subresources and decoded on the render
//! thread (DESIGN.md, "Web fonts"): those its text wants, each from
//! the first readable source that loads, sharing picture fetch slots.
//! Bound each stream and charge the retained faces to the page.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use td_adblock::Kind;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_css::fonts::FontFace;
use td_page::faces::{self, PageFonts};
use td_page::gather::Sheets;
use td_page::page::Styled;
use td_ui::face::FaceBytes;
use td_ui::prose::MAX_PAGE_FACES;
use td_url::Url;
use td_woff::{Container, Woff, WINDOW_BYTES};

use crate::blocking::{self, Blocking, Screen, Tally};
use crate::cookies::{self, Site};
use crate::document::Renderer;
use crate::fetch::{self, Ask, Failure};
use crate::subresource::{self, fetch_thread, Slot, Slots};

const WIDE: &[u8] = include_bytes!("../data/wide.bin");
const _: () = assert!(WIDE.len().is_multiple_of(36));

/// Only the browser links the wide fallback, shared by layout and raster.
pub(crate) fn with_wide(faces: td_ui::prose::Faces) -> td_ui::prose::Faces {
    faces.with_wide(WIDE.as_chunks().0)
}

/// How long, in ms, fonts that came wait for others before one relayout
/// lays them: `PICTURE_SETTLE`'s.
pub const FONT_SETTLE: u64 = crate::pictures::PICTURE_SETTLE;
/// How long a font's fetch is given, from its ask.
pub const FONT_WAIT: Duration = crate::pictures::PICTURE_WAIT;
/// The most bytes a font's body is fetched to: a whole script's font, a
/// subset for a page being a hundredth of it.
pub const MAX_FONT_BODY: u64 = 4 << 20;
/// The most bytes a font decodes to: its sfnt, held while the page is, of
/// the fonts term.
pub const MAX_FONT_BYTES: usize = 4 << 20;
/// What a font asks for.
pub const ACCEPT: &str = "font/woff2,font/woff,font/ttf,font/otf,*/*;q=0.1";
/// What a font asks: `public` whatever its page's reach; its deadline is
/// set as it is asked.
const FONT: Ask = Ask {
    public: true,
    accept: ACCEPT,
    limit: MAX_FONT_BODY,
    deadline: None,
};

const _: () = assert!(MAX_FONT_BODY as usize <= MAX_FONT_BYTES);
const _: () = assert!(MAX_FONT_BYTES <= td_woff::MAX_SFNT_BYTES);
// A font decoding beside its window fits the fonts term.
const _: () = assert!(MAX_FONT_BYTES + WINDOW_BYTES < td_page::memory::FONTS);

/// Why a font is not drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Why {
    /// Its fetch failed or was refused, or what came is no font that
    /// reads.
    Failed,
    /// A font td does not draw: CFF2 outlines or a collection.
    Unsupported,
    /// The fonts term had not the room for it, or it decodes past
    /// `MAX_FONT_BYTES`, or its body is past `MAX_FONT_BODY`.
    Room,
    /// Not fetched: no source of a scheme td-web fetches.
    Skipped,
    /// The script cannot make another network request for a font.
    Allowance,
    /// `Escape` stopped it before it came.
    Stopped,
}

/// Untrusted family names in the status row, never source URLs.
pub fn label(name: &str) -> impl std::fmt::Display + '_ {
    use std::fmt::Write;
    std::fmt::from_fn(move |out| {
        for (at, ch) in name.chars().enumerate() {
            if at == 32 {
                return out.write_str("…");
            }
            out.write_char(
                if ch.is_alphanumeric() || matches!(ch, ' ' | '.' | '-' | '_') {
                    ch
                } else {
                    '?'
                },
            )?;
        }
        Ok(())
    })
}

/// What became of a font asked for.
#[derive(Clone)]
pub enum Answer {
    Font(FaceBytes),
    Refused(Why),
}

enum Place {
    Empty,
    Ready(Answer),
    Taken,
}

/// Where a page's font fetches and decodings answer, each font a place of
/// its own, and whether the page has gone, read before each hop and
/// before an answer is put.
pub struct Inbox {
    access: Option<subresource::assets::Access>,
    places: Mutex<BudgetVec<Place>>,
    gone: AtomicBool,
}

impl Inbox {
    fn new(term: &Budget, count: usize) -> Result<Self, BudgetError> {
        let mut places = td_alloc::BudgetVec::with_capacity(term, count)?;
        for _ in 0..count {
            places.try_push(Place::Empty)?;
        }
        Ok(Self {
            places: Mutex::new(places),
            access: None,
            gone: AtomicBool::new(false),
        })
    }

    /// `answer` for font `at`, given back when the page has gone or the
    /// font was answered already.
    fn put(&self, at: usize, answer: Answer) -> Option<Answer> {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if self.gone.load(Ordering::SeqCst) {
            return Some(answer);
        }
        match places.get_mut(at) {
            Some(place @ Place::Empty) => {
                *place = Place::Ready(answer);
                None
            }
            _ => Some(answer),
        }
    }

    /// Font `at`'s place emptied, its answer taken, to be asked again
    /// from its next source; false once the page has gone.
    fn rearm(&self, at: usize) -> bool {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if self.gone.load(Ordering::SeqCst) {
            return false;
        }
        match places.get_mut(at) {
            Some(place @ Place::Taken) => {
                *place = Place::Empty;
                true
            }
            _ => false,
        }
    }

    /// Marks the page gone, under the lock `put` reads it under.
    fn close(&self) {
        let _places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        self.gone.store(true, Ordering::SeqCst);
    }
}

/// Font `at`'s answer, owed to its inbox: put `Failed` as it drops,
/// unless it was answered first, so no font stays out whatever ends its
/// fetch or decoding.
struct Owed {
    at: usize,
    inbox: BudgetShared<Inbox>,
    armed: bool,
}

impl Owed {
    fn gone(&self) -> bool {
        self.inbox.gone.load(Ordering::SeqCst)
    }

    fn answer(mut self, answer: Answer) {
        self.armed = false;
        drop(self.inbox.put(self.at, answer));
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if self.armed {
            drop(self.inbox.put(self.at, Answer::Refused(Why::Failed)));
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Wanted,
    Out,
    /// Another rule in this same collection owns the active request.
    Joined(usize),
    Come,
    Refused(Why),
}

/// A font wanted: its rule, where it is fetched from, and whether its
/// sheet is foreign (`Sheets::is_foreign`), whose fonts carry no
/// cookies.
struct Entry {
    /// Its rule's sources td reads, joined, in order: the next is asked
    /// when one fails, is too large or is a font td does not draw.
    urls: BudgetVec<BudgetString>,
    /// The one asked, or to be.
    source: usize,
    /// A source was too large, whatever the next became.
    large: bool,
    foreign: bool,
    state: State,
}

/// What a font's fetch is given and asks with.
pub struct Asker<'a> {
    pub fetcher: &'a fetch::Shared,
    pub cookies: &'a cookies::Shared,
    pub renderer: &'a Renderer,
    pub slots: &'a Slots,
    /// The most slots pictures and fonts take at once: `PICTURE_SLOTS`.
    pub most: usize,
    pub wait: Duration,
    /// The window's blocking, and what the page had blocked, which a
    /// font blocked adds to.
    pub blocking: &'a Blocking,
    pub tally: Option<&'a Tally>,
}

/// A page's own fonts: those wanted, asked as slots free, those come
/// taken into the page's set of them, laid once they settle.
pub struct Fonts {
    inbox: BudgetShared<Inbox>,
    entries: BudgetVec<Entry>,
    /// Each entry's rule, its descriptors for the set.
    rules: BudgetVec<FontFace>,
    /// The fonts come, taken: what the next relayout measures with.
    fonts: Option<BudgetShared<PageFonts>>,
    site: Site,
    /// The page's URL as the blocking lists match it.
    page: BudgetString,
    term: Budget,
    next: usize,
    came: u32,
    settled: u32,
    /// When the first font not yet laid was taken.
    since: Option<u64>,
}

impl Fonts {
    /// The fonts `styled`'s text wants (td-page's `faces::wanted`), a
    /// page from `url` whose `style` elements' URLs join against `base`
    /// and whose gathered `sheets`' URLs against the URL each answered
    /// from (`subresource::sheet_url`), in a term a child of `page` of
    /// `td_page::memory::FONTS` bytes; none when it wants none.
    pub fn new(
        styled: &Styled,
        sheets: Option<&Sheets>,
        url: &Url,
        base: &Url,
        page: &Budget,
        wanted: faces::Selection,
        access: Option<subresource::assets::Access>,
    ) -> Result<Option<Self>, BudgetError> {
        let rules = styled.font_rules();
        if wanted.is_empty() {
            return Ok(None);
        }
        let term = page.child(td_page::memory::FONTS.saturating_add(Budget::metadata_bytes()))?;
        let site = Site::of(url, &term)?;
        let mut entries = td_alloc::BudgetVec::with_capacity(&term, wanted.count())?;
        let mut kept = td_alloc::BudgetVec::with_capacity(&term, wanted.count())?;
        for (at, rule) in rules.iter().enumerate() {
            if !wanted.contains(at) {
                continue;
            }
            let from = styled.sheet_base(rule.sheet());
            if matches!(from, td_page::sheets::SheetBase::Document)
                && access.as_ref().is_some_and(|a| !a.inline)
            {
                continue;
            }
            let joined_against = subresource::sheet_url(from, sheets, base, &term)?;
            let foreign = subresource::sheet_foreign(from, sheets);
            let mut urls = td_alloc::BudgetVec::with_capacity(&term, rule.sources().len())?;
            let readable = rule
                .sources()
                .iter()
                .filter(|source| faces::readable(source.format()));
            for source in readable {
                if let Some(url) =
                    subresource::join_in_sheet(&term, joined_against.as_deref(), source.url())?
                {
                    let (url, _room) = url.into_charged();
                    let url = match access.as_ref() {
                        Some(a) => a.asked(url),
                        None => url,
                    };
                    if access.as_ref().is_some_and(|a| !a.admits(&url, false)) {
                        continue;
                    }
                    if fetch::check_address(&url, None).is_ok() {
                        urls.try_push(blocking::page_text(&url, &term)?)?;
                    }
                }
            }
            let state = if urls.is_empty() {
                State::Refused(Why::Skipped)
            } else {
                State::Wanted
            };
            entries.try_push(Entry {
                urls,
                source: 0,
                large: false,
                foreign,
                state,
            })?;
            kept.try_push(rule.try_clone().map_err(|_| BudgetError::Limit)?)?;
        }
        if access.is_some() && entries.iter().all(|e| e.state != State::Wanted) {
            return Ok(None);
        }
        let made = Self {
            inbox: BudgetShared::new(
                &term,
                Inbox {
                    access,
                    ..Inbox::new(&term, entries.len())?
                },
            )?,
            entries,
            rules: kept,
            fonts: None,
            site,
            page: blocking::page_text(url, &term)?,
            term,
            next: 0,
            came: 0,
            settled: 0,
            since: None,
        };
        if made.inbox.access.as_ref().is_some_and(|a| !a.collected()) {
            return Ok(None);
        }
        Ok(Some(made))
    }

    /// Asks for each font wanted, in its rules' order, while a slot is
    /// free.
    pub fn ask(&mut self, asker: &Asker<'_>) {
        while let Some(entry) = self.entries.get_mut(self.next) {
            let at = self.next;
            if entry.state != State::Wanted {
                self.next += 1;
                continue;
            }
            if asker.slots.out() >= asker.most || self.inbox.gone.load(Ordering::SeqCst) {
                return;
            }
            let Some(slot) = asker.slots.take_within(asker.most) else {
                return;
            };
            let Some(deadline) = Instant::now().checked_add(asker.wait) else {
                entry.state = State::Refused(Why::Failed);
                continue;
            };
            if self.inbox.access.as_ref().is_some_and(|a| !a.take()) {
                entry.state = State::Refused(Why::Allowance);
                continue;
            }
            let asked = (|| {
                let url = entry.urls.get(entry.source).ok_or(BudgetError::Limit)?;
                Ok::<_, BudgetError>(Asked {
                    owed: Owed {
                        at,
                        inbox: self.inbox.try_clone()?,
                        armed: false,
                    },
                    url: BudgetString::copy(&self.term, url)?,
                    foreign: entry.foreign,
                    site: self.site.copy(&self.term)?,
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
            if let Some((entry, rest)) =
                self.entries.get_mut(at..).and_then(|e| e.split_first_mut())
            {
                entry.state = match spawned {
                    Ok(()) => State::Out,
                    Err(()) => State::Refused(Why::Room),
                };
                // Each scripted revision can share a live request between
                // rules under the same credential policy. Never cache a
                // response for a later source or revision.
                if self.inbox.access.is_some() && entry.state == State::Out {
                    for rule in rest {
                        if rule.state == State::Wanted
                            && rule.foreign == entry.foreign
                            && rule.urls.get(rule.source).map(|s| s.as_str())
                                == entry.urls.get(entry.source).map(|s| s.as_str())
                        {
                            rule.state = State::Joined(at);
                        }
                    }
                }
            }
            self.next += 1;
        }
    }

    /// Takes the answers come since, `now` in ms: each font into the
    /// page's set, each refusal noted. Whether any font came.
    pub fn take(&mut self, now: u64) -> bool {
        let mut answers: [Option<Answer>; MAX_PAGE_FACES] = std::array::from_fn(|_| None);
        {
            let mut places = self
                .inbox
                .places
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (place, answer) in places.iter_mut().zip(answers.iter_mut()) {
                if matches!(place, Place::Ready(_)) {
                    if let Place::Ready(ready) = std::mem::replace(place, Place::Taken) {
                        *answer = Some(ready);
                    }
                }
            }
        }
        for (at, entry) in self.entries.iter().enumerate() {
            if let State::Joined(owner) = entry.state {
                let shared = answers.get(owner).and_then(Clone::clone);
                if let Some(slot) = answers.get_mut(at) {
                    *slot = shared;
                }
            }
        }
        let mut came = false;
        for (at, answer) in answers.into_iter().enumerate() {
            let Some(answer) = answer else {
                continue;
            };
            let state = match answer {
                Answer::Font(bytes) => match self.add(at, bytes) {
                    Ok(()) => {
                        came = true;
                        State::Come
                    }
                    Err(why) => State::Refused(why),
                },
                Answer::Refused(why) => State::Refused(why),
            };
            let Some(entry) = self.entries.get_mut(at) else {
                continue;
            };
            entry.large |= state == State::Refused(Why::Room);
            // A source that failed, is too large or a font td does not draw gives
            // way to the next, as CSS Fonts 4 takes the first that loads.
            let next = matches!(
                state,
                State::Refused(Why::Failed | Why::Unsupported | Why::Room)
            ) && entry.source + 1 < entry.urls.len()
                && (matches!(entry.state, State::Joined(_)) || self.inbox.rearm(at));
            if next {
                entry.source += 1;
                entry.state = State::Wanted;
                self.next = self.next.min(at);
            } else {
                entry.state = state;
            }
        }
        if came {
            self.came = self.came.saturating_add(1);
            self.since.get_or_insert(now);
        }
        came
    }

    /// Font `at`'s bytes taken into a new set of the page's fonts.
    fn add(&mut self, at: usize, bytes: FaceBytes) -> Result<(), Why> {
        let rule = self.rules.get(at).ok_or(Why::Failed)?;
        let made = match &self.fonts {
            Some(fonts) => fonts.with(rule, bytes, &self.term),
            None => PageFonts::new(&self.term)
                .map_err(faces::Refused::Memory)
                .and_then(|none| none.with(rule, bytes, &self.term)),
        };
        let fonts = match made {
            Ok(fonts) => fonts,
            Err(faces::Refused::Memory(_)) => return Err(Why::Room),
            Err(faces::Refused::Font(_)) => return Err(Why::Failed),
        };
        self.fonts = Some(BudgetShared::new(&self.term, fonts).map_err(|_| Why::Room)?);
        Ok(())
    }

    /// Whether fonts came that no layout has laid, the last
    /// `FONT_SETTLE` ms ago.
    pub fn due(&self, now: u64) -> bool {
        self.came > self.settled
            && self
                .since
                .is_some_and(|since| now.saturating_sub(since) >= FONT_SETTLE)
    }

    /// Those come counted laid: the next relayout measures with them.
    pub fn settle(&mut self) {
        self.settled = self.came;
        self.since = None;
    }

    /// The page's fonts come and taken, for a relayout.
    pub fn fonts(&self) -> Option<&BudgetShared<PageFonts>> {
        self.fonts.as_ref()
    }

    /// Whether any is still to be asked for or to come.
    #[cfg(test)]
    pub fn out(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.state, State::Wanted | State::Out | State::Joined(_)))
    }

    /// Final omissions only. A refusal with a fallback still in flight
    /// is Wanted or Out until the last source has failed.
    pub fn omitted(&self) -> impl Iterator<Item = (&str, &'static str)> {
        self.entries
            .iter()
            .zip(self.rules.iter())
            .filter_map(|(entry, rule)| {
                let why = match entry.state {
                    State::Refused(Why::Allowance) => "request limit",
                    State::Refused(Why::Failed) => "failed",
                    State::Refused(Why::Unsupported) => "unsupported",
                    State::Refused(Why::Room) => "too large",
                    State::Refused(Why::Skipped) if self.inbox.access.is_none() => "unavailable",
                    _ => return None,
                };
                Some((rule.family(), why))
            })
    }

    /// How many have no source td draws and one that was too large for the
    /// page, their text in td's own.
    pub fn large(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| match entry.state {
                State::Refused(Why::Room) => true,
                State::Refused(Why::Failed | Why::Unsupported) => entry.large,
                _ => false,
            })
            .count()
    }

    /// How many came, and how many were wanted.
    #[cfg(test)]
    pub fn count(&self) -> (usize, usize) {
        let come = self
            .entries
            .iter()
            .filter(|entry| entry.state == State::Come)
            .count();
        (come, self.entries.len())
    }

    /// Why font `at` is not drawn, if it is not.
    #[cfg(test)]
    pub fn refused(&self, at: usize) -> Option<Why> {
        match self.entries.get(at)?.state {
            State::Refused(why) => Some(why),
            _ => None,
        }
    }

    /// `Escape`: those still to come stopped, their fetches asking no
    /// further hop; those come stay. Whether any was.
    pub fn stop(&mut self) -> bool {
        let mut any = false;
        for entry in self.entries.iter_mut() {
            if matches!(entry.state, State::Wanted | State::Out | State::Joined(_)) {
                entry.state = State::Refused(Why::Stopped);
                any = true;
            }
        }
        if any {
            self.inbox.close();
        }
        any
    }

    /// The page is left: its fetches ask no further hop and what they
    /// answer is let go where it is put.
    pub fn leave(&self) {
        self.inbox.close();
    }
}

/// What a font's fetch thread is given.
struct Asked {
    owed: Owed,
    url: BudgetString,
    foreign: bool,
    site: Site,
    /// The page's URL, the window's blocking and the page's tally the
    /// font's request is screened by.
    page: BudgetString,
    blocking: Blocking,
    tally: Option<Tally>,
    cookies: cookies::Shared,
    deadline: Instant,
    term: Budget,
    renderer: Renderer,
}

/// Fetches a font on a thread of its own, holding `slot` until the
/// render thread has decoded it, or it was refused.
fn spawn(fetcher: &fetch::Shared, asked: Asked, slot: Slot) -> Result<(), ()> {
    let fetcher = fetch::Shared::clone(fetcher);
    fetch_thread(&asked.term, "td-web font")
        .spawn(move || {
            let Asked {
                mut owed,
                url,
                foreign,
                site,
                page,
                blocking,
                tally,
                cookies,
                deadline,
                term,
                renderer,
            } = asked;
            owed.armed = true;
            let ask = Ask {
                deadline: Some(deadline),
                ..FONT
            };
            let access = owed.inbox.access.as_ref();
            let gone =
                || owed.inbox.gone.load(Ordering::SeqCst) || access.is_some_and(|a| a.stopped());
            let screen = Screen::subresource(
                &blocking,
                tally.as_ref(),
                Kind::Font,
                page.as_str(),
                site.host(),
            );
            let judge = |url: &Url, redirected| access.is_none_or(|a| a.admits(url, redirected));
            let fetched = match crate::address::parse(owed.inbox.budget(), url.as_str()) {
                Ok(url) => {
                    let fetcher = fetcher.as_ref();
                    fetch::subresource_bound(
                        &screen,
                        fetcher,
                        &cookies,
                        &site,
                        foreign,
                        url.into_charged(),
                        ask,
                        &gone,
                        access.map(|a| {
                            fetch::RequestPolicy::granted(a.origin(), &judge)
                                .upgrading(a.upgrades())
                        }),
                    )
                }
                Err(_) => Err(Failure::Fetch),
            };
            drop((url, site, page, blocking, tally, cookies));
            if matches!(fetched, Err(Failure::Large)) {
                owed.answer(Answer::Refused(Why::Room));
            } else if let Ok(loaded) = fetched {
                const TYPES: &[&str] = &[
                    "font/woff2",
                    "font/woff",
                    "application/font-woff",
                    "font/ttf",
                    "font/otf",
                    "application/x-font-ttf",
                ];
                if (200..300).contains(&loaded.reply.status)
                    && (access.is_none() || subresource::complete(&loaded, TYPES) && !gone())
                {
                    renderer.font(Decode {
                        owed,
                        reply: loaded.reply,
                        term,
                    });
                }
            }
            drop(slot);
        })
        .map(drop)
        .map_err(drop)
}

/// A fetched font for the render thread to decode.
pub struct Decode {
    owed: Owed,
    reply: fetch::Reply,
    term: Budget,
}

/// On the render thread: a fetched font decoded into its page's inbox.
pub(crate) fn decode(job: Decode) {
    let Decode { owed, reply, term } = job;
    if owed.gone() {
        return;
    }
    let answer = decoded(&reply.body, &term);
    drop(reply);
    owed.answer(answer);
}

/// A font's bytes as td draws them, in storage charged to `term`: a
/// TrueType or CFF 1 sfnt copied, WOFF 1.0 or 2.0 decoded (td-woff), each held to
/// `MAX_FONT_BYTES` and read by td-font's reader before it is kept.
fn decoded(body: &[u8], term: &Budget) -> Answer {
    let bytes = match td_woff::sniff(body) {
        Container::TrueType | Container::Cff => {
            if body.len() > MAX_FONT_BYTES {
                return Answer::Refused(Why::Room);
            }
            let mut out = match td_alloc::BudgetVec::with_capacity(term, body.len()) {
                Ok(out) => out,
                Err(_) => return Answer::Refused(Why::Room),
            };
            if out.try_extend_from_slice(body).is_err() {
                return Answer::Refused(Why::Room);
            }
            out
        }
        Container::Woff => match woff(body, term) {
            Ok(out) => out,
            Err(why) => return Answer::Refused(why),
        },
        Container::Woff2 => match woff2(body, term) {
            Ok(out) => out,
            Err(why) => return Answer::Refused(why),
        },
        Container::Collection => return Answer::Refused(Why::Unsupported),
        Container::Unknown => return Answer::Refused(Why::Failed),
    };
    if let Err(error) = td_ui::prose::PageFaces::validate(&bytes) {
        return Answer::Refused(match error {
            td_ui::sfnt::Error::Unsupported(_) => Why::Unsupported,
            td_ui::sfnt::Error::Limit(_) if td_woff::sniff(&bytes) == Container::Cff => Why::Room,
            _ => Why::Failed,
        });
    }
    Answer::Font(FaceBytes::charged(bytes))
}

/// Reconstruct after releasing the Brotli scratch. One stream can
/// spend up to eight units per admitted font byte, independent of
/// previously decoded fonts.
fn woff2(body: &[u8], term: &Budget) -> Result<BudgetVec<u8>, Why> {
    let reason = |error| match error {
        td_woff::Error::Limit(_) => Why::Room,
        _ => Why::Failed,
    };
    let file = td_woff::Woff2::read(body).map_err(reason)?;
    if file.stream_len() > MAX_FONT_BYTES {
        return Err(Why::Room);
    }
    let mut transformed = BudgetVec::filled(term, file.stream_len(), 0u8).map_err(|_| Why::Room)?;
    let mut scratch =
        BudgetVec::filled(term, td_woff::WOFF2_SCRATCH, 0u16).map_err(|_| Why::Room)?;
    let tables = file
        .unpack(&mut transformed, &mut scratch, 8 * MAX_FONT_BYTES)
        .map_err(reason)?;
    drop(scratch);
    if tables.sfnt_len() > MAX_FONT_BYTES {
        return Err(Why::Room);
    }
    let mut out = BudgetVec::filled(term, tables.sfnt_len(), 0u8).map_err(|_| Why::Room)?;
    tables.write(&mut out).map_err(reason)?;
    Ok(out)
}

/// A WOFF 1.0 font decoded into storage charged to `term`, its DEFLATE
/// window charged while it decodes.
fn woff(body: &[u8], term: &Budget) -> Result<BudgetVec<u8>, Why> {
    let file = Woff::read(body).map_err(|_| Why::Failed)?;
    if file.sfnt_len() > MAX_FONT_BYTES {
        return Err(Why::Room);
    }
    let mut out = BudgetVec::filled(term, file.sfnt_len(), 0u8).map_err(|_| Why::Room)?;
    let mut window = BudgetVec::filled(term, WINDOW_BYTES, 0u8).map_err(|_| Why::Room)?;
    file.decode(&mut out, &mut window, term)
        .map_err(|_| Why::Failed)?;
    drop(window);
    Ok(out)
}

/// td-font's test font encoder, so no fetched font takes part.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
#[path = "../../td-font/tests/fonts/mod.rs"]
mod encoder;

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
#[path = "../../td-woff/tests/fixtures/woff2.rs"]
mod packed;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use encoder::{encoded, rectangle, Glyph};

    /// td-ui's prose faces over one test font, 'm' 800 units wide and
    /// '0' its cell's 600: a window measuring proportionally, as page
    /// fonts are measured.
    pub(crate) fn prose() -> td_ui::prose::Faces {
        let m = ('m', Glyph::Simple(vec![rectangle(0, 0, 700, 500)]), 800);
        let zero = ('0', Glyph::Simple(vec![rectangle(0, 0, 500, 500)]), 600);
        let bytes = encoded(&[m, zero], 800, -200);
        let four = [bytes.clone(), bytes.clone(), bytes.clone(), bytes];
        td_ui::prose::Faces::new(four.clone(), four).unwrap()
    }

    #[test]
    fn wide_fallback_has_pinned_coverage_and_advances() {
        use td_primitives::sha::{Digest, Sha256};
        use td_ui::{
            atlas::Style,
            prose::{Metrics, Size, Source, UNIT},
            raster::{Scale, TextFamily},
        };
        let digest = Sha256::digest(WIDE)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert_eq!(
            digest,
            "cd103bd359985459d7be0a14b08c317211a7b18259cc6badf283bd1c0c1ae73a"
        );
        let pinned = td_ui::font::pinned().unwrap();
        for c in ['\u{fe8e}', '\u{fe90}', '\u{fe91}', '\u{fe92}', '\u{fb58}'] {
            assert!(pinned.covers(c));
        }
        let faces = with_wide(prose());
        let mut last = None;
        for row in WIDE.as_chunks::<36>().0 {
            let scalar = char::from_u32(u32::from_be_bytes(row[..4].try_into().unwrap())).unwrap();
            assert!(last.is_none_or(|previous| previous < scalar));
            last = Some(scalar);
        }
        let sans = TextFamily::Sans;
        let regular = Style::Regular;
        let mut m = Metrics::new(Some(&faces), Scale::new(2).unwrap());
        assert_eq!(m.source(sans, regular, 'm'), Source::Family);
        assert_eq!(m.source(sans, regular, 'a'), Source::Bitmap);
        for c in [
            '\u{200d}',
            '\u{fe0f}',
            '\u{e0100}',
            '\u{202e}',
            '\u{2069}',
            '\u{61c}',
        ] {
            assert_eq!(m.source(sans, regular, c), Source::Invisible);
            assert_eq!(m.advance_at(Size::new(48).unwrap(), sans, regular, c), 0);
        }
        for c in "中日汉한あア𠀀😀🚀❤".chars() {
            assert_eq!(m.source(sans, regular, c), Source::Wide, "{c}");
            assert_eq!(m.advance(sans, regular, c), 32 * UNIT);
            assert_eq!(
                m.advance_at(Size::new(48).unwrap(), sans, regular, c),
                48 * UNIT
            );
            assert_eq!(m.advance(TextFamily::Cell, regular, c), 16 * UNIT);
        }
    }

    #[test]
    fn wide_fallback_paints_both_halves_at_the_line_baseline() {
        use td_ui::{
            prose::{Metrics, CELL_BASELINE},
            raster::{Draw, GlyphStyle, Primitive, Raster, Scale, Surface, TextFamily},
        };
        let mut faces = with_wide(prose());
        let pinned = td_ui::font::pinned().unwrap();
        for scale in [1, 2] {
            let surface = Surface::new(96, 96, Scale::new(scale).unwrap()).unwrap();
            let baseline = Metrics::new(Some(&faces), surface.scale).line().baseline;
            let mut pixels = vec![0; 96 * 96 * 4];
            let mut raster = Raster::new(&mut pixels, &pinned, surface, 96 * 4)
                .unwrap()
                .with_prose(Some(&mut faces));
            raster.draw(Draw {
                clip: surface.bounds(),
                primitive: Primitive::Glyph {
                    x: 10,
                    y: 10,
                    scalar: '一',
                    style: GlyphStyle::regular(0xffffff, 0).with_family(TextFamily::Sans),
                },
            });
            // U+4E00 is one horizontal stroke, FFFE on row seven.
            let scale = usize::from(scale);
            let row = 10 + baseline as usize - (CELL_BASELINE - 7) * scale;
            for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let lit = (row..row + scale).contains(&(index / 96))
                    && (10..10 + 15 * scale).contains(&(index % 96));
                assert_eq!(pixel[3] != 0, lit, "{index}");
            }
        }
    }

    /// A TrueType font mapping each of `scalars`, `advance` units wide.
    pub(crate) fn ttf(scalars: &[char], advance: u16) -> Vec<u8> {
        let glyphs: Vec<(char, Glyph, u16)> = scalars
            .iter()
            .map(|&c| {
                let ink = Glyph::Simple(vec![rectangle(0, 0, i32::from(advance), 500)]);
                (c, ink, advance)
            })
            .collect();
        encoded(&glyphs, 800, -200)
    }

    fn be16(bytes: &[u8], at: usize) -> usize {
        usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]))
    }

    fn be32(bytes: &[u8], at: usize) -> usize {
        u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
    }

    /// `sfnt` wrapped as WOFF 1.0, every table stored.
    pub(crate) fn woff(sfnt: &[u8]) -> Vec<u8> {
        let count = be16(sfnt, 4);
        let mut records: Vec<(&[u8], &[u8], usize)> = (0..count)
            .map(|index| {
                let at = 12 + 16 * index;
                let (offset, length) = (be32(sfnt, at + 8), be32(sfnt, at + 12));
                (&sfnt[at..at + 4], &sfnt[offset..offset + length], length)
            })
            .collect();
        records.sort_by(|a, b| a.0.cmp(b.0));
        let start = 44 + 20 * count;
        let mut directory = Vec::new();
        let mut data = Vec::new();
        for (tag, table, length) in &records {
            directory.extend_from_slice(tag);
            directory.extend_from_slice(&((start + data.len()) as u32).to_be_bytes());
            directory.extend_from_slice(&(*length as u32).to_be_bytes());
            directory.extend_from_slice(&(*length as u32).to_be_bytes());
            directory.extend_from_slice(&[0; 4]);
            data.extend_from_slice(table);
            while data.len() % 4 != 0 {
                data.push(0);
            }
        }
        let mut out = b"wOFF".to_vec();
        out.extend_from_slice(&sfnt[0..4]);
        out.extend_from_slice(&((start + data.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(count as u16).to_be_bytes());
        out.extend_from_slice(&[0; 30]);
        out.extend_from_slice(&directory);
        out.extend_from_slice(&data);
        out
    }

    fn term() -> Budget {
        Budget::new(td_page::memory::FONTS).unwrap()
    }

    fn font(answer: Answer) -> FaceBytes {
        match answer {
            Answer::Font(bytes) => bytes,
            Answer::Refused(why) => panic!("{why:?}"),
        }
    }

    fn refused(answer: Answer) -> Why {
        match answer {
            Answer::Font(_) => panic!("a font"),
            Answer::Refused(why) => why,
        }
    }

    pub(crate) fn woff2(sfnt: &[u8]) -> Vec<u8> {
        let mut tables = Vec::new();
        for i in 0..be16(sfnt, 4) {
            let record = 12 + i * 16;
            let tag: [u8; 4] = sfnt[record..record + 4].try_into().unwrap();
            let at = be32(sfnt, record + 8);
            let n = be32(sfnt, record + 12);
            let version = if matches!(&tag, b"glyf" | b"loca") {
                3
            } else {
                0
            };
            tables.push((tag, sfnt[at..at + n].to_vec(), version, n));
        }
        tables.sort_by_key(|(tag, ..)| *tag);
        packed::wrap(be32(sfnt, 0) as u32, &tables)
    }

    pub(crate) fn cff_face() -> Vec<u8> {
        encoder::cff_face(encoder::ARCH)
    }

    #[test]
    fn cff_as_opentype_woff_and_woff2_uses_only_its_charged_font_storage() {
        let term = term();
        let base = term.used();
        let cff = cff_face();
        for body in [woff(&cff), woff2(&cff), cff] {
            let face = font(decoded(&body, &term));
            assert_eq!(term.used(), base + face.len());
            drop(face);
            assert_eq!(term.used(), base);
        }
    }
    #[test]
    fn a_broken_unused_cff_glyph_keeps_the_face_and_its_other_glyphs() {
        let mut cff = cff_face();
        let at = cff
            .windows(encoder::ARCH.len())
            .position(|w| w == encoder::ARCH)
            .unwrap();
        cff[at - 1] = 8; // .notdef with a curve but no operands.
        let term = term();
        for body in [woff(&cff), woff2(&cff), cff] {
            let bytes = font(decoded(&body, &term));
            let mut set = td_ui::prose::PageFaces::default();
            set.add(bytes).unwrap();
            assert!(set.maps(0, 'A'));
        }
    }

    #[test]
    fn a_broken_cff_directory_is_refused_before_the_font_is_published() {
        let mut bad = cff_face();
        let at = bad
            .windows(encoder::ARCH.len())
            .position(|w| w == encoder::ARCH)
            .unwrap();
        bad[at - 7] = 255; // CharStrings INDEX claims more entries than fit.
        let term = term();
        for body in [woff(&bad), woff2(&bad), bad] {
            assert_eq!(refused(decoded(&body, &term)), Why::Failed);
        }
    }

    #[test]
    fn woff2_fonts_are_requested_and_temporary_storage_released() {
        let bytes = woff2(&ttf(&['m', '\u{e000}'], 600));
        let term = term();
        let base = term.used();
        let face = font(decoded(&bytes, &term));
        assert!(ACCEPT.starts_with("font/woff2,"));
        assert!(td_ui::sfnt::Font::parse(&face)
            .unwrap()
            .glyph('\u{e000}')
            .is_some());
        assert_eq!(term.used(), base + face.len());
        drop(face);
        assert_eq!(term.used(), base);
        let tight = Budget::new(4096).unwrap();
        assert_eq!(refused(decoded(&bytes, &tight)), Why::Room);
        assert_eq!(
            refused(decoded(&bytes[..bytes.len() - 1], &term)),
            Why::Failed
        );
    }

    #[test]
    fn a_truetype_font_is_kept_and_a_woff_one_decoded_each_charged() {
        let sfnt = ttf(&['m', '\u{e000}'], 600);
        let term = term();
        let base = term.used();
        let kept = font(decoded(&sfnt, &term));
        assert_eq!(&kept[..], &sfnt[..]);
        assert!(term.used() >= base + sfnt.len());
        let read = td_ui::sfnt::Font::parse(&kept).unwrap();
        assert!(read.glyph('\u{e000}').is_some());
        drop(kept);
        assert_eq!(term.used(), base, "its charge goes with it");
        let wrapped = woff(&sfnt);
        assert_eq!(td_woff::sniff(&wrapped), Container::Woff);
        let decoded = font(decoded(&wrapped, &term));
        let read = td_ui::sfnt::Font::parse(&decoded).unwrap();
        assert_eq!(
            read.glyph('m'),
            td_ui::sfnt::Font::parse(&sfnt).unwrap().glyph('m')
        );
        assert!(term.used() >= base + decoded.len());
        drop(decoded);
        assert_eq!(term.used(), base, "the window let go too");
    }

    #[test]
    fn fonts_td_does_not_draw_or_read_are_refused_by_why() {
        let term = term();
        let sfnt = ttf(&['m'], 600);
        let mut cff = sfnt.clone();
        cff[0..4].copy_from_slice(b"OTTO");
        assert_eq!(refused(decoded(&cff, &term)), Why::Unsupported);
        let mut cff_woff = woff(&sfnt);
        cff_woff[4..8].copy_from_slice(b"OTTO");
        assert_eq!(refused(decoded(&cff_woff, &term)), Why::Unsupported);
        assert_eq!(refused(decoded(b"wOF2 and more", &term)), Why::Failed);
        assert_eq!(refused(decoded(b"ttcf and more", &term)), Why::Unsupported);
        assert_eq!(refused(decoded(b"<html>", &term)), Why::Failed);
        assert_eq!(refused(decoded(b"", &term)), Why::Failed);
        // A TrueType tag over bytes that do not read.
        assert_eq!(
            refused(decoded(b"\x00\x01\x00\x00junk", &term)),
            Why::Failed
        );
        let mut broken = woff(&sfnt);
        broken[8..12].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(refused(decoded(&broken, &term)), Why::Failed);
    }

    #[test]
    fn a_font_past_its_bound_or_its_term_is_refused_for_room() {
        let sfnt = ttf(&['m'], 600);
        // A WOFF whose one table claims more than a font may decode to.
        let mut big = woff(&sfnt);
        let table = 44 + 8;
        let past = (MAX_FONT_BYTES as u32).to_be_bytes();
        big[table + 4..table + 8].copy_from_slice(&past);
        assert_eq!(refused(decoded(&big, &term())), Why::Room);
        // A TrueType body past it.
        let mut long = sfnt.clone();
        long.resize(MAX_FONT_BYTES + 1, 0);
        assert_eq!(refused(decoded(&long, &term())), Why::Room);
        // A term without room for the font, or for the window beside it.
        let tight = Budget::new(sfnt.len() / 2).unwrap();
        assert_eq!(refused(decoded(&sfnt, &tight)), Why::Room);
        let wrapped = woff(&sfnt);
        let tight = Budget::new(sfnt.len() + WINDOW_BYTES / 2).unwrap();
        assert_eq!(refused(decoded(&wrapped, &tight)), Why::Room);
    }

    #[test]
    fn mutated_fonts_are_kept_or_refused_without_a_panic() {
        let sfnt = ttf(&['m', 'q', '\u{e000}'], 600);
        let cff = encoder::cff_face(encoder::ARCH);
        let files = [woff(&sfnt), sfnt, woff2(&cff), cff];
        let term = term();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for round in 0..2000 {
            let mut bytes = files[round % files.len()].clone();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let at = state as usize % bytes.len();
            bytes[at] = (state >> 32) as u8;
            if round % 7 == 0 {
                bytes.truncate(at);
            }
            if let Answer::Font(bytes) = decoded(&bytes, &term) {
                assert!(td_ui::prose::PageFaces::validate(&bytes).is_ok());
            }
        }
    }
}
