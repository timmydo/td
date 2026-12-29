//! Ad and tracker blocking (DESIGN.md, "Blocking"): each navigation
//! hop and subresource checked against EasyList and EasyPrivacy before it
//! is asked of the fetch service, unless the person turned blocking off
//! for its page's site this session; and what each page had blocked.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::left_out::{self, Reason};
use td_adblock::{pinned, Filters, Hit, Kind, Verdict};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString};
use td_url::Url;

/// The most sites blocking is off for at once.
pub const MAX_OFF: usize = 64;
/// The pinned lists' index and its budget's control block.
pub const INDEX: usize = pinned::INDEX_BYTES + Budget::metadata_bytes();
/// What blocking holds outside the page budgets (DESIGN.md, "The
/// jail"): the index, and the lists' text it reads, compiled in and
/// resident once read. `the_page_budgets_fit_the_jail` counts it.
#[cfg(test)]
pub const MEMORY: usize = INDEX + pinned::EASYLIST.text.len() + pinned::EASYPRIVACY.text.len();
/// The most of a rule a notice names.
const MAX_RULE_SHOWN: usize = 200;

/// The pinned lists' index, built once a process, at its first check;
/// none when its budget refuses it.
static PINNED: OnceLock<Option<Filters<'static>>> = OnceLock::new();

fn pinned_filters() -> Option<&'static Filters<'static>> {
    PINNED.get_or_init(|| built(INDEX)).as_ref()
}

/// The pinned lists' index in a budget of `limit` bytes, if it fits.
fn built(limit: usize) -> Option<Filters<'static>> {
    let budget = Budget::new(limit).ok()?;
    Filters::build(pinned::LISTS, &budget).ok()
}

/// Whether `index` was built and refused.
fn refused(index: &OnceLock<Option<Filters<'static>>>) -> bool {
    index.get().is_some_and(Option::is_none)
}

/// The lists a window blocks by.
#[derive(Clone, Copy)]
pub enum Lists {
    /// EasyList and EasyPrivacy as td-adblock pins them.
    Pinned,
    /// Others, a test's.
    #[cfg(test)]
    Given(&'static Filters<'static>),
    /// An index a test's budget refused.
    #[cfg(test)]
    Refused,
    /// None: nothing is blocked.
    None,
}

struct State {
    lists: Lists,
    /// The hosts blocking is off for, this session.
    off: Mutex<[Option<BudgetString>; MAX_OFF]>,
}

/// Why blocking could not be turned off for a site.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refused {
    /// It is off for `MAX_OFF` sites already.
    Full,
    Memory,
}

/// The window's blocking, shared with its fetch threads.
pub struct Blocking(BudgetShared<State>);

impl Blocking {
    pub fn new(lists: Lists, budget: &Budget) -> Result<Self, BudgetError> {
        let state = State {
            lists,
            off: Mutex::new([const { None }; MAX_OFF]),
        };
        BudgetShared::new(budget, state).map(Self)
    }

    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        self.0.try_clone().map(Self)
    }

    fn filters(&self) -> Option<&'static Filters<'static>> {
        match self.0.lists {
            Lists::Pinned => pinned_filters(),
            #[cfg(test)]
            Lists::Given(filters) => Some(filters),
            #[cfg(test)]
            Lists::Refused => None,
            Lists::None => None,
        }
    }

    /// Whether the lists' index was refused its budget, so nothing is
    /// blocked; not known until the first check builds it.
    pub fn unavailable(&self) -> bool {
        match self.0.lists {
            Lists::Pinned => refused(&PINNED),
            #[cfg(test)]
            Lists::Refused => true,
            #[cfg(test)]
            Lists::Given(_) => false,
            Lists::None => false,
        }
    }

    /// Whether the person turned blocking off for `host` this session.
    pub fn is_off(&self, host: &str) -> bool {
        let off = self.0.off.lock().unwrap_or_else(PoisonError::into_inner);
        off.iter().flatten().any(|site| site.as_str() == host)
    }

    /// Turns blocking off for `host`, or on again when it is off: whether
    /// it is now off. Its name is kept in `budget`.
    pub fn toggle(&self, host: &str, budget: &Budget) -> Result<bool, Refused> {
        let mut off = self.0.off.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = off
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|site| site.as_str() == host))
        {
            *slot = None;
            return Ok(false);
        }
        let free = off
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Refused::Full)?;
        *free = Some(BudgetString::copy(budget, host).map_err(|_| Refused::Memory)?);
        Ok(true)
    }
}

/// What a page went without: what it had blocked, its navigation's hops
/// and its subresources, counted as each is refused, and its scripts not
/// run.
pub struct Tally(BudgetShared<Told>);

#[derive(Default)]
struct Told {
    blocked: AtomicUsize,
    scripts: left_out::Scripts,
}

impl Tally {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        BudgetShared::new(budget, Told::default()).map(Self)
    }

    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        self.0.try_clone().map(Self)
    }

    /// What was blocked.
    pub fn count(&self) -> usize {
        self.0.blocked.load(Ordering::SeqCst)
    }

    pub fn scripts(&self) -> &left_out::Scripts {
        &self.0.scripts
    }

    /// The reason `why` that `count` scripts do not run, one of them from
    /// `origin`.
    pub fn leave(&self, why: Reason, count: usize, origin: Option<&str>) {
        self.scripts().add(why, count, origin, self.0.budget());
    }

    /// Changes to the status row, including replaced address notices.
    pub fn told(&self) -> usize {
        self.count()
            .saturating_add(self.scripts().told())
            .saturating_add(self.scripts().address_updates())
    }
}

/// Held with a page's scripts from before they are read: once it goes,
/// on whichever path, none of them runs any more.
pub struct Scripts(pub Tally);

impl Drop for Scripts {
    fn drop(&mut self) {
        self.0.scripts().end();
    }
}

/// What a request is checked with: the window's blocking, the page's
/// tally, what kind of request it is, the page it is asked for (a
/// navigation is its own) and the site whose switch turns blocking off
/// for it.
#[derive(Clone, Copy)]
pub struct Screen<'a> {
    blocking: Option<&'a Blocking>,
    tally: Option<&'a Tally>,
    kind: Kind,
    page: &'a str,
    site: &'a str,
}

impl<'a> Screen<'a> {
    /// Nothing blocked: a request td-web makes for itself, or a test's.
    pub const NONE: Screen<'static> = Screen {
        blocking: None,
        tally: None,
        kind: Kind::Other,
        page: "",
        site: "",
    };

    /// A navigation's hops, each its own page, turned off by `site`, its
    /// first hop's host.
    pub fn navigation(blocking: &'a Blocking, tally: &'a Tally, site: &'a str) -> Self {
        Self {
            blocking: Some(blocking),
            tally: Some(tally),
            kind: Kind::Document,
            page: "",
            site,
        }
    }

    /// A subresource of `kind` of the page at `page`, turned off by
    /// `site`, the page's host.
    pub fn subresource(
        blocking: &'a Blocking,
        tally: Option<&'a Tally>,
        kind: Kind,
        page: &'a str,
        site: &'a str,
    ) -> Self {
        Self {
            blocking: Some(blocking),
            tally,
            kind,
            page,
            site,
        }
    }

    /// The rule that blocks `url`, counted in the page's tally; none when
    /// no rule does, blocking is off for the site, or the check could not
    /// decide (td-adblock/DESIGN.md, "A check"), which lets the request
    /// go.
    pub fn blocks(&self, url: &Url) -> Option<Hit<'static>> {
        let blocking = self.blocking?;
        let mut text = [0u8; td_adblock::MAX_URL];
        if let Some(short) = written(url, &mut text) {
            return self.blocks_text(short);
        }
        let long = page_text(url, blocking.0.budget()).ok()?;
        self.blocks_text(&long)
    }

    pub fn blocks_text(&self, url: &str) -> Option<Hit<'static>> {
        let blocking = self.blocking?;
        let filters = blocking.filters()?;
        if blocking.is_off(self.site) {
            return None;
        }
        let page = match self.kind {
            Kind::Document => url,
            _ => self.page,
        };
        let Verdict::Blocked(hit) = filters.check_within(
            url,
            page,
            self.kind,
            crate::address::MAX_URL,
            blocking.0.budget(),
        ) else {
            return None;
        };
        if let Some(tally) = self.tally {
            tally.0.blocked.fetch_add(1, Ordering::SeqCst);
        }
        Some(hit)
    }

    /// The site blocking is turned off for.
    pub fn site(&self) -> &str {
        self.site
    }
}

/// `url` as it is fetched, kept in `budget`: the page a subresource is
/// checked for.
pub fn page_text(url: &Url, budget: &Budget) -> Result<BudgetString, BudgetError> {
    let mut text = BudgetString::copy(budget, url.origin())?;
    text.try_push_str(url.path_and_query())?;
    Ok(text)
}

/// `url` as it is fetched, written into `out`; none when it does not fit.
fn written<'b>(url: &Url, out: &'b mut [u8]) -> Option<&'b str> {
    let (origin, path) = (url.origin().as_bytes(), url.path_and_query().as_bytes());
    let len = origin.len().checked_add(path.len())?;
    out.get_mut(..origin.len())?.copy_from_slice(origin);
    out.get_mut(origin.len()..len)?.copy_from_slice(path);
    std::str::from_utf8(out.get(..len)?).ok()
}

/// What td-web's notice page says of a hop `hit` blocked: where, by which
/// list and rule, and the key that lets the site's requests go.
pub fn notice<'a>(url: &'a Url, hit: Hit<'a>, site: &'a str) -> impl std::fmt::Display + 'a {
    let rule = hit.rule.get(..MAX_RULE_SHOWN).unwrap_or(hit.rule);
    let cut = if rule.len() < hit.rule.len() {
        "…"
    } else {
        ""
    };
    let (origin, path) = (url.origin(), url.path_and_query());
    let list = hit.list;
    std::fmt::from_fn(move |f| {
        write!(
            f,
            "td-web blocked {origin}{path}: {list}'s rule {rule}{cut} matches it. \
             Ctrl+Shift+B turns blocking off for {site} for this session and \
             loads it again."
        )
    })
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    /// Lists of `text` alone, named `Test`, for the process's life.
    pub fn given(text: &'static str) -> Lists {
        let budget = Budget::new(usize::MAX).unwrap();
        let lists: &'static [td_adblock::List<'static>] = Box::leak(Box::new([td_adblock::List {
            name: "Test",
            text: text.as_bytes(),
        }]));
        Lists::Given(Box::leak(Box::new(Filters::build(lists, &budget).unwrap())))
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn budget() -> Budget {
        Budget::new(1 << 20).unwrap()
    }

    #[test]
    fn a_site_is_turned_off_and_on_again_within_its_bound() {
        let budget = budget();
        let blocking = Blocking::new(Lists::None, &budget).unwrap();
        assert!(!blocking.is_off("example.org"));
        assert_eq!(blocking.toggle("example.org", &budget), Ok(true));
        assert!(blocking.is_off("example.org"));
        assert!(!blocking.is_off("www.example.org"));
        assert_eq!(blocking.toggle("example.org", &budget), Ok(false));
        assert!(!blocking.is_off("example.org"));
        for at in 0..MAX_OFF {
            let host = format!("h{at}.example");
            assert_eq!(blocking.toggle(&host, &budget), Ok(true));
        }
        assert_eq!(
            blocking.toggle("one-more.example", &budget),
            Err(Refused::Full)
        );
        // A site's own switch still turns back on when the list is full.
        assert_eq!(blocking.toggle("h0.example", &budget), Ok(false));
        let tight = Budget::new(Budget::metadata_bytes()).unwrap();
        assert_eq!(
            blocking.toggle("roomless.example", &tight),
            Err(Refused::Memory)
        );
        // Shared with a fetch thread's clone.
        let clone = blocking.try_clone().unwrap();
        assert!(clone.is_off("h1.example"));
    }

    #[test]
    fn a_screen_blocks_counts_and_lets_an_off_site_through() {
        let budget = budget();
        let blocking = Blocking::new(given("||ads.example^\n"), &budget).unwrap();
        let tally = Tally::new(&budget).unwrap();
        let page = "https://news.example.org/story";
        let screen = Screen::subresource(
            &blocking,
            Some(&tally),
            Kind::Image,
            page,
            "news.example.org",
        );
        let hit = screen.blocks(&url("https://ads.example/a.png")).unwrap();
        assert_eq!((hit.list, hit.rule), ("Test", "||ads.example^"));
        assert!(screen
            .blocks(&url("https://cdn.example.org/a.png"))
            .is_none());
        assert_eq!(tally.count(), 1);
        blocking.toggle("news.example.org", &budget).unwrap();
        assert!(screen.blocks(&url("https://ads.example/a.png")).is_none());
        assert_eq!(tally.count(), 1);
        // Nothing is blocked without lists, nor by `NONE`.
        let none = Blocking::new(Lists::None, &budget).unwrap();
        let nothing = Screen::subresource(&none, Some(&tally), Kind::Image, page, "x");
        assert!(nothing.blocks(&url("https://ads.example/a.png")).is_none());
        assert!(Screen::NONE.blocks(&url("https://ads.example/")).is_none());
    }

    #[test]
    fn long_requests_and_pages_still_apply_rules_and_exceptions() {
        let budget = budget();
        let blocking = Blocking::new(
            given("||ads.example^\n@@||allowed.example^$document\n"),
            &budget,
        )
        .unwrap();
        let page = format!("https://news.example/{}", "x/".repeat(3000));
        let allowed = format!("https://allowed.example/{}", "x/".repeat(3000));
        let target = format!("https://ads.example/{}", "y/".repeat(3000));
        let request = Url::parse_within(&target, target.len()).unwrap();
        let idle = budget.used();
        let check = |page| {
            Screen::subresource(&blocking, None, Kind::Image, page, "news.example").blocks(&request)
        };
        assert!(check(&page).is_some());
        assert!(check(&allowed).is_none());
        assert_eq!(budget.used(), idle);
    }

    #[test]
    fn a_navigation_is_its_own_page_and_blocked_only_by_document_rules() {
        let budget = budget();
        let blocking = Blocking::new(
            given("||ads.example^\n||popunder.example^$document\n"),
            &budget,
        )
        .unwrap();
        let tally = Tally::new(&budget).unwrap();
        let screen = Screen::navigation(&blocking, &tally, "start.example");
        assert!(screen.blocks(&url("https://ads.example/")).is_none());
        let hit = screen.blocks(&url("https://popunder.example/go")).unwrap();
        assert_eq!(hit.rule, "||popunder.example^$document");
        assert_eq!(tally.count(), 1);
        // Turned off by the navigation's first site, whatever its hop.
        blocking.toggle("start.example", &budget).unwrap();
        assert!(screen.blocks(&url("https://popunder.example/go")).is_none());
        // Its own page, so first-party to itself.
        let own = Blocking::new(given("||self.example^$document,~third-party\n"), &budget).unwrap();
        let screen = Screen::navigation(&own, &tally, "start.example");
        assert!(screen.blocks(&url("https://self.example/")).is_some());
    }

    /// An index its budget refuses is known refused once built, and not
    /// before; one that fits is not.
    #[test]
    fn a_refused_index_is_unavailable() {
        let tight = OnceLock::new();
        assert!(!refused(&tight));
        assert!(tight
            .get_or_init(|| built(Budget::metadata_bytes() + 1))
            .is_none());
        assert!(refused(&tight));
        let room = OnceLock::new();
        assert!(room.get_or_init(|| built(INDEX)).is_some());
        assert!(!refused(&room));
        let budget = budget();
        assert!(Blocking::new(Lists::Refused, &budget)
            .unwrap()
            .unavailable());
        assert!(!Blocking::new(Lists::None, &budget).unwrap().unavailable());
    }

    #[test]
    fn the_pinned_lists_block_a_tracker() {
        let budget = budget();
        let blocking = Blocking::new(Lists::Pinned, &budget).unwrap();
        let screen = Screen::subresource(
            &blocking,
            None,
            Kind::Script,
            "https://news.example.org/",
            "news.example.org",
        );
        let hit = screen
            .blocks(&url("https://www.googletagmanager.com/gtag/js?id=G-1"))
            .unwrap();
        assert_eq!(hit.list, "EasyPrivacy");
        assert!(screen
            .blocks(&url("https://news.example.org/a.css"))
            .is_none());
    }

    #[test]
    fn a_notice_names_the_list_the_rule_and_the_key() {
        let hit = Hit {
            list: "EasyList",
            rule: "||ads.example^",
        };
        let at = url("https://ads.example/x?y");
        let said = notice(&at, hit, "start.example").to_string();
        assert_eq!(
            said,
            "td-web blocked https://ads.example/x?y: EasyList's rule ||ads.example^ matches it. \
             Ctrl+Shift+B turns blocking off for start.example for this session and loads it \
             again."
        );
        let long = "a".repeat(MAX_RULE_SHOWN + 1);
        let hit = Hit {
            list: "EasyList",
            rule: &long,
        };
        let said = notice(&at, hit, "s").to_string();
        assert!(said.contains(&format!("{}… matches", &long[..MAX_RULE_SHOWN])));
    }

    #[test]
    fn a_url_is_written_as_it_is_fetched_or_not_at_all() {
        let mut out = [0u8; 64];
        let at = url("https://example.org:8443/a/../b?q");
        assert_eq!(written(&at, &mut out), Some("https://example.org:8443/b?q"));
        let mut short = [0u8; 8];
        assert_eq!(written(&at, &mut short), None);
        let budget = budget();
        assert_eq!(
            page_text(&at, &budget).unwrap().as_str(),
            "https://example.org:8443/b?q"
        );
    }
}
