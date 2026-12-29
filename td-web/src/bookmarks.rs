//! Bookmarks (DESIGN.md §6, "Bookmarks"): pages the person keeps, each
//! in a folder or none, in the profile's `bookmarks` table, bounded by
//! its share and never let go to make room; read and written as the
//! Netscape bookmarks file browsers import and export.

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};

use crate::address::MAX_URL;
use crate::profile::{self, Forgetting, Profile};

/// The most bytes of a folder's name kept; a longer one is cut at a
/// character.
pub const MAX_FOLDER: usize = 64;
/// The most bytes of a title kept; a longer one is cut at a character
/// and ends in `ELLIPSIS`.
pub const MAX_TITLE: usize = 256;
/// What ends a title cut to `MAX_TITLE`.
const ELLIPSIS: &str = "…";
/// The most bytes of a bookmarks file imported, read whole: some browsers
/// write each page's icon into it, several KiB a bookmark.
pub const MAX_IMPORT: usize = 32 << 20;
/// Said of a file past it.
pub const IMPORT_LARGE: &str =
    "not imported: the file is past 32 MiB; split it, or remove the icons in it";
/// The most folders within folders an import follows.
const MAX_DEPTH: usize = 16;
/// The farthest a character reference's `;` is from its `&`, as in
/// `&#1114111;`: no `;` is looked for past it.
const MAX_REFERENCE: usize = 10;

/// A bookmark as the table keeps it: its id is its key, eight bytes big
/// endian, the order it was added in.
pub struct Bookmark<'a> {
    pub id: u64,
    pub folder: &'a str,
    pub title: &'a str,
    pub url: &'a str,
}

/// Why a bookmark was not kept, or filed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The table is at its share's rows or bytes.
    Full,
    /// The profile, or memory, refused the write.
    Profile,
    /// Not an `http` or `https` URL within the browser's bound.
    Address,
}

/// What a full table is said to keep, and what makes room.
pub struct Bound(&'static profile::Table);

impl Bound {
    pub fn of(profile: &Profile) -> Self {
        Self(profile.of(&profile::BOOKMARKS).1)
    }
}

impl std::fmt::Display for Bound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (rows, kib) = (self.0.rows, self.0.bytes >> 10);
        let (size, unit) = match kib >> 10 {
            0 => (kib, "KiB"),
            mib => (mib, "MiB"),
        };
        write!(
            f,
            "{rows} bookmarks, or {size} {unit}, are kept; Ctrl+Alt+B removes some"
        )
    }
}

/// `text`'s longest prefix within `most` bytes that ends at a character.
pub fn cut(text: &str, most: usize) -> &str {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text.get(..end).unwrap_or_default()
}

/// A row's folder, title and URL; none when td-web did not write it.
fn read_value(value: &[u8]) -> Option<(&str, &str, &str)> {
    let folder_end = 1usize.checked_add(usize::from(*value.first()?))?;
    let folder = core::str::from_utf8(value.get(1..folder_end)?).ok()?;
    let title_at = folder_end.checked_add(2)?;
    let title_len = u16::from_be_bytes(value.get(folder_end..title_at)?.try_into().ok()?);
    let title_end = title_at.checked_add(usize::from(title_len))?;
    let title = core::str::from_utf8(value.get(title_at..title_end)?).ok()?;
    let url = core::str::from_utf8(value.get(title_end..)?).ok()?;
    (url.len() <= MAX_URL).then_some((folder, title, url))
}

/// The bookmark a row holds; none when td-web did not write it.
pub fn read<'a>(key: &[u8], value: &'a [u8]) -> Option<Bookmark<'a>> {
    let id = u64::from_be_bytes(key.try_into().ok()?);
    let (folder, title, url) = read_value(value)?;
    Some(Bookmark {
        id,
        folder,
        title,
        url,
    })
}

/// Whether `c` is a control character or one of Unicode's bidirectional
/// formatting characters, which no bookmark's text holds: shown on a
/// page or in the status row, either could disguise what it names.
fn control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// `text`, or nothing when it holds a control character (`control`).
fn plain(text: &str) -> &str {
    if text.chars().any(control) {
        ""
    } else {
        text
    }
}

/// `url` as a bookmark keeps it: an `http` or
/// `https` URL, read as td-url reads an address typed, kept as its
/// origin, path and query without a fragment, as `Ctrl+D` keeps the page
/// shown's, so one page is one string however it was written. Refuse
/// any other, or one holding a control character.
fn normal(url: &str, budget: &Budget) -> Result<BudgetString, Refusal> {
    let url = url.trim_matches(|c: char| c.is_ascii_whitespace());
    let web = ["https://", "http://"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if !web || url.chars().any(control) {
        return Err(Refusal::Address);
    }
    let parsed = crate::address::address(budget, url).map_err(|why| match why {
        td_url::AddressError::Storage => Refusal::Profile,
        _ => Refusal::Address,
    })?;
    let td_url::Reference::Fetch { url, .. } = &*parsed else {
        return Err(Refusal::Address);
    };
    crate::blocking::page_text(url, budget).map_err(|_| Refusal::Profile)
}

/// The folder a bookmark filed in `folder` is kept in: cut to its bound,
/// and none when it holds a control character.
pub fn kept_folder(folder: &str) -> &str {
    cut(plain(folder), MAX_FOLDER)
}

/// A row's value for `folder`, `title` and `url`, written into `out`:
/// the folder as `kept_folder` keeps it, the title cut to its bound with
/// `ELLIPSIS`, and a title holding a control character kept empty.
fn value(folder: &str, title: &str, url: &str, out: &mut BudgetVec<u8>) -> Result<(), BudgetError> {
    let folder = kept_folder(folder);
    let title = plain(title);
    let (title, more) = if title.len() > MAX_TITLE {
        (
            cut(title, MAX_TITLE.saturating_sub(ELLIPSIS.len())),
            ELLIPSIS,
        )
    } else {
        (title, "")
    };
    let title_len = u16::try_from(title.len() + more.len()).map_err(|_| BudgetError::Overflow)?;
    let folder_len = u8::try_from(folder.len()).map_err(|_| BudgetError::Overflow)?;
    out.clear();
    for part in [
        &[folder_len][..],
        folder.as_bytes(),
        &title_len.to_be_bytes(),
        title.as_bytes(),
        more.as_bytes(),
        url.as_bytes(),
    ] {
        out.try_extend_from_slice(part)?;
    }
    Ok(())
}

/// A URL's hash, by which an adding finds the URLs it must compare.
fn hash(url: &str) -> u64 {
    looked(url.len());
    url.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The places of an adding's table of URLs by hash: a power of two past
/// twice the rows the table holds with one adding, so a probe
/// ends soon at a free place.
fn slots(rows: usize) -> usize {
    rows.saturating_add(1).saturating_mul(2).next_power_of_two()
}
/// A free place.
const EMPTY: usize = usize::MAX;

/// Where a URL's hash leads in the table.
enum Place {
    /// The URL is there already.
    Found,
    /// Not there: the free place it would take.
    Free(usize),
    /// No place is free, which `slots` keeps from happening.
    Full,
}

/// The place in `slots` (each a hash and its URL's index, `EMPTY` for
/// none) of the URL hashed `sought`, `same` telling whether an index
/// names it: probed linearly from the hash.
fn place(slots: &[(u64, usize)], sought: u64, same: impl Fn(usize) -> bool) -> Place {
    let mask = slots.len().saturating_sub(1);
    let start = usize::try_from(sought & u64::try_from(mask).unwrap_or(0)).unwrap_or(0);
    let mut at = start;
    for _ in 0..slots.len() {
        looked(1);
        match slots.get(at) {
            Some(&(_, EMPTY)) => return Place::Free(at),
            Some(&(hashed, index)) if hashed == sought && same(index) => return Place::Found,
            _ => {}
        }
        at = at.wrapping_add(1) & mask;
    }
    Place::Full
}

/// The URL index `index` names: below `kept`'s length a row the table
/// kept, past it one an adding took (its value in `values`, ending at
/// its place in `ends`).
fn url_at<'a>(kept: &[&'a str], values: &'a [u8], ends: &[usize], index: usize) -> Option<&'a str> {
    let Some(taken) = index.checked_sub(kept.len()) else {
        return kept.get(index).copied();
    };
    let start = match taken.checked_sub(1) {
        Some(before) => *ends.get(before)?,
        None => 0,
    };
    let end = *ends.get(taken)?;
    values
        .get(start..end)
        .and_then(read_value)
        .map(|(_, _, url)| url)
}

/// The id of the bookmark of `url`, if one keeps it.
pub fn find(profile: &Profile, url: &str) -> Option<u64> {
    matching(profile, |kept| kept == url)
}

/// A menu lookup must distinguish an absent bookmark from a failed copy.
pub fn find_page(profile: &Profile, url: &td_url::Url) -> Option<u64> {
    matching(profile, |kept| {
        kept.strip_prefix(url.origin()) == Some(url.path_and_query())
    })
}

fn matching(profile: &Profile, matches: impl Fn(&str) -> bool) -> Option<u64> {
    let (profile, table) = profile.of(&profile::BOOKMARKS);
    profile.scan(table, |rows| {
        rows.filter_map(|(key, value)| read(key, value))
            .find(|bookmark| matches(bookmark.url))
            .map(|bookmark| bookmark.id)
    })
}

/// What adding bookmarks did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Added {
    pub added: usize,
    /// Those passed over: duplicates, invalid addresses or no room.
    pub passed: usize,
    /// Whether any row was refused for the table's share.
    pub full: bool,
}

/// Adds, in one write, each bookmark `give` hands its argument as
/// (folder, title, URL): one whose URL (`normal`) a bookmark keeps, or
/// the adding took already, is passed over, as is one that is no `http`
/// or `https` URL. A row past the table's share leaves the remaining
/// room for smaller rows. Each bookmark is made a row in `budget` first,
/// in one snapshot of the profile; the profile's writer is taken only to
/// put the rows, so fetches keeping cookies meanwhile wait on no parse.
/// Only the window's thread writes the table, so that snapshot is the
/// write's base.
pub fn add_all(
    profile: &Profile,
    budget: &Budget,
    give: impl FnOnce(&mut dyn FnMut(&str, &str, &str)),
) -> Result<Added, Refusal> {
    let memory = |_: BudgetError| Refusal::Profile;
    let (profile, table) = profile.of(&profile::BOOKMARKS);
    // The rows to add, back to back, and where each ends.
    let mut values: BudgetVec<u8> = td_alloc::BudgetVec::new(budget).map_err(memory)?;
    let mut ends: BudgetVec<usize> = td_alloc::BudgetVec::new(budget).map_err(memory)?;
    let mut done = Added {
        added: 0,
        passed: 0,
        full: false,
    };
    let mut spent = false;
    let next = profile.scan(table, |found| {
        // The URLs kept, and every URL's place by its hash.
        let mut kept: BudgetVec<&str> =
            td_alloc::BudgetVec::with_capacity(budget, table.rows).map_err(memory)?;
        let mut slots: BudgetVec<(u64, usize)> =
            td_alloc::BudgetVec::filled(budget, slots(table.rows), (0, EMPTY)).map_err(memory)?;
        let (mut rows, mut bytes, mut next) = (0usize, 0usize, 1u64);
        for (key, value) in found {
            rows = rows.saturating_add(1);
            bytes = bytes.saturating_add(profile::entry_bytes(table, key, value));
            let Some(bookmark) = read(key, value) else {
                continue;
            };
            next = next.max(bookmark.id.saturating_add(1));
            let sought = hash(bookmark.url);
            let at = place(&slots, sought, |index| {
                kept.get(index).is_some_and(|kept| *kept == bookmark.url)
            });
            if let Place::Free(at) = at {
                if kept.push_within_capacity(bookmark.url).is_ok() {
                    if let Some(slot) = slots.get_mut(at) {
                        *slot = (sought, kept.len().saturating_sub(1));
                    }
                }
            }
        }
        let mut buffer = BudgetVec::new(budget).map_err(memory)?;
        give(&mut |folder, title, url| {
            if spent {
                return;
            }
            if rows >= table.rows && done.full {
                done.passed = done.passed.saturating_add(1);
                return;
            }
            let address = match normal(url, budget) {
                Ok(address) => address,
                Err(Refusal::Address) => {
                    done.passed = done.passed.saturating_add(1);
                    return;
                }
                Err(_) => {
                    spent = true;
                    return;
                }
            };
            let url = address.as_str();
            let sought = hash(url);
            let at = place(&slots, sought, |index| {
                url_at(&kept, &values, &ends, index) == Some(url)
            });
            let Place::Free(at) = at else {
                // Kept already, or taken by this adding.
                done.passed = done.passed.saturating_add(1);
                return;
            };
            if value(folder, title, url, &mut buffer).is_err() {
                spent = true;
                return;
            }
            let row = buffer.as_slice();
            let cost = profile::entry_bytes(table, &next.to_be_bytes(), row);
            if rows >= table.rows || bytes.saturating_add(cost) > table.bytes {
                done.full = true;
                done.passed = done.passed.saturating_add(1);
                return;
            }
            // Memory that runs out says nothing of the table.
            if values.try_extend_from_slice(row).is_err()
                || ends.try_push(values.as_slice().len()).is_err()
            {
                spent = true;
                return;
            }
            if let Some(slot) = slots.get_mut(at) {
                *slot = (
                    sought,
                    kept.len().saturating_add(ends.len()).saturating_sub(1),
                );
            }
            rows = rows.saturating_add(1);
            bytes = bytes.saturating_add(cost);
            done.added = done.added.saturating_add(1);
        });
        if spent {
            return Err(Refusal::Profile);
        }
        Ok(next)
    })?;
    if done.added == 0 {
        return Ok(done);
    }
    let mut writing = profile.writing();
    let (mut start, mut id) = (0usize, next);
    for &end in ends.as_slice() {
        let row = values.as_slice().get(start..end).ok_or(Refusal::Profile)?;
        writing.put(table, &id.to_be_bytes(), row);
        start = end;
        id = id.saturating_add(1);
    }
    writing.commit().map_err(|_| Refusal::Profile)?;
    Ok(done)
}

/// Adds `url`, titled `title`, in no folder.
pub fn add(profile: &Profile, budget: &Budget, title: &str, url: &str) -> Result<(), Refusal> {
    normal(url, budget)?;
    match add_all(profile, budget, |put| put("", title, url))? {
        Added { added: 1, .. } => Ok(()),
        Added { full: true, .. } => Err(Refusal::Full),
        // Kept already, as a race with another add would leave it.
        _ => Ok(()),
    }
}

/// Removes bookmark `id`, td-kv's log rewritten so it leaves the file:
/// what the profile did.
pub fn remove(profile: &Profile, id: u64) -> Forgetting {
    let (profile, table) = profile.of(&profile::BOOKMARKS);
    let mut writing = profile.writing();
    writing.remove(table, &id.to_be_bytes());
    writing.commit_and_rewrite()
}

/// Puts bookmark `id` in `folder`, trimmed and cut to `MAX_FOLDER`; an
/// empty one is none. Refused, `Full`, past the table's share of bytes,
/// so no filing makes the profile one that does not open again.
pub fn file(profile: &Profile, id: u64, folder: &str, budget: &Budget) -> Result<(), Refusal> {
    let key = id.to_be_bytes();
    let (profile, table) = profile.of(&profile::BOOKMARKS);
    let mut writing = profile.writing();
    let mut buffer = BudgetVec::new(budget).map_err(|_| Refusal::Profile)?;
    let bookmark = writing
        .get(table, &key)
        .and_then(|row| read(&key, row))
        .ok_or(Refusal::Profile)?;
    value(folder.trim(), bookmark.title, bookmark.url, &mut buffer)
        .map_err(|_| Refusal::Profile)?;
    writing.put(table, &key, &buffer);
    if writing.usage(table).1 > table.bytes {
        return Err(Refusal::Full);
    }
    writing.commit().map_err(|_| Refusal::Profile)
}

/// The folder of bookmark `id`, copied into `budget`.
pub fn folder_of(profile: &Profile, id: u64, budget: &Budget) -> Option<BudgetString> {
    let key = id.to_be_bytes();
    let (profile, table) = profile.of(&profile::BOOKMARKS);
    profile.scan(table, |rows| {
        rows.filter(|(row, _)| *row == key.as_slice())
            .find_map(|(row, value)| read(row, value))
            .and_then(|bookmark| BudgetString::copy(budget, bookmark.folder).ok())
    })
}

/// Calls `visit` with each bookmark, by folder (none first, then by
/// name), then in the order added.
pub fn each_by_folder(
    profile: &Profile,
    budget: &Budget,
    mut visit: impl FnMut(&Bookmark<'_>),
) -> Result<(), BudgetError> {
    let (profile, table) = profile.of(&profile::BOOKMARKS);
    profile.scan(table, |rows| {
        let mut all: td_alloc::BudgetVec<Bookmark<'_>> = td_alloc::BudgetVec::new(budget)?;
        for (key, value) in rows {
            if let Some(bookmark) = read(key, value) {
                all.try_push(bookmark)?;
            }
        }
        all.sort_unstable_by(|a, b| a.folder.cmp(b.folder).then(a.id.cmp(&b.id)));
        for bookmark in all.iter() {
            visit(bookmark);
        }
        Ok(())
    })
}

/// `n` more steps of reading or adding: bytes looked at, URLs compared.
#[cfg(not(test))]
fn looked(_: usize) {}
#[cfg(test)]
use counted::looked;

/// What tests count, a thread's own.
#[cfg(test)]
mod counted {
    std::thread_local! {
        static LOOKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    pub fn looked(n: usize) {
        LOOKED.set(LOOKED.get() + n);
    }
    /// The steps since this was last asked.
    pub fn taken() -> usize {
        LOOKED.take()
    }
}

/// Where `text` has `sought` first: each search of a file is this one, so
/// that what it looks at is counted.
fn seek(text: &str, sought: char) -> Option<usize> {
    let at = text.find(sought);
    looked(at.map_or(text.len(), |at| at.saturating_add(1)));
    at
}

/// Pushes `piece` onto `out`, or as much of it as fits, cut at a
/// character: whether it all fit.
fn fit(out: &mut BudgetString, piece: &str) -> bool {
    let room = out.capacity().saturating_sub(out.len());
    let kept = cut(piece, room);
    let _ = out.push_str_within_capacity(kept);
    kept.len() == piece.len()
}

/// Decodes into `out`, cleared first and within its capacity, the
/// character references a bookmarks file writes: the five named ones
/// and numeric ones; another `&` is kept as it is. Whether it all fit:
/// what did not is left off at a character, never spliced, so `out` is
/// then a prefix of the whole. Linear in `text`: a reference's `;` is
/// looked for within `MAX_REFERENCE` bytes alone.
fn decoded(text: &str, out: &mut BudgetString) -> bool {
    out.clear();
    let mut rest = text;
    while let Some(at) = seek(rest, '&') {
        let (plain, from) = rest.split_at(at);
        if !fit(out, plain) {
            return false;
        }
        // A second '&' starts a different reference. Do not scan it twice.
        let end = from
            .as_bytes()
            .iter()
            .take(MAX_REFERENCE.saturating_add(1))
            .enumerate()
            .skip(1)
            .inspect(|_| looked(1))
            .find(|(_, byte)| matches!(byte, b'&' | b';'))
            .and_then(|(at, byte)| (*byte == b';').then_some(at));
        let decoded = match end.and_then(|end| from.get(1..end)) {
            Some("amp") => Some('&'),
            Some("lt") => Some('<'),
            Some("gt") => Some('>'),
            Some("quot") => Some('"'),
            Some("apos") => Some('\''),
            Some(number) => number.strip_prefix('#').and_then(|digits| {
                match digits.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => digits.parse().ok(),
                }
                .and_then(char::from_u32)
            }),
            None => None,
        };
        let (piece, next) = match (decoded, end) {
            (Some(c), Some(end)) => {
                let mut bytes = [0u8; 4];
                let whole = fit(out, c.encode_utf8(&mut bytes));
                (whole, end.saturating_add(1))
            }
            _ => (fit(out, "&"), 1),
        };
        if !piece {
            return false;
        }
        rest = from.get(next..).unwrap_or_default();
    }
    fit(out, rest)
}

/// The value of attribute `name` in `tag` (its text between `<` and
/// `>`), quoted or not, its name in either case.
fn attribute<'t>(tag: &'t str, name: &str) -> Option<&'t str> {
    let mut rest = tag;
    loop {
        let at = rest
            .as_bytes()
            .windows(name.len())
            .inspect(|_| looked(1))
            .position(|window| window.eq_ignore_ascii_case(name.as_bytes()))?;
        let spaced = rest
            .get(..at)
            .and_then(|before| before.chars().next_back())
            .is_some_and(char::is_whitespace);
        let after = rest.get(at.saturating_add(name.len())..)?;
        if let Some(value) = after.trim_start().strip_prefix('=').filter(|_| spaced) {
            let value = value.trim_start();
            return match value.chars().next() {
                Some(quote @ ('"' | '\'')) => {
                    let inner = value.get(1..)?;
                    seek(inner, quote).and_then(|end| inner.get(..end))
                }
                _ => value.split(char::is_whitespace).next(),
            };
        }
        rest = after;
    }
}

/// The bookmarks of `file`, a Netscape bookmarks file, as `found(folder,
/// title, url)` with each, read as browsers write it: `<H3>` names the
/// folder whose `<DL>` follows, `<A HREF>` is a bookmark of the list it
/// is in, `</DL>` ends a list. Folders within folders are named by their
/// path, ` / ` between, cut to `MAX_FOLDER`. At most `MAX_IMPORT` bytes
/// of it are read, and `MAX_DEPTH` lists deep; deeper ones are their
/// outer list's. A bookmark whose URL, decoded, is past the browser's
/// `MAX_URL` is passed over, never cut: how many were.
pub fn read_netscape(
    file: &str,
    budget: &Budget,
    mut found: impl FnMut(&str, &str, &str),
) -> Result<usize, BudgetError> {
    let mut path = td_alloc::BudgetString::with_capacity(budget, MAX_FOLDER)?;
    let mut name = td_alloc::BudgetString::with_capacity(budget, MAX_FOLDER * 4)?;
    let mut title = td_alloc::BudgetString::with_capacity(budget, MAX_TITLE * 4)?;
    let mut url = td_alloc::BudgetString::with_capacity(budget, file.len().min(MAX_URL))?;
    // The path's length for each list open.
    let mut lists = [0usize; MAX_DEPTH];
    let mut depth = 0usize;
    let mut beyond = 0usize;
    let mut passed = 0usize;
    let mut rest = cut(file, MAX_IMPORT);
    while let Some(open) = seek(rest, '<') {
        let after = rest.get(open.saturating_add(1)..).unwrap_or_default();
        let Some(close) = seek(after, '>') else {
            break;
        };
        let tag = after.get(..close).unwrap_or_default();
        let body = after.get(close.saturating_add(1)..).unwrap_or_default();
        let ends = seek(body, '<').unwrap_or(body.len());
        let text = body.get(..ends).unwrap_or_default().trim();
        let kind = tag.split(char::is_whitespace).next().unwrap_or_default();
        let list = depth
            .checked_sub(1)
            .and_then(|at| lists.get(at).copied())
            .unwrap_or(0);
        if kind.eq_ignore_ascii_case("h3") {
            // The name of the folder the next list is: a prefix of it
            // when it is long, cut below.
            path.truncate(list);
            decoded(text, &mut name);
            let separator = if path.is_empty() { "" } else { " / " };
            let room = MAX_FOLDER
                .saturating_sub(path.len())
                .saturating_sub(separator.len());
            let named = cut(plain(name.as_str()), room);
            if !named.is_empty() {
                let _ = path.push_str_within_capacity(separator);
                let _ = path.push_str_within_capacity(named);
            }
        } else if kind.eq_ignore_ascii_case("dl") {
            match lists.get_mut(depth) {
                Some(slot) => {
                    *slot = path.len();
                    depth = depth.saturating_add(1);
                }
                // Deeper than followed: its own end ends it.
                None => beyond = beyond.saturating_add(1),
            }
        } else if kind.eq_ignore_ascii_case("/dl") {
            if beyond > 0 {
                beyond = beyond.saturating_sub(1);
            } else {
                depth = depth.saturating_sub(1);
            }
        } else if kind.eq_ignore_ascii_case("a") {
            if let Some(href) = attribute(tag, "href") {
                // A title too long for its buffer is a prefix of it, which
                // `value` cuts with its ellipsis.
                decoded(text, &mut title);
                if decoded(href.trim(), &mut url) {
                    let folder = path.as_str().get(..list).unwrap_or_default();
                    found(folder, title.as_str(), url.as_str());
                } else {
                    passed = passed.saturating_add(1);
                }
            }
        }
        rest = body;
    }
    Ok(passed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    fn profile_in(dir: &TempDir) -> Profile {
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        profile::open_at(&file, &aside).unwrap().profile
    }

    fn listed(profile: &Profile) -> Vec<String> {
        let budget = Budget::new(4 << 20).unwrap();
        let mut all = Vec::new();
        each_by_folder(profile, &budget, |b| {
            all.push(format!("{}|{}|{}", b.folder, b.title, b.url))
        })
        .unwrap();
        all
    }

    fn long_address(label: &str) -> String {
        let prefix = format!("https://example.org/{label}?signed=&");
        format!(
            "{prefix}{}",
            "x".repeat(crate::address::MAX_URL - prefix.len())
        )
    }

    #[test]
    fn long_bookmark_is_kept_whole_and_round_trips_through_export() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        let url = long_address("exact");
        let past = format!("{url}y");
        let file = format!(
            "<A HREF='{past}'>past</A><A HREF='{}'>exact</A>",
            url.replace('&', "&amp;")
        );
        let mut long = 0;
        let done = add_all(&profile, &budget, |put| {
            long = read_netscape(&file, &budget, put).unwrap();
        })
        .unwrap();
        assert_eq!((done.added, done.passed, long), (1, 0, 1));
        assert_eq!(add(&profile, &budget, "past", &past), Err(Refusal::Address));
        assert!(find(&profile, &past).is_none());
        drop(profile);
        let profile = profile_in(&dir);
        assert!(find(&profile, &url).is_some());
        let html = crate::pages::netscape(&profile, &budget).unwrap().unwrap();
        let mut rows = 0;
        assert_eq!(
            read_netscape(html.as_str(), &budget, |_, title, kept| {
                assert_eq!(title, "exact");
                assert!(kept == url);
                rows += 1;
            })
            .unwrap(),
            0
        );
        assert_eq!(rows, 1);
    }

    #[test]
    fn long_bookmark_out_of_room_does_not_block_a_shorter_row() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        std::fs::create_dir_all(dir.path().join("td-web/bookmarks.tdkv")).unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        let short = "https://short.example/";
        let done = add_all(&profile, &budget, |put| {
            for name in ["first", "second", "third", "omitted"] {
                put("", name, &long_address(name));
            }
            put("", "short", short);
        })
        .unwrap();
        assert_eq!((done.added, done.passed, done.full), (4, 1, true));
        drop(profile);
        let profile = profile_in(&dir);
        assert!(find(&profile, &long_address("first")).is_some());
        assert!(find(&profile, &long_address("omitted")).is_none());
        assert!(find(&profile, short).is_some());
    }

    #[test]
    fn a_full_import_skips_an_unaffordable_tail() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        std::fs::create_dir_all(dir.path().join("td-web/bookmarks.tdkv")).unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(256 << 10).unwrap();
        let done = add_all(&profile, &budget, |put| {
            for n in 0..=profile::BOOKMARKS.rows {
                put("", "", &format!("https://example.org/{n}"));
            }
            let _rest = budget.charge(budget.limit() - budget.used()).unwrap();
            put("", "", &long_address("no_room"));
        })
        .unwrap();
        assert_eq!(
            (done.added, done.passed, done.full),
            (profile::BOOKMARKS.rows, 2, true)
        );
        assert!(find(&profile, "https://example.org/0").is_some());
    }

    #[test]
    fn long_bookmark_normalization_refusal_does_not_commit_a_partial_batch() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        std::fs::create_dir_all(dir.path().join("td-web/bookmarks.tdkv")).unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(64 << 10).unwrap();
        let used = budget.used();
        let result = add_all(&profile, &budget, |put| {
            put("", "short", "https://short.example/");
            put("", "long", &long_address("no_room"));
        });
        assert_eq!(result, Err(Refusal::Profile));
        assert_eq!(used, budget.used());
        assert!(listed(&profile).is_empty());
    }

    /// A bookmark is added once by its URL, filed, listed by folder,
    /// and removed out of the file.
    #[test]
    fn bookmarks_are_added_filed_listed_and_removed() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        add(&profile, &budget, "B", "https://b.example/").unwrap();
        add(&profile, &budget, "A", "https://a.example/").unwrap();
        add(&profile, &budget, "A again", "https://a.example/").unwrap();
        assert_eq!(
            add(&profile, &budget, "x", "file:///etc"),
            Err(Refusal::Address)
        );
        let a = find(&profile, "https://a.example/").unwrap();
        file(&profile, a, "  Reading ", &budget).unwrap();
        assert_eq!(folder_of(&profile, a, &budget).unwrap().as_str(), "Reading");
        assert_eq!(
            listed(&profile),
            ["|B|https://b.example/", "Reading|A|https://a.example/"]
        );
        assert_eq!(remove(&profile, a), Forgetting::Done);
        assert!(find(&profile, "https://a.example/").is_none());
        let bytes = std::fs::read(dir.path().join("td-web/bookmarks.tdkv")).unwrap();
        assert!(!bytes.windows(9).any(|w| w == b"a.example"));
    }

    /// Memory that runs out is not a table that is full, and adds nothing.
    #[test]
    fn an_adding_without_memory_is_refused_whole() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let title = "t".repeat(MAX_TITLE);
        let budget = Budget::new(4 << 20).unwrap();
        let refused = add_all(&profile, &budget, |put| {
            for n in 0..profile::OWN_BOOKMARKS.rows {
                put("", &title, &format!("https://example.org/{n}"));
            }
        });
        assert_eq!(refused, Err(Refusal::Profile));
        assert!(listed(&profile).is_empty());
    }

    /// The table's share ends an adding, nothing let go for it.
    #[test]
    fn a_full_table_lets_nothing_go() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(32 << 20).unwrap();
        let urls: Vec<String> = (0..profile::OWN_BOOKMARKS.rows + 3)
            .map(|n| format!("https://example.org/{n}"))
            .collect();
        let done = add_all(&profile, &budget, |put| {
            for url in &urls {
                put("", "t", url);
            }
        })
        .unwrap();
        assert_eq!(done.added, profile::OWN_BOOKMARKS.rows);
        assert!(done.full);
        assert_eq!(
            add(&profile, &budget, "t", "https://new.example/"),
            Err(Refusal::Full)
        );
        assert!(find(&profile, "https://example.org/0").is_some());
        // All of them are there again at the next start, and in the export.
        drop(profile);
        let profile = profile_in(&dir);
        let kept = profile.of(&profile::BOOKMARKS).0;
        assert_eq!(
            kept.scan(&profile::BOOKMARKS, |rows| rows.count()),
            profile::OWN_BOOKMARKS.rows
        );
        let budget = Budget::new(64 << 20).unwrap();
        let file = crate::pages::netscape(&profile, &budget).unwrap().unwrap();
        assert_eq!(
            file.as_str().matches("<DT><A ").count(),
            profile::OWN_BOOKMARKS.rows
        );
    }

    /// A Netscape file's folders, nested ones by their path, and its
    /// bookmarks with their references decoded.
    #[test]
    fn a_netscape_file_is_read_with_its_folders() {
        let budget = Budget::new(4096).unwrap();
        let mut decoded_url = BudgetString::with_capacity(&budget, 64).unwrap();
        assert!(decoded("&amp&amp;&#1114111;", &mut decoded_url));
        assert_eq!(decoded_url.as_str(), "&amp&\u{10ffff}");
        let file = "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<TITLE>Bookmarks</TITLE>\n\
            <H1>Bookmarks</H1>\n<DL><p>\n\
            <DT><A HREF=\"https://top.example/?a=1&amp;b=2\" ADD_DATE=\"1\">Top &lt;1&gt;</A>\n\
            <DT><H3 ADD_DATE=\"1\">News</H3>\n<DL><p>\n\
              <DT><A HREF='https://news.example/'>N&#233;ws</A>\n\
              <DT><H3>Local</H3>\n<DL><p>\n\
                <DT><a href=https://local.example/>Local</a>\n\
              </DL><p>\n\
              <DT><A HREF=\"https://after.example/\"></A>\n\
            </DL><p>\n\
            <DT><A HREF=\"https://last.example/\">Last</A>\n</DL>\n";
        let mut found = Vec::new();
        read_netscape(
            file,
            &Budget::new(4 << 20).unwrap(),
            |folder, title, url| found.push(format!("{folder}|{title}|{url}")),
        )
        .unwrap();
        assert_eq!(
            found,
            [
                "|Top <1>|https://top.example/?a=1&b=2",
                "News|Néws|https://news.example/",
                "News / Local|Local|https://local.example/",
                "News||https://after.example/",
                "|Last|https://last.example/",
            ]
        );
    }

    /// Lists deeper than followed end at their own ends: a bookmark
    /// after them is still its folder's.
    #[test]
    fn lists_past_the_depth_followed_end_at_their_own_ends() {
        let file = format!(
            "<DL><DT><H3>F</H3><DL>{}{}<DT><A HREF=\"https://deep.example/\">D</A></DL></DL>",
            "<DL>".repeat(MAX_DEPTH),
            "</DL>".repeat(MAX_DEPTH)
        );
        let mut found = Vec::new();
        read_netscape(&file, &Budget::new(4 << 20).unwrap(), |folder, _, url| {
            found.push(format!("{folder}|{url}"))
        })
        .unwrap();
        assert_eq!(found, ["F|https://deep.example/"]);
    }

    /// The steps that reading a file of some `size` bytes of `piece`
    /// between `before` and `after` takes, and the file's length.
    fn steps(
        profile: &Profile,
        size: usize,
        [before, piece, after]: [&str; 3],
    ) -> (usize, usize, Added, usize) {
        let budget = Budget::new(32 << 20).unwrap();
        let file = format!("{before}{}{after}", piece.repeat(size / piece.len()));
        counted::taken();
        // What the table's own rows take is no part of the file's.
        add_all(profile, &budget, |_| {}).unwrap();
        let own = counted::taken();
        let mut long = 0;
        let added = add_all(profile, &budget, |put| {
            long = read_netscape(&file, &budget, |folder, title, url| put(folder, title, url))
                .unwrap();
        })
        .unwrap();
        (counted::taken() - own, file.len(), added, long)
    }

    /// Whatever a file holds, each of its bytes is looked at a few times:
    /// no reference's `;` is looked for past `MAX_REFERENCE`, and a URL is
    /// found by its hash's place, not by comparing it with every row of a
    /// full table. Counted, for a small file and one 16 times as large: a
    /// clock would measure the machine.
    #[test]
    fn a_pathological_file_is_read_in_linear_time() {
        const MOST: usize = 5;
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(32 << 20).unwrap();
        // The one kept last: a search from the first would pass them all.
        let last = format!("https://k.example/{}", profile::OWN_BOOKMARKS.rows - 1);
        let kept = format!("<DT><A HREF=\"{last}\">d</A>");
        counted::taken();
        add_all(&profile, &budget, |put| {
            for n in 0..profile::OWN_BOOKMARKS.rows {
                put("", "", &format!("https://k.example/{n}"));
            }
        })
        .unwrap();
        let filled = counted::taken();
        let bytes = last.len() * profile::OWN_BOOKMARKS.rows;
        assert!(filled <= MOST * bytes, "{filled} steps to fill {bytes}");
        let link = "<DT><A HREF=\"https://e.example/?q=";
        for size in [64 << 10, 1 << 20] {
            for (said, parts, passed, long) in [
                ("a URL of &", [link, "&", "\">t</A>"], 0, 1),
                (
                    "a title of &",
                    ["<A HREF=\"https://k.example/7\">", "&", "</A>"],
                    1,
                    0,
                ),
                ("an attribute's name", ["<A ", "href ", ">t</A>"], 0, 0),
                ("tags left open", ["", "<a", ""], 0, 0),
                ("empty tags", ["", "<>", ""], 0, 0),
                ("bookmarks kept", ["", &kept, ""], size / kept.len(), 0),
            ] {
                let (steps, length, added, urls) = steps(&profile, size, parts);
                assert!(
                    steps <= MOST * length,
                    "{said}: {steps} steps for {length} bytes"
                );
                assert_eq!(
                    (added.added, added.passed, urls),
                    (0, passed, long),
                    "{said}"
                );
            }
        }
    }

    /// What the status row says a table keeps is what the one in use does:
    /// less in the profile's own file, where theirs did not open.
    #[test]
    fn a_full_table_says_its_own_bound() {
        for (open, says) in [
            (true, "20000 bookmarks, or 8 MiB, are kept"),
            (false, "1000 bookmarks, or 252 KiB, are kept"),
        ] {
            let dir = TempDir::new("td-web-bookmarks").unwrap();
            if !open {
                std::fs::create_dir_all(dir.path().join("td-web/bookmarks.tdkv")).unwrap();
            }
            let profile = profile_in(&dir);
            let said = Bound::of(&profile).to_string();
            assert!(said.starts_with(says), "{said}");
        }
    }

    /// The import is read before the profile's writer is taken: another
    /// write, a fetch keeping cookies say, is made while it is read.
    #[test]
    fn the_writer_waits_on_no_import() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        std::thread::scope(|scope| {
            let (ask, asked) = std::sync::mpsc::channel::<()>();
            let (wrote, written) = std::sync::mpsc::channel::<()>();
            // The one store the import writes to.
            let (other, table) = profile.of(&profile::BOOKMARKS);
            let key = u64::MAX.to_be_bytes();
            scope.spawn(move || {
                if asked.recv().is_ok() {
                    let mut writing = other.writing();
                    writing.put(table, &key, b"x");
                    writing.commit().unwrap();
                    let _ = wrote.send(());
                }
            });
            add_all(&profile, &budget, |put| {
                ask.send(()).unwrap();
                let made = written.recv_timeout(std::time::Duration::from_secs(20));
                assert!(made.is_ok(), "the writer was held while reading");
                put("", "A", "https://a.example/");
            })
            .unwrap();
        });
        assert!(find(&profile, "https://a.example/").is_some());
    }

    /// A URL past `MAX_URL` once decoded is passed over, never spliced
    /// from the pieces that fit; a long title is cut at a character and
    /// ends in an ellipsis.
    #[test]
    fn long_urls_are_passed_over_and_long_titles_cut() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        let long = format!("&amp;{}&amp;tail", "x".repeat(MAX_URL));
        let file = format!(
            "<DL><DT><A HREF=\"https://a.example/?q={long}\">A</A>\
             <DT><A HREF=\"https://b.example/\">{long}</A></DL>"
        );
        let mut long_urls = 0;
        let done = add_all(&profile, &budget, |put| {
            long_urls = read_netscape(&file, &budget, |folder, title, url| put(folder, title, url))
                .unwrap();
        })
        .unwrap();
        assert_eq!((done.added, done.passed, long_urls), (1, 0, 1));
        let listed = listed(&profile);
        let [only] = listed.as_slice() else {
            panic!("{listed:?}");
        };
        let title = only.split('|').nth(1).unwrap();
        assert!(
            title.starts_with("&xxx") && title.ends_with("x…"),
            "{title}"
        );
        assert!(title.len() <= MAX_TITLE && !title.contains("tail"));
        assert!(only.ends_with("|https://b.example/"));
    }

    /// An imported URL is kept as `Ctrl+D` keeps a page's, origin, path
    /// and query, so one page is one bookmark however it was written; a
    /// URL with a control character is passed over, and a title with one
    /// is not kept.
    #[test]
    fn imported_urls_are_kept_as_ctrl_d_keeps_them() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        let file = "<DL>\
            <DT><A HREF=\"HTTPS://Example.ORG/a#top\">A</A>\
            <DT><A HREF=\"https://example.org/a\">A again</A>\
            <DT><A HREF=\"https://example.org\">Root</A>\
            <DT><A HREF=\"ftp://example.org/\">F</A>\
            <DT><A HREF=\"example.org/relative\">R</A>\
            <DT><A HREF=\"https://nul.example/&#0;\">N</A>\
            <DT><A HREF=\"https://bidi.example/&#x202E;\">B</A>\
            <DT><A HREF=\"https://titled.example/\">t&#0;itle</A>\
            <DT><A HREF=\"https://rtl.example/\">x &#x202E;gnp.exe</A>\
            </DL>";
        let done = add_all(&profile, &budget, |put| {
            read_netscape(file, &budget, |folder, title, url| put(folder, title, url)).unwrap();
        })
        .unwrap();
        assert_eq!((done.added, done.passed), (4, 5));
        assert!(find(&profile, "https://example.org/a").is_some());
        assert!(find(&profile, "https://example.org/").is_some());
        assert_eq!(
            listed(&profile),
            [
                "|A|https://example.org/a",
                "|Root|https://example.org/",
                "||https://titled.example/",
                "||https://rtl.example/",
            ]
        );
        // As Ctrl+D gives it, the page shown's URL is the one kept.
        assert_eq!(add(&profile, &budget, "A", "https://example.org/a"), Ok(()));
        assert_eq!(listed(&profile).len(), 4);
    }

    /// Filing past the table's share of bytes is refused, so the profile
    /// still opens.
    #[test]
    fn filing_past_the_share_is_refused() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(32 << 20).unwrap();
        let title = "t".repeat(MAX_TITLE);
        let long = "l".repeat(1000);
        let urls: Vec<String> = (0..profile::OWN_BOOKMARKS.rows)
            .map(|n| format!("https://example.org/{n}?{long}"))
            .collect();
        let done = add_all(&profile, &budget, |put| {
            for url in &urls {
                put("", &title, url);
            }
        })
        .unwrap();
        assert!(done.full && done.added < profile::OWN_BOOKMARKS.rows);
        // The last room taken by the shortest bookmarks there are.
        let mut n = 0;
        while add(&profile, &budget, "", &format!("https://s.example/{n}")) == Ok(()) {
            n += 1;
        }
        let first = find(&profile, urls.first().unwrap()).unwrap();
        let folder = "f".repeat(MAX_FOLDER);
        assert_eq!(file(&profile, first, &folder, &budget), Err(Refusal::Full));
        assert_eq!(folder_of(&profile, first, &budget).unwrap().as_str(), "");
        drop(profile);
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        assert!(profile::open_at(&file, &aside).is_ok());
    }
}
