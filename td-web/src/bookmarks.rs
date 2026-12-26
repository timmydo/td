//! Bookmarks (DESIGN.md §6, "Bookmarks"): pages the person keeps, each
//! in a folder or none, in the profile's `bookmarks` table, bounded by
//! its share and never let go to make room; read and written as the
//! Netscape bookmarks file browsers import and export.

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};

use crate::profile::{self, Forgetting, Profile};

/// The most bytes of a folder's name kept; a longer one is cut at a
/// character.
pub const MAX_FOLDER: usize = 64;
/// The most bytes of a title kept; a longer one is cut at a character
/// and ends in `ELLIPSIS`.
pub const MAX_TITLE: usize = 256;
/// What ends a title cut to `MAX_TITLE`.
const ELLIPSIS: &str = "…";
/// The most bytes of a bookmarks file imported.
pub const MAX_IMPORT: usize = 4 << 20;
/// Said of a file past it.
pub const IMPORT_LARGE: &str = "not imported: the file is past 4 MiB";
/// The most folders within folders an import follows.
const MAX_DEPTH: usize = 16;
/// The farthest a character reference's `;` is from its `&`, as in
/// `&#1114111;`: no `;` is looked for past it.
const MAX_REFERENCE: usize = 10;
/// The longest value: a folder's length and name, a title's length and
/// text, and a URL.
const VALUE_MOST: usize = 1 + MAX_FOLDER + 2 + MAX_TITLE + td_url::MAX_URL;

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
    /// Not an `http` or `https` URL within td-url's bound.
    Address,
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
    Some((folder, title, url))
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

/// `url` as a bookmark keeps it, written into `out`: an `http` or
/// `https` URL, read as td-url reads an address typed, kept as its
/// origin, path and query without a fragment, as `Ctrl+D` keeps the page
/// shown's, so one page is one string however it was written. None for
/// any other, or one holding a control character.
fn normal<'o>(url: &str, out: &'o mut [u8; td_url::MAX_URL]) -> Option<&'o str> {
    let url = url.trim_matches(|c: char| c.is_ascii_whitespace());
    let web = ["https://", "http://"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if !web || url.chars().any(control) {
        return None;
    }
    let Ok(td_url::Reference::Fetch { url, .. }) = td_url::address(url) else {
        return None;
    };
    td_alloc::format_into(
        out,
        format_args!("{}{}", url.origin(), url.path_and_query()),
    )
    .ok()
}

/// The folder a bookmark filed in `folder` is kept in: cut to its bound,
/// and none when it holds a control character.
pub fn kept_folder(folder: &str) -> &str {
    cut(plain(folder), MAX_FOLDER)
}

/// A row's value for `folder`, `title` and `url`, written into `out`:
/// the folder as `kept_folder` keeps it, the title cut to its bound with
/// `ELLIPSIS`, and a title holding a control character kept empty.
fn value<'o>(
    folder: &str,
    title: &str,
    url: &str,
    out: &'o mut [u8; VALUE_MOST],
) -> Option<&'o [u8]> {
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
    let title_len = u16::try_from(title.len().checked_add(more.len())?).ok()?;
    let mut at = 0usize;
    for part in [
        &[u8::try_from(folder.len()).ok()?][..],
        folder.as_bytes(),
        &title_len.to_be_bytes(),
        title.as_bytes(),
        more.as_bytes(),
        url.as_bytes(),
    ] {
        let end = at.checked_add(part.len())?;
        out.get_mut(at..end)?.copy_from_slice(part);
        at = end;
    }
    out.get(..at)
}

/// A URL's hash, by which an adding finds the URLs it must compare.
fn hash(url: &str) -> u64 {
    url.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The places of an adding's table of URLs by hash: a power of two past
/// twice the rows the table and one adding hold together, so a probe
/// ends soon at a free place.
const SLOTS: usize = 4096;
/// A free place.
const EMPTY: usize = usize::MAX;

/// Where a URL's hash leads in the table.
enum Place {
    /// The URL is there already.
    Found,
    /// Not there: the free place it would take.
    Free(usize),
    /// No place is free, which `SLOTS` keeps from happening.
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
    profile.scan(&profile::BOOKMARKS, |rows| {
        rows.filter_map(|(key, value)| read(key, value))
            .find(|bookmark| bookmark.url == url)
            .map(|bookmark| bookmark.id)
    })
}

/// What adding bookmarks did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Added {
    pub added: usize,
    /// Those passed over: a URL a bookmark keeps, or not one kept.
    pub passed: usize,
    /// Whether the table's share ended the adding.
    pub full: bool,
}

/// Adds, in one write, each bookmark `give` hands its argument as
/// (folder, title, URL): one whose URL (`normal`) a bookmark keeps, or
/// the adding took already, is passed over, as is one that is no `http`
/// or `https` URL; the table's share ends the adding, nothing let go for
/// it. Every bookmark is read, checked and made a row in `budget` first,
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
    // The rows to add, back to back, and where each ends; one place past
    // the bound, so the bound is the check below, not the capacity.
    const ROOM: usize = profile::BOOKMARKS.rows.saturating_add(1);
    let mut values: BudgetVec<u8> =
        td_alloc::BudgetVec::with_capacity(budget, profile::BOOKMARKS.bytes).map_err(memory)?;
    let mut ends: BudgetVec<usize> =
        td_alloc::BudgetVec::with_capacity(budget, ROOM).map_err(memory)?;
    let mut done = Added {
        added: 0,
        passed: 0,
        full: false,
    };
    let next = profile.scan(&profile::BOOKMARKS, |found| {
        // The URLs kept, and every URL's place by its hash.
        let mut kept: BudgetVec<&str> =
            td_alloc::BudgetVec::with_capacity(budget, profile::BOOKMARKS.rows).map_err(memory)?;
        let mut slots: BudgetVec<(u64, usize)> =
            td_alloc::BudgetVec::filled(budget, SLOTS, (0, EMPTY)).map_err(memory)?;
        let (mut rows, mut bytes, mut next) = (0usize, 0usize, 1u64);
        for (key, value) in found {
            rows = rows.saturating_add(1);
            bytes = bytes.saturating_add(profile::entry_bytes(&profile::BOOKMARKS, key, value));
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
        let mut buffer = [0u8; VALUE_MOST];
        let mut address = [0u8; td_url::MAX_URL];
        give(&mut |folder, title, url| {
            if done.full {
                return;
            }
            let Some(url) = normal(url, &mut address) else {
                done.passed = done.passed.saturating_add(1);
                return;
            };
            let sought = hash(url);
            let at = place(&slots, sought, |index| {
                url_at(&kept, &values, &ends, index) == Some(url)
            });
            let Place::Free(at) = at else {
                // Kept already, or taken by this adding.
                done.passed = done.passed.saturating_add(1);
                return;
            };
            let Some(row) = value(folder, title, url, &mut buffer) else {
                done.passed = done.passed.saturating_add(1);
                return;
            };
            let cost = profile::entry_bytes(&profile::BOOKMARKS, &next.to_be_bytes(), row);
            let start = values.as_slice().len();
            if rows >= profile::BOOKMARKS.rows
                || bytes.saturating_add(cost) > profile::BOOKMARKS.bytes
                || start.saturating_add(row.len()) > values.capacity()
                || values.try_extend_from_slice(row).is_err()
            {
                done.full = true;
                return;
            }
            if ends.push_within_capacity(values.as_slice().len()).is_err() {
                values.truncate(start);
                done.full = true;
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
        Ok(next)
    })?;
    if done.added == 0 {
        return Ok(done);
    }
    let mut writing = profile.writing();
    let (mut start, mut id) = (0usize, next);
    for &end in ends.as_slice() {
        let row = values.as_slice().get(start..end).ok_or(Refusal::Profile)?;
        writing.put(&profile::BOOKMARKS, &id.to_be_bytes(), row);
        start = end;
        id = id.saturating_add(1);
    }
    writing.commit().map_err(|_| Refusal::Profile)?;
    Ok(done)
}

/// Adds `url`, titled `title`, in no folder.
pub fn add(profile: &Profile, budget: &Budget, title: &str, url: &str) -> Result<(), Refusal> {
    if normal(url, &mut [0u8; td_url::MAX_URL]).is_none() {
        return Err(Refusal::Address);
    }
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
    let mut writing = profile.writing();
    writing.remove(&profile::BOOKMARKS, &id.to_be_bytes());
    writing.commit_and_rewrite()
}

/// Puts bookmark `id` in `folder`, trimmed and cut to `MAX_FOLDER`; an
/// empty one is none. Refused, `Full`, past the table's share of bytes,
/// so no filing makes the profile one that does not open again.
pub fn file(profile: &Profile, id: u64, folder: &str) -> Result<(), Refusal> {
    let key = id.to_be_bytes();
    let mut writing = profile.writing();
    let mut buffer = [0u8; VALUE_MOST];
    let row = writing
        .get(&profile::BOOKMARKS, &key)
        .and_then(|row| read(&key, row))
        .and_then(|bookmark| value(folder.trim(), bookmark.title, bookmark.url, &mut buffer))
        .ok_or(Refusal::Profile)?;
    writing.put(&profile::BOOKMARKS, &key, row);
    if writing.usage(&profile::BOOKMARKS).1 > profile::BOOKMARKS.bytes {
        return Err(Refusal::Full);
    }
    writing.commit().map_err(|_| Refusal::Profile)
}

/// The folder of bookmark `id`, copied into `budget`.
pub fn folder_of(profile: &Profile, id: u64, budget: &Budget) -> Option<BudgetString> {
    let key = id.to_be_bytes();
    profile.scan(&profile::BOOKMARKS, |rows| {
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
    profile.scan(&profile::BOOKMARKS, |rows| {
        let mut all: td_alloc::BudgetVec<Bookmark<'_>> =
            td_alloc::BudgetVec::with_capacity(budget, profile::BOOKMARKS.rows)?;
        for (key, value) in rows {
            if let Some(bookmark) = read(key, value) {
                if all.push_within_capacity(bookmark).is_err() {
                    break;
                }
            }
        }
        all.sort_unstable_by(|a, b| a.folder.cmp(b.folder).then(a.id.cmp(&b.id)));
        for bookmark in all.iter() {
            visit(bookmark);
        }
        Ok(())
    })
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
    while let Some(at) = rest.find('&') {
        let (plain, from) = rest.split_at(at);
        if !fit(out, plain) {
            return false;
        }
        let end = from
            .as_bytes()
            .iter()
            .take(MAX_REFERENCE.saturating_add(1))
            .position(|byte| *byte == b';');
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
                    inner.find(quote).and_then(|end| inner.get(..end))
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
/// outer list's. A bookmark whose URL, decoded, is past td-url's
/// `MAX_URL` is passed over, never cut: how many were.
pub fn read_netscape(
    file: &str,
    budget: &Budget,
    mut found: impl FnMut(&str, &str, &str),
) -> Result<usize, BudgetError> {
    let mut path = td_alloc::BudgetString::with_capacity(budget, MAX_FOLDER)?;
    let mut name = td_alloc::BudgetString::with_capacity(budget, MAX_FOLDER * 4)?;
    let mut title = td_alloc::BudgetString::with_capacity(budget, MAX_TITLE * 4)?;
    let mut url = td_alloc::BudgetString::with_capacity(budget, td_url::MAX_URL)?;
    // The path's length for each list open.
    let mut lists = [0usize; MAX_DEPTH];
    let mut depth = 0usize;
    let mut beyond = 0usize;
    let mut passed = 0usize;
    let mut rest = cut(file, MAX_IMPORT);
    while let Some(open) = rest.find('<') {
        let after = rest.get(open.saturating_add(1)..).unwrap_or_default();
        let Some(close) = after.find('>') else {
            break;
        };
        let tag = after.get(..close).unwrap_or_default();
        let body = after.get(close.saturating_add(1)..).unwrap_or_default();
        let text = body.split('<').next().unwrap_or_default().trim();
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
        let budget = Budget::new(1 << 20).unwrap();
        let mut all = Vec::new();
        each_by_folder(profile, &budget, |b| {
            all.push(format!("{}|{}|{}", b.folder, b.title, b.url))
        })
        .unwrap();
        all
    }

    /// A bookmark is added once by its URL, filed, listed by folder,
    /// and removed out of the file.
    #[test]
    fn bookmarks_are_added_filed_listed_and_removed() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(1 << 20).unwrap();
        add(&profile, &budget, "B", "https://b.example/").unwrap();
        add(&profile, &budget, "A", "https://a.example/").unwrap();
        add(&profile, &budget, "A again", "https://a.example/").unwrap();
        assert_eq!(
            add(&profile, &budget, "x", "file:///etc"),
            Err(Refusal::Address)
        );
        let a = find(&profile, "https://a.example/").unwrap();
        file(&profile, a, "  Reading ").unwrap();
        assert_eq!(folder_of(&profile, a, &budget).unwrap().as_str(), "Reading");
        assert_eq!(
            listed(&profile),
            ["|B|https://b.example/", "Reading|A|https://a.example/"]
        );
        assert_eq!(remove(&profile, a), Forgetting::Done);
        assert!(find(&profile, "https://a.example/").is_none());
        let bytes = std::fs::read(dir.path().join("td-web/profile.tdkv")).unwrap();
        assert!(!bytes.windows(9).any(|w| w == b"a.example"));
    }

    /// The table's share ends an adding, nothing let go for it.
    #[test]
    fn a_full_table_lets_nothing_go() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(1 << 20).unwrap();
        let urls: Vec<String> = (0..profile::BOOKMARKS.rows + 3)
            .map(|n| format!("https://example.org/{n}"))
            .collect();
        let done = add_all(&profile, &budget, |put| {
            for url in &urls {
                put("", "t", url);
            }
        })
        .unwrap();
        assert_eq!(done.added, profile::BOOKMARKS.rows);
        assert!(done.full);
        assert_eq!(
            add(&profile, &budget, "t", "https://new.example/"),
            Err(Refusal::Full)
        );
        assert!(find(&profile, "https://example.org/0").is_some());
    }

    /// A Netscape file's folders, nested ones by their path, and its
    /// bookmarks with their references decoded.
    #[test]
    fn a_netscape_file_is_read_with_its_folders() {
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
            &Budget::new(1 << 20).unwrap(),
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
        read_netscape(&file, &Budget::new(1 << 20).unwrap(), |folder, _, url| {
            found.push(format!("{folder}|{url}"))
        })
        .unwrap();
        assert_eq!(found, ["F|https://deep.example/"]);
    }

    /// A file of `MAX_IMPORT` bytes of `&` is read in linear time: no
    /// reference's `;` is looked for past `MAX_REFERENCE`.
    #[test]
    fn a_pathological_file_is_read_in_linear_time() {
        let half = MAX_IMPORT / 2 - 64;
        let file = format!(
            "<DL><DT><A HREF=\"https://e.example/?q={}\">{}</A></DL>",
            "&".repeat(half),
            "&".repeat(half)
        );
        assert!(file.len() <= MAX_IMPORT);
        let started = std::time::Instant::now();
        let mut found = 0;
        let passed =
            read_netscape(&file, &Budget::new(1 << 20).unwrap(), |_, _, _| found += 1).unwrap();
        // Quadratic, this is minutes; linear, milliseconds.
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!((found, passed), (0, 1), "the URL is past MAX_URL");
        // A file of short duplicate bookmarks, beside a full table's
        // worth of rows kept: each is found by its hash's place, not by
        // comparing it with every row.
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(8 << 20).unwrap();
        let kept: Vec<String> = (0..profile::BOOKMARKS.rows - 1)
            .map(|n| format!("https://k.example/{n}"))
            .collect();
        add_all(&profile, &budget, |put| {
            for url in &kept {
                put("", "", url);
            }
        })
        .unwrap();
        let tag = "<DT><A HREF=\"https://k.example/7\">d</A>";
        let file = format!(
            "<DL>{}<DT><A HREF=\"https://new.example/\">n</A></DL>",
            tag.repeat((MAX_IMPORT - 64) / tag.len())
        );
        let started = std::time::Instant::now();
        let done = add_all(&profile, &budget, |put| {
            read_netscape(&file, &budget, |folder, title, url| put(folder, title, url)).unwrap();
        })
        .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(done.added, 1, "the one new");
        assert_eq!(done.passed, (MAX_IMPORT - 64) / tag.len());
    }

    /// The import is read before the profile's writer is taken: another
    /// write, a fetch keeping cookies say, is made while it is read.
    #[test]
    fn the_writer_waits_on_no_import() {
        let dir = TempDir::new("td-web-bookmarks").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(1 << 20).unwrap();
        std::thread::scope(|scope| {
            let (ask, asked) = std::sync::mpsc::channel::<()>();
            let (wrote, written) = std::sync::mpsc::channel::<()>();
            let other = &profile;
            scope.spawn(move || {
                if asked.recv().is_ok() {
                    let mut writing = other.writing();
                    writing.put(&profile::HISTORY, b"https://h.example/", b"x");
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
        let long = format!("&amp;{}&amp;tail", "x".repeat(3000));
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
        let budget = Budget::new(4 << 20).unwrap();
        let title = "t".repeat(MAX_TITLE);
        let urls: Vec<String> = (0..profile::BOOKMARKS.rows)
            .map(|n| format!("https://example.org/{n}"))
            .collect();
        let done = add_all(&profile, &budget, |put| {
            for url in &urls {
                put("", &title, url);
            }
        })
        .unwrap();
        assert!(done.full && done.added < profile::BOOKMARKS.rows);
        // The last room taken by the shortest bookmarks there are.
        let mut n = 0;
        while add(&profile, &budget, "", &format!("https://s.example/{n}")) == Ok(()) {
            n += 1;
        }
        let first = find(&profile, "https://example.org/0").unwrap();
        let folder = "f".repeat(MAX_FOLDER);
        assert_eq!(file(&profile, first, &folder), Err(Refusal::Full));
        assert_eq!(folder_of(&profile, first, &budget).unwrap().as_str(), "");
        drop(profile);
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        assert!(profile::open_at(&file, &aside).is_ok());
    }
}
