//! The cookie jar (DESIGN.md §6, "Cookies"): RFC 6265bis's `set-cookie`
//! algorithm (§5.6, §5.7) and the `cookie` header it builds (§5.8.3),
//! held in memory for the session within the caller's `Budget`. A
//! `Domain` attribute is clamped to the host that set it because td
//! has no public suffix list. A script never sees an HttpOnly cookie.

use core::cmp::Ordering;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_url::Url;

use crate::origins::name_of;
use crate::profile::{self, Forgetting, Profile, Writing};

pub mod script;

#[derive(Clone, Copy)]
struct Scope<'a> {
    host: &'a str,
    path: &'a str,
    https: bool,
    script: bool,
}
impl<'a> Scope<'a> {
    fn http(url: &'a Url) -> Self {
        Self {
            host: &url.destination.host,
            path: request_path(url),
            https: url.https,
            script: false,
        }
    }
}

/// The most bytes of a cookie's name and value together (6265bis §5.6):
/// a longer one is ignored.
pub const MAX_NAME_VALUE: usize = 4096;
/// The longest attribute value read (6265bis §5.6): a longer attribute
/// is ignored, the cookie kept.
pub const MAX_ATTRIBUTE: usize = 1024;
/// The most cookies one host keeps, as many as other browsers let a site
/// have, since sites count on it; one more evicts the host's least
/// recently used, a non-Secure one before any Secure.
pub const MAX_PER_SITE: usize = 180;
/// The most cookies the jar keeps, twice what other browsers do: each is
/// looked at for a header. One more evicts the jar's least
/// recently used, a non-Secure one before any Secure.
pub const MAX_COOKIES: usize = 6000;
/// The term a window gives its jar. The jar keeps `MAX_TEXT` of it spare,
/// evicting as it evicts past `MAX_COOKIES`.
pub const TERM: usize = 6 << 20;
/// The part of the jar's cookies, and of its term, that the hosts of one
/// name take (`origins::name_of`): past it they evict their own, so no name
/// sends away the others' cookies with hosts of its own making.
const NAME_PART: usize = 5;
/// The most bytes a cookie keeps: its name and value, and a domain and a
/// path each within an attribute's bound. The jar keeps as many of its
/// budget spare, so a cookie's text is reserved before any cookie is
/// evicted for it.
pub const MAX_TEXT: usize = MAX_NAME_VALUE + 2 * MAX_ATTRIBUTE;
/// The places the jar takes: one past `MAX_COOKIES`, for a cookie kept
/// before the excess is removed (6265bis §5.7).
const PLACES: usize = MAX_COOKIES + 1;
/// The furthest a cookie's expiry reaches, in seconds: 400 days
/// (6265bis §5.6.1, §5.6.2).
pub const MAX_AGE: u64 = 400 * 24 * 60 * 60;
/// The browser service admits one extended Cookie value.
pub const MAX_HEADER: usize = td_fetch_client::MAX_BROWSER_COOKIE;

/// Months as a cookie date names them, by their first three letters.
const MONTHS: &[&str] = &[
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// A cookie's `SameSite` attribute; `Default` when it names none or
/// another value, sent as `Lax` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
    Default,
}

/// How the request a header is built for stands to its site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    /// A request its own site led to, or a navigation the person chose
    /// (DESIGN.md §6, "Cookies"): every cookie matching.
    SameSite,
    /// A navigation another site or another program led to, by a link or
    /// a redirect: not the `Strict` ones.
    CrossSiteNavigation,
    /// A form POSTed cross-site, its first hop or one a `307` or `308`
    /// sent again: only the `SameSite=None` ones (DESIGN.md §11,
    /// "Forms"), so no `Lax` or unstated cookie rides a page's request
    /// to change another site's state.
    CrossSitePost,
}

/// What a `set-cookie` line did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Set {
    /// The cookie is kept, in place of any of the same name, domain and
    /// path.
    Kept,
    /// It had expired: any it names is removed and none kept.
    Expired,
    /// It is not a cookie the jar keeps: malformed, past a bound, Secure
    /// from `http`, a prefix's rule broken, or a domain not the host's.
    Ignored,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Persistence {
    Ordinary,
    ScriptEdit,
    // Still live for this session. Never volunteer this row again
    // during reconciliation unless a later write replaces it.
    Omitted,
}

/// A cookie kept: its name, value, domain and path, one after another in
/// one string, with the bookkeeping 6265bis §5.7 keeps.
struct Cookie {
    text: BudgetString,
    /// Where the name, the value and the domain end in `text`.
    name: usize,
    value: usize,
    domain: usize,
    /// When it expires, in seconds since the epoch; none for the session.
    expires: Option<u64>,
    secure: bool,
    http_only: bool,
    same_site: SameSite,
    /// The jar's clock when it was first kept, and when last sent or set.
    created: u64,
    accessed: u64,
    /// Whether the header being built sends it: marked used only once
    /// the header is whole.
    sending: bool,
    persistence: Persistence,
}

impl Cookie {
    fn part(&self, from: usize, to: usize) -> &str {
        self.text.get(from..to).unwrap_or_default()
    }

    fn name(&self) -> &str {
        self.part(0, self.name)
    }

    fn value(&self) -> &str {
        self.part(self.name, self.value)
    }

    fn domain(&self) -> &str {
        self.part(self.value, self.domain)
    }

    fn path(&self) -> &str {
        self.part(self.domain, self.text.len())
    }

    fn expired(&self, now: u64) -> bool {
        self.expires.is_some_and(|at| at <= now)
    }

    /// What a header carries for it: `; ` but for the `first`, then its
    /// name, `=` but when nameless, and its value.
    fn parts(&self, first: bool) -> [&str; 4] {
        let separator = if first { "" } else { "; " };
        let equals = if self.name().is_empty() { "" } else { "=" };
        [separator, self.name(), equals, self.value()]
    }

    /// The order 6265bis §5.8.3 sends cookies in: longer paths first, then
    /// those created earlier.
    fn order(&self, other: &Self) -> Ordering {
        other
            .path()
            .len()
            .cmp(&self.path().len())
            .then(self.created.cmp(&other.created))
    }
}

/// A `set-cookie` line as 6265bis §5.6 reads it, before it is kept.
struct Parsed<'a> {
    name: &'a str,
    value: &'a str,
    path: &'a str,
    expires: Option<u64>,
    secure: bool,
    http_only: bool,
    same_site: SameSite,
}

/// The cookies a window keeps for its session.
pub struct Jar {
    cookies: BudgetVec<Cookie>,
    budget: Budget,
    /// The room of `held`, taken with the places: a full jar has none left.
    hashes: BudgetVec<u64>,
    /// Counts each cookie kept and each header built: what creation and
    /// access are ordered by.
    clock: u64,
}

impl Jar {
    /// An empty jar charged to `budget`, the caller's (`TERM`), its
    /// places taken from it now, so keeping a cookie never grows them;
    /// refused when the budget has not `MAX_TEXT` past them.
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        let jar = Self {
            cookies: td_alloc::BudgetVec::with_capacity(budget, PLACES)?,
            hashes: td_alloc::BudgetVec::with_capacity(budget, PLACES)?,
            budget: budget.try_clone()?,
            clock: 0,
        };
        if jar.room() < MAX_TEXT {
            return Err(BudgetError::Limit);
        }
        Ok(jar)
    }

    /// Keeps the cookie `line`, a `set-cookie` header's value, as `url`'s
    /// answer set it at `now`, in seconds since the epoch. As 6265bis
    /// §5.7 orders it, the cookie is kept first, then the excess removed:
    /// the expired, then the site's least recently used past
    /// `MAX_PER_SITE`, then the jar's past `MAX_COOKIES` or past its
    /// spare `MAX_TEXT`, a non-Secure one before any Secure at each; the
    /// cookie itself removed is `Ignored`. A reservation refused is
    /// returned before any cookie is removed: the jar is as it was.
    #[cfg(test)]
    pub fn store(&mut self, url: &Url, line: &str, now: u64) -> Result<Set, BudgetError> {
        self.store_noting(Scope::http(url), line, now, &mut |_| {})
    }

    /// `store`, telling `note` of each cookie it removes, and of the one
    /// it keeps, as the profile mirrors them (DESIGN.md §6, "Cookies").
    fn store_noting(
        &mut self,
        url: Scope<'_>,
        line: &str,
        now: u64,
        note: &mut dyn FnMut(Note<'_>),
    ) -> Result<Set, BudgetError> {
        let host = url.host;
        let Some(cookie) = parse(url, line, now) else {
            return Ok(Set::Ignored);
        };
        // An `http` answer leaves a Secure cookie of the name alone
        // (6265bis §5.7), unless it has expired.
        if !url.https
            && self.cookies.iter().any(|old| {
                old.secure
                    && !old.expired(now)
                    && old.name() == cookie.name
                    && old.domain() == host
                    && path_match(cookie.path, old.path())
            })
        {
            return Ok(Set::Ignored);
        }
        let same = |old: &Cookie| {
            old.name() == cookie.name && old.domain() == host && old.path() == cookie.path
        };
        // Check the old identity before either replacement or expiry.
        if url.script
            && (cookie.http_only
                || self
                    .cookies
                    .iter()
                    .any(|old| old.http_only && !old.expired(now) && same(old)))
        {
            return Ok(Set::Ignored);
        }
        if cookie.expires.is_some_and(|at| at <= now) {
            self.purge(now, note);
            if let Some(at) = self.cookies.iter().position(same) {
                if let Some(old) = self.cookies.remove(at) {
                    note(Note::Gone(&old));
                }
            }
            return Ok(Set::Expired);
        }
        // Reserved within the spare room before anything is removed.
        let text = text(
            &self.budget,
            &[cookie.name, cookie.value, host, cookie.path],
        )?;
        self.purge(now, note);
        self.clock = self.clock.saturating_add(1);
        let created = self
            .cookies
            .iter()
            .find(|old| same(old))
            .map_or(self.clock, |old| old.created);
        let name = cookie.name.len();
        let value = name.saturating_add(cookie.value.len());
        let domain = value.saturating_add(host.len());
        let new = Cookie {
            text,
            name,
            value,
            domain,
            expires: cookie.expires,
            secure: cookie.secure,
            http_only: cookie.http_only,
            same_site: cookie.same_site,
            created,
            accessed: self.clock,
            sending: false,
            persistence: if url.script {
                Persistence::ScriptEdit
            } else {
                Persistence::Ordinary
            },
        };
        if let Some(old) = self.cookies.iter_mut().find(|old| same(old)) {
            // A script task reconciles persistent rows once when it ends.
            // Tell it when a session cookie displaced a persistent row.
            if url.script && old.expires.is_some() && new.expires.is_none() {
                note(Note::Gone(old));
            }
            *old = new;
        } else if self.cookies.push_within_capacity(new).is_err() {
            // No more than `MAX_COOKIES` are kept between stores, and
            // `PLACES` were taken.
            return Err(BudgetError::Limit);
        }
        while self
            .cookies
            .iter()
            .filter(|old| old.domain() == host)
            .count()
            > MAX_PER_SITE
        {
            if !self.evict(|old| old.domain() == host, note) {
                break;
            }
        }
        let name = name_of(host);
        let ours = |old: &Cookie| name_of(old.domain()) == name;
        loop {
            let (count, bytes) = self.cookies.iter().filter(|old| ours(old)).fold(
                (0usize, 0usize),
                |(count, bytes), old| {
                    (
                        count.saturating_add(1),
                        bytes.saturating_add(old.text.len()),
                    )
                },
            );
            let over = count > MAX_COOKIES / NAME_PART || bytes > self.budget.limit() / NAME_PART;
            if !over || !self.evict(ours, note) {
                break;
            }
        }
        while self.cookies.len() > MAX_COOKIES || self.room() < MAX_TEXT {
            if !self.evict(|_| true, note) {
                break;
            }
        }
        Ok(match self.cookies.iter().find(|old| same(old)) {
            Some(kept) => {
                note(Note::Kept(kept));
                Set::Kept
            }
            None => Set::Ignored,
        })
    }

    /// The `cookie` header's value for a request of `url` at `now`, as
    /// `context` stands it to its site, into `out`, cleared first: each
    /// cookie it matches, longer paths first, then those created earlier,
    /// each left out that would take it past `MAX_HEADER`. Those sent are
    /// marked used. A reservation refused leaves `out` empty and marks
    /// none.
    pub fn header(
        &mut self,
        url: &Url,
        context: Context,
        now: u64,
        out: &mut BudgetString,
    ) -> Result<(), BudgetError> {
        self.header_for(Scope::http(url), context, now, out)
    }

    fn header_for(
        &mut self,
        url: Scope<'_>,
        context: Context,
        now: u64,
        out: &mut BudgetString,
    ) -> Result<(), BudgetError> {
        out.clear();
        self.purge(now, &mut |_| {});
        self.cookies.sort_unstable_by(Cookie::order);
        let host = url.host;
        let path = url.path;
        // Which are sent, and the header's length, before any is reserved.
        let mut length = 0usize;
        for cookie in self.cookies.iter_mut() {
            cookie.sending = false;
            let matches = (!url.script || !cookie.http_only)
                && cookie.domain() == host
                && path_match(path, cookie.path())
                && (url.https || !cookie.secure)
                && match context {
                    Context::SameSite => true,
                    Context::CrossSiteNavigation => cookie.same_site != SameSite::Strict,
                    Context::CrossSitePost => cookie.same_site == SameSite::None,
                };
            if !matches {
                continue;
            }
            let longer = cookie
                .parts(length == 0)
                .iter()
                .map(|part| part.len())
                .fold(length, usize::saturating_add);
            if longer <= MAX_HEADER {
                length = longer;
                cookie.sending = true;
            }
        }
        if out.capacity() < length {
            *out = td_alloc::BudgetString::with_capacity(out.budget(), length)?;
        }
        for cookie in self.cookies.iter().filter(|cookie| cookie.sending) {
            for part in cookie.parts(out.is_empty()) {
                if let Err(refused) = out.push_str_within_capacity(part) {
                    out.clear();
                    return Err(refused);
                }
            }
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        for cookie in self.cookies.iter_mut().filter(|cookie| cookie.sending) {
            cookie.accessed = clock;
        }
        Ok(())
    }

    /// Forgets every cookie, its text given back to the term and its
    /// places kept: how many there were, expired ones among them.
    pub fn clear(&mut self) -> usize {
        let had = self.cookies.len();
        self.cookies.clear();
        had
    }

    /// Forgets every cookie, as `clear`: how many were live at `now`,
    /// the expired not counted.
    pub fn forget(&mut self, now: u64) -> usize {
        self.purge(now, &mut |_| {});
        self.clear()
    }

    /// The budget's bytes not yet charged.
    fn room(&self) -> usize {
        self.budget.limit().saturating_sub(self.budget.used())
    }

    /// Removes the least recently used cookie of those `within` takes, a
    /// non-Secure one before any Secure, the earlier created first among
    /// those used together, telling `note`: whether one was.
    fn evict(&mut self, within: impl Fn(&Cookie) -> bool, note: &mut dyn FnMut(Note<'_>)) -> bool {
        let oldest = self
            .cookies
            .iter()
            .enumerate()
            .filter(|(_, cookie)| within(cookie))
            .min_by_key(|(_, cookie)| (cookie.secure, cookie.accessed, cookie.created))
            .map(|(at, _)| at);
        match oldest.and_then(|at| self.cookies.remove(at)) {
            Some(old) => {
                note(Note::Gone(&old));
                true
            }
            None => false,
        }
    }

    /// Removes the cookies expired at `now`, telling `note`.
    fn purge(&mut self, now: u64, note: &mut dyn FnMut(Note<'_>)) {
        while let Some(at) = self.cookies.iter().position(|cookie| cookie.expired(now)) {
            if let Some(old) = self.cookies.remove(at) {
                note(Note::Gone(&old));
            }
        }
    }

    /// The jar's persistent cookies by hash, to seek many rows in.
    fn held(&mut self) -> Held<'_> {
        let seed = std::collections::hash_map::RandomState::new();
        self.hashes.clear();
        for cookie in self
            .cookies
            .iter()
            .filter(|cookie| cookie.expires.is_some())
        {
            let hash = hash(&seed, [cookie.name(), cookie.domain(), cookie.path()]);
            // As many as the places.
            let _ = self.hashes.push_within_capacity(hash);
        }
        self.hashes.sort_unstable();
        Held {
            seed,
            hashes: &self.hashes,
        }
    }

    /// Keeps the cookie the profile kept as `row` (DESIGN.md §6,
    /// "Cookies"), unless it has expired at `now`, is not one the jar
    /// would keep, or has no room: whether it was kept. Its creation keeps
    /// its order among those kept before, and the jar's clock goes on
    /// past it. The rows are no copies of one another: only the first `before`
    /// cookies are, those the jar held already.
    fn restore(&mut self, row: &Row<'_>, now: u64, before: usize) -> bool {
        // What the spare was kept beside then has room again, in any order.
        let size = [row.name, row.value, row.domain, row.path]
            .iter()
            .fold(MAX_TEXT, |size, part| size.saturating_add(part.len()));
        if row.expires <= now
            || row.name.len().saturating_add(row.value.len()) > MAX_NAME_VALUE
            || (row.name.is_empty() && row.value.is_empty())
            || row.domain.len() > MAX_ATTRIBUTE
            || row.domain.is_empty()
            || row.path.len() > MAX_ATTRIBUTE
            || !row.path.starts_with('/')
            || self.room() < size
            || self.cookies.iter().take(before).any(|old| {
                old.name() == row.name && old.domain() == row.domain && old.path() == row.path
            })
        {
            return false;
        }
        let Ok(text) = text(&self.budget, &[row.name, row.value, row.domain, row.path]) else {
            return false;
        };
        let name = row.name.len();
        let value = name.saturating_add(row.value.len());
        let domain = value.saturating_add(row.domain.len());
        let cookie = Cookie {
            text,
            name,
            value,
            domain,
            expires: Some(row.expires),
            secure: row.secure,
            http_only: row.http_only,
            same_site: row.same_site,
            created: row.created,
            accessed: row.created,
            sending: false,
            persistence: Persistence::Ordinary,
        };
        if self.cookies.len() >= MAX_COOKIES || self.cookies.push_within_capacity(cookie).is_err() {
            return false;
        }
        self.clock = self.clock.max(row.created);
        true
    }
}

/// The hashes of names, domains and paths, under a seed no site knows.
struct Held<'a> {
    seed: std::collections::hash_map::RandomState,
    hashes: &'a [u64],
}

impl Held<'_> {
    fn contains(&self, row: &Row<'_>) -> bool {
        self.hashes
            .binary_search(&hash(&self.seed, [row.name, row.domain, row.path]))
            .is_ok()
    }
}

fn hash(seed: &std::collections::hash_map::RandomState, parts: [&str; 3]) -> u64 {
    use core::hash::BuildHasher as _;
    seed.hash_one(parts)
}

/// What forgetting the cookies did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forgot {
    /// How many the jar held, the expired not counted.
    pub cookies: usize,
    /// What the profile did; done when there is none.
    pub profile: Forgetting,
}

/// What the jar tells the profile as it changes (DESIGN.md §6,
/// "Cookies").
enum Note<'c> {
    /// The cookie kept, new or in place of one of its name, domain and
    /// path.
    Kept(&'c Cookie),
    /// A cookie removed: expired, evicted or expired by its site.
    Gone(&'c Cookie),
}

/// A cookie as the profile keeps it: its key, the length of its domain
/// and of its path, each as two bytes, its domain, its path and its name;
/// its value, when it expires and its creation, each eight bytes, a byte
/// of flags (`Secure`, `SameSite` in two bits and non-`HttpOnly`) and
/// its value's text.
struct Row<'a> {
    domain: &'a str,
    path: &'a str,
    name: &'a str,
    value: &'a str,
    expires: u64,
    created: u64,
    secure: bool,
    http_only: bool,
    same_site: SameSite,
}

// An unset bit protects the cookie. Every valid version 1 row has
// this bit clear. Only a new HTTP header can grant visibility.
const NON_HTTP_ONLY: u8 = 1 << 3;

pub(super) fn legacy_flags(value: &[u8]) -> bool {
    value.get(16).is_some_and(|flags| *flags < NON_HTTP_ONLY)
}

/// The most bytes of a row's key and value.
const KEY_MOST: usize = 4 + 2 * MAX_ATTRIBUTE + MAX_NAME_VALUE;
const VALUE_MOST: usize = 17 + MAX_NAME_VALUE;

/// Appends `bytes` to `out` at `at`.
fn put_bytes(out: &mut [u8], at: &mut usize, bytes: &[u8]) -> Option<()> {
    let end = at.checked_add(bytes.len())?;
    out.get_mut(*at..end)?.copy_from_slice(bytes);
    *at = end;
    Some(())
}

/// `cookie`'s key, written into `out`.
fn row_key<'o>(cookie: &Cookie, out: &'o mut [u8; KEY_MOST]) -> Option<&'o [u8]> {
    let mut at = 0;
    for part in [cookie.domain(), cookie.path()] {
        let length = u16::try_from(part.len()).ok()?;
        put_bytes(out, &mut at, &length.to_be_bytes())?;
        put_bytes(out, &mut at, part.as_bytes())?;
    }
    put_bytes(out, &mut at, cookie.name().as_bytes())?;
    out.get(..at)
}

/// `cookie`'s value as the profile keeps it, written into `out`; none for
/// a session cookie.
fn row_value<'o>(cookie: &Cookie, out: &'o mut [u8; VALUE_MOST]) -> Option<&'o [u8]> {
    let expires = cookie.expires?;
    let same_site = match cookie.same_site {
        SameSite::Strict => 0,
        SameSite::Lax => 1,
        SameSite::None => 2,
        SameSite::Default => 3,
    };
    let flags =
        u8::from(cookie.secure) | same_site << 1 | if cookie.http_only { 0 } else { NON_HTTP_ONLY };
    let mut at = 0;
    put_bytes(out, &mut at, &expires.to_be_bytes())?;
    put_bytes(out, &mut at, &cookie.created.to_be_bytes())?;
    put_bytes(out, &mut at, &[flags])?;
    put_bytes(out, &mut at, cookie.value().as_bytes())?;
    out.get(..at)
}

/// A row's creation, by which the profile evicts its oldest.
fn row_created(value: &[u8]) -> u64 {
    value
        .get(8..16)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map_or(0, u64::from_be_bytes)
}

/// The row the profile keeps under `key`, `value`; none when it is not
/// one td-web wrote.
fn read_row<'a>(key: &'a [u8], value: &'a [u8]) -> Option<Row<'a>> {
    let mut at = 0usize;
    let mut part = || -> Option<&'a str> {
        let length = key.get(at..at.checked_add(2)?)?;
        let length = usize::from(u16::from_be_bytes(<[u8; 2]>::try_from(length).ok()?));
        let start = at.checked_add(2)?;
        let end = start.checked_add(length)?;
        at = end;
        core::str::from_utf8(key.get(start..end)?).ok()
    };
    let domain = part()?;
    let path = part()?;
    let name = core::str::from_utf8(key.get(at..)?).ok()?;
    let expires = u64::from_be_bytes(<[u8; 8]>::try_from(value.get(..8)?).ok()?);
    let flags = *value.get(16)?;
    let same_site = match (flags & !NON_HTTP_ONLY) >> 1 {
        0 => SameSite::Strict,
        1 => SameSite::Lax,
        2 => SameSite::None,
        3 => SameSite::Default,
        _ => return None,
    };
    Some(Row {
        domain,
        path,
        name,
        value: core::str::from_utf8(value.get(17..)?).ok()?,
        expires,
        created: row_created(value),
        secure: flags & 1 == 1,
        http_only: flags & NON_HTTP_ONLY == 0,
        same_site,
    })
}

/// The order the profile lets its rows go in, as the jar evicts: a
/// non-Secure one before any Secure, then the earlier created.
pub(crate) fn row_order(value: &[u8]) -> (bool, u64) {
    let secure = value.get(16).is_some_and(|flags| flags & 1 == 1);
    (secure, row_created(value))
}

/// Mirrors `note` into `writing`: a persistent cookie kept is put, and a
/// cookie gone, or replaced by a session one, removed: whether it removed
/// a row the profile held before this write, which a row the write itself
/// put is not. The row's bytes are zeroed once written, as td's other
/// private buffers are.
fn mirror(writing: &mut Writing<'_>, note: Note<'_>) -> bool {
    let mut key = [0u8; KEY_MOST];
    let mut value = [0u8; VALUE_MOST];
    let (cookie, kept) = match note {
        Note::Kept(cookie) => (cookie, true),
        Note::Gone(cookie) => (cookie, false),
    };
    let removed = match row_key(cookie, &mut key) {
        Some(key) => match row_value(cookie, &mut value).filter(|_| kept) {
            Some(value) => {
                // A row the profile holds as it is stays the base's own,
                // so `fit` may still let it go (the owed write puts
                // every cookie the jar keeps).
                if writing.get(&profile::COOKIES, key) != Some(value) {
                    writing.put(&profile::COOKIES, key, value);
                }
                false
            }
            None => {
                let held = writing.found(&profile::COOKIES, key);
                writing.remove(&profile::COOKIES, key) && held
            }
        },
        None => false,
    };
    key.fill(0);
    value.fill(0);
    // So the zeroing is not elided as a store nothing reads.
    core::hint::black_box((&key, &value));
    removed
}

/// The most fetches holding a `cookie` header at once: the window's
/// navigations, `app::MAX_WORKERS` of them, its saves, `app::MAX_SAVES`,
/// and its subresources, `subresource::MAX_SUBRESOURCES`.
pub const FETCHES: usize = 16;
/// The term their headers are reserved from: one header's most for each,
/// past the term's own control block.
pub const HEADERS: usize = FETCHES * MAX_HEADER + Budget::metadata_bytes();

/// The window's jar, shared with the threads its fetches run on, and the
/// term their `cookie` headers are reserved from.
pub struct Cookies {
    jar: Mutex<Jar>,
    // Shared by all fetch workers in this session, including script requests.
    cache_epoch: AtomicU64,
    headers: Budget,
    /// The profile its persistent cookies are mirrored into, once the
    /// window has one (DESIGN.md §6, "Cookies").
    profile: OnceLock<BudgetShared<Profile>>,
    /// Whether an answer's cookies could not be kept between runs, and
    /// whether the window has said so (`unkept_once`).
    unkept: AtomicU8,
    /// Whether the profile may hold rows, or bytes in its log, the jar
    /// does not: a write or a rewrite it refused, made good at the next.
    owed: AtomicBool,
    /// Whether the person forgot what the profile's own file still holds of
    /// an older td-web (`Profile::forget_rows`).
    older_owed: AtomicBool,
}

/// No cookie the profile refused; one refused, not yet said; said.
const UNKEPT_NONE: u8 = 0;
const UNKEPT_UNTOLD: u8 = 1;
const UNKEPT_TOLD: u8 = 2;

/// What the status row says, once a run, when the profile refused an
/// answer's cookies.
pub const UNKEPT_NOTICE: &str =
    "some cookies are kept for this run only: the profile refused them (its bound, or the disk)";

/// The jar as the window and its fetch threads hold it.
pub type Shared = BudgetShared<Cookies>;

impl Cookies {
    pub(crate) fn cache_epoch(&self) -> u64 {
        self.cache_epoch.load(SeqCst)
    }

    pub(crate) fn invalidate_documents(&self) {
        self.cache_epoch.fetch_add(1, SeqCst);
    }

    /// The window owns separate reservation allowances for the session's
    /// cookies and the headers its fetch workers hold.
    pub fn for_window(jar_attempts: usize, header_attempts: usize) -> Result<Shared, BudgetError> {
        let term = Budget::with_reservation_limit(TERM, jar_attempts)?;
        let headers = Budget::with_reservation_limit(HEADERS, header_attempts)?;
        Self::shared(&term, &headers)
    }

    /// An empty jar charged to `term`, the caller's (`TERM`), which holds
    /// this too, its headers reserved from `headers` (`HEADERS`); refused
    /// when `term` has not `MAX_TEXT` past them both.
    pub fn shared(term: &Budget, headers: &Budget) -> Result<Shared, BudgetError> {
        let cookies = Self {
            jar: Mutex::new(Jar::new(term)?),
            cache_epoch: AtomicU64::new(0),
            headers: headers.try_clone()?,
            profile: OnceLock::new(),
            unkept: AtomicU8::new(UNKEPT_NONE),
            owed: AtomicBool::new(false),
            older_owed: AtomicBool::new(false),
        };
        let shared = BudgetShared::new(term, cookies)?;
        if term.limit().saturating_sub(term.used()) < MAX_TEXT {
            return Err(BudgetError::Limit);
        }
        Ok(shared)
    }

    /// The bytes the headers' term has reserved.
    #[cfg(test)]
    pub fn headers_used(&self) -> usize {
        self.headers.used()
    }

    /// A fetch's `cookie` header, one header's most reserved from the
    /// headers' term for as long as it is held; refused past `FETCHES`
    /// at once.
    pub fn header_buffer(&self) -> Result<BudgetString, BudgetError> {
        td_alloc::BudgetString::with_capacity(&self.headers, MAX_HEADER)
    }

    /// The `cookie` header for a request of `url`, as `context` stands it
    /// to its site, into `out`: empty when the jar refuses it, or a fetch
    /// that held the jar ended in a panic.
    pub fn header(&self, url: &Url, context: Context, out: &mut BudgetString) {
        out.clear();
        if let Ok(mut jar) = self.jar.lock() {
            // A refused header is left empty, no cookie marked used.
            let _ = jar.header(url, context, now(), out);
        }
    }

    /// Where sites keep their databases; none for a private window's jar.
    pub(crate) fn origins(&self) -> Option<&crate::origins::Origins> {
        self.profile.get().and_then(|profile| profile.origins())
    }

    /// Commit under the jar lock, leaving both copies intact on refusal.
    /// `Later` where the cookies' own store is not open: the start that opens
    /// it clears it of all, since it cannot be asked for the host's.
    pub fn forget_host(&self, host: &str) -> Forgetting {
        let Ok(mut jar) = self.jar.lock() else {
            return Forgetting::Refused;
        };
        let result = if let Some(profile) = self.profile.get() {
            // The one store that holds any: a start leaves none in the
            // profile's own file beside an open one.
            let (store, table) = profile.of(&profile::COOKIES);
            let mut write = store.writing();
            write.retain(table, |key, value| {
                read_row(key, value).is_none_or(|row| row.domain != host)
            });
            if profile.keeps_cookies() {
                write.commit_and_rewrite()
            } else {
                Profile::renumber(&mut write);
                write.commit_and_rewrite().and(Forgetting::Later)
            }
        } else {
            Forgetting::Done
        };
        if result != Forgetting::Refused {
            while let Some(at) = jar
                .cookies
                .iter()
                .position(|cookie| cookie.domain() == host)
            {
                let _ = jar.cookies.remove(at);
            }
        }
        result
    }

    /// Forgets every cookie the jar keeps (`Ctrl+Shift+Delete`), and the
    /// profile's, its log rewritten so their bytes leave the file: how
    /// many there were, and what the profile did. A jar a fetch left by a
    /// panic is emptied too, and still sends and keeps nothing more.
    pub fn forget(&self) -> Forgot {
        let (mut jar, poisoned) = match self.jar.lock() {
            Ok(jar) => (jar, false),
            // Half made, perhaps: dropped, never read.
            Err(poisoned) => (poisoned.into_inner(), true),
        };
        let had = if poisoned {
            jar.clear()
        } else {
            jar.forget(now())
        };
        // Under the jar's lock, so no cookie kept meanwhile is lost.
        let profile = match self.profile.get() {
            None => Forgetting::Done,
            Some(profile) => profile.forget_all(),
        };
        if profile == Forgetting::Refused {
            // Those rows are read only at a start.
            self.older_owed.store(true, SeqCst);
            // Made good at the next answer's write; a rewrite refused is
            // the profile's to make (`Writing::commit`).
            self.owed.store(true, SeqCst);
        }
        Forgot {
            cookies: had,
            profile,
        }
    }

    /// Keeps each `set-cookie` among `headers` (names in lower case),
    /// `url`'s answer, the persistent ones mirrored into the profile;
    /// none once a fetch that held the jar ended in a panic.
    pub fn keep(&self, url: &Url, headers: &[(String, String)]) {
        self.keep_unless(url, headers, &|| false);
    }

    pub fn keep_unless(&self, url: &Url, headers: &[(String, String)], stopped: &dyn Fn() -> bool) {
        let mut lines = headers
            .iter()
            .filter(|(name, _)| name == "set-cookie")
            .peekable();
        if lines.peek().is_none() {
            return;
        }
        self.keep_lines(
            Scope::http(url),
            lines.map(|(_, line)| line.as_str()),
            false,
            stopped,
        );
    }

    fn keep_lines<'a>(
        &self,
        url: Scope<'_>,
        lines: impl Iterator<Item = &'a str>,
        mut expired: bool,
        stopped: &dyn Fn() -> bool,
    ) {
        let Ok(mut jar) = self.jar.lock() else {
            return;
        };
        // A clear may have cancelled this navigation while it waited for the jar.
        if stopped() {
            return;
        }
        let now = now();
        let Some(profile) = self.profile.get() else {
            for line in lines {
                // A refused reservation leaves the jar as it was: the
                // cookie is not kept.
                let _ = jar.store_noting(url, line, now, &mut |_| {});
            }
            return;
        };
        let owed = self.owed.swap(false, SeqCst);
        let mut forgotten = owed && self.older_owed.load(SeqCst);
        let unsettled = forgotten && {
            // Before the writer below is taken: it may be the same.
            let refused = profile.forget_rows(None) == Forgetting::Refused;
            self.older_owed.store(refused, SeqCst);
            refused
        };
        // Its own store refused to forget: what it holds goes before it is
        // said to be current.
        let attuned = profile.attuned();
        forgotten |= !attuned;
        let owed = owed || forgotten;
        let (store, table) = profile.of(&profile::COOKIES);
        let mut writing = store.writing();
        if forgotten {
            // Every row, also one a script has set again since and not yet
            // ended: that is written when its task ends.
            writing.clear(table);
        }
        if !attuned {
            profile.attune(&mut writing);
        }
        if owed || url.script {
            // A refused HTTP write or a batch of script edits. Reconcile
            // from the current jar, including any intervening clear.
            if !forgotten {
                let held = jar.held();
                writing.retain(table, |key, value| {
                    read_row(key, value).is_some_and(|row| held.contains(&row))
                });
            }
            for cookie in jar.cookies.iter_mut() {
                let needs_write = match cookie.persistence {
                    Persistence::ScriptEdit => url.script,
                    Persistence::Ordinary => owed,
                    Persistence::Omitted => false,
                };
                if needs_write {
                    mirror(&mut writing, Note::Kept(cookie));
                    // This task has finished even if the commit cannot fit.
                    // A later HTTP response can now retry this edit too.
                    cookie.persistence = Persistence::Ordinary;
                }
            }
        }
        // Whether a site expired a cookie the profile held before this
        // answer: a logout, whose value should leave the file soon, not at
        // td-kv's own rewrite. A row this answer put and then expired was
        // never written.
        for line in lines {
            let mut removed = false;
            let set = jar.store_noting(url, line, now, &mut |note| {
                removed |= mirror(&mut writing, note);
            });
            expired |= removed && matches!(set, Ok(Set::Expired));
        }
        if expired || owed {
            // Made by the commit, or the first past `REWRITE_INTERVAL`.
            writing.owe_rewrite();
        }
        // Past its bounds the profile lets its oldest rows go, which the
        // jar keeps for the session; a write refused keeps none.
        let fitted = writing.fit(table, row_order);
        if fitted {
            // An omitted row stays in the jar. Re-putting it on the next
            // write would protect it from fit and evict another site.
            let mut key = [0u8; KEY_MOST];
            for cookie in jar.cookies.iter_mut() {
                if cookie.expires.is_none() || cookie.persistence == Persistence::ScriptEdit {
                    continue;
                }
                let present =
                    row_key(cookie, &mut key).is_some_and(|key| writing.get(table, key).is_some());
                cookie.persistence = if present {
                    Persistence::Ordinary
                } else {
                    Persistence::Omitted
                };
            }
            key.fill(0);
            core::hint::black_box(&key);
        }
        let kept = fitted && writing.commit().is_ok();
        if unsettled {
            self.owed.store(true, SeqCst);
        }
        if !kept {
            self.owed.store(true, SeqCst);
            let _ = self
                .unkept
                .compare_exchange(UNKEPT_NONE, UNKEPT_UNTOLD, SeqCst, SeqCst);
        }
    }

    /// A task's script sets `line` at `url`, not yet kept: `script_ends`
    /// ends the task.
    #[cfg(test)]
    pub(crate) fn script_sets(&self, url: &Url, line: &str) {
        let scope = Scope {
            script: true,
            ..Scope::http(url)
        };
        if let Ok(mut jar) = self.jar.lock() {
            let _ = jar.store_noting(scope, line, now(), &mut |_| {});
        }
    }

    #[cfg(test)]
    pub(crate) fn script_ends(&self, url: &Url) {
        let scope = Scope {
            script: true,
            ..Scope::http(url)
        };
        self.keep_lines(scope, core::iter::empty(), false, &|| false);
    }

    /// Marks the profile as owing the jar a write, as a disk refusing a
    /// commit does.
    #[cfg(test)]
    pub fn owe(&self) {
        self.owed.store(true, SeqCst);
    }

    /// Marks the profile as having refused an answer's cookies, as a disk
    /// refusing a commit does.
    #[cfg(test)]
    pub fn refuse(&self) {
        let _ = self
            .unkept
            .compare_exchange(UNKEPT_NONE, UNKEPT_UNTOLD, SeqCst, SeqCst);
    }

    /// Whether the profile refused an answer's cookies and the window has
    /// not said so yet: true once a run.
    pub fn unkept_once(&self) -> bool {
        self.unkept
            .compare_exchange(UNKEPT_UNTOLD, UNKEPT_TOLD, SeqCst, SeqCst)
            .is_ok()
    }

    /// Mirrors the jar's persistent cookies into `profile` from now on,
    /// first keeping those it holds that have not expired: how many. Rows
    /// not kept, expired, malformed or past the jar's room, are removed.
    /// A jar given a profile already keeps the first.
    pub fn restore(&self, profile: BudgetShared<Profile>) -> usize {
        let Ok(mut jar) = self.jar.lock() else {
            return 0;
        };
        let now = now();
        let (store, table) = profile.of(&profile::COOKIES);
        let mut writing = store.writing();
        let mut kept = 0usize;
        let before = jar.cookies.len();
        store.each(table, |key, value| {
            if read_row(key, value).is_some_and(|row| jar.restore(&row, now, before)) {
                kept = kept.saturating_add(1);
            } else {
                writing.remove(table, key);
            }
        });
        // Nothing to remove writes nothing; a removal refused is made good
        // at the next answer's write.
        if writing.commit().is_err() {
            self.owed.store(true, SeqCst);
        }
        let _ = self.profile.set(profile);
        kept
    }
}

/// Whether `a` and `b` are the same site: the same scheme and host, a
/// site being its host until td has a public suffix list (DESIGN.md §6,
/// "Cookies").
pub fn same_site(a: &Url, b: &Url) -> bool {
    a.https == b.https && a.same_host(b)
}

/// A page's site, held by its subresources' fetches: its scheme and its
/// host, copied into the caller's budget.
pub struct Site {
    https: bool,
    host: BudgetString,
}

impl Site {
    /// `url`'s site.
    pub fn of(url: &Url, budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            https: url.https,
            host: BudgetString::copy(budget, &url.destination.host)?,
        })
    }

    /// The same site again, its host reserved from `budget`.
    pub fn copy(&self, budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            https: self.https,
            host: BudgetString::copy(budget, &self.host)?,
        })
    }

    /// The page is `https`.
    pub fn https(&self) -> bool {
        self.https
    }

    /// The page's host.
    pub fn host(&self) -> &str {
        self.host.as_str()
    }

    /// Whether `url` is of this site, as `same_site` judges it.
    pub fn holds(&self, url: &Url) -> bool {
        url.https == self.https && url.destination.host == self.host.as_str()
    }
}

/// The clock cookies expire by, in seconds since the epoch.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// `parts` in one string reserved from `budget`.
fn text(budget: &Budget, parts: &[&str]) -> Result<BudgetString, BudgetError> {
    let length = parts
        .iter()
        .try_fold(0usize, |length, part| length.checked_add(part.len()))
        .ok_or(BudgetError::Overflow)?;
    let mut text = td_alloc::BudgetString::with_capacity(budget, length)?;
    for part in parts {
        text.push_str_within_capacity(part)?;
    }
    Ok(text)
}

/// `line` as 6265bis §5.6 reads it from `url`'s answer at `now`, and
/// none when §5.7 would not keep it.
fn parse<'a>(url: Scope<'a>, line: &'a str, now: u64) -> Option<Parsed<'a>> {
    // Control characters but a tab ignore the line whole.
    if line
        .bytes()
        .any(|byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f)
    {
        return None;
    }
    let (pair, attributes) = line.split_once(';').unwrap_or((line, ""));
    let (name, value) = pair.split_once('=').unwrap_or(("", pair));
    let (name, value) = (trim(name), trim(value));
    if name.len().saturating_add(value.len()) > MAX_NAME_VALUE
        || (name.is_empty() && value.is_empty())
    {
        return None;
    }
    // The fetch service refuses a control byte in a request's head line,
    // a tab too (net/src/fetchd.rs, `read_line`), and the name and value
    // are what the `cookie` header carries.
    if name.contains('\t') || value.contains('\t') {
        return None;
    }
    let mut expires = None;
    let mut max_age = None;
    let mut domain = None;
    let mut domain_named = false;
    let mut path = None;
    let mut secure = false;
    let mut http_only = false;
    let mut same_site = SameSite::Default;
    for attribute in attributes.split(';') {
        let (key, text) = attribute.split_once('=').unwrap_or((attribute, ""));
        let (key, text) = (trim(key), trim(text));
        if text.len() > MAX_ATTRIBUTE {
            continue;
        }
        if key.eq_ignore_ascii_case("expires") {
            if let Some(at) = cookie_date(text) {
                expires = Some(at);
            }
        } else if key.eq_ignore_ascii_case("max-age") {
            if let Some(age) = max_age_of(text) {
                max_age = Some(age);
            }
        } else if key.eq_ignore_ascii_case("domain") {
            // The last wins; empty, or `.` alone, it leaves the cookie
            // host-only (6265bis §5.6.3, §5.7).
            let text = text.strip_prefix('.').unwrap_or(text);
            domain = (!text.is_empty()).then_some(text);
            domain_named = true;
        } else if key.eq_ignore_ascii_case("path") {
            path = Some(text);
        } else if key.eq_ignore_ascii_case("secure") {
            secure = true;
        } else if key.eq_ignore_ascii_case("httponly") {
            http_only = true;
        } else if key.eq_ignore_ascii_case("samesite") {
            same_site = if text.eq_ignore_ascii_case("strict") {
                SameSite::Strict
            } else if text.eq_ignore_ascii_case("lax") {
                SameSite::Lax
            } else if text.eq_ignore_ascii_case("none") {
                SameSite::None
            } else {
                SameSite::Default
            };
        }
    }
    // Max-Age wins over Expires; either reaches no further than
    // `MAX_AGE`, and one past is the epoch, expired.
    let latest = now.saturating_add(MAX_AGE);
    let expires = match max_age {
        Some(None) => Some(0),
        Some(Some(age)) => Some(now.saturating_add(age.min(MAX_AGE))),
        None => expires.map(|at: i64| u64::try_from(at).map_or(0, |at| at.min(latest))),
    };
    let host = url.host;
    // A domain the host is not within ignores the cookie; one it is
    // within is clamped to the host, which keeps it host-only.
    if domain.is_some_and(|domain| !domain_match(host, domain)) {
        return None;
    }
    let path_named = path;
    let path = match path {
        Some(path) if path.starts_with('/') => path,
        _ => default_path(url.path),
    };
    // A host or a default path past an attribute's bound ignores the
    // cookie, which keeps its text within `MAX_TEXT`.
    if host.len() > MAX_ATTRIBUTE || path.len() > MAX_ATTRIBUTE {
        return None;
    }
    if secure && !url.https {
        return None;
    }
    // SameSite=None is kept only Secure, as browsers keep it.
    if same_site == SameSite::None && !secure {
        return None;
    }
    let prefixed = |prefix: &str, text: &str| {
        text.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    // Nameless, a value may not pose as a prefixed name.
    if name.is_empty() && (prefixed("__secure-", value) || prefixed("__host-", value)) {
        return None;
    }
    if prefixed("__secure-", name) && !secure {
        return None;
    }
    // `__Host-` asks a `Path=/` written and no `Domain`, an empty one
    // neither.
    if prefixed("__host-", name) && (!secure || domain_named || path_named != Some("/")) {
        return None;
    }
    Some(Parsed {
        name,
        value,
        path,
        expires,
        secure,
        http_only,
        same_site,
    })
}

/// `text` without the spaces and tabs about it.
fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

/// A `Max-Age` value: its seconds, or `Some(None)` for zero or less, the
/// cookie expired; none when it is not one, the attribute ignored.
fn max_age_of(text: &str) -> Option<Option<u64>> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds = digits.bytes().fold(0u64, |seconds, byte| {
        seconds
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'))
    });
    Some((!negative && seconds > 0).then_some(seconds))
}

/// A cookie date (6265bis §5.1.1), in seconds since the epoch: its
/// tokens read in turn as the time, the day of the month, the month and
/// the year, each taken once, a year of two digits read as 1970 to
/// 2069. None when one is missing, out of its range, or the date does
/// not exist.
pub(crate) fn cookie_date(text: &str) -> Option<i64> {
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    let tokens = text.split(delimiter).filter(|token| !token.is_empty());
    for token in tokens {
        if time.is_none() {
            if let Some(found) = hms(token) {
                time = Some(found);
                continue;
            }
        }
        if day.is_none() {
            if let Some(found) = leading(token, 1, 2) {
                day = Some(found);
                continue;
            }
        }
        if month.is_none() {
            if let Some(found) = month_of(token) {
                month = Some(found);
                continue;
            }
        }
        if year.is_none() {
            if let Some(found) = leading(token, 2, 4) {
                year = Some(found);
            }
        }
    }
    let ((hour, minute, second), day, month, year) = (time?, day?, month?, year?);
    let year = match year {
        70..=99 => year + 1900,
        0..=69 => year + 2000,
        _ => year,
    };
    if !(1..=31).contains(&day) || year < 1601 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let civil = td_civil::Civil::new(
        i32::try_from(year).ok()?,
        month,
        u8::try_from(day).ok()?,
        u8::try_from(hour).ok()?,
        u8::try_from(minute).ok()?,
        u8::try_from(second).ok()?,
    );
    td_civil::civil_to_unix_utc(&civil)
}

/// Whether `c` separates a cookie date's tokens.
fn delimiter(c: char) -> bool {
    matches!(c, '\t' | ' '..='/' | ';'..='@' | '['..='`' | '{'..='~')
}

/// The number `token` begins with, of `least` to `most` digits.
fn leading(token: &str, least: usize, most: usize) -> Option<u32> {
    let count = token.bytes().take_while(u8::is_ascii_digit).count();
    if !(least..=most).contains(&count) {
        return None;
    }
    token.get(..count)?.parse().ok()
}

/// The hours, minutes and seconds `token` begins with: three fields of
/// one or two digits, apart by colons, then nothing or not a digit.
fn hms(token: &str) -> Option<(u32, u32, u32)> {
    let field = |text: &str| -> Option<(u32, usize)> {
        let count = text.bytes().take_while(u8::is_ascii_digit).count();
        (1..=2)
            .contains(&count)
            .then(|| text.get(..count)?.parse().ok().map(|value| (value, count)))?
    };
    let (hour, at) = field(token)?;
    let rest = token.get(at..)?.strip_prefix(':')?;
    let (minute, at) = field(rest)?;
    let rest = rest.get(at..)?.strip_prefix(':')?;
    let (second, _) = field(rest)?;
    Some((hour, minute, second))
}

/// The month `token` begins with, by its first three letters in any case.
fn month_of(token: &str) -> Option<u8> {
    let start = token.get(..3)?;
    let at = MONTHS
        .iter()
        .position(|month| month.eq_ignore_ascii_case(start))?;
    u8::try_from(at).ok()?.checked_add(1)
}

/// Whether `host` is within `domain` (6265bis §5.1.3): the same, in any
/// case, or a name ending in `.` and it; an address only the same.
fn domain_match(host: &str, domain: &str) -> bool {
    if host.eq_ignore_ascii_case(domain) {
        return true;
    }
    let address = host.starts_with('[') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let Some(dot) = host.len().checked_sub(domain.len().saturating_add(1)) else {
        return false;
    };
    !address
        && host.get(dot..dot.saturating_add(1)) == Some(".")
        && host
            .get(dot.saturating_add(1)..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(domain))
}

/// `url`'s path without its query.
fn request_path(url: &Url) -> &str {
    let path = url.path_and_query();
    path.split_once('?').map_or(path, |(path, _)| path)
}

/// The path a cookie with none takes (6265bis §5.1.4): the request's up
/// to its last `/`, or `/`.
fn default_path(path: &str) -> &str {
    match path.rfind('/') {
        Some(at) if at > 0 && path.starts_with('/') => path.get(..at).unwrap_or("/"),
        _ => "/",
    }
}

/// Whether a request's `path` is within a cookie's (6265bis §5.1.4).
fn path_match(path: &str, cookie: &str) -> bool {
    path == cookie
        || (path.starts_with(cookie)
            && (cookie.ends_with('/')
                || path
                    .get(cookie.len()..)
                    .is_some_and(|rest| rest.starts_with('/'))))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;

    /// 2020-01-01T00:00:00Z.
    const NOW: u64 = 1_577_836_800;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn jar() -> Jar {
        Jar::new(&Budget::new(TERM).unwrap()).unwrap()
    }

    /// The `cookie` header the jar builds for `at`, same-site, at `NOW`.
    fn sent(jar: &mut Jar, at: &str) -> String {
        sent_as(jar, at, Context::SameSite)
    }

    fn sent_as(jar: &mut Jar, at: &str, context: Context) -> String {
        let budget = Budget::new(64 << 10).unwrap();
        let mut out = BudgetString::new(&budget).unwrap();
        jar.header(&url(at), context, NOW, &mut out).unwrap();
        out.as_str().to_string()
    }

    fn set(jar: &mut Jar, at: &str, line: &str) -> Set {
        jar.store(&url(at), line, NOW).unwrap()
    }

    /// Every cookie the jar keeps, with what orders it, in one order.
    fn snapshot(jar: &Jar) -> Vec<String> {
        let mut all: Vec<String> = jar
            .cookies
            .iter()
            .map(|c| {
                let (name, value, secure) = (c.name(), c.value(), c.secure);
                let (created, accessed) = (c.created, c.accessed);
                format!(
                    "{} {} {name}={value} {secure} {created} {accessed}",
                    c.domain(),
                    c.path()
                )
            })
            .collect();
        all.sort_unstable();
        all
    }

    /// What a jar's budget is charged on its creation.
    fn places() -> usize {
        let probe = Budget::new(TERM).unwrap();
        let _jar = Jar::new(&probe).unwrap();
        probe.used()
    }

    fn expires(jar: &Jar, name: &str) -> Option<u64> {
        jar.cookies
            .iter()
            .find(|cookie| cookie.name() == name)
            .and_then(|cookie| cookie.expires)
    }

    /// 6265bis §3.1's examples, the `Domain` one clamped to its host.
    #[test]
    fn the_rfcs_examples() {
        let mut jar = jar();
        assert_eq!(
            set(&mut jar, "https://example.com/", "SID=31d4d96e407aad42"),
            Set::Kept
        );
        assert_eq!(
            sent(&mut jar, "https://example.com/"),
            "SID=31d4d96e407aad42"
        );

        let mut jar = self::jar();
        let line = "SID=31d4d96e407aad42; Path=/; Domain=example.com";
        assert_eq!(set(&mut jar, "https://example.com/", line), Set::Kept);
        assert_eq!(
            sent(&mut jar, "https://example.com/a"),
            "SID=31d4d96e407aad42"
        );
        // 6265bis sends it to a subdomain too; clamped, it is not.
        assert_eq!(sent(&mut jar, "https://www.example.com/"), "");

        let mut jar = self::jar();
        let at = "https://example.com/";
        set(
            &mut jar,
            at,
            "SID=31d4d96e407aad42; Path=/; Secure; HttpOnly",
        );
        set(&mut jar, at, "lang=en-US; Path=/; Domain=example.com");
        assert_eq!(sent(&mut jar, at), "SID=31d4d96e407aad42; lang=en-US");
        assert_eq!(sent(&mut jar, "http://example.com/"), "lang=en-US");

        // Set a month before it expires: from 2020, it would be capped.
        let mut jar = self::jar();
        let then = 1_620_000_000;
        let line = "lang=en-US; Expires=Wed, 09 Jun 2021 10:18:14 GMT";
        assert_eq!(jar.store(&url(at), line, then).unwrap(), Set::Kept);
        assert_eq!(expires(&jar, "lang"), Some(1_623_233_894));
        let line = "lang=; Expires=Sun, 06 Nov 1994 08:49:37 GMT";
        assert_eq!(jar.store(&url(at), line, then).unwrap(), Set::Expired);
        assert!(jar.cookies.is_empty());
    }

    /// Vectors transcribed from the http-state and WPT cookie suites:
    /// each line set from its URL, then the header the last URL gets.
    #[test]
    fn the_suites_vectors() {
        let cases: &[(&str, &[&str], &str, &str)] = &[
            // 0001, 0002: a plain cookie; an expired one.
            (
                "http://home.example.org/",
                &["foo=bar"],
                "http://home.example.org/",
                "foo=bar",
            ),
            (
                "http://home.example.org/",
                &["foo=bar; Expires=Fri, 07 Aug 2007 08:04:19 GMT"],
                "http://home.example.org/",
                "",
            ),
            // 0003, 0004: spaces about the name and value; attribute
            // names in any case.
            (
                "http://home.example.org/",
                &["  foo  =  bar  "],
                "http://home.example.org/",
                "foo=bar",
            ),
            (
                "http://home.example.org/cookie-parser",
                &["foo=bar; pAtH=/cookie-parser"],
                "http://home.example.org/cookie-parser-result",
                "",
            ),
            // name0004 and name0005: no `=` is a nameless value; `=bar`
            // a nameless one too.
            (
                "http://home.example.org/",
                &["foo"],
                "http://home.example.org/",
                "foo",
            ),
            (
                "http://home.example.org/",
                &["=bar"],
                "http://home.example.org/",
                "bar",
            ),
            // value0002: the value keeps what is within it.
            (
                "http://home.example.org/",
                &["foo=b a r"],
                "http://home.example.org/",
                "foo=b a r",
            ),
            // value0003: a semicolon ends the value.
            (
                "http://home.example.org/",
                &["foo=bar;baz"],
                "http://home.example.org/",
                "foo=bar",
            ),
            // attribute0001 and 0005: an unknown attribute is ignored;
            // `secure` over http ignores the cookie.
            (
                "http://home.example.org/",
                &["foo=bar; bar"],
                "http://home.example.org/",
                "foo=bar",
            ),
            (
                "http://home.example.org/",
                &["foo=bar; secure"],
                "http://home.example.org/",
                "",
            ),
            // ordering0001: longer paths first, then the earlier set.
            (
                "http://home.example.org/cookie-parser?ordering0001",
                &[
                    "key=val0;",
                    "key=val1; path=/cookie-parser-result",
                    "key=val2; path=/",
                    "key=val3; path=/bar",
                    "key=val4; domain=.example.org",
                    "key=val5; domain=.example.org; path=/cookie-parser-result/foo",
                ],
                "http://home.example.org/cookie-parser-result/foo/baz?ordering0001",
                // val5 and val4 kept host-only here; val0's default path
                // is `/`, as val2's, which replaced it; val4 replaced it
                // too, its path `/` as well.
                "key=val5; key=val1; key=val4",
            ),
            // path0006 and path0018: a path's boundary is a slash.
            (
                "http://home.example.org/cookie-parser",
                &["foo=bar; path=/cookie-parser-result/"],
                "http://home.example.org/cookie-parser-result",
                "",
            ),
            (
                "http://home.example.org/dir/",
                &["foo=bar; path=/dir"],
                "http://home.example.org/dirx",
                "",
            ),
            // max-age: zero and negative expire it, a non-number is
            // ignored, and it wins over Expires.
            (
                "http://home.example.org/",
                &["foo=bar", "foo=bar; max-age=0"],
                "http://home.example.org/",
                "",
            ),
            (
                "http://home.example.org/",
                &["foo=bar; max-age=-1"],
                "http://home.example.org/",
                "",
            ),
            (
                "http://home.example.org/",
                &["foo=bar; max-age=1x"],
                "http://home.example.org/",
                "foo=bar",
            ),
            (
                "http://home.example.org/",
                &["foo=bar; max-age=60; expires=Fri, 07 Aug 2007 08:04:19 GMT"],
                "http://home.example.org/",
                "foo=bar",
            ),
            // A control character ignores the line, a tab in the name or
            // value too; one about them is trimmed.
            (
                "http://home.example.org/",
                &["foo=b\u{1}ar"],
                "http://home.example.org/",
                "",
            ),
            (
                "http://home.example.org/",
                &["foo=a\tb", "f\too=bar", "foo=bar\t;\tpath=/"],
                "http://home.example.org/",
                "foo=bar",
            ),
        ];
        for (from, lines, to, want) in cases {
            let mut jar = jar();
            for line in *lines {
                jar.store(&url(from), line, NOW).unwrap();
            }
            assert_eq!(&sent(&mut jar, to), want, "{lines:?} from {from} to {to}");
        }
    }

    /// The cookie-date algorithm: the formats servers send, two-digit
    /// years, and dates out of range or that do not exist.
    #[test]
    fn cookie_dates() {
        let cases: &[(&str, Option<i64>)] = &[
            ("Wed, 09 Jun 2021 10:18:14 GMT", Some(1_623_233_894)),
            ("Wednesday, 09-Jun-21 10:18:14 GMT", Some(1_623_233_894)),
            ("Sun Nov  6 08:49:37 1994", Some(784_111_777)),
            ("Thu, 01-Jan-70 00:00:01 GMT", Some(1)),
            ("01 Jan 69 00:00:00", Some(3_124_224_000)),
            ("1 jAN 99 0:0:0", Some(915_148_800)),
            ("Mon, 01 Jan 1601 00:00:00 GMT", Some(-11_644_473_600)),
            ("Fri, 01 Jan 1600 00:00:00 GMT", None),
            ("Sat, 31 Feb 2020 00:00:00 GMT", None),
            ("Wed, 32 Jan 2020 00:00:00 GMT", None),
            ("Wed, 01 Jan 2020 24:00:00 GMT", None),
            ("Wed, 01 Jan 2020 23:60:00 GMT", None),
            ("Wed, 01 Jan 2020 GMT", None),
            ("Wed, 01 2020 10:00:00 GMT", None),
            ("Wed, 01 Jan 10:00:00 GMT", None),
            ("Wed, 01 Jan 2020 10:00:000 GMT", None),
            ("", None),
        ];
        for (text, want) in cases {
            assert_eq!(cookie_date(text), *want, "{text}");
        }
    }

    /// Max-Age wins over Expires, whichever comes first; neither reaches
    /// past 400 days, however far it names; an Expires before the epoch
    /// is expired.
    #[test]
    fn max_age_wins_and_both_are_capped() {
        let at = "https://example.com/";
        let mut jar = jar();
        let far = "Fri, 01 Jan 2100 00:00:00 GMT";
        set(&mut jar, at, &format!("a=1; Max-Age=60; Expires={far}"));
        set(&mut jar, at, &format!("b=1; Expires={far}; Max-Age=60"));
        set(&mut jar, at, &format!("c=1; Expires={far}"));
        set(&mut jar, at, "d=1; Max-Age=99999999999999999999999");
        set(&mut jar, at, "e=1");
        assert_eq!(expires(&jar, "a"), Some(NOW + 60));
        assert_eq!(expires(&jar, "b"), Some(NOW + 60));
        assert_eq!(expires(&jar, "c"), Some(NOW + MAX_AGE));
        assert_eq!(expires(&jar, "d"), Some(NOW + MAX_AGE));
        assert_eq!(expires(&jar, "e"), None);
        let line = "f=1; Expires=Mon, 01 Jan 1601 00:00:00 GMT";
        assert_eq!(set(&mut jar, at, line), Set::Expired);
        // Expired by the time a header is built.
        let mut later = BudgetString::new(&Budget::new(1 << 16).unwrap()).unwrap();
        jar.header(&url(at), Context::SameSite, NOW + 61, &mut later)
            .unwrap();
        assert_eq!(later.as_str(), "c=1; d=1; e=1");
    }

    /// `__Secure-` asks Secure; `__Host-` Secure, no Domain, an empty one
    /// neither, and `Path=/` written, a default `/` not enough; both in
    /// any case; and a nameless value may not take either.
    #[test]
    fn the_prefixes() {
        let https = "https://example.com/a/b";
        let cases: &[(&str, &str, Set)] = &[
            (https, "__Secure-a=1", Set::Ignored),
            (https, "__Secure-a=1; Secure", Set::Kept),
            (https, "__secure-b=1; Secure", Set::Kept),
            ("http://example.com/", "__Secure-a=1; Secure", Set::Ignored),
            (https, "__Host-a=1; Secure; Path=/", Set::Kept),
            (https, "__HOST-b=1; Secure; Path=/", Set::Kept),
            (https, "__Host-c=1; Secure", Set::Ignored),
            (https, "__Host-c=1; Secure; Path=/a", Set::Ignored),
            (https, "__Host-c=1; Path=/", Set::Ignored),
            (
                https,
                "__Host-c=1; Secure; Path=/; Domain=example.com",
                Set::Ignored,
            ),
            ("https://example.com/", "__Host-c=1; Secure", Set::Ignored),
            (
                "https://example.com/login",
                "__Host-c=1; Secure",
                Set::Ignored,
            ),
            (
                "https://example.com/login",
                "__Host-c=1; Secure; Path=relative",
                Set::Ignored,
            ),
            (
                "https://example.com/login",
                "__Host-c=1; Secure; Path=/",
                Set::Kept,
            ),
            (https, "__Host-c=1; Secure; Path=/; Domain=", Set::Ignored),
            (https, "__Host-c=1; Secure; Path=/; Domain=.", Set::Ignored),
            (https, "=__Secure-c; Secure", Set::Ignored),
            (https, "__host-x; Secure; Path=/", Set::Ignored),
        ];
        for (at, line, want) in cases {
            let mut jar = jar();
            assert_eq!(set(&mut jar, at, line), *want, "{line}");
        }
    }

    /// An `http` answer sets no Secure cookie and replaces none, an
    /// expired one aside, nor does an `http` request get one;
    /// SameSite=None is kept only Secure.
    #[test]
    fn http_and_secure() {
        let mut jar = jar();
        assert_eq!(
            set(&mut jar, "http://example.com/", "a=1; Secure"),
            Set::Ignored
        );
        assert_eq!(
            set(&mut jar, "https://example.com/", "a=1; Secure"),
            Set::Kept
        );
        assert_eq!(set(&mut jar, "http://example.com/", "a=2"), Set::Ignored);
        assert_eq!(
            set(&mut jar, "http://example.com/x/", "a=3; Path=/x"),
            Set::Ignored
        );
        assert_eq!(sent(&mut jar, "https://example.com/"), "a=1");
        assert_eq!(sent(&mut jar, "http://example.com/"), "");
        assert_eq!(set(&mut jar, "https://example.com/", "a=4"), Set::Kept);
        assert_eq!(sent(&mut jar, "http://example.com/"), "a=4");
        assert_eq!(
            set(&mut jar, "https://example.com/", "n=1; SameSite=None"),
            Set::Ignored
        );
        let line = "n=1; SameSite=None; Secure";
        assert_eq!(set(&mut jar, "https://example.com/", line), Set::Kept);
        // An expired Secure cookie leaves an `http` one be.
        let mut jar = self::jar();
        let line = "e=1; Secure; Max-Age=60";
        assert_eq!(set(&mut jar, "https://example.com/", line), Set::Kept);
        let later = jar.store(&url("http://example.com/"), "e=2", NOW + 100);
        assert_eq!(later.unwrap(), Set::Kept);
    }

    /// SameSite: a navigation another site led to gets no Strict cookie,
    /// and every other kind.
    #[test]
    fn same_site_on_a_cross_site_navigation() {
        let at = "https://example.com/";
        let mut jar = jar();
        set(&mut jar, at, "s=1; SameSite=Strict");
        set(&mut jar, at, "l=1; SameSite=Lax");
        set(&mut jar, at, "n=1; SameSite=None; Secure");
        set(&mut jar, at, "d=1; SameSite=Other");
        assert_eq!(sent(&mut jar, at), "s=1; l=1; n=1; d=1");
        let cross = sent_as(&mut jar, at, Context::CrossSiteNavigation);
        assert_eq!(cross, "l=1; n=1; d=1");
        // A form POSTed cross-site: the `None` one alone.
        let post = sent_as(&mut jar, at, Context::CrossSitePost);
        assert_eq!(post, "n=1");
    }

    /// A `Domain` the host is within is clamped to the host: a suffix's,
    /// `co.uk` or `github.io`, reaches none of its other names; one the
    /// host is not within ignores the cookie; the last wins, and an empty
    /// one leaves the cookie host-only.
    #[test]
    fn the_domain_is_clamped_to_the_host() {
        let mut jar = jar();
        let home = "https://www.example.co.uk/";
        assert_eq!(set(&mut jar, home, "a=1; Domain=co.uk"), Set::Kept);
        assert_eq!(set(&mut jar, home, "b=1; Domain=.EXAMPLE.co.uk"), Set::Kept);
        assert_eq!(sent(&mut jar, home), "a=1; b=1");
        assert_eq!(sent(&mut jar, "https://other.co.uk/"), "");
        assert_eq!(sent(&mut jar, "https://example.co.uk/"), "");
        assert_eq!(sent(&mut jar, "https://x.www.example.co.uk/"), "");
        let user = "https://someone.github.io/";
        assert_eq!(set(&mut jar, user, "c=1; Domain=github.io"), Set::Kept);
        assert_eq!(sent(&mut jar, "https://another.github.io/"), "");
        assert_eq!(sent(&mut jar, user), "c=1");
        assert_eq!(
            set(&mut jar, home, "d=1; Domain=evil.example"),
            Set::Ignored
        );
        assert_eq!(
            set(&mut jar, home, "d=1; Domain=ww.example.co.uk"),
            Set::Ignored
        );
        // The last Domain wins; an empty one, or `.` alone, leaves the
        // cookie host-only.
        let at = "https://example.com/";
        let line = "f=1; Domain=other.example; Domain=";
        assert_eq!(set(&mut jar, at, line), Set::Kept);
        assert_eq!(set(&mut jar, at, "g=1; Domain=."), Set::Kept);
        let line = "h=1; Domain=; Domain=other.example";
        assert_eq!(set(&mut jar, at, line), Set::Ignored);
        assert_eq!(sent(&mut jar, at), "f=1; g=1");
        let address = "http://192.0.2.1/";
        assert_eq!(set(&mut jar, address, "e=1; Domain=0.2.1"), Set::Ignored);
        assert_eq!(set(&mut jar, address, "e=1; Domain=192.0.2.1"), Set::Kept);
        assert_eq!(sent(&mut jar, address), "e=1");
    }

    /// A cookie with no path takes the request's up to its last slash;
    /// one is sent to its path and those below it, not to a name that
    /// only begins as it does; a default path past an attribute's bound
    /// ignores the cookie.
    #[test]
    fn path_default_and_matching() {
        let mut jar = jar();
        set(&mut jar, "https://example.com/a/b/c?q=/x/y", "p=1");
        set(&mut jar, "https://example.com/x", "q=1");
        set(&mut jar, "https://example.com/", "r=1; Path=relative");
        let paths: Vec<&str> = jar.cookies.iter().map(Cookie::path).collect();
        assert_eq!(paths, ["/a/b", "/", "/"]);
        assert_eq!(sent(&mut jar, "https://example.com/a/b"), "p=1; q=1; r=1");
        assert_eq!(sent(&mut jar, "https://example.com/a/b/"), "p=1; q=1; r=1");
        assert_eq!(
            sent(&mut jar, "https://example.com/a/b/c/d"),
            "p=1; q=1; r=1"
        );
        assert_eq!(sent(&mut jar, "https://example.com/a/bc"), "q=1; r=1");
        assert_eq!(sent(&mut jar, "https://example.com/a"), "q=1; r=1");
        set(&mut jar, "https://example.com/", "s=1; Path=/d/");
        assert_eq!(sent(&mut jar, "https://example.com/d"), "q=1; r=1");
        assert_eq!(sent(&mut jar, "https://example.com/d/e"), "s=1; q=1; r=1");
        // A default path past an attribute's bound ignores the cookie.
        let long = format!("https://example.com/{}/x", "p".repeat(MAX_ATTRIBUTE));
        assert_eq!(set(&mut jar, &long, "t=1"), Set::Ignored);
        assert_eq!(set(&mut jar, &long, "t=1; Path=/"), Set::Kept);
    }

    /// The header lists longer paths first, then the earlier created,
    /// one set again keeping its place; a cookie that would take it past
    /// `MAX_HEADER` is left out and a shorter after it sent.
    #[test]
    fn header_order_and_its_cap() {
        let at = "https://example.com/a/b";
        let mut jar = jar();
        set(&mut jar, at, "first=1; Path=/");
        set(&mut jar, at, "second=1; Path=/");
        set(&mut jar, at, "deep=1; Path=/a/b");
        set(&mut jar, at, "first=2; Path=/");
        assert_eq!(sent(&mut jar, at), "deep=1; first=2; second=1");

        let mut jar = self::jar();
        let mut expected = String::new();
        // Leave room only for "; tail=1". The next large cookie must
        // be skipped whole, and the short one must still be sent.
        for i in 0..12 {
            let name = format!("pair{i}=");
            let extra = if i == 11 { "; tail=1".len() } else { 0 };
            let delimiter = if i == 0 { "" } else { "; " };
            let value = "v".repeat(MAX_HEADER / 12 - name.len() - delimiter.len() - extra);
            let pair = format!("{name}{value}");
            assert_eq!(set(&mut jar, at, &pair), Set::Kept);
            expected.push_str(delimiter);
            expected.push_str(&pair);
        }
        assert_eq!(set(&mut jar, at, "over=12"), Set::Kept);
        assert_eq!(set(&mut jar, at, "tail=1"), Set::Kept);
        expected.push_str("; tail=1");
        assert_eq!(expected.len(), MAX_HEADER);
        assert_eq!(sent(&mut jar, at), expected);
        assert_eq!(
            set(&mut jar, at, &format!("c={}", "v".repeat(MAX_NAME_VALUE))),
            Set::Ignored
        );
        let attribute = format!("d=1; Path=/{}", "p".repeat(MAX_ATTRIBUTE));
        assert_eq!(set(&mut jar, at, &attribute), Set::Kept);
        assert_eq!(
            jar.cookies.iter().find(|c| c.name() == "d").unwrap().path(),
            "/a"
        );
    }

    /// Past `MAX_PER_SITE`, the site's least recently used goes, a
    /// non-Secure one before any Secure, an expired one first; past
    /// `MAX_COOKIES`, the jar's, by the same order.
    #[test]
    fn eviction_at_each_bound() {
        let mut jar = jar();
        let at = "https://example.com/";
        set(&mut jar, at, "c0=1");
        set(&mut jar, at, "c1=1");
        for n in 2..MAX_PER_SITE {
            set(&mut jar, at, &format!("c{n}=1; Secure"));
        }
        set(&mut jar, "https://other.example/", "other=1");
        // Set again, c0 is used later than c1.
        set(&mut jar, at, "c0=2");
        assert_eq!(set(&mut jar, at, "new=1"), Set::Kept);
        let names: Vec<&str> = jar.cookies.iter().map(Cookie::name).collect();
        assert_eq!(names.len(), MAX_PER_SITE + 1);
        assert!(!names.contains(&"c1") && names.contains(&"c0"));
        assert!(names.contains(&"new") && names.contains(&"c2"));
        assert!(names.contains(&"other"));
        assert_eq!(set(&mut jar, at, "newer=1"), Set::Kept);
        let names: Vec<&str> = jar.cookies.iter().map(Cookie::name).collect();
        assert!(!names.contains(&"c0") && names.contains(&"c2"));
        assert!(names.contains(&"new") && names.contains(&"newer"));
        // An expired one goes before any.
        jar.cookies
            .iter_mut()
            .find(|cookie| cookie.name() == "c30")
            .unwrap()
            .expires = Some(NOW);
        assert_eq!(set(&mut jar, at, "newest=1"), Set::Kept);
        let names: Vec<&str> = jar.cookies.iter().map(Cookie::name).collect();
        assert!(!names.contains(&"c30") && names.contains(&"c2"));
        assert!(names.contains(&"new") && names.contains(&"newer"));

        // The jar's least recently used non-Secure: s1's first, s0's
        // being Secure.
        let mut jar = self::jar();
        for n in 0..MAX_COOKIES {
            let site = n / MAX_PER_SITE;
            let secure = if site == 0 { "; Secure" } else { "" };
            let line = format!("c{}=1{secure}", n % MAX_PER_SITE);
            set(&mut jar, &format!("https://s{site}.example/"), &line);
        }
        assert_eq!(jar.cookies.len(), MAX_COOKIES);
        set(&mut jar, "https://last.example/", "last=1");
        assert_eq!(jar.cookies.len(), MAX_COOKIES);
        let kept = |site: &str| {
            jar.cookies
                .iter()
                .any(|cookie| cookie.domain() == site && cookie.name() == "c0")
        };
        assert!(kept("s0.example") && !kept("s1.example"));
        assert_eq!(sent(&mut jar, "https://last.example/"), "last=1");
    }

    /// An `http` answer evicts no Secure cookie: fifty from it, then one
    /// of a Secure cookie's name, plant nothing in its place; at a site
    /// full of Secure cookies, one from it is itself the one removed.
    #[test]
    fn an_http_answer_evicts_no_secure_cookie() {
        let (https, http) = ("https://example.com/", "http://example.com/");
        let mut jar = jar();
        set(&mut jar, https, "sid=secret; Secure");
        set(&mut jar, https, "__Host-id=secret; Secure; Path=/");
        for n in 0..MAX_PER_SITE {
            set(&mut jar, http, &format!("junk{n}=1"));
        }
        assert_eq!(set(&mut jar, http, "sid=planted"), Set::Ignored);
        let header = sent(&mut jar, https);
        assert!(header.contains("sid=secret"), "{header}");
        assert!(header.contains("__Host-id=secret"), "{header}");
        assert!(!header.contains("planted"), "{header}");

        let mut jar = self::jar();
        for n in 0..MAX_PER_SITE {
            set(&mut jar, https, &format!("s{n}=1; Secure"));
        }
        assert_eq!(set(&mut jar, http, "junk=1"), Set::Ignored);
        assert_eq!(jar.cookies.len(), MAX_PER_SITE);
        assert!(jar.cookies.iter().all(|cookie| cookie.secure));
    }

    /// A host at its `MAX_PER_SITE` makes room from its own cookies, never
    /// another site's; and answers filling the term evict non-Secure
    /// cookies before a Secure one of any site.
    #[test]
    fn the_sites_bound_before_the_jars() {
        let attacker = "https://s0.attacker.example/";
        let banks: Vec<String> = (0..20)
            .map(|n| format!("https://bank{n:02}.example/"))
            .collect();
        let count = |jar: &Jar, host: &str| {
            jar.cookies
                .iter()
                .filter(|cookie| cookie.domain().starts_with(host))
                .count()
        };
        let mut jar = jar();
        for at in &banks {
            assert_eq!(set(&mut jar, at, "sid=1"), Set::Kept);
        }
        for n in 0..MAX_PER_SITE + 10 {
            assert_eq!(set(&mut jar, attacker, &format!("c{n}=v")), Set::Kept);
            assert_eq!(count(&jar, "bank"), 20, "{n}");
        }
        assert_eq!(count(&jar, "s0.attacker.example"), MAX_PER_SITE);
        // The term full: the banks' Secure cookies stay.
        let budget = Budget::new(places() + (4 << 20)).unwrap();
        let mut jar = Jar::new(&budget).unwrap();
        for at in &banks {
            assert_eq!(set(&mut jar, at, "sid=1; Secure"), Set::Kept);
        }
        let value = "v".repeat(4000);
        for name in 0..8 {
            for n in 0..MAX_PER_SITE {
                let at = format!("https://attacker{name}.example/");
                assert_eq!(set(&mut jar, &at, &format!("c{n}={value}")), Set::Kept);
            }
            assert_eq!(count(&jar, "bank"), 20, "{name}");
        }
        assert!(
            count(&jar, "attacker") < 8 * MAX_PER_SITE,
            "the term is full"
        );
        assert!(budget.used() <= budget.limit());
    }

    /// A reservation refused leaves the jar as it was: the cookie it was
    /// for not kept, the one it would replace and the rest kept, though
    /// evicting would have made room.
    #[test]
    fn a_refusal_leaves_the_jar_as_it_was() {
        let at = "https://example.com/";
        let (old, new) = (
            format!("a={}", "v".repeat(3000)),
            format!("a={}", "x".repeat(3500)),
        );
        // The allocator refuses.
        let budget = Budget::with_reservation_limit(TERM, 3).unwrap();
        let mut jar = Jar::new(&budget).unwrap();
        assert_eq!(set(&mut jar, at, &old), Set::Kept);
        let was = snapshot(&jar);
        let refused = jar.store(&url(at), &new, NOW);
        assert_eq!(refused, Err(BudgetError::Allocation));
        assert_eq!(snapshot(&jar), was);
        // The budget is short too, by less than the one replaced.
        let budget = Budget::with_reservation_limit(TERM, 3).unwrap();
        let mut jar = Jar::new(&budget).unwrap();
        assert_eq!(set(&mut jar, at, &old), Set::Kept);
        let was = snapshot(&jar);
        let _held = budget
            .charge(budget.limit() - budget.used() - 1000)
            .unwrap();
        let refused = jar.store(&url(at), &new, NOW);
        assert_eq!(refused, Err(BudgetError::Limit));
        assert_eq!(snapshot(&jar), was);
        // The budget is short of the cookie with every other evicted.
        let budget = Budget::new(TERM).unwrap();
        let mut jar = Jar::new(&budget).unwrap();
        set(&mut jar, at, "a=1");
        set(&mut jar, at, "b=1");
        let was = snapshot(&jar);
        let _held = budget.charge(budget.limit() - budget.used() - 100).unwrap();
        let line = format!("a={}", "v".repeat(4000));
        let refused = jar.store(&url(at), &line, NOW);
        assert_eq!(refused, Err(BudgetError::Limit));
        assert_eq!(snapshot(&jar), was);
    }

    /// Past the jar's budget, its least recently used goes to make room.
    #[test]
    fn eviction_at_the_budget() {
        // Its table of cookies, and little text beside it.
        let budget =
            Budget::new((128 << 10) + MAX_COOKIES * std::mem::size_of::<Cookie>()).unwrap();
        let mut jar = Jar::new(&budget).unwrap();
        let value = "v".repeat(4000);
        for n in 0..40 {
            let at = format!("https://s{n}.example/");
            assert_eq!(set(&mut jar, &at, &format!("c={value}")), Set::Kept);
        }
        let kept = jar.cookies.len();
        assert!(kept < 40, "{kept}");
        assert_eq!(sent(&mut jar, "https://s0.example/"), "");
        assert!(sent(&mut jar, "https://s39.example/").starts_with("c=v"));
        assert!(budget.used() <= budget.limit());
    }

    /// A reservation refused at each step, by the allocator or the
    /// budget, is returned, never a panic, the jar as it was; and a header
    /// refused is left empty, no cookie marked used.
    #[test]
    fn refusal_under_a_stepped_reservation_limit() {
        let at = "https://example.com/";
        let big = format!("a={}", "v".repeat(3000));
        let steps: &[(&str, &str, bool)] = &[
            ("a", "a=1", false),
            ("b", "b=1", false),
            ("a", big.as_str(), true),
            ("a", "a=2", false),
        ];
        let (mut done, mut limited, mut refused) = (false, false, false);
        for attempts in 0..64 {
            for short in [false, true] {
                let Ok(budget) = Budget::with_reservation_limit(TERM, attempts) else {
                    continue;
                };
                let Ok(mut jar) = Jar::new(&budget) else {
                    continue;
                };
                let mut kept: Vec<(&str, &str)> = Vec::new();
                for &(name, line, squeezed) in steps {
                    // The budget's other holder leaves less room than the
                    // cookie, but more than the one it replaces.
                    let room = budget.limit() - budget.used();
                    let _held = (short && squeezed).then(|| budget.charge(room - 1000).unwrap());
                    let was = snapshot(&jar);
                    match jar.store(&url(at), line, NOW) {
                        Ok(set) => {
                            assert_eq!(set, Set::Kept);
                            kept.retain(|(had, _)| *had != name);
                            kept.push((name, line));
                        }
                        Err(error) => {
                            assert_eq!(snapshot(&jar), was, "{attempts} {line}");
                            limited |= error == BudgetError::Limit;
                            refused |= error == BudgetError::Allocation;
                        }
                    }
                }
                let mut names: Vec<(String, String)> = jar
                    .cookies
                    .iter()
                    .map(|cookie| (cookie.name().to_string(), cookie.value().to_string()))
                    .collect();
                let mut want: Vec<(String, String)> = kept
                    .iter()
                    .map(|(name, line)| {
                        (
                            name.to_string(),
                            line.split_once('=').unwrap().1.to_string(),
                        )
                    })
                    .collect();
                want.sort_unstable();
                names.sort_unstable();
                assert_eq!(names, want, "{attempts}");
                let outside = Budget::new(1 << 16).unwrap();
                let mut out = BudgetString::new(&outside).unwrap();
                jar.header(&url(at), Context::SameSite, NOW, &mut out)
                    .unwrap();
                done |= names.len() == 2;
            }
        }
        assert!(done && limited && refused);
        // A header refused leaves its string empty and marks no cookie
        // used, though it could hold the first.
        let mut jar = jar();
        let (a, b) = (
            format!("a={}", "v".repeat(1000)),
            format!("b={}", "v".repeat(4000)),
        );
        set(&mut jar, at, &a);
        set(&mut jar, at, &b);
        let mut header_refused = false;
        for attempts in 0..4 {
            let short = Budget::with_reservation_limit(1 << 16, attempts).unwrap();
            let mut out = BudgetString::new(&short).unwrap();
            let was = snapshot(&jar);
            match jar.header(&url(at), Context::SameSite, NOW, &mut out) {
                Ok(()) => assert_eq!(out.as_str(), format!("{a}; {b}")),
                Err(refused) => {
                    assert_eq!(refused, BudgetError::Allocation);
                    assert!(out.is_empty());
                    assert_eq!(snapshot(&jar), was, "{attempts}");
                    header_refused = true;
                }
            }
        }
        assert!(header_refused);
    }

    /// The shared jar keeps its spare past its own control block: a term
    /// with `MAX_TEXT` past the places alone, as `Jar::new` takes, is
    /// refused.
    #[test]
    fn the_shared_jar_keeps_its_spare() {
        let headers = Budget::new(HEADERS).unwrap();
        let tight = Budget::new(places() + MAX_TEXT).unwrap();
        assert!(Jar::new(&tight).is_ok());
        assert!(Cookies::shared(&tight, &headers).is_err());
        let room = Budget::new(TERM).unwrap();
        assert!(Cookies::shared(&room, &headers).is_ok());
    }

    /// Forgetting counts only the cookies live at its time: the expired
    /// go uncounted.
    #[test]
    fn forget_counts_only_the_live() {
        let mut jar = jar();
        set(&mut jar, "https://example.org/", "a=1; Max-Age=1");
        set(&mut jar, "https://example.org/", "b=2; Max-Age=10");
        set(&mut jar, "https://example.org/", "c=3");
        assert_eq!(jar.forget(NOW + 2), 2);
        assert!(jar.cookies.is_empty());
    }

    /// Forgetting empties the jar, gives its cookies' text back to its
    /// term and keeps its places, so cookies are kept again after; it
    /// says how many went. A poisoned jar is emptied too, and still sends
    /// nothing.
    #[test]
    fn forget_empties_the_jar_and_says_how_many() {
        let term = Budget::new(TERM).unwrap();
        let cookies = Cookies::shared(&term, &Budget::new(HEADERS).unwrap()).unwrap();
        let empty = term.used();
        let home = url("https://example.org/");
        let lines = [
            ("set-cookie".to_string(), "a=1".to_string()),
            ("set-cookie".to_string(), "b=2".to_string()),
        ];
        cookies.keep(&home, &lines);
        cookies.keep(&url("https://other.example/"), &lines);
        assert!(term.used() > empty);
        assert_eq!(cookies.forget().cookies, 4);
        assert_eq!(term.used(), empty, "their text given back, the places kept");
        assert_eq!(cookies.forget().cookies, 0);
        let mut out = cookies.header_buffer().unwrap();
        cookies.header(&home, Context::SameSite, &mut out);
        assert_eq!(out.as_str(), "");
        cookies.keep(&home, &lines);
        cookies.header(&home, Context::SameSite, &mut out);
        assert_eq!(out.as_str(), "a=1; b=2", "kept again after");
        let poisoned = std::panic::catch_unwind(|| {
            let _jar = cookies.jar.lock().unwrap();
            panic!("a fetch ended holding the jar");
        });
        assert!(poisoned.is_err());
        assert_eq!(cookies.forget().cookies, 2);
        assert!(cookies.jar.lock().is_err(), "still poisoned");
        assert_eq!(term.used(), empty, "its text given back");
        cookies.header(&home, Context::SameSite, &mut out);
        assert_eq!(out.as_str(), "");
    }

    /// A jar a fetch left by a panic, mid-store or mid-header, sends and
    /// keeps nothing more: what it holds may be half made.
    #[test]
    fn a_jar_left_by_a_panic_sends_and_keeps_nothing() {
        let cookies =
            Cookies::shared(&Budget::new(TERM).unwrap(), &Budget::new(HEADERS).unwrap()).unwrap();
        let headers = |line: &str| [("set-cookie".to_string(), line.to_string())];
        let home = url("https://example.org/");
        cookies.keep(&home, &headers("a=1"));
        let mut out = cookies.header_buffer().unwrap();
        cookies.header(&home, Context::SameSite, &mut out);
        assert_eq!(out.as_str(), "a=1");
        let poisoned = std::panic::catch_unwind(|| {
            let _jar = cookies.jar.lock().unwrap();
            panic!("a fetch ended holding the jar");
        });
        assert!(poisoned.is_err());
        cookies.keep(&home, &headers("b=2"));
        cookies.header(&home, Context::SameSite, &mut out);
        assert_eq!(out.as_str(), "");
        let Err(poisoned) = cookies.jar.lock() else {
            panic!("the jar is no longer poisoned");
        };
        assert_eq!(poisoned.into_inner().cookies.len(), 1, "b was not kept");
    }

    /// A profile in `dir`, shared as the window shares it.
    fn profile_in(dir: &td_fs::TempDir) -> BudgetShared<Profile> {
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        let opened = crate::profile::open_at(&file, &aside).unwrap();
        BudgetShared::new(&Budget::new(4096).unwrap(), opened.profile).unwrap()
    }

    /// A window's jar, given `dir`'s profile: how many cookies it kept.
    fn restored(dir: &td_fs::TempDir) -> (Shared, BudgetShared<Profile>, usize) {
        let cookies = Cookies::for_window(usize::MAX, usize::MAX).unwrap();
        let profile = profile_in(dir);
        let kept = cookies.restore(profile.try_clone().unwrap());
        (cookies, profile, kept)
    }

    fn lines(list: &[&str]) -> Vec<(String, String)> {
        list.iter()
            .map(|line| ("set-cookie".to_string(), line.to_string()))
            .collect()
    }

    fn sent_by(cookies: &Cookies, at: &str, context: Context) -> String {
        let mut out = cookies.header_buffer().unwrap();
        cookies.header(&url(at), context, &mut out);
        out.as_str().to_string()
    }

    /// The profile's cookie rows, as `name=value` in key order.
    fn rows(profile: &Profile) -> Vec<String> {
        let mut all = Vec::new();
        profile.each(&profile::COOKIES, |key, value| {
            let row = read_row(key, value).unwrap();
            all.push(format!("{}={}", row.name, row.value));
        });
        all
    }

    #[test]
    fn http_only_survives_reload_until_the_server_replaces_it() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let home = "https://example.org/";
        let protected = |cookies: &Cookies, name: &str| {
            cookies
                .jar
                .lock()
                .unwrap()
                .cookies
                .iter()
                .find(|c| c.name() == name)
                .unwrap()
                .http_only
        };
        {
            let (cookies, _, _) = restored(&dir);
            cookies.keep(
                &url(home),
                &lines(&[
                    "a=1; Max-Age=3600; Secure; HttpOnly; SameSite=None",
                    "b=2; Max-Age=3600; SameSite=Strict",
                    "c=3; hTtPoNlY=ignored",
                ]),
            );
            assert!(protected(&cookies, "a"));
            assert!(!protected(&cookies, "b"));
            assert!(protected(&cookies, "c"));
            assert_eq!(sent_by(&cookies, home, Context::SameSite), "a=1; b=2; c=3");
        }
        {
            let (cookies, _, count) = restored(&dir);
            assert_eq!(count, 2);
            assert!(protected(&cookies, "a"));
            assert!(!protected(&cookies, "b"));
            cookies.keep(
                &url(home),
                &lines(&["a=4; Max-Age=3600", "b=5; Max-Age=3600; HttpOnly"]),
            );
        }
        let (cookies, _, count) = restored(&dir);
        assert_eq!(count, 2);
        assert!(!protected(&cookies, "a"));
        assert!(protected(&cookies, "b"));
        assert_eq!(sent_by(&cookies, home, Context::SameSite), "a=4; b=5");
    }

    #[test]
    fn legacy_cookies_restore_as_http_only() {
        let key = b"\0\x0bexample.org\0\x01/a";
        let mut value = [0; 18];
        value[..8].copy_from_slice(&(now() + 3600).to_be_bytes());
        value[17] = b'1';
        for flags in 0..8 {
            value[16] = flags;
            assert!(legacy_flags(&value));
            let row = read_row(key, &value).unwrap();
            let mut jar = jar();
            assert!(jar.restore(&row, now(), 0));
            assert!(jar.cookies[0].http_only);
            let (secure, same_site) = (row.secure, row.same_site);
            value[16] |= NON_HTTP_ONLY;
            let ordinary = read_row(key, &value).unwrap();
            assert!(!ordinary.http_only);
            assert_eq!((ordinary.secure, ordinary.same_site), (secure, same_site));
        }
        assert!(!legacy_flags(&value[..16]));
        for flags in 8..=255 {
            value[16] = flags;
            assert!(!legacy_flags(&value));
            assert_eq!(read_row(key, &value).is_some(), flags < 16);
        }
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        std::fs::create_dir_all(dir.path().join("td-web")).unwrap();
        {
            let store = td_kv::Store::open(dir.path().join("td-web/profile.tdkv")).unwrap();
            let mut write = store.write();
            write.insert("meta", b"version", b"1");
            value[16] = 0;
            write.insert("cookies", key, &value);
            value[16] = NON_HTTP_ONLY;
            write.insert("cookies", b"\0\x0bexample.org\0\x01/b", &value);
            write.commit().unwrap();
        }
        let (cookies, profile, kept) = restored(&dir);
        assert_eq!(kept, 1);
        assert_eq!(rows(&profile), ["a=1"]);
        assert!(cookies.jar.lock().unwrap().cookies[0].http_only);
    }

    /// A cookie with an expiry outlives the run, its attributes and its
    /// order kept; a session cookie does not.
    #[test]
    fn persistent_cookies_outlive_the_run_and_session_ones_do_not() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, kept) = restored(&dir);
        assert_eq!(kept, 0);
        let home = "https://example.org/";
        cookies.keep(
            &url(home),
            &lines(&[
                "a=1; Max-Age=3600",
                "s=2",
                "__Host-x=3; Secure; Path=/; SameSite=Strict; Max-Age=3600",
            ]),
        );
        cookies.keep(
            &url("http://other.example/p/q"),
            &lines(&["o=4; Max-Age=60"]),
        );
        assert_eq!(rows(&profile), ["__Host-x=3", "a=1", "o=4"]);
        assert_eq!(
            sent_by(&cookies, home, Context::SameSite),
            "a=1; s=2; __Host-x=3"
        );
        drop((cookies, profile));
        let (cookies, profile, kept) = restored(&dir);
        assert_eq!(kept, 3);
        // A cookie set after the restart is created after those restored.
        cookies.keep(&url(home), &lines(&["b=5; Max-Age=60"]));
        assert_eq!(
            sent_by(&cookies, home, Context::SameSite),
            "a=1; __Host-x=3; b=5"
        );
        cookies.keep(&url(home), &lines(&["b=; Max-Age=0"]));
        assert_eq!(
            sent_by(&cookies, home, Context::SameSite),
            "a=1; __Host-x=3"
        );
        assert_eq!(sent_by(&cookies, home, Context::CrossSiteNavigation), "a=1");
        assert_eq!(
            sent_by(&cookies, "http://example.org/", Context::SameSite),
            "a=1"
        );
        assert_eq!(
            sent_by(&cookies, "http://other.example/p/r", Context::SameSite),
            "o=4"
        );
        assert_eq!(
            sent_by(&cookies, "http://other.example/", Context::SameSite),
            ""
        );
        assert_eq!(rows(&profile), ["__Host-x=3", "a=1", "o=4"]);
    }

    /// A cookie expired by its site, or replaced by a session cookie of
    /// its name, leaves the profile; one forgotten leaves it whole.
    #[test]
    fn the_profile_lets_go_what_the_jar_lets_go() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, _) = restored(&dir);
        let home = url("https://example.org/");
        cookies.keep(
            &home,
            &lines(&["a=1; Max-Age=60", "b=1; Max-Age=60", "c=1; Max-Age=60"]),
        );
        cookies.keep(&home, &lines(&["a=; Max-Age=0", "b=2"]));
        assert_eq!(rows(&profile), ["c=1"]);
        cookies.keep(&home, &lines(&["c=2; Max-Age=60"]));
        assert_eq!(rows(&profile), ["c=2"]);
        assert_eq!(cookies.forget().cookies, 2);
        assert!(rows(&profile).is_empty());
        drop((cookies, profile));
        assert_eq!(restored(&dir).2, 0);
    }

    /// A row expired since it was kept, or one td-web did not write, is
    /// not kept and is removed.
    #[test]
    fn expired_and_malformed_rows_are_not_restored() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        {
            let profile = profile_in(&dir);
            let mut writing = profile.of(&profile::COOKIES).0.writing();
            let key = b"\0\x0bexample.org\0\x01/x";
            writing.put(
                &profile::COOKIES,
                key,
                b"\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\x05\x06v",
            );
            writing.put(&profile::COOKIES, b"\0\x09short", b"\xff");
            let live = b"\xff\xff\xff\xff\xff\xff\xff\xff\0\0\0\0\0\0\0\x05\x06v";
            writing.put(&profile::COOKIES, b"\0\x0bexample.org\0\x01/y", live);
            writing.commit().unwrap();
        }
        let (cookies, profile, kept) = restored(&dir);
        assert_eq!(kept, 1);
        assert_eq!(rows(&profile), ["y=v"]);
        assert_eq!(
            sent_by(&cookies, "https://example.org/", Context::SameSite),
            "y=v"
        );
    }

    /// Past its bound in bytes the profile lets its oldest rows go, the
    /// newest kept; the jar keeps them all for the session.
    #[test]
    fn the_profile_keeps_its_newest_cookies_within_its_bound() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, _) = cramped(&dir);
        let value = "v".repeat(3900);
        let mut set = 0;
        for site in 0..5 {
            flood(&cookies, site, &value);
            set += MAX_PER_SITE;
        }
        let mut bytes = 0;
        let mut names = Vec::new();
        profile.each(&profile::COOKIES, |key, row| {
            bytes += 13 + "cookies".len() + key.len() + row.len();
            names.push(read_row(key, row).unwrap().name.to_string());
        });
        assert!(bytes <= profile::COOKIES.bytes, "{bytes}");
        assert!(names.len() < set, "{}", names.len());
        assert!(names.iter().any(|name| name == "c4x49"), "the newest kept");
        assert!(
            !names.iter().any(|name| name == "c0x0"),
            "the oldest let go"
        );
        let jar = cookies.jar.lock().unwrap();
        assert_eq!(jar.cookies.len(), set);
    }

    /// A name's hosts together keep a fifth of the jar, in number and in
    /// bytes, and evict their own past it: another site's stay, though not
    /// Secure and never sent again.
    #[test]
    fn a_names_hosts_evict_their_own() {
        for (value, most) in [
            (1, MAX_COOKIES / NAME_PART),
            (4000, TERM / NAME_PART / 4000),
        ] {
            let mut jar = jar();
            set(&mut jar, "https://bank.example/", "session=1");
            let value = "v".repeat(value);
            for host in 0..MAX_COOKIES / MAX_PER_SITE + 1 {
                let at = format!("http://h{host}.attacker.example/");
                for n in 0..MAX_PER_SITE {
                    assert_eq!(set(&mut jar, &at, &format!("c{n}={value}")), Set::Kept);
                }
            }
            let theirs = jar.cookies.len() - 1;
            assert!(
                theirs <= most && theirs > most - most / 20,
                "{theirs} of {most}"
            );
            assert_eq!(sent(&mut jar, "https://bank.example/"), "session=1");
        }
    }

    /// A full jar is restored whole at the next start, from its own file.
    #[test]
    fn as_many_as_the_jar_keeps_come_back() {
        // Past the count, and past the bytes long before it.
        for (value, sites) in [("value".to_string(), 34), ("v".repeat(3900), 12)] {
            let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
            let (cookies, profile, _) = restored(&dir);
            for site in 0..sites {
                flood(&cookies, site, &value);
            }
            assert!(!cookies.unkept_once());
            let held = cookies.jar.lock().unwrap().cookies.len();
            assert!(held < sites * MAX_PER_SITE, "{held} are all that fit");
            assert_eq!(rows(&profile).len(), held);
            drop((cookies, profile));
            assert_eq!(restored(&dir).2, held);
        }
    }

    /// Whether the profile's file holds `needle` anywhere, live or not.
    fn file_holds(dir: &td_fs::TempDir, needle: &[u8]) -> bool {
        let bytes = std::fs::read(dir.path().join("td-web/cookies.tdkv")).unwrap();
        bytes.windows(needle.len()).any(|window| window == needle)
    }

    /// Forgetting the cookies, and a site expiring one (a logout), take
    /// their values out of the file, not just out of the live rows.
    #[test]
    fn forgotten_and_expired_values_leave_the_file() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, _) = restored(&dir);
        let home = url("https://example.org/");
        cookies.keep(&home, &lines(&["session=s3cr3t-login; Max-Age=3600"]));
        cookies.keep(&home, &lines(&["keep=k33p; Max-Age=3600"]));
        assert!(file_holds(&dir, b"s3cr3t-login"));
        cookies.keep(&home, &lines(&["session=; Max-Age=0"]));
        assert!(!file_holds(&dir, b"s3cr3t-login"), "the logout's value");
        assert!(file_holds(&dir, b"k33p"));
        // The host's go from the open store; all of them make it old.
        let first = profile.forgettings().unwrap();
        assert_eq!(cookies.forget_host("example.net"), Forgetting::Done);
        assert_eq!(profile.forgettings(), Some(first));
        let forgot = cookies.forget();
        assert_eq!(
            forgot,
            Forgot {
                cookies: 1,
                profile: Forgetting::Done
            }
        );
        assert_eq!(profile.forgettings(), Some(first + 1));
        assert!(!file_holds(&dir, b"k33p"), "the forgotten value");
        assert!(rows(&profile).is_empty());
    }

    /// A logout rewrites the profile at most once an interval: a cookie
    /// set and expired in one answer is none, one sooner stays owed, and
    /// the first commit past the interval, or the next start, makes it.
    #[test]
    fn a_logout_rewrites_at_most_once_an_interval() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, _) = restored(&dir);
        let home = url("https://example.org/");
        // A value replaced stays in the log until a rewrite.
        cookies.keep(&home, &lines(&["a=0ld-value; Max-Age=60"]));
        cookies.keep(&home, &lines(&["a=s3cr3t-one; Max-Age=60"]));
        cookies.keep(&home, &lines(&["b=1; Max-Age=60", "b=; Max-Age=0"]));
        assert!(file_holds(&dir, b"0ld-value"), "no logout, no rewrite");
        cookies.keep(&home, &lines(&["a=; Max-Age=0"]));
        assert!(!file_holds(&dir, b"s3cr3t-one"), "the first logout's");
        assert!(!file_holds(&dir, b"0ld-value"));
        cookies.keep(&home, &lines(&["c=s3cr3t-two; Max-Age=60"]));
        cookies.keep(&home, &lines(&["c=; Max-Age=0"]));
        assert!(file_holds(&dir, b"s3cr3t-two"), "within the interval");
        profile.let_interval_pass();
        cookies.keep(&home, &lines(&["d=1; Max-Age=60"]));
        assert!(!file_holds(&dir, b"s3cr3t-two"), "the owed rewrite made");
        cookies.keep(&home, &lines(&["e=s3cr3t-three; Max-Age=60"]));
        cookies.keep(&home, &lines(&["e=; Max-Age=0"]));
        assert!(file_holds(&dir, b"s3cr3t-three"), "within the interval");
        drop(cookies);
        drop(profile);
        let (_, profile, kept) = restored(&dir);
        assert!(!file_holds(&dir, b"s3cr3t-three"), "made at the start");
        assert_eq!(kept, 1);
        assert_eq!(rows(&profile), ["d=1"]);
    }

    /// A row's SameSite survives the run, each as it was set.
    #[test]
    fn same_site_survives_the_run() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, _, _) = restored(&dir);
        let home = "https://example.org/";
        cookies.keep(
            &url(home),
            &lines(&[
                "strict=1; SameSite=Strict; Max-Age=60",
                "lax=1; SameSite=Lax; Max-Age=60",
                "none=1; SameSite=None; Secure; Max-Age=60",
                "default=1; Max-Age=60",
            ]),
        );
        drop(cookies);
        let (cookies, _, kept) = restored(&dir);
        assert_eq!(kept, 4);
        assert_eq!(
            sent_by(&cookies, home, Context::CrossSiteNavigation),
            "lax=1; none=1; default=1"
        );
        assert_eq!(sent_by(&cookies, home, Context::CrossSitePost), "none=1");
    }

    /// Past its bound the profile lets non-Secure rows go before any
    /// Secure one, however old: another site's flood does not take a
    /// login's Secure cookie.
    #[test]
    fn the_profile_lets_non_secure_rows_go_first() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, _) = cramped(&dir);
        cookies.keep(
            &url("https://bank.example/"),
            &lines(&["login=1; Secure; Max-Age=60"]),
        );
        let value = "v".repeat(3900);
        for site in 0..5 {
            flood(&cookies, site, &value);
        }
        assert!(rows(&profile).iter().any(|row| row == "login=1"));
    }

    /// `restored`, with the cookies' own file refused: the profile's keeps
    /// them, within the smaller share it has for them.
    fn cramped(dir: &td_fs::TempDir) -> (Shared, BudgetShared<Profile>, usize) {
        std::fs::create_dir_all(dir.path().join("td-web/cookies.tdkv")).unwrap();
        let restored = restored(dir);
        let (_, table) = restored.1.of(&profile::COOKIES);
        assert_eq!(table.bytes, profile::COOKIES.bytes);
        restored
    }

    /// `MAX_PER_SITE` cookies of `value` from site `site`, in one answer:
    /// one commit, not one a cookie.
    fn flood(cookies: &Cookies, site: usize, value: &str) {
        let at = url(&format!("https://s{site}.example/"));
        let set: Vec<String> = (0..MAX_PER_SITE)
            .map(|name| format!("c{site}x{name}={value}; Max-Age=60"))
            .collect();
        let set: Vec<&str> = set.iter().map(String::as_str).collect();
        cookies.keep(&at, &lines(&set));
    }

    /// A write the profile owes is made good at the next answer: rows
    /// the jar does not hold go, and those it holds are put again.
    #[test]
    fn an_owed_write_is_made_good_at_the_next_answer() {
        // The cookies in a store of their own, and in the profile's, whose
        // one writer the clear of older rows takes too: once, and not twice.
        for open in [restored, cramped] {
            let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
            let (cookies, profile, _) = open(&dir);
            let home = url("https://example.org/");
            cookies.keep(&home, &lines(&["kept=1; Max-Age=60"]));
            {
                let mut writing = profile.writing();
                writing.put(&profile::DATABASES, b"origin", b"stale");
                writing.commit().unwrap();
                let mut writing = profile.of(&profile::COOKIES).0.writing();
                writing.clear(&profile::COOKIES);
                let stale = b"\xff\xff\xff\xff\xff\xff\xff\xff\0\0\0\0\0\0\0\x05\x06v";
                writing.put(&profile::COOKIES, b"\0\x0bexample.org\0\x01/stale", stale);
                writing.commit().unwrap();
            }
            assert_eq!(rows(&profile), ["stale=v"]);
            cookies.owe();
            cookies.older_owed.store(true, SeqCst);
            let (done, ended) = std::sync::mpsc::channel();
            let jar = cookies.try_clone().unwrap();
            std::thread::spawn(move || {
                jar.keep(&home, &lines(&["other=2"]));
                done.send(())
            });
            let wait = std::time::Duration::from_secs(60);
            assert!(ended.recv_timeout(wait).is_ok(), "waits for itself");
            assert_eq!(rows(&profile), ["kept=1"]);
            assert!(!cookies.older_owed.load(SeqCst) && !cookies.owed.load(SeqCst));
            assert!(profile
                .writing()
                .get(&profile::DATABASES, b"origin")
                .is_none());
        }
    }

    /// Cookies forgotten in the profile's file alone do not return from
    /// their own, whichever td-web forgot them and wherever it stopped;
    /// those kept since do, and all of them where none was forgotten.
    #[test]
    fn forgotten_cookies_do_not_return_from_their_own_store() {
        type Act<'a> = &'a dyn Fn(&td_fs::TempDir, BudgetShared<Profile>);
        let raw = |dir: &td_fs::TempDir, act: &dyn Fn(&mut td_kv::WriteTxn<'_>)| {
            let store = td_kv::Store::open(dir.path().join("td-web/profile.tdkv")).unwrap();
            let mut write = store.write();
            act(&mut write);
            write.commit().unwrap();
        };
        let left = |forgotten: Act<'_>| {
            let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
            let home = url("https://example.org/");
            let (cookies, profile, _) = restored(&dir);
            cookies.keep(&home, &lines(&["old=1; Max-Age=600"]));
            drop(cookies);
            forgotten(&dir, profile);
            let (cookies, profile, kept) = restored(&dir);
            assert_eq!(kept, rows(&profile).len());
            cookies.keep(&home, &lines(&["new=1; Max-Age=600"]));
            drop((cookies, profile));
            let (_, profile, _) = restored(&dir);
            assert!(rows(&profile).contains(&"new=1".to_string()));
            let own = std::fs::read(dir.path().join("td-web/cookies.tdkv")).unwrap();
            assert_eq!(own.windows(3).any(|part| part == b"old"), kept > 0);
            kept
        };
        assert_eq!(left(&|_, _| {}), 1, "none was");
        let before_files: Act<'_> = &|dir, profile| {
            drop(profile);
            raw(dir, &|write| write.remove("indexed", b"filed"));
        };
        let before_this: Act<'_> = &|dir, profile| {
            let next = profile.forgettings().unwrap() + 1;
            drop(profile);
            raw(dir, &|write| {
                write.insert("meta", b"filed", &next.to_be_bytes());
                write.insert("indexed", b"filed", &next.to_be_bytes());
            });
        };
        let ran_out: Act<'_> = &|dir, profile| {
            before_this(dir, profile);
            let store = td_kv::Store::open(dir.path().join("td-web/cookies.tdkv")).unwrap();
            let read = store.read();
            let mut write = store.write();
            for (key, _) in read.table("cookies").unwrap().iter() {
                write.remove("cookies", key);
            }
            write.commit().unwrap();
        };
        let stopped: Act<'_> = &|_, profile| {
            assert_eq!(profile.forget_rows(None), Forgetting::Done);
        };
        let begun_anew: Act<'_> = &|dir, profile| {
            drop(profile);
            std::fs::remove_file(dir.path().join("td-web/profile.tdkv")).unwrap();
        };
        let unopened = |forget: &dyn Fn(&Cookies) -> Forgetting| {
            left(&|dir, profile| {
                drop(profile);
                let file = dir.path().join("td-web/cookies.tdkv");
                let away = dir.path().join("td-web/away");
                std::fs::rename(&file, &away).unwrap();
                let (cookies, _, _) = cramped(dir);
                assert_eq!(forget(&cookies), Forgetting::Later);
                drop(cookies);
                std::fs::remove_dir(&file).unwrap();
                std::fs::rename(&away, &file).unwrap();
            })
        };
        assert_eq!(left(before_files), 0, "a td-web before site files");
        assert_eq!(left(before_this), 0, "one before this store");
        assert_eq!(left(stopped), 0, "stopped between the two files");
        assert_eq!(left(ran_out), 0, "its bytes, the row gone before");
        assert_eq!(left(begun_anew), 0, "a new profile");
        assert_eq!(unopened(&|cookies| cookies.forget().profile), 0);
        assert_eq!(unopened(&|cookies| cookies.forget_host("example.org")), 0);
    }

    /// Their own store refusing to forget, the next answer clears it before
    /// it names it current.
    #[test]
    fn a_store_that_did_not_forget_does_at_the_next_answer() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let home = url("https://example.org/");
        let (cookies, profile, _) = restored(&dir);
        cookies.keep(&home, &lines(&["old=1; Max-Age=600"]));
        cookies.jar.lock().unwrap().clear();
        assert_eq!(profile.forget_rows(None), Forgetting::Done);
        assert!(!profile.attuned());
        cookies.keep(&home, &lines(&["new=1; Max-Age=600"]));
        assert!(profile.attuned());
        drop((cookies, profile));
        let (_, profile, _) = restored(&dir);
        assert_eq!(rows(&profile), ["new=1"]);
    }

    /// An owed write is made good with the jar's persistent cookies past
    /// the profile's share: rows it holds as they are stay the base's,
    /// so the commit can still let them go to fit, and a logout reaches
    /// the profile.
    #[test]
    fn an_owed_write_fits_with_the_jar_past_the_share() {
        let dir = td_fs::TempDir::new("td-web-cookies").unwrap();
        let (cookies, profile, _) = cramped(&dir);
        let value = "v".repeat(3900);
        for site in 0..5 {
            flood(&cookies, site, &value);
        }
        let bank = url("https://bank.example/");
        cookies.keep(&bank, &lines(&["session=1; Max-Age=60"]));
        assert!(rows(&profile).iter().any(|row| row == "session=1"));
        cookies.owe();
        cookies.keep(&bank, &lines(&["session=; Max-Age=0"]));
        assert!(
            !rows(&profile).iter().any(|row| row == "session=1"),
            "the logout reached the profile"
        );
        assert!(!cookies.unkept_once(), "no commit refused");
    }

    #[test]
    fn a_finished_script_write_is_retried_by_http_after_a_fit_refusal() {
        let dir = td_fs::TempDir::new("td-web-cookie-retry").unwrap();
        let (cookies, profile, _) = cramped(&dir);
        let home = url("https://example.org/");
        let scope = Scope {
            script: true,
            ..Scope::http(&home)
        };
        // As after a run of refused writes, more is owed than fits.
        {
            let value = "v".repeat(4050);
            let mut jar = cookies.jar.lock().unwrap();
            let now = now();
            for i in 0..4 {
                let site = url(&format!("https://s{i}.example/"));
                for j in 0..50 {
                    jar.store(&site, &format!("k{j}={value}; Max-Age=3600"), now)
                        .unwrap();
                }
            }
            jar.store_noting(scope, "task=1; Max-Age=3600", now, &mut |_| {})
                .unwrap();
        }
        cookies.owe();
        cookies.keep_lines(scope, std::iter::empty(), false, &|| false);
        assert!(cookies.unkept_once());
        let remove: Vec<_> = (0..50)
            .map(|j| ("set-cookie".into(), format!("k{j}=; Max-Age=0")))
            .collect();
        cookies.keep(&url("https://s0.example/"), &remove);
        assert!(!cookies.owed.load(SeqCst));
        assert!(rows(&profile).iter().any(|row| row == "task=1"));
    }
}
