//! Filter lists read into one index, and a request checked against it
//! (DESIGN.md, "The index" and "A check").

use td_alloc::{Budget, BudgetError, BudgetVec};

use crate::parse::{self, Kind, Line};
use crate::pattern::{self, Exhausted, Pattern, Work};

/// The most lists one index holds.
pub const MAX_LISTS: usize = 8;
/// The most bytes of one list read.
pub const MAX_LIST_BYTES: usize = 16 << 20;
/// The longest URL or page URL checked without scratch storage.
pub const MAX_URL: usize = 4096;
/// What one check may spend: byte comparisons, and the bytes of the
/// rules it reads again. Past it the check is undecided.
pub const MAX_WORK: usize = 1 << 22;
/// A URL's tokens: each run of token bytes is followed by a byte that is
/// none, so at most half its bytes and one more.
const MAX_TOKENS: usize = MAX_URL / 2 + 1;

const EXCEPTION: u8 = 1;
const THIRD_PARTY: u8 = 2;
const FIRST_PARTY: u8 = 4;
/// The rule's key is a label of every host it matches.
const IN_HOST: u8 = 8;
/// A host's distinct keys: a DNS name is at most 253 bytes.
const MAX_HOST_KEYS: usize = 256;

/// A filter list: the name a blocked request is said to be blocked by,
/// and its text, borrowed for the index's life.
#[derive(Clone, Copy, Debug)]
pub struct List<'a> {
    pub name: &'a str,
    pub text: &'a [u8],
}

const NO_LIST: List<'static> = List {
    name: "",
    text: &[],
};

/// What the lists held, line by line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub lines: usize,
    /// Comments, the header and empty lines.
    pub comments: usize,
    pub blocking: usize,
    pub exceptions: usize,
    /// Network rules with no token to key them, checked for every
    /// request.
    pub unkeyed: usize,
    /// Element-hiding rules, not read here.
    pub cosmetic: usize,
    /// Regular-expression rules, skipped.
    pub regex: usize,
    /// Rules with syntax or an option not read, skipped.
    pub unsupported: usize,
    /// Rules for requests td makes none of, skipped.
    pub inapplicable: usize,
}

/// Why an index was not built.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// More than `MAX_LISTS` lists.
    Lists,
    /// A list past `MAX_LIST_BYTES`.
    Size,
    /// The budget refused the index.
    Memory(BudgetError),
}

impl From<BudgetError> for Error {
    fn from(why: BudgetError) -> Self {
        Self::Memory(why)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Lists => write!(f, "more than {MAX_LISTS} filter lists"),
            Self::Size => write!(f, "a filter list is past {MAX_LIST_BYTES} bytes"),
            Self::Memory(why) => write!(f, "the filter index: {why}"),
        }
    }
}

/// A network rule as the index keeps it: its key, where its line is,
/// and what can be judged without reading it again.
#[derive(Clone, Copy, Debug)]
struct Rule {
    key: u32,
    line: u32,
    len: u16,
    kinds: u16,
    flags: u8,
    list: u8,
}

/// The bytes the index keeps for each network rule.
pub const RULE_BYTES: usize = core::mem::size_of::<Rule>();

/// The rule that blocked a request, and its list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hit<'a> {
    pub list: &'a str,
    /// The rule's line as the list has it.
    pub rule: &'a str,
}

/// What a check found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict<'a> {
    /// No blocking rule matched, or an exception did too.
    Allowed,
    Blocked(Hit<'a>),
    /// The URL, scratch storage, or comparison work passed its bound.
    Undecided,
}

/// The network rules of up to `MAX_LISTS` lists, the blocking ones and
/// then the exceptions, each sorted by key.
pub struct Filters<'a> {
    lists: [List<'a>; MAX_LISTS],
    rules: BudgetVec<Rule>,
    blocking: usize,
    stats: Stats,
}

/// Each line of `text`, white space at either end removed, with where
/// it begins.
fn lines(text: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let mut at = 0;
    core::iter::from_fn(move || {
        let rest = text.get(at..).filter(|rest| !rest.is_empty())?;
        let len = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        let line = rest.get(..len)?;
        let start = at;
        at += len + 1;
        let lead = line
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .unwrap_or(line.len());
        let trail = line
            .iter()
            .rposition(|b| !b.is_ascii_whitespace())
            .map_or(lead, |last| last + 1);
        Some((start + lead, line.get(lead..trail).unwrap_or_default()))
    })
}

impl<'a> Filters<'a> {
    /// Reads `lists` into an index held in `budget`: their network rules
    /// counted first, so the index is reserved once at its size.
    pub fn build(lists: &[List<'a>], budget: &Budget) -> Result<Self, Error> {
        if lists.len() > MAX_LISTS {
            return Err(Error::Lists);
        }
        if lists.iter().any(|list| list.text.len() > MAX_LIST_BYTES) {
            return Err(Error::Size);
        }
        let mut stats = Stats::default();
        for list in lists {
            for (_, line) in lines(list.text) {
                stats.lines += 1;
                match parse::line(line) {
                    Line::Comment => stats.comments += 1,
                    Line::Cosmetic => stats.cosmetic += 1,
                    Line::Regex => stats.regex += 1,
                    Line::Unsupported => stats.unsupported += 1,
                    Line::Inapplicable => stats.inapplicable += 1,
                    Line::Network(rule) if rule.exception => stats.exceptions += 1,
                    Line::Network(_) => stats.blocking += 1,
                }
            }
        }
        let mut rules =
            td_alloc::BudgetVec::with_capacity(budget, stats.blocking + stats.exceptions)?;
        let mut held = [NO_LIST; MAX_LISTS];
        for ((index, list), slot) in lists.iter().enumerate().zip(held.iter_mut()) {
            *slot = *list;
            for (at, line) in lines(list.text) {
                let Line::Network(rule) = parse::line(line) else {
                    continue;
                };
                let (from, to) = rule.body;
                let body = line.get(from..to).unwrap_or_default();
                let key = pattern::key(body, rule.anchors);
                if key.hash == 0 {
                    stats.unkeyed += 1;
                }
                let flags = match rule.third_party {
                    Some(true) => THIRD_PARTY,
                    Some(false) => FIRST_PARTY,
                    None => 0,
                } | if rule.exception { EXCEPTION } else { 0 }
                    | if key.in_host { IN_HOST } else { 0 };
                // A line is within `MAX_LINE` and a list within
                // `MAX_LIST_BYTES`, so neither conversion fails.
                let (Ok(line_at), Ok(len), Ok(list)) = (
                    u32::try_from(at),
                    u16::try_from(line.len()),
                    u8::try_from(index),
                ) else {
                    continue;
                };
                rules.try_push(Rule {
                    key: key.hash,
                    line: line_at,
                    len,
                    kinds: rule.kinds,
                    flags,
                    list,
                })?;
            }
        }
        rules.sort_unstable_by_key(|rule| (rule.flags & EXCEPTION, rule.key));
        let blocking = rules.partition_point(|rule| rule.flags & EXCEPTION == 0);
        Ok(Self {
            lists: held,
            rules,
            blocking,
            stats,
        })
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The bytes the index holds, its rules' capacity.
    pub fn bytes(&self) -> usize {
        self.rules.capacity() * RULE_BYTES
    }

    /// Whether `url`, a request of `kind` made for a page at `page`,
    /// is blocked: a blocking rule matches it and no exception does,
    /// either to it or, as `$document`, to its page. A navigation is
    /// its own page.
    pub fn check(&self, url: &str, page: &str, kind: Kind) -> Verdict<'a> {
        if url.len() > MAX_URL || page.len() > MAX_URL {
            return Verdict::Undecided;
        }
        let mut tokens = [Token::default(); MAX_TOKENS];
        self.decide(url.as_bytes(), page.as_bytes(), kind, &mut tokens)
            .unwrap_or(Verdict::Undecided)
    }

    /// Check longer addresses within the caller's limit. The request and
    /// its page share a single token buffer and comparison allowance.
    pub fn check_within(
        &self,
        url: &str,
        page: &str,
        kind: Kind,
        limit: usize,
        budget: &Budget,
    ) -> Verdict<'a> {
        let len = url.len().max(page.len());
        if len > limit || u32::try_from(len).is_err() {
            return Verdict::Undecided;
        }
        if len <= MAX_URL {
            return self.check(url, page, kind);
        }
        let Ok(mut tokens) = BudgetVec::filled(budget, len / 2 + 1, Token::default()) else {
            return Verdict::Undecided;
        };
        self.decide(url.as_bytes(), page.as_bytes(), kind, &mut tokens)
            .unwrap_or(Verdict::Undecided)
    }

    fn decide(
        &self,
        url: &[u8],
        page: &[u8],
        kind: Kind,
        tokens: &mut [Token],
    ) -> Result<Verdict<'a>, Exhausted> {
        let work = &mut Work::new(MAX_WORK);
        let (blocking, exceptions) = self.rules.split_at(self.blocking.min(self.rules.len()));
        let mut host_keys = [0u32; MAX_HOST_KEYS];
        let hit = {
            let request = Request::new(url, page, kind, tokens, &mut host_keys);
            let Some(hit) = self.first(blocking, &request, work)? else {
                return Ok(Verdict::Allowed);
            };
            if self.first(exceptions, &request, work)?.is_some() {
                return Ok(Verdict::Allowed);
            }
            hit
        };
        if kind != Kind::Document {
            let whole = Request::new(page, page, Kind::Document, tokens, &mut host_keys);
            if self.first(exceptions, &whole, work)?.is_some() {
                return Ok(Verdict::Allowed);
            }
        }
        Ok(Verdict::Blocked(hit))
    }

    /// The first of `rules` under one of the request's keys that applies
    /// to it. Each rule is under one key, so a check reads each rule at
    /// most once.
    fn first(
        &self,
        rules: &[Rule],
        request: &Request<'_>,
        work: &mut Work,
    ) -> Result<Option<Hit<'a>>, Exhausted> {
        let mut last = None;
        let keys = request.tokens.iter().filter_map(move |token| {
            let new = last != Some(token.key);
            last = Some(token.key);
            new.then_some(token.key)
        });
        for key in core::iter::once(0).chain(keys) {
            let from = rules.partition_point(|rule| rule.key < key);
            let bucket = rules.get(from..).unwrap_or_default();
            let in_host = request.host_keys.binary_search(&key).is_ok();
            for rule in bucket.iter().take_while(|rule| rule.key == key) {
                if rule.flags & IN_HOST != 0 && !in_host {
                    continue;
                }
                work.spend(1)?;
                if let Some(hit) = self.applies(rule, request, work)? {
                    return Ok(Some(hit));
                }
            }
        }
        Ok(None)
    }

    fn applies(
        &self,
        rule: &Rule,
        request: &Request<'_>,
        work: &mut Work,
    ) -> Result<Option<Hit<'a>>, Exhausted> {
        if rule.kinds & request.kind.bit() == 0
            || (rule.flags & THIRD_PARTY != 0 && !request.third_party)
            || (rule.flags & FIRST_PARTY != 0 && request.third_party)
        {
            return Ok(None);
        }
        let list = self
            .lists
            .get(usize::from(rule.list))
            .copied()
            .unwrap_or(NO_LIST);
        let at = rule.line as usize;
        let Some(line) = list.text.get(at..at + usize::from(rule.len)) else {
            return Ok(None);
        };
        work.spend(line.len())?;
        let Line::Network(parsed) = parse::line(line) else {
            return Ok(None);
        };
        if let Some((from, to)) = parsed.domains {
            if !domain_applies(line.get(from..to).unwrap_or_default(), request.site) {
                return Ok(None);
            }
        }
        let (from, to) = parsed.body;
        let pattern = Pattern {
            body: line.get(from..to).unwrap_or_default(),
            anchors: parsed.anchors,
            match_case: parsed.match_case,
        };
        // An unanchored body whose key lies before any `*` can begin
        // only where the URL holds its key that far before: tried there
        // alone, a long URL costs it its key's places, not its length.
        let key = pattern::key(pattern.body, pattern.anchors);
        let head = pattern.body.get(..key.at).unwrap_or_default();
        let placed = !pattern.anchors.start
            && !pattern.anchors.host
            && key.hash != 0
            && !head.contains(&b'*');
        let matched = if placed {
            let mut found = false;
            for token in request.places(key.hash) {
                let Some(start) = (token.at as usize).checked_sub(key.at) else {
                    continue;
                };
                if pattern.matches_at(request.url, start, work)? {
                    found = true;
                    break;
                }
            }
            found
        } else {
            pattern.matches(request.url, request.host, work)?
        };
        if !matched {
            return Ok(None);
        }
        Ok(Some(Hit {
            list: list.name,
            rule: core::str::from_utf8(line).unwrap_or_default(),
        }))
    }
}

/// A request as a check reads it.
struct Request<'r> {
    url: &'r [u8],
    /// The URL's host, a range of it.
    host: (usize, usize),
    /// The page's host.
    site: &'r [u8],
    kind: Kind,
    third_party: bool,
    /// The URL's tokens, by key and then place.
    tokens: &'r [Token],
    /// Its host's distinct keys, sorted.
    host_keys: &'r [u32],
}

/// A run of token bytes in a URL: its key and where it begins.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
struct Token {
    key: u32,
    at: u32,
}

impl<'r> Request<'r> {
    fn new(
        url: &'r [u8],
        page: &'r [u8],
        kind: Kind,
        tokens: &'r mut [Token],
        host_keys: &'r mut [u32; MAX_HOST_KEYS],
    ) -> Self {
        let host = host_of(url);
        let (from, to) = host_of(page);
        let site = page.get(from..to).unwrap_or_default();
        let name = url.get(host.0..host.1).unwrap_or_default();
        let third_party = !same_party(name, site);
        let count = tokens_of(url, tokens);
        let host_count = keys_of(name, host_keys);
        Self {
            url,
            host,
            site,
            kind,
            third_party,
            tokens: tokens.get(..count).unwrap_or_default(),
            host_keys: host_keys.get(..host_count).unwrap_or_default(),
        }
    }

    /// The URL's tokens under `key`.
    fn places(&self, key: u32) -> impl Iterator<Item = &Token> {
        let from = self.tokens.partition_point(|token| token.key < key);
        let rest = self.tokens.get(from..).unwrap_or_default();
        rest.iter().take_while(move |token| token.key == key)
    }
}

/// The host of `url`: after its `://`, before its path, query or
/// fragment, without a user or a port.
fn host_of(url: &[u8]) -> (usize, usize) {
    let start = url
        .windows(3)
        .position(|w| w == b"://")
        .map_or(0, |at| at + 3);
    let rest = url.get(start..).unwrap_or_default();
    let end = start
        + rest
            .iter()
            .position(|b| matches!(b, b'/' | b'?' | b'#'))
            .unwrap_or(rest.len());
    let authority = url.get(start..end).unwrap_or_default();
    let start = start
        + authority
            .iter()
            .rposition(|&b| b == b'@')
            .map_or(0, |at| at + 1);
    let authority = url.get(start..end).unwrap_or_default();
    let len = if authority.starts_with(b"[") {
        authority
            .iter()
            .position(|&b| b == b']')
            .map_or(authority.len(), |at| at + 1)
    } else {
        authority
            .iter()
            .position(|&b| b == b':')
            .unwrap_or(authority.len())
    };
    (start, start + len)
}

/// Match the two shared hosting boundaries in the browser contract.
/// These exceptions apply to network filters only. Never use this
/// approximation for cookie scope.
fn same_party(a: &[u8], b: &[u8]) -> bool {
    party(a).eq_ignore_ascii_case(party(b))
}

fn party(host: &[u8]) -> &[u8] {
    let host = host.strip_suffix(b".").unwrap_or(host);
    if host.starts_with(b"[") || host.iter().all(|&b| b.is_ascii_digit() || b == b'.') {
        return host;
    }
    let mut dots = host
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, &b)| b == b'.')
        .map(|(at, _)| at);
    let Some(at) = dots.nth(1) else {
        return host;
    };
    let pair = host.get(at + 1..).unwrap_or(host);
    if pair.eq_ignore_ascii_case(b"co.uk") || pair.eq_ignore_ascii_case(b"github.io") {
        dots.next()
            .and_then(|at| host.get(at + 1..))
            .unwrap_or(host)
    } else {
        pair
    }
}

/// Whether a `$domain=` value lets its rule apply on a page of `site`:
/// the most specific entry `site` is within decides, `~` excluding it;
/// within none, the rule applies only if no entry includes.
fn domain_applies(value: &[u8], site: &[u8]) -> bool {
    let mut best: Option<(usize, bool)> = None;
    let mut includes = false;
    for entry in value.split(|&b| b == b'|') {
        let excluded = entry.starts_with(b"~");
        let name = entry.strip_prefix(b"~").unwrap_or(entry);
        includes |= !excluded;
        if within(site, name) && best.is_none_or(|(len, _)| name.len() > len) {
            best = Some((name.len(), !excluded));
        }
    }
    best.map_or(!includes, |(_, applies)| applies)
}

/// `host` is `name` or a host under it.
fn within(host: &[u8], name: &[u8]) -> bool {
    match host.len().checked_sub(name.len()) {
        Some(0) => host.eq_ignore_ascii_case(name),
        Some(cut) => {
            host.get(cut - 1) == Some(&b'.')
                && host
                    .get(cut..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case(name))
        }
        None => false,
    }
}

/// `url`'s tokens, sorted into `tokens` by key and place; how many there
/// are. Tokens past what `tokens` holds are left out.
fn tokens_of(url: &[u8], tokens: &mut [Token]) -> usize {
    let mut count = 0;
    for ((start, end), slot) in pattern::runs(url).zip(tokens.iter_mut()) {
        let (Ok(at), Some(run)) = (u32::try_from(start), url.get(start..end)) else {
            break;
        };
        *slot = Token {
            key: pattern::hash(run),
            at,
        };
        count += 1;
    }
    let held = tokens.get_mut(..count).unwrap_or_default();
    held.sort_unstable();
    count
}

/// The distinct keys of `host`'s tokens, sorted into `keys`; how many
/// there are. Tokens past what `keys` holds are left out.
fn keys_of(host: &[u8], keys: &mut [u32]) -> usize {
    let mut count = 0;
    for ((start, end), slot) in pattern::runs(host).zip(keys.iter_mut()) {
        *slot = pattern::hash(host.get(start..end).unwrap_or_default());
        count += 1;
    }
    let held = keys.get_mut(..count).unwrap_or_default();
    held.sort_unstable();
    let mut distinct = 0;
    for at in 0..held.len() {
        let key = held.get(at).copied().unwrap_or_default();
        if distinct == 0 || held.get(distinct - 1) != Some(&key) {
            if let Some(slot) = held.get_mut(distinct) {
                *slot = key;
            }
            distinct += 1;
        }
    }
    distinct
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;

    fn index(text: &'static str) -> Filters<'static> {
        let budget = Budget::new(usize::MAX).unwrap();
        Filters::build(
            &[List {
                name: "Test",
                text: text.as_bytes(),
            }],
            &budget,
        )
        .unwrap()
    }

    fn blocked(filters: &Filters<'_>, url: &str, page: &str, kind: Kind) -> bool {
        matches!(filters.check(url, page, kind), Verdict::Blocked(_))
    }

    const PAGE: &str = "https://news.example.org/story";

    #[test]
    fn a_socket_uses_its_own_type_and_url() {
        let f = index(
            "||example.org^$websocket,~third-party\n@@|wss://news.example.org/live|$websocket\n",
        );
        let url = "wss://news.example.org/track";
        assert!(blocked(&f, url, PAGE, Kind::WebSocket));
        assert!(!blocked(
            &f,
            "wss://news.example.org/live",
            PAGE,
            Kind::WebSocket
        ));
        assert!(!blocked(
            &f,
            "https://news.example.org/track",
            PAGE,
            Kind::XmlHttpRequest
        ));
        assert!(!blocked(&f, url, "https://other.net/", Kind::WebSocket));
        assert!(blocked(&index("/track"), url, PAGE, Kind::WebSocket));
        let all = index("$websocket,domain=example.org");
        assert!(blocked(&all, url, PAGE, Kind::WebSocket));
        assert!(!blocked(&all, url, "https://other.net/", Kind::WebSocket));
        assert!(!blocked(
            &index("/track$~websocket"),
            url,
            PAGE,
            Kind::WebSocket
        ));
    }

    #[test]
    fn a_host_rule_blocks_its_host_and_hosts_under_it() {
        let f = index("||ads.example.com^\n");
        assert!(blocked(
            &f,
            "https://ads.example.com/a.js",
            PAGE,
            Kind::Script
        ));
        assert!(blocked(&f, "https://x.ads.example.com/", PAGE, Kind::Image));
        assert!(!blocked(&f, "https://bads.example.com/", PAGE, Kind::Image));
        assert!(!blocked(
            &f,
            "https://example.com/ads.example.com/",
            PAGE,
            Kind::Image
        ));
        // No type option: never a navigation.
        assert!(!blocked(
            &f,
            "https://ads.example.com/",
            "https://ads.example.com/",
            Kind::Document
        ));
    }

    #[test]
    fn a_hit_names_its_list_and_its_rule() {
        let budget = Budget::new(usize::MAX).unwrap();
        let f = Filters::build(
            &[
                List {
                    name: "EasyList",
                    text: b"/banner/*\n",
                },
                List {
                    name: "EasyPrivacy",
                    text: b"! trackers\r\n||track.example.net^$third-party\r\n",
                },
            ],
            &budget,
        )
        .unwrap();
        assert_eq!(
            f.check("https://track.example.net/p.gif", PAGE, Kind::Image),
            Verdict::Blocked(Hit {
                list: "EasyPrivacy",
                rule: "||track.example.net^$third-party",
            })
        );
        assert_eq!(
            f.check("https://cdn.example.org/banner/1.png", PAGE, Kind::Image),
            Verdict::Blocked(Hit {
                list: "EasyList",
                rule: "/banner/*",
            })
        );
    }

    #[test]
    fn an_exception_allows_what_a_rule_blocks() {
        let f = index("||ads.example.com^\n@@||ads.example.com/ok/$image\n");
        assert!(blocked(
            &f,
            "https://ads.example.com/no/1.png",
            PAGE,
            Kind::Image
        ));
        assert!(!blocked(
            &f,
            "https://ads.example.com/ok/1.png",
            PAGE,
            Kind::Image
        ));
        assert!(blocked(
            &f,
            "https://ads.example.com/ok/1.js",
            PAGE,
            Kind::Script
        ));
    }

    #[test]
    fn a_document_exception_allows_a_page_whole() {
        let f = index("/ad.\n@@||trusted.example^$document\n||popunder.example^$document\n");
        let trusted = "https://www.trusted.example/";
        assert!(blocked(
            &f,
            "https://cdn.example.net/ad.png",
            PAGE,
            Kind::Image
        ));
        assert!(!blocked(
            &f,
            "https://cdn.example.net/ad.png",
            trusted,
            Kind::Image
        ));
        let popunder = "https://popunder.example/go";
        assert!(blocked(&f, popunder, popunder, Kind::Document));
        // A request that is not a navigation reads its page's exceptions
        // even at the page's own URL.
        let own = "https://www.trusted.example/ad.png";
        assert!(!blocked(&f, own, own, Kind::Image));
    }

    #[test]
    fn a_separator_before_a_final_bar_needs_no_end() {
        let f = index("||x.example^|\n");
        assert!(blocked(&f, "https://x.example/path", PAGE, Kind::Image));
        assert!(blocked(&f, "https://x.example", PAGE, Kind::Image));
    }

    #[test]
    fn tenant_boundaries_apply_in_both_party_directions() {
        let f = index("||cdn.alpha.github.io^$third-party\n||stats.paper.co.uk^$~third-party\n");
        for (url, first, third, expected) in [
            (
                "https://cdn.alpha.github.io/a",
                "https://alpha.github.io/",
                "https://beta.github.io/",
                false,
            ),
            (
                "https://stats.paper.co.uk/p",
                "https://www.paper.co.uk/",
                "https://press.co.uk/",
                true,
            ),
        ] {
            assert_eq!(blocked(&f, url, first, Kind::Image), expected);
            assert_eq!(blocked(&f, url, third, Kind::Image), !expected);
        }
        assert!(same_party(b"static.Alpha.GitHub.IO.", b"alpha.github.io"));
        assert!(!same_party(b"github.io", b"alpha.github.io"));
        assert!(!same_party(b"one.CO.UK.", b"two.co.uk"));
        assert!(same_party(b"a.notgithub.io", b"b.notgithub.io"));
        assert!(same_party(b"static.example.com.", b"example.com"));
        assert!(!same_party(b"192.0.2.1.", b"198.51.2.1"));
    }

    #[test]
    fn third_party_is_another_party_than_the_page() {
        let f = index("||cdn.example.org^$third-party\n||stats.example.net^$~third-party\n");
        assert!(!blocked(
            &f,
            "https://cdn.example.org/x.js",
            PAGE,
            Kind::Script
        ));
        assert!(blocked(
            &f,
            "https://cdn.example.org/x.js",
            "https://other.example/",
            Kind::Script
        ));
        assert!(!blocked(
            &f,
            "https://stats.example.net/p",
            PAGE,
            Kind::Image
        ));
        assert!(blocked(
            &f,
            "https://stats.example.net/p",
            "https://www.example.net/",
            Kind::Image
        ));
        assert!(same_party(b"a.b.example.org", b"example.org"));
        assert!(!same_party(b"example.org", b"example.net"));
        assert!(same_party(b"192.0.2.1", b"192.0.2.1"));
        assert!(!same_party(b"192.0.2.1", b"198.51.100.1"));
        assert!(!same_party(b"[2001:db8::1]", b"[2001:db8::2]"));
        assert!(same_party(b"localhost", b"localhost"));
    }

    #[test]
    fn domains_include_and_exclude_by_the_most_specific() {
        let f = index("/ad.$domain=example.org|~shop.example.org\n/promo.$domain=~example.org\n");
        let url = "https://cdn.example.com/ad.png";
        assert!(blocked(&f, url, "https://news.example.org/", Kind::Image));
        assert!(!blocked(&f, url, "https://shop.example.org/", Kind::Image));
        assert!(!blocked(
            &f,
            url,
            "https://a.shop.example.org/",
            Kind::Image
        ));
        assert!(!blocked(&f, url, "https://other.example/", Kind::Image));
        let promo = "https://cdn.example.com/promo.png";
        assert!(!blocked(&f, promo, "https://example.org/", Kind::Image));
        assert!(blocked(&f, promo, "https://other.example/", Kind::Image));
        assert!(within(b"a.example.org", b"example.org"));
        assert!(!within(b"aexample.org", b"example.org"));
    }

    #[test]
    fn types_limit_a_rule() {
        let f = index("/sheet.$stylesheet\n/pic.$~image\n");
        let sheet = "https://x.example/sheet.css";
        assert!(blocked(&f, sheet, PAGE, Kind::Stylesheet));
        assert!(!blocked(&f, sheet, PAGE, Kind::Image));
        let pic = "https://x.example/pic.png";
        assert!(!blocked(&f, pic, PAGE, Kind::Image));
        assert!(blocked(&f, pic, PAGE, Kind::Font));
    }

    #[test]
    fn an_end_anchor_holds_where_the_key_is_placed() {
        let f = index("/pixel.gif|\n");
        assert!(blocked(
            &f,
            "https://x.example/pixel.gif",
            PAGE,
            Kind::Image
        ));
        assert!(!blocked(
            &f,
            "https://x.example/pixel.gif?x=1",
            PAGE,
            Kind::Image
        ));
    }

    #[test]
    fn match_case_is_kept() {
        let f = index("/BigAd.$match-case\n");
        assert!(blocked(
            &f,
            "https://x.example/BigAd.png",
            PAGE,
            Kind::Image
        ));
        assert!(!blocked(
            &f,
            "https://x.example/bigad.png",
            PAGE,
            Kind::Image
        ));
    }

    #[test]
    fn a_rule_with_no_key_is_checked_for_every_request() {
        let f = index("*ad*\n");
        assert_eq!(f.stats().unkeyed, 1);
        assert!(blocked(
            &f,
            "https://x.example/b/ad-1.png",
            PAGE,
            Kind::Image
        ));
    }

    #[test]
    fn stats_count_each_kind_of_line() {
        let f = index(
            "[Adblock Plus 2.0]\n! c\n\n||a.example^\n@@||b.example^\n##.ad\n/ads?/\n||c.example^$redirect=noop.js\n||d.example^$popup\n",
        );
        assert_eq!(
            f.stats(),
            Stats {
                lines: 9,
                comments: 3,
                blocking: 1,
                exceptions: 1,
                unkeyed: 0,
                cosmetic: 1,
                regex: 1,
                unsupported: 1,
                inapplicable: 1,
            }
        );
        assert_eq!(f.bytes(), 2 * RULE_BYTES);
    }

    #[test]
    fn skipped_rules_block_nothing() {
        let f = index("/ads?/\n||c.example^$redirect=noop.js\n||d.example^$popup\n");
        for url in [
            "https://x.example/ads/",
            "https://c.example/",
            "https://d.example/",
        ] {
            assert_eq!(f.check(url, PAGE, Kind::Image), Verdict::Allowed, "{url}");
        }
    }

    #[test]
    fn the_index_is_held_in_the_callers_budget() {
        let text = b"||a.example^\n||b.example^\n";
        let lists = [List { name: "T", text }];
        let exact = Budget::new(Budget::metadata_bytes() + 2 * RULE_BYTES).unwrap();
        assert!(Filters::build(&lists, &exact).is_ok());
        let short = Budget::new(Budget::metadata_bytes() + 2 * RULE_BYTES - 1).unwrap();
        assert_eq!(
            Filters::build(&lists, &short).err(),
            Some(Error::Memory(BudgetError::Limit))
        );
        let many = [List { name: "T", text }; MAX_LISTS + 1];
        assert_eq!(Filters::build(&many, &exact).err(), Some(Error::Lists));
    }

    #[test]
    fn a_long_url_or_a_costly_check_is_undecided() {
        let f = index("/ad.\n");
        let mut long = String::from("https://x.example/ad.");
        long.extend(core::iter::repeat_n('a', MAX_URL));
        assert_eq!(f.check(&long, PAGE, Kind::Image), Verdict::Undecided);
        // Each of these rules is keyed by `a` and fails at the URL's end,
        // so each costs its pattern across the URL.
        let mut text = String::new();
        for _ in 0..2000 {
            text.push_str("/a/b/c/d/e/f/g/h/x\n");
        }
        let text: &'static str = text.leak();
        let f = index(text);
        let url = format!("https://x.example/{}", "a/b/c/d/e/f/g/h/".repeat(200));
        assert_eq!(f.check(&url, PAGE, Kind::Image), Verdict::Undecided);
    }

    #[test]
    fn long_checks_require_room_for_all_tokens_and_release_it() {
        let filters = index("/blocked^\n");
        let url = format!("https://x.example/{}blocked/", "x/".repeat(3000));
        let limit = url.len();
        let budget = Budget::new(1 << 20).unwrap();
        let tiny = Budget::new(128).unwrap();
        let check = |n, b| filters.check_within(&url, PAGE, Kind::Image, n, b);
        assert_eq!(check(limit - 1, &budget), Verdict::Undecided);
        assert_eq!(check(limit, &tiny), Verdict::Undecided);
        assert!(matches!(check(limit, &budget), Verdict::Blocked(_)));
        assert_eq!(budget.used(), Budget::metadata_bytes());
    }

    #[test]
    fn tokens_are_sorted_by_key_and_place_and_a_hosts_keys_distinct() {
        let mut tokens = [Token::default(); MAX_TOKENS];
        let url = b"https://a.example/a/a/x";
        assert_eq!(tokens_of(url, &mut tokens), 6);
        let a = pattern::hash(b"a");
        let places: Vec<u32> = tokens[..6]
            .iter()
            .filter(|t| t.key == a)
            .map(|t| t.at)
            .collect();
        assert_eq!(places, [8, 18, 20]);
        assert!(tokens[..6].windows(2).all(|w| w[0] <= w[1]));
        // A URL at its bound has no more tokens than there are places.
        let long = "a/".repeat(MAX_URL / 2);
        assert_eq!(tokens_of(long.as_bytes(), &mut tokens), MAX_URL / 2);
        let mut keys = [0u32; MAX_HOST_KEYS];
        assert_eq!(keys_of(b"a.b.a.example", &mut keys), 3);
    }

    #[test]
    fn a_key_is_tried_at_each_of_its_places() {
        let f = index("/ad/x\n");
        assert!(blocked(
            &f,
            "https://e.example/ad/y/ad/x",
            PAGE,
            Kind::Image
        ));
        assert!(!blocked(
            &f,
            "https://e.example/ad/y/ad/z",
            PAGE,
            Kind::Image
        ));
        // A key after a wildcard is looked for across the URL.
        let f = index("/ad*/x/y\n");
        assert!(blocked(
            &f,
            "https://e.example/adz/q/x/y",
            PAGE,
            Kind::Image
        ));
    }

    #[test]
    fn a_host_is_read_without_its_user_or_port() {
        let host = |url: &str| {
            let (a, b) = host_of(url.as_bytes());
            url[a..b].to_string()
        };
        assert_eq!(host("https://x.example:8080/a"), "x.example");
        assert_eq!(host("https://u@x.example/a"), "x.example");
        assert_eq!(host("http://[2001:db8::1]:80/"), "[2001:db8::1]");
        assert_eq!(host("https://x.example?q"), "x.example");
    }
}
