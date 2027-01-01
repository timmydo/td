//! Subresources fetched (DESIGN.md §10, "Subresources" and "Slots"): at
//! most `MAX_SUBRESOURCES` fetches out across the window's pages, stopped
//! ones included until the service answers, each on a thread of its own
//! and each hop asked within its page's `STYLE_WAIT`; and a navigation's
//! page waiting for its sheets, on the navigation's fetch thread, until
//! they settle or `STYLE_WAIT` passes, the render thread decoding each as
//! it comes.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::blocking::{self, Blocking, Screen, Tally};
use crate::cookies::{self, Site};
use crate::document::{Document, Dropped, Made, Renderer, Stop, Styling};
use crate::fetch::{self, Ask, Failure, Loaded, RequestPolicy};
use td_adblock::Kind;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString};
use td_js_web::script::{Resource, Resources};
use td_page::gather::{self, Refused, Sheets};
use td_page::sheets::SheetBase;
use td_url::{Reference, Url};

pub mod assets;
pub mod download;
mod integrity;
pub mod late;
pub mod request;
mod scripts;
pub mod socket;

/// The most subresource fetches out at once, across the window's pages.
pub const MAX_SUBRESOURCES: usize = 8;

/// The counted requests td-web's fetch service serves at once: its
/// `[web-fetch]` unit's `--workers` and td-launch's `WEB_FETCH_WORKERS` on a
/// host, which a recipe test holds equal to this.
pub const SERVICE_WORKERS: usize = 12;
// Leave headroom for navigation handoff among counted subresources.
// After handoff each stream uses a separate place in the stream pool.
const _: () = assert!(crate::app::MAX_WORKERS + MAX_SUBRESOURCES <= SERVICE_WORKERS);
const _: () =
    assert!(crate::app::MAX_WORKERS + crate::app::MAX_SAVES + SCRIPT_SLOTS <= SERVICE_WORKERS);
/// One wait per page, from the reply or the first scripted snapshot.
pub const STYLE_WAIT: Duration = Duration::from_secs(3);
/// How often a waiting page looks at its stop flag and for a free slot.
pub const TICK: Duration = Duration::from_millis(20);
/// What a sheet asks: `public` whatever its page's reach, CSS, at most
/// td-css's bound for one sheet; its page's deadline is set as it asks.
pub(crate) const SHEET: Ask = Ask {
    public: true,
    accept: gather::ACCEPT,
    limit: gather::MAX_SHEET as u64,
    deadline: None,
};

pub(crate) const SCRIPT_SLOTS: usize = 4;

#[derive(Default)]
struct Counts {
    out: AtomicUsize,
    scripts: AtomicUsize,
    sockets: AtomicUsize,
    large: AtomicBool,
}

/// The window's subresource slots: how many fetches are out.
pub struct Slots(BudgetShared<Counts>);

/// One subresource fetch out, held until its body is let go.
pub struct Slot {
    counts: BudgetShared<Counts>,
    script: bool,
}

impl Slots {
    pub fn new(memory: &Budget) -> Result<Self, BudgetError> {
        BudgetShared::new(memory, Counts::default()).map(Self)
    }

    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        self.0.try_clone().map(Self)
    }

    /// A slot, when fewer than `MAX_SUBRESOURCES` are out.
    fn take(&self) -> Option<Slot> {
        self.take_within(MAX_SUBRESOURCES)
    }

    /// A slot, when fewer than `most` are out: pictures leave room for
    /// sheets (DESIGN.md §10, "Slots").
    pub(crate) fn take_within(&self, most: usize) -> Option<Slot> {
        let most = most.min(MAX_SUBRESOURCES);
        let out = self.0.try_clone().ok()?;
        let mut held = self.out();
        loop {
            if held >= most {
                return None;
            }
            match self
                .0
                .out
                .compare_exchange(held, held + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => {
                    return Some(Slot {
                        counts: out,
                        script: false,
                    })
                }
                Err(now) => held = now,
            }
        }
    }

    /// Script sources and Fetch share four of the non-sheet slots.
    fn take_script(&self) -> Option<Slot> {
        let mut slot = self.take_within(crate::pictures::PICTURE_SLOTS)?;
        self.0
            .scripts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < SCRIPT_SLOTS).then_some(n + 1)
            })
            .ok()?;
        slot.script = true;
        Some(slot)
    }

    /// How many fetches are out, all kinds together.
    pub fn out(&self) -> usize {
        self.0.out.load(Ordering::SeqCst)
    }
}

impl Slot {
    /// The window's one place for a body past `MAX_PICTURE_BODY`, waited
    /// for until `deadline`; none past it or once `gone`.
    pub(crate) fn large(&self, deadline: Instant, gone: &dyn Fn() -> bool) -> Option<Large> {
        let counts = self.counts.try_clone().ok()?;
        loop {
            if gone() || Instant::now() >= deadline {
                return None;
            }
            if !self.counts.large.swap(true, Ordering::SeqCst) {
                return Some(Large(counts));
            }
            std::thread::sleep(TICK);
        }
    }
}

/// Held until the large body is let go.
pub(crate) struct Large(BudgetShared<Counts>);

impl Drop for Large {
    fn drop(&mut self) {
        self.0.large.store(false, Ordering::SeqCst);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.script {
            self.counts.scripts.fetch_sub(1, Ordering::SeqCst);
        }
        self.counts.out.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A sheet that came, its slot held until the render thread lets its
/// body go.
pub struct Arrived {
    pub at: usize,
    pub loaded: Loaded,
    _address: td_alloc::Charge,
    _slot: Slot,
}

impl Arrived {
    pub(crate) fn decode(self, sheets: &mut Sheets) {
        let reply = &self.loaded.reply;
        let content_type = reply
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        if sheets
            .arrived(self.at, &self.loaded.url, content_type, &reply.body)
            .is_err()
        {
            sheets.refused(self.at, Refused::Skipped);
        }
    }
}

/// The sheets a page hands the render thread at once: one a slot.
pub type Arrivals = [Option<Arrived>; MAX_SUBRESOURCES];

/// What a sheet's fetch thread answers, each holding its slot until it is
/// taken, so no page has more answers waiting than there are slots.
/// Held by value: the mailbox has one place a slot for them.
#[allow(clippy::large_enum_variant)]
enum Answer {
    Came(Arrived),
    Refused(usize, Refused, Slot),
}

/// Where a page's sheet fetches answer: a place for each slot, since each
/// answer holds one until it is taken; and whether the page has gone on
/// without them, stopped, styled or late, which each reads before each
/// hop.
struct Mailbox {
    answers: Mutex<[Option<Answer>; MAX_SUBRESOURCES]>,
    ready: Condvar,
    gone: AtomicBool,
}

/// Sets `gone` however the page's wait ends, and lets go of the answers
/// left, so their slots free at once.
struct Leaving<'a>(&'a Mailbox);

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        self.0.gone.store(true, Ordering::SeqCst);
        // Taken under the lock `put` reads `gone` under, so none is put
        // after; dropped once it is released.
        let left = std::mem::take(
            &mut *self
                .0
                .answers
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        drop(left);
    }
}

impl Mailbox {
    /// `answer` left for the page, or, the page gone, dropped here with
    /// its body and slot. A place is always free: each answer waiting
    /// holds one of the `MAX_SUBRESOURCES` slots.
    fn put(&self, answer: Answer) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        let unkept = if self.gone.load(Ordering::SeqCst) {
            Some(answer)
        } else {
            match answers.iter_mut().find(|answer| answer.is_none()) {
                Some(free) => {
                    *free = Some(answer);
                    None
                }
                None => Some(answer),
            }
        };
        drop(answers);
        drop(unkept);
        self.ready.notify_one();
    }

    /// The answers come, each taken by `each`, after waiting at most
    /// `wait` for the first when none has.
    fn take(&self, wait: Duration, mut each: impl FnMut(Answer)) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if !wait.is_zero() && answers.iter().all(Option::is_none) {
            answers = match self.ready.wait_timeout(answers, wait) {
                Ok((answers, _)) => answers,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        for answer in answers.iter_mut() {
            if let Some(answer) = answer.take() {
                each(answer);
            }
        }
    }
}

pub(crate) enum SheetUrl<'a> {
    Document(&'a Url),
    Response(crate::address::Held<Url>),
}

impl core::ops::Deref for SheetUrl<'_> {
    type Target = Url;

    fn deref(&self) -> &Url {
        match self {
            Self::Document(base) => base,
            Self::Response(url) => url,
        }
    }
}

/// The URL the URLs a sheet of the page's style set names are joined
/// against (td-page's `SheetBase`): the page's `base` for a `style`
/// element's or attribute's; for a gathered sheet the URL it answered
/// from, after redirects, as CSS Values 4 resolves a sheet's URLs against
/// its response URL; none for a `data:` sheet's, which has no URL.
pub(crate) fn sheet_url<'u>(
    from: SheetBase,
    sheets: Option<&Sheets>,
    base: &'u Url,
    memory: &Budget,
) -> Result<Option<SheetUrl<'u>>, BudgetError> {
    match from {
        SheetBase::Document => Ok(Some(SheetUrl::Document(base))),
        SheetBase::Gathered(at) => match sheets.and_then(|sheets| sheets.answered(at as usize)) {
            Some(text) => match crate::address::parse(memory, text) {
                Ok(url) => Ok(Some(SheetUrl::Response(url))),
                Err(td_url::AddressError::Storage) => Err(BudgetError::Limit),
                Err(_) => Ok(None),
            },
            None => Ok(None),
        },
    }
}

/// Whether what a sheet of the page's style set names is fetched as
/// another site's (`Sheets::is_foreign`): a gathered sheet off-site at
/// any hop, or imported by one that was; with no sheets at hand, so too.
/// A `style` element's or attribute's is the page's own.
pub(crate) fn sheet_foreign(from: SheetBase, sheets: Option<&Sheets>) -> bool {
    match from {
        SheetBase::Document => false,
        SheetBase::Gathered(at) => sheets.is_none_or(|sheets| sheets.is_foreign(at as usize)),
    }
}

/// `text`, a URL a sheet names, joined against the sheet's URL
/// (`sheet_url`); with none, a `data:` sheet's, only an absolute URL. None
/// when it does not parse.
pub(crate) fn join_in_sheet(
    memory: &Budget,
    sheet: Option<&Url>,
    text: &str,
) -> Result<Option<crate::address::Held<Url>>, BudgetError> {
    let joined = match sheet {
        Some(base) => {
            crate::address::resolve(memory, base, text).and_then(|to| match to.into_charged() {
                (Reference::Fetch { url, .. }, room) => {
                    crate::address::Held::redirect(memory, url, None, room).map(Some)
                }
                (Reference::Other { .. }, _) => Ok(None),
            })
        }
        None => crate::address::parse(memory, text.trim_matches(|c: char| c <= ' ')).map(Some),
    };
    match joined {
        Ok(url) => Ok(url),
        Err(td_url::AddressError::Storage) => Err(BudgetError::Limit),
        Err(_) => Ok(None),
    }
}

/// Whether a sheet that answered is applied: a status `2xx` and a type
/// `text/css`, or none given, as Fetch takes a style sheet's (DESIGN.md
/// §10, "Requests").
pub(crate) fn acceptable(loaded: &Loaded) -> bool {
    let css = loaded.reply.header("content-type").is_none_or(|kind| {
        let essence = kind.split(';').next().unwrap_or("");
        essence.trim().eq_ignore_ascii_case("text/css")
    });
    (200..300).contains(&loaded.reply.status) && css
}

fn complete_css(loaded: &Loaded) -> bool {
    complete(loaded, &["text/css"])
}

pub fn complete(loaded: &Loaded, accepted: &[&str]) -> bool {
    let reply = &loaded.reply;
    if reply.status != 200 {
        return false;
    }
    let mut found = false;
    for (name, value) in &reply.headers {
        if name.eq_ignore_ascii_case("content-range") {
            return false;
        }
        if name.eq_ignore_ascii_case("content-type") {
            if found
                || value.contains(',')
                || !value.split(';').next().is_some_and(|s| {
                    accepted
                        .iter()
                        .any(|kind| s.trim_matches([' ', '\t']).eq_ignore_ascii_case(kind))
                })
            {
                return false;
            }
            found = true;
        }
    }
    found
}

/// What a sheet of a page with script is asked and taken under.
struct Grant {
    origin: BudgetString,
    resources: BudgetShared<Resources>,
    /// Another origin must grant the page's: its link asks for CORS, or
    /// names a digest, and whether that one fits would tell of the bytes.
    shared: bool,
    // A late link reports its result, so a passive foreign answer
    // without an explicit grant is never eligible.
    local: bool,
    integrity: Option<BudgetString>,
}

impl Grant {
    fn of(styling: &Styling, at: usize, b: &Budget) -> Result<Option<Self>, BudgetError> {
        let Some(resources) = styling.sheet_policy() else {
            return Ok(None);
        };
        let integrity = styling
            .sheet_attribute(at, "integrity")
            .filter(|value| !value.trim_ascii().is_empty());
        Ok(Some(Self {
            origin: BudgetString::copy(b, styling.url().origin())?,
            resources: resources.try_clone()?,
            shared: integrity.is_some() || styling.sheet_attribute(at, "crossorigin").is_some(),
            local: false,
            integrity: integrity
                .map(|value| BudgetString::copy(b, value))
                .transpose()?,
        }))
    }

    fn takes(&self, loaded: &Loaded) -> bool {
        complete_css(loaded)
            && self
                .integrity
                .as_ref()
                .is_none_or(|value| integrity::verifies(value, &loaded.reply.body))
    }
}

/// What a sheet's fetch thread is given: where it is fetched from, its
/// page's site, whether another site's sheet imports it, the jar, its
/// deadline, its navigation's stop flag, and where it answers.
struct Asked {
    at: usize,
    url: BudgetString,
    grant: Option<Grant>,
    site: Site,
    foreign: bool,
    /// The page's URL, the window's blocking and the page's tally the
    /// sheet is checked with (DESIGN.md, "Blocking").
    page: BudgetString,
    blocking: Blocking,
    tally: Tally,
    cookies: cookies::Shared,
    deadline: Instant,
    stopped: Option<Stop>,
    mailbox: BudgetShared<Mailbox>,
}

/// A refused thread name leaves the fetch free to run unnamed.
pub(super) fn fetch_thread(budget: &Budget, name: &str) -> std::thread::Builder {
    let builder = std::thread::Builder::new();
    match td_alloc::string_in(budget, name) {
        Ok(name) => builder.name(name),
        Err(_) => builder,
    }
}

/// Fetches sheet `asked.at` on a thread of its own, holding `slot` until
/// its answer is taken, and a body that came until it is let go. A page
/// stopped, or past its deadline, before a hop asks no more and answers
/// nothing: it is let go, or late.
fn spawn(fetcher: &fetch::Shared, asked: Asked, slot: Slot) -> Result<(), ()> {
    let fetcher = fetch::Shared::clone(fetcher);
    fetch_thread(asked.url.budget(), "td-web sheet")
        .spawn(move || {
            let Asked {
                at,
                url,
                grant,
                site,
                foreign,
                page,
                blocking,
                tally,
                cookies,
                deadline,
                stopped,
                mailbox,
            } = asked;
            let ask = Ask {
                deadline: Some(deadline),
                ..SHEET
            };
            // The page let go, or its navigation stopped or overtaken,
            // which the window says at once.
            let gone = || {
                mailbox.gone.load(Ordering::SeqCst) || stopped.as_ref().is_some_and(Stop::is_set)
            };
            let screen = Screen::subresource(
                &blocking,
                Some(&tally),
                Kind::Stylesheet,
                page.as_str(),
                site.host(),
            );
            let judge = |url: &Url, redirected| {
                grant
                    .as_ref()
                    .is_none_or(|g| g.resources.admits(Resource::Style, url, redirected))
            };
            let fetched = match crate::address::parse(mailbox.budget(), url.as_str()) {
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
                        grant.as_ref().map(|g| {
                            let policy = match (g.shared, g.local) {
                                (true, _) => RequestPolicy::granted(&g.origin, &judge),
                                (false, true) => {
                                    RequestPolicy::local(&g.origin, false).judged(&judge)
                                }
                                (false, false) => RequestPolicy::passive(&g.origin, &judge),
                            };
                            policy.upgrading(g.resources.upgrades())
                        }),
                    )
                }
                Err(_) => Err(Failure::Fetch),
            };
            drop((url, site, page, blocking, tally, cookies));
            let taken = |loaded: &Loaded| match &grant {
                Some(grant) => grant.takes(loaded),
                None => acceptable(loaded),
            };
            let answer = match fetched {
                Ok(loaded) if taken(&loaded) => {
                    match mailbox.budget().charge(loaded.url.retained_bytes()) {
                        Ok(room) => Answer::Came(Arrived {
                            at,
                            loaded,
                            _address: room,
                            _slot: slot,
                        }),
                        Err(_) => Answer::Refused(at, Refused::Skipped, slot),
                    }
                }
                Ok(_)
                | Err(
                    Failure::Fetch
                    | Failure::Large
                    | Failure::Mixed
                    | Failure::Redirect
                    | Failure::TooLong(_)
                    | Failure::Away(_)
                    | Failure::Policy
                    | Failure::Blocked,
                ) => Answer::Refused(at, Refused::Failed, slot),
                Err(Failure::Stopped) => return,
            };
            // A page no longer waiting lets the body go with the last of
            // the mailbox, here, a fetch thread's own allocation.
            mailbox.put(answer);
        })
        .map(drop)
        .map_err(drop)
}

/// The page `styling` once its sheets have settled, or once the deadline
/// passes with those that came by then; none once `stopped`, the page
/// let go on the render thread. Its sheets are fetched as slots free
/// until the deadline, each handed to the render thread as it comes so
/// its imports are asked for at once, those of its own site with the
/// jar's `cookies` (DESIGN.md §6, "Cookies"), each checked by `blocking`
/// and one blocked counted in the page's `tally` (DESIGN.md,
/// "Blocking").
#[allow(clippy::too_many_arguments)]
pub fn gather(
    blocking: &Blocking,
    tally: &Tally,
    fetcher: &fetch::Shared,
    cookies: &cookies::Shared,
    renderer: &Renderer,
    slots: &Slots,
    styling: Styling,
    waiting: &std::sync::mpsc::Sender<()>,
    received: Instant,
    wait: Duration,
    stopped: &AtomicBool,
) -> Option<Document> {
    let mut styling = styling;
    if let Some((page, queue, encoding)) = styling.scripts() {
        scripts::gather(
            blocking, tally, fetcher, cookies, slots, page, queue, encoding, stopped,
        );
        match renderer.styles(styling, Default::default(), wait.is_zero())? {
            Made::Document(document) => return Some(document),
            Made::Styles(next) => styling = next,
        }
    }
    // Inline-only startup ran in the first render job. Both paths
    // determine the permitted sheet list only at the scripted snapshot.
    let start = if styling.sheet_policy().is_some() {
        Instant::now()
    } else {
        received
    };
    let deadline = start.checked_add(wait).unwrap_or(start);
    if Instant::now() < deadline && styling.wanted().is_some() {
        let _ = waiting.send(());
    }
    let mailbox = Mailbox {
        answers: Mutex::new(Default::default()),
        ready: Condvar::new(),
        gone: AtomicBool::new(false),
    };
    let Ok(mailbox) = BudgetShared::new(renderer.budget(), mailbox) else {
        // No room to wait: styled now with what it has.
        return finished(
            renderer,
            renderer.styles(styling, Default::default(), true)?,
        );
    };
    let _leaving = Leaving(&mailbox);
    let mut held: Arrivals = Default::default();
    loop {
        if stopped.load(Ordering::SeqCst) {
            // Its fetches told first, so none asks another hop once the
            // page is gone.
            mailbox.gone.store(true, Ordering::SeqCst);
            drop(held);
            renderer.let_go(Dropped::Styling(styling));
            return None;
        }
        let finish = Instant::now() >= deadline;
        // Ask for what is wanted, in order, while slots last and there
        // is time.
        while let Some((at, url)) = styling.wanted().filter(|_| !finish) {
            if styling.sheet_policy().is_some()
                && styling
                    .sheet_attribute(at, "integrity")
                    .is_some_and(|value| {
                        !value.trim_ascii().is_empty() && !integrity::readable(value)
                    })
            {
                styling.refused(at, Refused::Skipped);
                continue;
            }
            let Some(slot) = slots.take() else {
                break;
            };
            let budget = renderer.budget();
            let copied = (|| {
                Ok::<_, BudgetError>(Asked {
                    at,
                    url: BudgetString::copy(budget, url)?,
                    grant: Grant::of(&styling, at, budget)?,
                    site: Site::of(styling.url(), budget)?,
                    foreign: styling.is_foreign(at),
                    page: blocking::page_text(styling.url(), budget)?,
                    blocking: blocking.try_clone()?,
                    tally: tally.try_clone()?,
                    cookies: cookies.try_clone()?,
                    deadline,
                    stopped: Some(styling.stop()),
                    mailbox: mailbox.try_clone()?,
                })
            })();
            let Ok(asked) = copied else {
                styling.refused(at, Refused::Skipped);
                continue;
            };
            match spawn(fetcher, asked, slot) {
                Ok(()) => styling.asked(at),
                Err(()) => styling.refused(at, Refused::Failed),
            }
        }
        // What has come, each holding a slot, so no more than there are.
        mailbox.take(Duration::ZERO, |answer| {
            take(&mut styling, &mut held, answer)
        });
        if finish || held.iter().any(Option::is_some) || !styling.unsettled() {
            let arrived = std::mem::take(&mut held);
            match renderer.styles(styling, arrived, finish)? {
                Made::Document(document) => return Some(document),
                Made::Styles(next) => {
                    styling = next;
                    continue;
                }
            }
        }
        let wait = deadline.saturating_duration_since(Instant::now()).min(TICK);
        mailbox.take(wait, |answer| take(&mut styling, &mut held, answer));
    }
}

/// A finished styling's document; a page asked to wait again is not
/// reached, since `finish` styles it, and is let go on the render
/// thread.
fn finished(renderer: &Renderer, made: Made) -> Option<Document> {
    match made {
        Made::Document(document) => Some(document),
        Made::Styles(styling) => {
            renderer.let_go(Dropped::Styling(styling));
            None
        }
    }
}

/// An answer taken: a sheet that came held for the render thread, one
/// refused counted, its slot given back.
fn take(styling: &mut Styling, held: &mut Arrivals, answer: Answer) {
    match answer {
        Answer::Came(arrived) => {
            // Before it arrives, so the sheets it imports are foreign too.
            if arrived.loaded.off_site {
                styling.foreign(arrived.at);
            }
            match held.iter_mut().find(|slot| slot.is_none()) {
                Some(free) => *free = Some(arrived),
                // Not reached: each held holds one of the slots.
                None => styling.refused(arrived.at, Refused::Skipped),
            }
        }
        Answer::Refused(at, why, slot) => {
            drop(slot);
            styling.refused(at, why);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::unreachable)]
mod tests {
    use super::*;
    use crate::fetch::Reply;
    use crate::made::{markup, measure, WANT};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use td_alloc::Budget;

    fn classic_memory(redirect: bool) {
        struct Host;
        impl td_js_web::PageHost for Host {}
        impl td_js::Host for Host {
            fn allow_compile_strings(&self) -> bool {
                false
            }
            fn random_u64(&mut self) -> u64 {
                1
            }
            fn print(&mut self, _: td_js::StrView<'_>) {}
            fn wall_time_ms(&mut self) -> i64 {
                0
            }
            fn now(&mut self) -> u64 {
                0
            }
            fn deadline(&self) -> Option<u64> {
                None
            }
            fn cancelled(&self) -> bool {
                false
            }
        }
        let root = Budget::new(32 << 20).unwrap();
        let page = "https://example.org/";
        let path = format!("{page}{}", "x".repeat(60_000));
        let start = "https://example.org/first";
        let source = if redirect { start } else { &path };
        let later = if redirect {
            "<script>1</script>"
        } else {
            "<script src='/other'></script>"
        };
        let html = format!("<script src='{source}'></script>{later}");
        let mut prepared = td_js_web::Session::prepare_scripts(&html, &root, &mut Host, true, page)
            .unwrap()
            .unwrap();
        let _fill = root.charge(root.limit() - root.used() - 32768).unwrap();
        let table = Arc::new(
            fetch::tests::Table::default()
                .redirect(start, &path)
                .page(&path, "text/javascript", "1")
                .page("https://example.org/other", "text/javascript", "2"),
        );
        let service = table.clone() as fetch::Shared;
        let memory = Budget::new(4 << 20).unwrap();
        let tally = Tally::new(&memory).unwrap();
        scripts::gather(
            &Blocking::new(blocking::Lists::None, &memory).unwrap(),
            &tally,
            &service,
            &fetch::tests::jar(),
            &Slots::new(&memory).unwrap(),
            &Url::parse(page).unwrap(),
            &mut prepared,
            td_charset::Encoding::Utf8,
            &AtomicBool::new(false),
        );
        if redirect {
            assert!(table.urls().contains(&path));
        } else {
            assert!(table.urls().is_empty(), "a later script was fetched");
        }
        assert!(tally.scripts().out_of_memory());
        drop(_fill);
        let options = td_js::EngineOptions {
            hash_key: [43, 73],
            verify: false,
            stress: false,
            print: false,
        };
        assert!(matches!(
            prepared.start(options, &mut Host),
            Err(td_js::Termination::OutOfMemory)
        ));
    }

    #[test]
    fn classic_memory_loss_before_dispatch_stops_the_batch() {
        classic_memory(false)
    }

    #[test]
    fn classic_memory_loss_on_redirect_stops_preparation() {
        classic_memory(true)
    }

    #[test]
    fn script_slots_are_shared_and_still_leave_room_for_sheets() {
        let b = Budget::new(1 << 20).unwrap();
        let slots = Slots::new(&b).unwrap();
        let scripts: Vec<_> = (0..4).map(|_| slots.take_script().unwrap()).collect();
        let other = slots.try_clone().unwrap();
        assert!(other.take_script().is_none());
        assert_eq!(other.out(), 4);
        let pictures: Vec<_> = (0..2)
            .map(|_| other.take_within(crate::pictures::PICTURE_SLOTS).unwrap())
            .collect();
        let sheets: Vec<_> = (0..2).map(|_| slots.take().unwrap()).collect();
        assert!(other.take().is_none());
        drop(scripts);
        assert_eq!(slots.out(), 4);
        assert!(other.take_script().is_some());
        drop((pictures, sheets));
        assert_eq!(slots.out(), 0);
    }

    /// One large body in the window at a time: another waits its turn, and
    /// is refused past its deadline or once its page is gone.
    #[test]
    fn large_bodies_take_turns() {
        let budget = Budget::new(1 << 20).unwrap();
        let slots = Slots::new(&budget).unwrap();
        let (one, two) = (slots.take().unwrap(), slots.take().unwrap());
        let soon = || Instant::now() + 2 * TICK;
        let later = Instant::now() + std::time::Duration::from_secs(60);
        let now = Instant::now();
        assert!(one.large(now, &|| false).is_none(), "past it, none out");
        assert!(one.large(later, &|| true).is_none(), "gone, none out");
        let held = one.large(later, &|| false).unwrap();
        assert!(two.large(soon(), &|| false).is_none(), "past its deadline");
        assert!(two.large(later, &|| true).is_none(), "its page gone");
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| two.large(later, &|| false).is_some());
            std::thread::sleep(2 * TICK);
            assert!(!waiting.is_finished());
            drop(held);
            assert!(waiting.join().unwrap());
        });
        assert!(one.large(later, &|| false).is_some(), "let go again");
    }

    #[test]
    fn sheet_worker_names_use_the_page_root() {
        let url = Url::parse("https://example.org/a.css").unwrap();
        let fixture = Budget::with_reservation_limit(1 << 20, usize::MAX).unwrap();
        let slots = Slots::new(&fixture).unwrap();
        for (attempts, name) in [(2, Some("td-web sheet")), (1, None)] {
            // Copying the request URL spends the first root reservation.
            let root = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            let mailbox = BudgetShared::new(&fixture, mailbox()).unwrap();
            let asked = Asked {
                grant: None,
                at: 0,
                url: BudgetString::copy(&root, &url.text()).unwrap(),
                site: Site::of(&url, &fixture).unwrap(),
                foreign: false,
                page: BudgetString::copy(&fixture, "https://example.org/").unwrap(),
                blocking: Blocking::new(blocking::Lists::None, &fixture).unwrap(),
                tally: Tally::new(&fixture).unwrap(),
                cookies: fetch::tests::jar(),
                deadline: Instant::now() + Duration::from_secs(60),
                stopped: Some(Stop(Arc::new(AtomicBool::new(false)))),
                mailbox: mailbox.try_clone().unwrap(),
            };
            let worker = fetch::tests::observe_worker(200, |fetcher| {
                spawn(fetcher, asked, slots.take().unwrap()).unwrap();
            });
            assert_eq!(worker.name(), name);
            assert_eq!(slots.out(), 1, "the sheet answer holds its slot");
            mailbox.take(Duration::ZERO, |answer| {
                assert!(matches!(answer, Answer::Came(_)))
            });
            assert_eq!(slots.out(), 0);
        }
    }

    /// Answers from a table, stopping the navigation once asked.
    struct StopsNavigation {
        table: crate::fetch::tests::Table,
        stop: Arc<AtomicBool>,
    }

    impl fetch::Fetcher for StopsNavigation {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            self.stop.store(true, Ordering::SeqCst);
            self.table.get(url, ask, cookie)
        }
    }

    /// A sheet's fetch watches its navigation's stop flag, not only its
    /// mailbox, which the page lets go a turn later: stopped while its
    /// answer was out, it keeps none of its cookies.
    #[test]
    fn a_sheet_fetch_keeps_no_cookie_once_its_navigation_stops() {
        let budget = Budget::new(1 << 20).unwrap();
        let slots = Slots::new(&budget).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let at = "https://example.org/a.css";
        let fetcher: fetch::Shared = Arc::new(StopsNavigation {
            table: crate::fetch::tests::Table::default().reply(
                at,
                200,
                &[("content-type", "text/css"), ("set-cookie", "a=1")],
                b"p{}",
            ),
            stop: Arc::clone(&stop),
        });
        let jar = crate::fetch::tests::jar();
        let mailbox = Mailbox {
            answers: Mutex::new(Default::default()),
            ready: Condvar::new(),
            gone: AtomicBool::new(false),
        };
        let mailbox = BudgetShared::new(&budget, mailbox).unwrap();
        let url = Url::parse(at).unwrap();
        let asked = Asked {
            grant: None,
            at: 0,
            url: BudgetString::copy(&budget, at).unwrap(),
            site: Site::of(&url, &budget).unwrap(),
            foreign: false,
            page: BudgetString::copy(&budget, at).unwrap(),
            blocking: Blocking::new(blocking::Lists::None, &budget).unwrap(),
            tally: Tally::new(&budget).unwrap(),
            cookies: jar.try_clone().unwrap(),
            deadline: Instant::now() + Duration::from_secs(60),
            stopped: Some(crate::document::Stop(Arc::clone(&stop))),
            mailbox: mailbox.try_clone().unwrap(),
        };
        spawn(&fetcher, asked, slots.take().unwrap()).unwrap();
        let mut answered = false;
        // A condvar may wake early: asked again until it answers.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !answered && Instant::now() < deadline {
            mailbox.take(Duration::from_millis(100), |_| answered = true);
        }
        assert!(answered, "the sheet answered");
        assert!(!mailbox.gone.load(Ordering::SeqCst));
        let mut header = jar.header_buffer().unwrap();
        jar.header(&url, cookies::Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "", "a=1 not kept");
    }

    fn loaded(status: u16, kind: Option<&str>) -> Loaded {
        Loaded {
            url: crate::address::parse(&Budget::new(1 << 20).unwrap(), "https://example.org/a.css")
                .unwrap(),
            fragment: None,
            inherit_fragment: false,
            reply: Reply {
                status,
                headers: kind
                    .map(|kind| ("content-type".to_string(), kind.to_string()))
                    .into_iter()
                    .collect(),
                ..Reply::default()
            },
            off_site: false,
            posted: None,
            resume: None,
        }
    }

    fn mailbox() -> Mailbox {
        Mailbox {
            answers: Mutex::new(Default::default()),
            ready: Condvar::new(),
            gone: AtomicBool::new(false),
        }
    }

    /// Every answer holds its slot until taken, so the slots out bound
    /// the answers waiting, which the mailbox has a place for each of.
    #[test]
    fn no_answer_is_lost_however_fast_refusals_come() {
        let memory = Budget::new(1 << 20).unwrap();
        let slots = Slots::new(&memory).unwrap();
        let mailbox = mailbox();
        for at in 0..MAX_SUBRESOURCES {
            let slot = slots.take().unwrap();
            mailbox.put(Answer::Refused(at, Refused::Failed, slot));
        }
        // Nothing more is asked until one is taken.
        assert!(slots.take().is_none());
        let mut taken = Vec::new();
        mailbox.take(Duration::ZERO, |answer| match answer {
            Answer::Refused(at, _, _) => taken.push(at),
            Answer::Came(_) => unreachable!(),
        });
        assert_eq!(taken, (0..MAX_SUBRESOURCES).collect::<Vec<_>>());
        assert_eq!(slots.out(), 0);
    }

    /// A page gone: an answer is dropped as it comes and those left are
    /// let go as it leaves, so their slots free without waiting for
    /// anything else.
    #[test]
    fn a_page_gone_frees_its_answers_slots_at_once() {
        let memory = Budget::new(1 << 20).unwrap();
        let slots = Slots::new(&memory).unwrap();
        let mailbox = mailbox();
        let leaving = Leaving(&mailbox);
        mailbox.put(Answer::Refused(0, Refused::Failed, slots.take().unwrap()));
        assert_eq!(slots.out(), 1);
        drop(leaving);
        assert!(mailbox.gone.load(Ordering::SeqCst));
        assert_eq!(slots.out(), 0);
        mailbox.put(Answer::Refused(1, Refused::Failed, slots.take().unwrap()));
        assert_eq!(slots.out(), 0);
    }

    #[test]
    fn a_sheet_is_css_by_its_types_essence_or_with_no_type() {
        assert!(acceptable(&loaded(200, Some("text/css"))));
        assert!(acceptable(&loaded(206, Some(" Text/CSS ; charset=utf-8"))));
        // Fetch takes a style sheet with no type at all.
        assert!(acceptable(&loaded(200, None)));
        assert!(!acceptable(&loaded(200, Some("text/plain"))));
        assert!(!acceptable(&loaded(200, Some("text/css2"))));
        assert!(!acceptable(&loaded(404, Some("text/css"))));
        assert!(!acceptable(&loaded(304, None)));
    }

    /// Resident and peak resident KiB, and the peak reset to now.
    fn resident() -> (usize, usize) {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let kib = |name: &str| -> usize {
            let line = status.lines().find(|l| l.starts_with(name)).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        (kib("VmRSS:"), kib("VmHWM:"))
    }

    fn reset_peak() {
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
    }

    /// The host measurement of sheets (DESIGN.md, "Measuring and checking"): each page of a
    /// captured corpus (`fetch::tests::Corpus`) parsed, its sheets
    /// gathered from the capture and compiled: the sheets linked and
    /// imported, the text held, the least sheets term that compiles them
    /// (by halving), and the resident peak's growth parsing and compiling
    /// past the bytes td-alloc holds after the step, `WORKING`'s part, the
    /// peak reset before each. A process a page: `TD_WEB_ONLY`.
    #[test]
    #[ignore = "host measurement: TD_WEB_CORPUS with a pages.tsv, release build"]
    fn measure_sheets() {
        use crate::fetch::{self, tests::Corpus, Fetcher};
        use td_page::gather::{Refused, Sheets};
        use td_page::pipeline::{parse, Parsed};
        use td_page::{memory, sheets};
        let dir = std::path::PathBuf::from(std::env::var_os("TD_WEB_CORPUS").unwrap());
        let corpus = Corpus::read(&dir).unwrap();
        let only = std::env::var("TD_WEB_ONLY").ok();
        let cancel = AtomicBool::new(false);
        let jar = crate::fetch::tests::jar();
        for (name, address) in &corpus.pages {
            if only.as_ref().is_some_and(|only| only != name) {
                continue;
            }
            let reply = corpus
                .table
                .get(address, fetch::Ask::navigation(true), "")
                .unwrap();
            let text = String::from_utf8_lossy(&reply.body);
            let page = Budget::new(memory::PAGES).unwrap();
            let markup = markup(&page, &text);
            let held = page.used();
            reset_peak();
            let (before, _) = resident();
            let parsed = parse(markup, WANT, &mut measure(WANT), &cancel, &page).unwrap();
            let (_, peak) = resident();
            let tree_bytes = page.used() - held;
            let parse_over = (peak - before) as f64 / 1024.0 - tree_bytes as f64 / 1048576.0;
            let Parsed::Tree { tree, .. } = parsed else {
                println!("{name}: not a tree");
                continue;
            };
            let url = td_url::Url::parse(address).unwrap();
            let mut sheets = Sheets::new(&tree, &url, td_charset::Encoding::Utf8, &page).unwrap();
            let site = crate::cookies::Site::of(&url, &page).unwrap();
            while let Some((at, wanted)) = sheets.wanted() {
                let wanted = td_url::Url::parse(wanted).unwrap();
                sheets.asked(at);
                let foreign = sheets.is_foreign(at);
                let stopped = || cancel.load(Ordering::SeqCst);
                match fetch::subresource(
                    &Screen::NONE,
                    &corpus,
                    &jar,
                    &site,
                    foreign,
                    wanted,
                    SHEET,
                    &stopped,
                ) {
                    Ok(loaded) if acceptable(&loaded) => {
                        // As `gather` does, before its imports are read.
                        if loaded.off_site {
                            sheets.foreign(at);
                        }
                        let kind = loaded.reply.header("content-type");
                        sheets
                            .arrived(at, &loaded.url, kind, &loaded.reply.body)
                            .unwrap();
                    }
                    _ => sheets.refused(at, Refused::Failed),
                }
            }
            sheets.finish();
            let environment = sheets::environment(WANT.width, WANT.height, u32::from(WANT.scale));
            let compile = |limit: usize| {
                let terms = page.child(limit + Budget::metadata_bytes()).unwrap();
                let compiled = sheets::compile(&tree, Some(&sheets), true, &environment, &terms);
                compiled.map(|(set, omitted, _)| (set, omitted, terms))
            };
            let room = memory::SHEETS - sheets.bytes();
            reset_peak();
            let (before, _) = resident();
            let started = std::time::Instant::now();
            let (set, omitted, terms) = compile(room).unwrap();
            let took = started.elapsed();
            let (_, peak) = resident();
            let set_bytes = terms.used();
            let compile_over = (peak - before) as f64 / 1024.0 - set_bytes as f64 / 1048576.0;
            drop(set);
            drop(terms);
            let (mut low, mut high) = (0, room);
            while high - low > 16 << 10 {
                let mid = low + (high - low) / 2;
                if compile(mid).is_ok() {
                    high = mid;
                } else {
                    low = mid;
                }
            }
            println!(
                "{name}: {} sheets, {:?}, {omitted:?}; tree {:.1} MiB, parsing {:.1} MiB \
                 past it; sheets {:.2} MiB held, set {:.1} MiB, compiled in {took:.1?} \
                 with {:.1} MiB past it, the least term compiling them {:.1} MiB",
                sheets.taken(),
                sheets.tally(),
                tree_bytes as f64 / 1048576.0,
                parse_over,
                sheets.bytes() as f64 / 1048576.0,
                set_bytes as f64 / 1048576.0,
                compile_over,
                (high + sheets.bytes()) as f64 / 1048576.0,
            );
        }
    }
}
