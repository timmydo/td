//! The history (DESIGN.md §6, "History"): each page visited, by its URL,
//! with its title, its last visit and how many visits, kept in the
//! profile's `history` table. Long addresses reclaim bytes only from
//! older long ones. A private window keeps none.

use td_alloc::{Budget, BudgetError, BudgetVec};
use td_url::Url;

use crate::profile::{self, Forgetting, Profile};

/// The most bytes of a title kept; a longer one is cut at a character.
pub const MAX_TITLE: usize = 256;
/// What precedes a row's title: its last visit, eight bytes, and its
/// visits, four.
const HEAD: usize = 12;

/// `title`'s longest prefix within `MAX_TITLE` bytes that ends at a
/// character.
fn cut(title: &str) -> &str {
    let mut end = title.len().min(MAX_TITLE);
    while !title.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    title.get(..end).unwrap_or_default()
}

/// The visits a row's value counts: its four bytes after the last visit.
fn visits_of(value: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(value.get(8..HEAD)?.try_into().ok()?))
}

/// The last visit a row's value holds, in seconds since the epoch.
pub fn last_visit(value: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(value.get(..8)?.try_into().ok()?))
}

/// A row's visits and its title; none when td-web did not write it.
pub fn visits_and_title(value: &[u8]) -> Option<(u32, &str)> {
    Some((
        visits_of(value)?,
        core::str::from_utf8(value.get(HEAD..)?).ok()?,
    ))
}

/// The last visit, by which the oldest is let go.
fn last_of(value: &[u8]) -> u64 {
    last_visit(value).unwrap_or(0)
}

/// The part of the history a window searches or lists at once.
pub const BATCH: usize = 256;

/// One allocation holds the key and the value. The copy lets the window
/// walk either end of the index without pinning a td-kv read across polls.
pub struct Row {
    bytes: BudgetVec<u8>,
    key: usize,
    last: u64,
}

impl Row {
    fn new(budget: &Budget, key: &[u8], value: &[u8]) -> Result<Self, BudgetError> {
        let mut bytes =
            td_alloc::BudgetVec::with_capacity(budget, key.len().saturating_add(value.len()))?;
        bytes.try_extend_from_slice(key)?;
        bytes.try_extend_from_slice(value)?;
        Ok(Self {
            bytes,
            key: key.len(),
            last: last_of(value),
        })
    }

    fn parts(&self) -> (&[u8], &[u8]) {
        self.bytes.split_at_checked(self.key).unwrap_or_default()
    }

    pub fn read(&self) -> Option<(&str, &[u8])> {
        let (key, value) = self.parts();
        Some((core::str::from_utf8(key).ok()?, value))
    }

    fn size(&self) -> usize {
        let (key, value) = self.parts();
        profile::entry_bytes(&profile::HISTORY, key, value)
    }

    fn order(&self) -> (u64, &[u8]) {
        (self.last, self.parts().0)
    }
}

/// Oldest first, so an ordinary new visit just appends.
struct Index {
    rows: BudgetVec<Row>,
    bytes: usize,
    revision: u64,
}

pub struct History {
    pub store: Profile,
    index: std::sync::Mutex<Index>,
    _store: td_alloc::Charge,
}

impl History {
    /// Merge the old profile once, keeping the newer copy when both
    /// remain after a crash or a rollback. Sort and trim once even if
    /// all the profile's older rows arrived at a full store.
    pub fn open(
        store: Profile,
        old: &Profile,
        memory: td_alloc::Charge,
    ) -> Result<Self, profile::Unkept> {
        let budget = memory.budget();
        let table = &profile::OWN_HISTORY;
        let mut from = old.writing();
        let mut into = store.writing();
        let moved = from.rows(table);
        let mut rows = td_alloc::BudgetVec::with_capacity(budget, table.rows + 1 + moved)
            .map_err(|_| profile::Unkept::Memory)?;
        let mut bytes = 0usize;
        let mut add = |key: &[u8], value: &[u8]| {
            let row = Row::new(budget, key, value)?;
            bytes = bytes.saturating_add(row.size());
            rows.try_push(row)
        };
        store
            .scan(table, |found| {
                for (key, value) in found {
                    if from
                        .get(table, key)
                        .is_some_and(|old| last_of(old) > last_of(value))
                    {
                        continue;
                    }
                    add(key, value)?;
                }
                Ok::<_, BudgetError>(())
            })
            .map_err(|_| profile::Unkept::Memory)?;
        old.scan(table, |found| {
            for (key, value) in found {
                if into
                    .get(table, key)
                    .is_some_and(|new| last_of(new) >= last_of(value))
                {
                    continue;
                }
                into.put(table, key, value);
                add(key, value)?;
            }
            Ok::<_, BudgetError>(())
        })
        .map_err(|_| profile::Unkept::Memory)?;
        rows.sort_unstable_by(|a, b| a.order().cmp(&b.order()));
        if moved > 0 {
            let mut drop = 0;
            for row in rows.iter() {
                if rows.len().saturating_sub(drop) <= table.rows && bytes <= table.bytes {
                    break;
                }
                into.remove(table, row.parts().0);
                bytes = bytes.saturating_sub(row.size());
                drop += 1;
            }
            rows.rotate_left(drop);
            let left = rows.len().saturating_sub(drop);
            rows.truncate(left);
            into.commit()?;
            from.clear(table);
            if from.commit_and_rewrite() == Forgetting::Refused {
                return Err(profile::Unkept::Io);
            }
        } else {
            drop(into);
            drop(from);
            if rows.len() > table.rows || bytes > table.bytes {
                return Err(profile::Unkept::TooLarge);
            }
        }
        let index = std::sync::Mutex::new(Index {
            rows,
            bytes,
            revision: 0,
        });
        Ok(Self {
            store,
            index,
            _store: memory,
        })
    }

    pub fn bytes(&self) -> usize {
        self.index().bytes
    }

    fn index(&self) -> std::sync::MutexGuard<'_, Index> {
        self.index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

pub fn revision(profile: &Profile) -> u64 {
    profile
        .history
        .as_ref()
        .map_or(0, |history| history.index().revision)
}

/// A batch from newest to oldest, in reverse index order. No snapshot
/// outlives this call.
pub fn batch<R>(profile: &Profile, offset: usize, read: impl FnOnce(&[Row], usize) -> R) -> R {
    let Some(history) = profile.history.as_ref() else {
        return read(&[], 0);
    };
    let index = history.index();
    let count = index.rows.len();
    let end = count.saturating_sub(offset);
    let rows = index
        .rows
        .get(end.saturating_sub(BATCH)..end)
        .unwrap_or_default();
    read(rows, count)
}

/// Read a batch, returning the count including those not visited.
pub fn recent(profile: &Profile, offset: usize, mut visit: impl FnMut(&str, &[u8])) -> usize {
    batch(profile, offset, |rows, count| {
        for (url, value) in rows.iter().rev().filter_map(Row::read) {
            visit(url, value);
        }
        count
    })
}

impl Index {
    /// Compact in place in one pass, without allocating after a commit.
    fn removed(&mut self, sorted: &[usize]) {
        let Some(&first) = sorted.first() else {
            return;
        };
        if sorted.last().copied() == Some(first + sorted.len() - 1) {
            if let Some(tail) = self.rows.get_mut(first..) {
                for row in tail.iter().take(sorted.len()) {
                    self.bytes = self.bytes.saturating_sub(row.size());
                }
                tail.rotate_left(sorted.len());
                let left = self.rows.len().saturating_sub(sorted.len());
                self.rows.truncate(left);
                return;
            }
        }
        let mut kept = first;
        let mut gone = sorted.iter().copied().peekable();
        for pos in first..self.rows.len() {
            if gone.next_if_eq(&pos).is_some() {
                if let Some(row) = self.rows.get(pos) {
                    self.bytes = self.bytes.saturating_sub(row.size());
                }
            } else {
                if let Ok([to, from]) = self.rows.get_disjoint_mut([kept, pos]) {
                    core::mem::swap(to, from);
                }
                kept += 1;
            }
        }
        self.rows.truncate(kept);
    }

    /// Reserve the new row before committing. Dropping a refused
    /// transaction leaves both the old visit and every victim in place.
    fn visit(
        &mut self,
        mut write: profile::Writing<'_>,
        table: &profile::Table,
        key: &[u8],
        value: &[u8],
    ) -> Option<()> {
        let new = Row::new(self.rows.budget(), key, value).ok()?;
        let mut gone = BudgetVec::new(self.rows.budget()).ok()?;
        let mut bytes = self.bytes.saturating_add(new.size());
        let mut count = self.rows.len().saturating_add(1);
        if let Some(previous) = write.get(table, key) {
            let order = (last_of(previous), key);
            let at = self
                .rows
                .binary_search_by(|row| row.order().cmp(&order))
                .ok()?;
            gone.try_push(at).ok()?;
            bytes = bytes.saturating_sub(profile::entry_bytes(table, key, previous));
            count -= 1;
        }
        let long_only = bytes > table.bytes && key.len() > td_url::MAX_URL;
        for (at, row) in self.rows.iter().enumerate() {
            if count <= table.rows && bytes <= table.bytes {
                break;
            }
            let other = row.parts().0;
            if other == key || (long_only && other.len() <= td_url::MAX_URL) {
                continue;
            }
            gone.try_push(at).ok()?;
            write.remove(table, other);
            bytes = bytes.saturating_sub(row.size());
            count -= 1;
        }
        if count > table.rows || bytes > table.bytes {
            return None;
        }
        gone.sort_unstable();
        if self.rows.len() == self.rows.capacity() {
            return None;
        }
        write.put(table, key, value);
        write.commit().ok()?;
        self.removed(&gone);
        let pos = self.rows.partition_point(|row| row.order() < new.order());
        self.rows.push_within_capacity(new).ok()?;
        self.rows.get_mut(pos..)?.rotate_right(1);
        self.bytes = bytes;
        self.revision = self.revision.wrapping_add(1);
        Some(())
    }
}

/// Records a visit to `url`, titled `title`, at `now`: its visits one
/// more, its last visit `now`. Whether the whole record was kept.
pub fn record(
    profile: &Profile,
    budget: &td_alloc::Budget,
    url: &Url,
    title: Option<&str>,
    now: u64,
) -> bool {
    let Ok(key) = crate::blocking::page_text(url, budget) else {
        return false;
    };
    let key = key.as_bytes();
    let title = cut(title.unwrap_or_default());
    let Some(history) = profile.history.as_ref() else {
        return false;
    };
    let mut index = history.index();
    let writing = history.store.writing();
    let visits = writing
        .get(&profile::HISTORY, key)
        .and_then(visits_of)
        .unwrap_or(0)
        .saturating_add(1);
    let mut value = [0u8; HEAD + MAX_TITLE];
    let Some(head) = value.get_mut(..HEAD) else {
        return false;
    };
    let (last, count) = head.split_at_mut(8);
    last.copy_from_slice(&now.to_be_bytes());
    count.copy_from_slice(&visits.to_be_bytes());
    let end = HEAD.saturating_add(title.len());
    let Some(text) = value.get_mut(HEAD..end) else {
        return false;
    };
    text.copy_from_slice(title.as_bytes());
    let Some(value) = value.get(..end) else {
        return false;
    };
    index
        .visit(writing, &profile::OWN_HISTORY, key, value)
        .is_some()
}

/// Forget a URL, an exact host across ports and schemes, or every row
/// whose latest visit is at or after a given second.
pub enum Remove<'a> {
    Page(&'a str),
    Host(&'a str),
    Since(u64),
}

pub fn remove(profile: &Profile, budget: &Budget, which: Remove<'_>) -> (usize, Forgetting) {
    let refused = (0, Forgetting::Refused);
    let Some(history) = profile.history.as_ref() else {
        return refused;
    };
    let mut index = history.index();
    let Ok(mut gone) = BudgetVec::new(budget) else {
        return refused;
    };
    let host = if let Remove::Host(url) = which {
        let Ok(url) = crate::address::parse(budget, url) else {
            return refused;
        };
        Some(url)
    } else {
        None
    };
    let mut write = history.store.writing();
    for (pos, row) in index.rows.iter().enumerate() {
        let (key, _) = row.parts();
        let selected = match which {
            Remove::Page(url) => key == url.as_bytes(),
            Remove::Host(_) => {
                let Some((url, _)) = row.read() else {
                    continue;
                };
                match crate::address::parse(budget, url) {
                    Ok(url) => host.as_ref().is_some_and(|target| target.same_host(&url)),
                    Err(td_url::AddressError::Storage) => return refused,
                    Err(_) => false,
                }
            }
            Remove::Since(start) => row.last >= start,
        };
        if selected {
            if gone.try_push(pos).is_err() {
                return refused;
            }
            write.remove(&profile::OWN_HISTORY, key);
        }
    }
    if gone.is_empty() {
        return (0, Forgetting::Done);
    }
    let result = write.commit_and_rewrite();
    if result == Forgetting::Refused {
        return refused;
    }
    index.removed(&gone);
    index.revision = index.revision.wrapping_add(1);
    (gone.len(), result)
}

/// Clear the restart list first. On failure the visits stay intact.
pub fn forget(profile: &Profile) -> (usize, Forgetting) {
    let Some(history) = profile.history.as_ref() else {
        return (0, Forgetting::Refused);
    };
    let mut index = history.index();
    let mut session = profile.writing();
    session.clear(&profile::SESSION);
    let saved = session.commit_and_rewrite();
    if saved == Forgetting::Refused {
        return (0, saved);
    }
    let mut writing = history.store.writing();
    let rows = index.rows.len();
    writing.clear(&profile::OWN_HISTORY);
    let result = writing.commit_and_rewrite();
    if result != Forgetting::Refused {
        index.rows.clear();
        index.bytes = 0;
        index.revision = index.revision.wrapping_add(1);
    }
    (rows, saved.and(result))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    struct Visit<'a> {
        url: &'a str,
        title: &'a str,
        last: u64,
        visits: u32,
    }

    fn each(profile: &Profile, mut visit: impl FnMut(Visit<'_>)) {
        profile.each(&profile::HISTORY, |key, value| {
            visit(Visit {
                url: core::str::from_utf8(key).unwrap(),
                title: core::str::from_utf8(&value[HEAD..]).unwrap(),
                last: last_of(value),
                visits: visits_of(value).unwrap(),
            })
        });
    }

    fn profile_in(dir: &TempDir) -> Profile {
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        profile::open_at(&file, &aside).unwrap().profile
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn all(profile: &Profile) -> Vec<(String, String, u64, u32)> {
        let mut found = Vec::new();
        each(profile, |visit| {
            found.push((
                visit.url.to_string(),
                visit.title.to_string(),
                visit.last,
                visit.visits,
            ))
        });
        found
    }

    fn seed(profile: &Profile, entries: usize) {
        let mut write = profile.writing();
        for n in 0..entries {
            let key = format!("https://history.example/articles/topic/{n:06}?view=full");
            let mut value = (n as u64).to_be_bytes().to_vec();
            value.extend_from_slice(&1u32.to_be_bytes());
            value.extend_from_slice(b"A simple title for a page in browsing history");
            write.put(&profile::HISTORY, key.as_bytes(), &value);
        }
        write.commit().unwrap();
    }

    #[test]
    fn history_scale_moves_old_visits_once_and_grows_past_a_thousand() {
        let dir = TempDir::new("td-web-history-upgrade").unwrap();
        let profile = profile_in(&dir);
        seed(&profile, 1000);
        drop(profile);
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        assert!(record(
            &profile,
            &budget,
            &url("https://new.test/"),
            None,
            2000
        ));
        assert_eq!(all(&profile).len(), 1001);
        assert_eq!(profile.writing().rows(&profile::HISTORY), 0);
        drop(profile);
        let profile = profile_in(&dir);
        assert_eq!(all(&profile).len(), 1001);
    }

    #[test]
    fn a_rollback_or_a_crash_between_migration_commits_keeps_the_newer_visit() {
        let dir = TempDir::new("td-web-history-rollback").unwrap();
        let mut profile = profile_in(&dir);
        let budget = Budget::new(1 << 20).unwrap();
        let at = url("https://example.org/");
        assert!(record(&profile, &budget, &at, Some("Newer"), 100));
        for last in [99u64, 101] {
            let mut write = profile.writing();
            let mut value = last.to_be_bytes().to_vec();
            value.extend_from_slice(&3u32.to_be_bytes());
            value.extend_from_slice(b"Rolled back");
            write.put(&profile::HISTORY, at.text().as_bytes(), &value);
            write.commit().unwrap();
            drop(profile);
            profile = profile_in(&dir);
            assert_eq!(profile.writing().rows(&profile::HISTORY), 0);
            let kept = all(&profile);
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].1, if last == 99 { "Newer" } else { "Rolled back" });
        }
    }

    #[test]
    fn deleting_a_host_or_span_is_durable_and_a_refusal_keeps_the_index() {
        let dir = TempDir::new("td-web-history-delete").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(1 << 20).unwrap();
        let at = "https://example.org/token";
        for (n, page) in [
            at,
            "http://else.test/recent",
            "http://example.org:8080/book",
            "https://cdn.example.org/",
            "https://end.test/",
        ]
        .iter()
        .enumerate()
        {
            assert!(record(&profile, &budget, &url(page), None, n as u64));
        }
        let before = revision(&profile);
        let failure = Budget::with_reservation_limit(1 << 20, 0).unwrap();
        assert_eq!(
            remove(&profile, &failure, Remove::Page(at)),
            (0, Forgetting::Refused)
        );
        assert_eq!(revision(&profile), before);
        assert_eq!(recent(&profile, 0, |_, _| {}), 5);
        assert_eq!(
            remove(&profile, &budget, Remove::Host(at)),
            (2, Forgetting::Done)
        );
        assert_eq!(
            remove(&profile, &budget, Remove::Since(3)),
            (2, Forgetting::Done)
        );
        drop(profile);
        let profile = profile_in(&dir);
        assert_eq!(
            all(&profile),
            [("http://else.test/recent".to_string(), String::new(), 1, 1)]
        );
        let file = std::fs::read(dir.path().join("td-web/history.tdkv")).unwrap();
        assert!(!file.windows(5).any(|part| part == b"token"));
    }

    /// Rerun with 'history_scale_measure -- --ignored --nocapture'.
    #[test]
    #[ignore]
    fn history_scale_measure() {
        use std::time::Instant;
        for (n, mib) in [(10_000, 2), (50_000, 8), (100_000, 16), (200_000, 32)] {
            let dir = TempDir::new("td-web-history-scale").unwrap();
            let profile = profile_in(&dir);
            let history = profile.history.as_ref().unwrap();
            let table = profile::Table {
                name: "history",
                rows: n,
                bytes: mib << 20,
            };
            seed(&history.store, n);
            // Exercise the real store and index above the shipping limit
            // without relaxing the limits on any file opened by td-web.
            let budget = Budget::new(crate::memory::PAGES).unwrap();
            let mut rows = BudgetVec::with_capacity(&budget, n + 1).unwrap();
            let mut bytes = 0;
            history.store.each(&table, |key, value| {
                let row = Row::new(&budget, key, value).unwrap();
                bytes += row.size();
                rows.try_push(row).unwrap();
            });
            assert!(bytes < table.bytes);
            *history.index() = Index {
                rows,
                bytes,
                revision: 0,
            };
            let mut searches = Vec::new();
            let mut writes = Vec::new();
            for k in n..n + 11 {
                let start = Instant::now();
                let (hits, next) =
                    crate::suggest::next(&profile, "unseen", &budget, 0, &[]).unwrap();
                searches.push(start.elapsed());
                assert!(hits.is_empty());
                assert_eq!(next, Some(BATCH));
                let key = format!("https://history.example/articles/topic/{k:06}?view=full");
                let mut value = (k as u64).to_be_bytes().to_vec();
                value.extend_from_slice(&1u32.to_be_bytes());
                value.extend_from_slice(b"A simple title for a page in browsing history");
                let start = Instant::now();
                history
                    .index()
                    .visit(history.store.writing(), &table, key.as_bytes(), &value)
                    .unwrap();
                writes.push(start.elapsed());
            }
            searches.sort();
            writes.sort();
            // Check the timing only when explicitly measuring. The
            // ordinary suite pins the number read per edit.
            assert!(
                searches[5] < std::time::Duration::from_millis(16),
                "{searches:?}"
            );
            eprintln!(
                "{n} rows, {} bytes of index, query {:?}, visit {:?}",
                budget.used(),
                searches[5],
                writes[5]
            );
        }
    }

    #[test]
    fn profile_long_addresses_rotate_when_the_row_count_is_full() {
        let dir = TempDir::new("td-web-history-rows").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let mut write = profile.of(&profile::HISTORY).0.writing();
        for n in 0..profile::OWN_HISTORY.rows {
            let page = format!("https://example.org/{n}");
            let mut value = [0; HEAD];
            value[..8].copy_from_slice(&((profile::OWN_HISTORY.rows - n) as u64).to_be_bytes());
            write.put(&profile::HISTORY, page.as_bytes(), &value);
        }
        write.commit().unwrap();
        drop(profile);
        let profile = profile_in(&dir);
        let target = format!("example.org/{}", profile::OWN_HISTORY.rows - 1);
        let (found, next) = crate::suggest::next(&profile, &target, &budget, 0, &[]).unwrap();
        assert!(found.is_empty());
        assert_eq!(next, Some(BATCH));
        assert_eq!(
            crate::suggest::suggest(&profile, &target, &budget)
                .unwrap()
                .len(),
            1
        );
        let file = dir.path().join("td-web/history.tdkv");
        let before = std::fs::metadata(&file).unwrap().len();
        let long = format!("https://example.org/{}", "x".repeat(6000));
        let at = crate::address::parse(&budget, &long).unwrap();
        assert!(record(&profile, &budget, &at, None, 2000));
        let after = std::fs::metadata(&file).unwrap().len();
        assert!((before + 6000..before + 7000).contains(&after));
        let kept = all(&profile);
        assert_eq!(kept.len(), profile::OWN_HISTORY.rows);
        assert!(kept.iter().any(|(url, ..)| *url == long));
        let oldest = format!("https://example.org/{}", profile::OWN_HISTORY.rows - 1);
        assert!(kept.iter().all(|(url, ..)| *url != oldest));
    }

    #[test]
    fn profile_long_addresses_rotate_only_long_visits_for_bytes() {
        let dir = TempDir::new("td-web-history-bytes").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let short = "https://example.org/start";
        assert!(record(&profile, &budget, &url(short), None, 1));
        let limit = profile::OWN_HISTORY.bytes / crate::address::MAX_URL;
        for n in 0..limit {
            let prefix = format!("https://example.org/{n}/");
            let page = format!(
                "{prefix}{}",
                "x".repeat(crate::address::MAX_URL - prefix.len())
            );
            let at = crate::address::parse(&budget, &page).unwrap();
            assert!(record(&profile, &budget, &at, None, 2 + n as u64));
        }
        let history = all(&profile);
        assert_eq!(history.len(), limit);
        assert!(history.iter().any(|(key, ..)| key == short));
        assert!(history
            .iter()
            .any(|(key, ..)| key.starts_with(&format!("https://example.org/{}/", limit - 1))));
        assert!(history
            .iter()
            .all(|(key, ..)| !key.starts_with("https://example.org/0/")));
    }

    /// A visit is kept by its URL with its title and time, a second
    /// counted and its title and time the latest; the whole history is
    /// forgotten at once, and it outlives the run.
    #[test]
    fn visits_are_counted_kept_and_forgotten() {
        let dir = TempDir::new("td-web-history").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        record(
            &profile,
            &budget,
            &url("https://example.org/a?q=1"),
            Some("A"),
            10,
        );
        record(&profile, &budget, &url("https://example.org/b"), None, 20);
        record(
            &profile,
            &budget,
            &url("https://example.org/a?q=1"),
            Some("A again"),
            30,
        );
        drop(profile);
        let profile = profile_in(&dir);
        assert_eq!(
            all(&profile),
            [
                ("https://example.org/a?q=1".into(), "A again".into(), 30, 2),
                ("https://example.org/b".into(), String::new(), 20, 1),
            ]
        );
        assert_eq!(forget(&profile), (2, Forgetting::Done));
        assert!(all(&profile).is_empty());
        // Out of the file, not just out of the live rows.
        let file = std::fs::read(dir.path().join("td-web/history.tdkv")).unwrap();
        assert!(!file.windows(11).any(|window| window == b"example.org"));
        assert!(!file.windows(7).any(|window| window == b"A again"));
        assert_eq!(forget(&profile), (0, Forgetting::Done));
    }

    /// A title past `MAX_TITLE` is cut at a character within it.
    #[test]
    fn a_long_title_is_cut_at_a_character() {
        let dir = TempDir::new("td-web-history").unwrap();
        let profile = profile_in(&dir);
        let title = format!("{}é", "t".repeat(MAX_TITLE - 1));
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        record(
            &profile,
            &budget,
            &url("https://example.org/"),
            Some(&title),
            1,
        );
        let kept = all(&profile);
        assert_eq!(kept[0].1, "t".repeat(MAX_TITLE - 1));
    }

    /// Past its share the history lets its least recently visited go.
    #[test]
    fn the_least_recently_visited_go_first() {
        let dir = TempDir::new("td-web-history").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let mut write = profile.of(&profile::HISTORY).0.writing();
        for page in 0..profile::OWN_HISTORY.rows {
            let at = format!("https://example.org/{page}");
            let mut value = [0; HEAD];
            value[..8].copy_from_slice(&(100 + page as u64).to_be_bytes());
            write.put(&profile::HISTORY, at.as_bytes(), &value);
        }
        write.commit().unwrap();
        drop(profile);
        let profile = profile_in(&dir);
        for page in profile::OWN_HISTORY.rows..profile::OWN_HISTORY.rows + 5 {
            let at = url(&format!("https://example.org/{page}"));
            assert!(record(&profile, &budget, &at, None, 100 + page as u64));
        }
        // The first page visited again is recent once more.
        record(
            &profile,
            &budget,
            &url("https://example.org/0"),
            None,
            100_000,
        );
        let kept = all(&profile);
        assert_eq!(kept.len(), profile::OWN_HISTORY.rows);
        let has = |page: &str| kept.iter().any(|visit| visit.0.ends_with(page));
        assert!(has("/0"));
        assert!(!has("/1") && !has("/5"));
        assert!(has("/6") && has(&format!("/{}", profile::OWN_HISTORY.rows + 4)));
    }
}
