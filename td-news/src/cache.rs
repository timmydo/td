use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::feed::{datetime_sort_key, Article, ArticleHead, FeedMeta};
use td_json::{Json, ToJson};
use td_kv::{Key, ReadTxn, Store, WriteTxn};

const ARTICLES: &str = "articles";
const FEEDS: &str = "feeds";
const FEED_INDEX: &str = "feed_index";
/// The hashes of read articles `trim` dropped, each with when, so that a
/// feed still carrying one does not bring it back as unread.
const DROPPED: &str = "dropped";

/// What the stored articles may take before `trim` drops read ones, and
/// then the text of old unread ones: with the store's own overhead it fits
/// what the jail leaves beside the costliest rendering at the largest
/// window measured (README.md, "Memory").
pub const ARTICLE_BYTES: usize = 8 << 20;

/// How many dropped articles are remembered, some 2 MB of them.
const REMEMBERED: usize = 16 << 10;

/// An article `trim` may drop or shorten: when it was published, its place
/// in the feed's index, whose newest arrivals lead, and what it takes.
type Droppable = (Option<i64>, usize, usize);

/// What a trim did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Trimmed {
    dropped: usize,
    shortened: usize,
}

/// A feed in a trim: its key, its index, what its articles take, and the
/// read and the unread of them, the next to go last.
struct Holding<'a> {
    url: &'a [u8],
    hashes: Vec<String>,
    held: usize,
    read: Vec<Droppable>,
    unread: Vec<Droppable>,
}

/// What stands in an unread article whose text went to make room.
pub const SHORTENED: &str =
    "<p>This article's text was let go to make room for newer ones. Open its link to read it.</p>";

/// The cache file. A new name, because the store is a different format:
/// a redb file left at the old name would be read as a damaged log, and
/// the point of the rename is that it is never opened at all.
const CACHE_FILE: &str = "cache.tdkv";

pub struct Cache {
    store: Arc<Held>,
}

/// The store, and whether `finish` wrote the last marks to it.
struct Held {
    store: Store,
    /// Read and set under the store's writer.
    finished: AtomicBool,
}

impl From<Store> for Held {
    fn from(store: Store) -> Self {
        Self {
            store,
            finished: AtomicBool::new(false),
        }
    }
}

impl std::ops::Deref for Held {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

/// Why a trim dropped nothing.
#[derive(Debug)]
enum Untrimmed {
    Memory(td_alloc::Error),
    Store(td_kv::Error),
}

impl From<td_alloc::Error> for Untrimmed {
    fn from(error: td_alloc::Error) -> Self {
        Self::Memory(error)
    }
}

impl From<td_kv::Error> for Untrimmed {
    fn from(error: td_kv::Error) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for Untrimmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory(error) => error.fmt(f),
            Self::Store(error) => error.fmt(f),
        }
    }
}

/// A feed's article hashes, as the array the index table holds.
fn hashes_to_json(hashes: &[String]) -> Json {
    Json::Arr(hashes.iter().map(|hash| Json::Str(hash.clone())).collect())
}

/// The reader for [`hashes_to_json`]; `None` for anything but an array of
/// strings.
fn hashes_from_json(value: &Json) -> Option<Vec<String>> {
    value
        .as_arr()?
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect()
}

pub struct FeedRefresh {
    pub url: String,
    pub name: String,
    pub title: String,
    pub fetched_at: String,
    pub articles: Vec<Article>,
}

pub struct FeedRefreshSummary {
    pub feed_url: String,
    pub feed_name: String,
    pub fetched_at: String,
    pub new_articles: usize,
    pub total: usize,
    pub unread: usize,
}

impl Cache {
    pub fn open() -> Result<Cache, String> {
        Self::open_at(Self::default_db_path()?)
    }

    pub fn open_at(path: PathBuf) -> Result<Cache, String> {
        let (store, replaced) = open_store(&path)?;
        if let Some(why) = replaced {
            crate::log::warn(format!(
                "cache {} unreadable ({}); starting an empty one",
                path.display(),
                why
            ));
        }
        Ok(Cache {
            store: Arc::new(store.into()),
        })
    }

    pub fn default_db_path() -> Result<PathBuf, String> {
        Ok(cache_dir()?.join(CACHE_FILE))
    }

    pub fn clear() -> Result<(), String> {
        Self::clear_at(Self::default_db_path()?);
        Ok(())
    }

    pub fn clear_at(path: PathBuf) {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        // The store's compaction scratch file, left behind only by a crash
        // mid-compaction; an open would delete it, and a clear should too.
        let mut scratch = path.into_os_string();
        scratch.push(".compact");
        let scratch = PathBuf::from(scratch);
        if scratch.exists() {
            let _ = std::fs::remove_file(&scratch);
        }
    }

    pub fn get_article(&self, hash: &str) -> Option<Article> {
        let txn = self.store.read();
        let table = txn.table(ARTICLES)?;
        let value = table.get(&Key::from_str(hash))?;
        Article::from_json(&td_json::parse_slice(value).ok()?)
    }

    /// The article without its text, for a list that holds many.
    pub fn get_head(&self, hash: &str) -> Option<ArticleHead> {
        self.get_article(hash).map(ArticleHead::from)
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    pub fn put_articles(&self, articles: &[Article]) {
        let mut txn = self.store.write();
        for article in articles {
            insert_json(&mut txn, ARTICLES, &article.hash, &article.to_json());
        }
        txn.commit().expect("seed cache");
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    pub fn forget_article(&self, hash: &str) {
        let mut txn = self.store.write();
        txn.remove(ARTICLES, &Key::from_str(hash));
        txn.commit().expect("forget article");
    }

    pub fn get_feed_meta(&self, url: &str) -> Option<FeedMeta> {
        let txn = self.store.read();
        let table = txn.table(FEEDS)?;
        let value = table.get(&Key::from_str(url))?;
        FeedMeta::from_json(&td_json::parse_slice(value).ok()?)
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    pub fn put_feed_meta(&self, meta: &FeedMeta) {
        let mut txn = self.store.write();
        insert_json(&mut txn, FEEDS, &meta.url, &meta.to_json());
        txn.commit().expect("seed cache");
    }

    pub fn get_feed_index(&self, feed_url: &str) -> Option<Vec<String>> {
        let txn = self.store.read();
        let table = txn.table(FEED_INDEX)?;
        let value = table.get(&Key::from_str(feed_url))?;
        hashes_from_json(&td_json::parse_slice(value).ok()?)
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    pub fn put_feed_index(&self, feed_url: &str, hashes: &[String]) {
        let mut txn = self.store.write();
        insert_json(&mut txn, FEED_INDEX, feed_url, &hashes_to_json(hashes));
        txn.commit().expect("seed cache");
    }

    /// Every feed's new articles, metadata and index, in one transaction:
    /// the three tables move together or not at all.
    pub fn apply_refresh_batch(
        &self,
        refreshes: &[FeedRefresh],
    ) -> Result<Vec<FeedRefreshSummary>, td_kv::Error> {
        if refreshes.is_empty() {
            return Ok(Vec::new());
        }

        let mut txn = self.store.write();
        let mut new_hashes_by_url = HashMap::<String, Vec<String>>::new();

        for refresh in refreshes {
            for article in &refresh.articles {
                // The transaction reads through its own writes, so an
                // article this batch has already staged counts as present
                // and its read state is not reset by a second feed
                // carrying it.
                let key = Key::from_str(&article.hash);
                if txn.get(ARTICLES, &key).is_some() || txn.get(DROPPED, &key).is_some() {
                    continue;
                }
                insert_json(&mut txn, ARTICLES, &article.hash, &article.to_json());
                new_hashes_by_url
                    .entry(refresh.url.clone())
                    .or_default()
                    .push(article.hash.clone());
            }
        }

        for refresh in refreshes {
            let meta = FeedMeta {
                url: refresh.url.clone(),
                title: refresh.title.clone(),
                last_fetched: refresh.fetched_at.clone(),
            };
            insert_json(&mut txn, FEEDS, &meta.url, &meta.to_json());
        }

        for refresh in refreshes {
            let mut hashes: Vec<String> = txn
                .get(FEED_INDEX, &Key::from_str(&refresh.url))
                .and_then(|value| td_json::parse_slice(value).ok())
                .and_then(|value| hashes_from_json(&value))
                .unwrap_or_default();

            if let Some(new_hashes) = new_hashes_by_url.get(&refresh.url) {
                for hash in new_hashes {
                    if !hashes.contains(hash) {
                        hashes.insert(0, hash.clone());
                    }
                }
            }

            insert_json(&mut txn, FEED_INDEX, &refresh.url, &hashes_to_json(&hashes));
        }
        txn.commit()?;
        self.trim();

        let stored = self.store.read();
        let mut summaries = Vec::with_capacity(refreshes.len());
        for refresh in refreshes {
            let hashes = self.get_feed_index(&refresh.url).unwrap_or_default();
            let unread = hashes
                .iter()
                .filter(|hash| {
                    stored
                        .table(ARTICLES)
                        .and_then(|table| table.get(&Key::from_str(hash)))
                        .and_then(parse_article)
                        .is_some_and(|article| !article.read)
                })
                .count();
            summaries.push(FeedRefreshSummary {
                feed_url: refresh.url.clone(),
                feed_name: refresh.name.clone(),
                fetched_at: refresh.fetched_at.clone(),
                new_articles: new_hashes_by_url
                    .get(&refresh.url)
                    .map(|hashes| hashes.len())
                    .unwrap_or(0),
                total: hashes.len(),
                unread,
            });
        }
        Ok(summaries)
    }

    /// Brings the stored articles under `ARTICLE_BYTES` by dropping read ones
    /// and, when those are not enough, the text of unread ones: an unread
    /// article keeps its title and link. The feed that holds the most gives
    /// first, and of its articles the oldest. A failure is logged:
    /// what is stored stays whole, and the next refresh trims again.
    pub fn trim(&self) {
        let said = |line: std::fmt::Arguments<'_>| {
            td_alloc::format_in(&td_alloc::Alloc::UNLIMITED, line).unwrap_or_default()
        };
        match self.trim_to(ARTICLE_BYTES, REMEMBERED) {
            Ok(Trimmed { dropped: 0, shortened: 0 }) => {}
            Ok(Trimmed { dropped, shortened }) => crate::log::info(said(format_args!(
                "to make room, {dropped} old read articles dropped and the text of {shortened} old unread ones"
            ))),
            Err(error) => crate::log::warn(said(format_args!("articles not trimmed: {error}"))),
        }
    }

    /// `trim` to `limit` bytes, remembering `remembered` dropped articles;
    /// what it did.
    fn trim_to(&self, limit: usize, remembered: usize) -> Result<Trimmed, Untrimmed> {
        let admission = td_alloc::Alloc::UNLIMITED;
        // The writer first, so that nothing is marked unread in between.
        let mut txn = self.store.write();
        let stored = self.store.read();
        let mut total = article_bytes(&stored);
        if total <= limit {
            return Ok(Trimmed::default());
        }
        // Room for some refreshes, so that not each of them does this.
        let target = limit - limit / 8;
        let articles = stored.table(ARTICLES);
        let mut feeds: Vec<Holding<'_>> = Vec::new();
        for (url, index) in stored.table(FEED_INDEX).iter().flat_map(|t| t.iter()) {
            let hashes = td_json::parse_slice(index)
                .ok()
                .and_then(|value| hashes_from_json(&value))
                .unwrap_or_default();
            let mut held = 0usize;
            let mut read: Vec<Droppable> = Vec::new();
            let mut unread: Vec<Droppable> = Vec::new();
            for (place, hash) in hashes.iter().enumerate() {
                let key = Key::from_str(hash);
                let Some(value) = articles.as_ref().and_then(|table| table.get(&key)) else {
                    continue;
                };
                let bytes = key.len().saturating_add(value.len());
                held = held.saturating_add(bytes);
                if let Some(article) = parse_article(value) {
                    let published = datetime_sort_key(article.published.as_deref());
                    // Only its text goes, and only one longer than its notice.
                    let text = article.description.len() + article.content.len();
                    if article.read {
                        td_alloc::push_in(&admission, &mut read, (published, place, bytes))?;
                    } else if text > SHORTENED.len() {
                        td_alloc::push_in(&admission, &mut unread, (published, place, bytes))?;
                    }
                }
            }
            // The next to go is last: the oldest, or of one date the
            // earliest to arrive.
            for articles in [&mut read, &mut unread] {
                articles.sort_unstable_by_key(|&(published, place, _)| {
                    (std::cmp::Reverse(published), place)
                });
            }
            td_alloc::push_in(
                &admission,
                &mut feeds,
                Holding {
                    url,
                    hashes,
                    held,
                    read,
                    unread,
                },
            )?;
        }

        let now = td_civil_std::now_unix().max(0).to_be_bytes();
        // In the order they went.
        let mut gone: Vec<Vec<u8>> = Vec::new();
        while total > target {
            let Some(feed) = feeds
                .iter_mut()
                .filter(|feed| !feed.read.is_empty())
                .max_by_key(|feed| feed.held)
            else {
                break;
            };
            let Some((_, place, bytes)) = feed.read.pop() else {
                break;
            };
            feed.held = feed.held.saturating_sub(bytes);
            let Some(key) = feed.hashes.get(place).map(|hash| Key::from_str(hash)) else {
                continue;
            };
            // Another feed's index may have named it already.
            if txn.get(ARTICLES, &key).is_some() {
                total = total.saturating_sub(bytes);
                txn.remove(ARTICLES, &key);
                td_alloc::push_in(&admission, &mut gone, key)?;
            }
        }
        // Read ones were not enough: old unread ones give their text.
        let mut shortened = 0usize;
        let enough = if total > limit { target } else { limit };
        while total > enough {
            let Some(feed) = feeds
                .iter_mut()
                .filter(|feed| !feed.unread.is_empty())
                .max_by_key(|feed| feed.held)
            else {
                break;
            };
            let Some((_, place, bytes)) = feed.unread.pop() else {
                break;
            };
            let Some(hash) = feed.hashes.get(place) else {
                continue;
            };
            let key = Key::from_str(hash);
            let Some(value) = txn.get(ARTICLES, &key) else {
                feed.held = feed.held.saturating_sub(bytes);
                continue;
            };
            let holds = key.len().saturating_add(value.len());
            // Another feed's index may have named it already.
            if holds != bytes {
                feed.held = feed.held.saturating_sub(bytes.saturating_sub(holds));
                continue;
            }
            let Some(article) = parse_article(value) else {
                continue;
            };
            let short = Article {
                description: String::new(),
                content: SHORTENED.into(),
                ..article
            }
            .to_json()
            .to_vec();
            let freed = bytes.saturating_sub(key.len().saturating_add(short.len()));
            txn.insert(ARTICLES, &key, &short);
            feed.held = feed.held.saturating_sub(freed);
            total = total.saturating_sub(freed);
            shortened += 1;
        }
        let dropped = gone.len();
        if dropped == 0 && shortened == 0 {
            return Ok(Trimmed::default());
        }
        for feed in feeds.iter_mut().filter(|_| dropped > 0) {
            let before = feed.hashes.len();
            feed.hashes
                .retain(|hash| txn.get(ARTICLES, &Key::from_str(hash)).is_some());
            if let Some(url) = Key::as_str(feed.url).filter(|_| feed.hashes.len() != before) {
                insert_json(&mut txn, FEED_INDEX, url, &hashes_to_json(&feed.hashes));
            }
        }
        // One trim may drop more than are remembered: the last to go are.
        let latest = dropped.saturating_sub(remembered);
        let gone = gone.get(latest..).unwrap_or_default();
        if let Some(table) = stored.table(DROPPED) {
            let excess = table
                .len()
                .saturating_add(gone.len())
                .saturating_sub(remembered);
            let mut known: Vec<(&[u8], &[u8])> = Vec::new();
            for (key, when) in table.iter().filter(|_| excess > 0) {
                td_alloc::push_in(&admission, &mut known, (when, key))?;
            }
            known.sort_unstable();
            for (_, key) in known.iter().take(excess) {
                txn.remove(DROPPED, key);
            }
        }
        for key in gone {
            txn.insert(DROPPED, key, &now);
        }
        drop(feeds);
        drop(stored);
        txn.commit()?;
        Ok(Trimmed { dropped, shortened })
    }

    /// What the stored articles take when that is over the limit, which
    /// after a `trim` only the titles and links of unread ones do.
    pub fn over_limit(&self) -> Option<usize> {
        Some(article_bytes(&self.store.read())).filter(|&bytes| bytes > ARTICLE_BYTES)
    }

    /// Apply the whole selection to the current versions in one transaction.
    /// An article `trim` dropped is read, and stays so.
    pub fn mark_read(
        &self,
        hashes: impl IntoIterator<Item = impl AsRef<str>>,
        read: bool,
    ) -> Result<usize, String> {
        let mut txn = self.store.write();
        if self.store.finished.load(Ordering::Relaxed) {
            return Err("td-news is closing".into());
        }
        let mut changed = 0;
        for hash in hashes {
            let hash = hash.as_ref();
            let key = Key::from_str(hash);
            let Some(mut article) = txn.get(ARTICLES, &key).and_then(parse_article) else {
                if txn.get(DROPPED, &key).is_none() {
                    return Err(format!("article not found: {hash}"));
                }
                if read {
                    continue;
                }
                return Err(NOT_KEPT.into());
            };
            if article.read != read {
                changed += 1;
                article.read = read;
                insert_json(&mut txn, ARTICLES, hash, &article.to_json());
            }
        }
        txn.commit().map_err(|error| format!("{error}"))?;
        Ok(changed)
    }

    /// Writes the marks that still wait for the worker as the reader
    /// closes, each article's own, since the process ends without waiting
    /// for a fetch the worker may be in. The worker then marks nothing
    /// more: what it has queued is older. An article no longer stored is
    /// passed over.
    pub fn finish<'a>(
        &self,
        marks: impl Iterator<Item = (&'a str, bool)>,
    ) -> Result<(), td_kv::Error> {
        let mut txn = self.store.write();
        self.store.finished.store(true, Ordering::Relaxed);
        for (hash, read) in marks {
            let kept = txn.get(ARTICLES, &Key::from_str(hash));
            let Some(article) = kept.and_then(parse_article).filter(|a| a.read != read) else {
                continue;
            };
            let marked = Article { read, ..article };
            insert_json(&mut txn, ARTICLES, hash, &marked.to_json());
        }
        txn.commit()
    }

    pub fn list_feed_urls(&self) -> Vec<String> {
        let mut urls = Vec::<String>::new();
        let txn = self.store.read();
        for name in [FEED_INDEX, FEEDS] {
            if let Some(table) = txn.table(name) {
                for (key, _) in table.iter() {
                    if let Some(url) = Key::as_str(key) {
                        urls.push(url.to_string());
                    }
                }
            }
        }

        urls.sort();
        urls.dedup();
        urls
    }

    pub fn list_feed_articles(&self, feed_url: &str) -> Vec<Article> {
        self.get_feed_index(feed_url)
            .unwrap_or_default()
            .iter()
            .filter_map(|hash| self.get_article(hash))
            .collect()
    }

    pub fn list_all_articles(&self) -> Vec<Article> {
        let mut articles = Vec::new();
        for url in self.list_feed_urls() {
            articles.extend(self.list_feed_articles(&url));
        }
        articles
    }

    pub fn list_unread_articles(&self) -> Vec<Article> {
        self.list_all_articles()
            .into_iter()
            .filter(|a| !a.read)
            .collect()
    }
}

/// Open the store, and say why it had to replace the file if it did.
///
/// A crash leaves a short tail, which the store repairs itself; anything
/// else is damage, or another format entirely (the redb cache, under a name
/// someone passed on the command line). The cache is derived data, so an
/// unreadable one is thrown away rather than reported to a person who could
/// do nothing with the news. Split from `open_at` because the caller is what
/// logs, and a test wants the answer rather than a log line.
fn open_store(path: &Path) -> Result<(Store, Option<String>), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create cache dir: {}", e))?;
    }
    match Store::open(path) {
        Ok(store) => Ok((store, None)),
        Err(td_kv::Error::Corrupt(why)) => {
            std::fs::remove_file(path)
                .map_err(|e| format!("remove unreadable cache {}: {}", path.display(), e))?;
            let store =
                Store::open(path).map_err(|e| format!("open cache {}: {}", path.display(), e))?;
            Ok((store, Some(why)))
        }
        Err(e) => Err(format!("open cache {}: {}", path.display(), e)),
    }
}

/// `td-news` under the cache home, or why there is none.
fn cache_dir() -> Result<PathBuf, String> {
    td_ui::xdg::from_env(td_ui::xdg::Base::Cache)
        .map(|dir| dir.join("td-news"))
        .ok_or_else(|| td_ui::xdg::Base::Cache.missing())
}

/// What a person who opens or marks a dropped article is told.
pub const NOT_KEPT: &str = "This article was read and is no longer kept";

fn parse_article(value: &[u8]) -> Option<Article> {
    Article::from_json(&td_json::parse_slice(value).ok()?)
}

/// The stored articles' keys and JSON, in bytes.
fn article_bytes(stored: &ReadTxn) -> usize {
    stored.table(ARTICLES).map_or(0, |table| {
        table.iter().fold(0usize, |total, (key, value)| {
            total.saturating_add(key.len()).saturating_add(value.len())
        })
    })
}

fn insert_json(txn: &mut WriteTxn<'_>, table: &str, key: &str, value: &Json) {
    txn.insert(table, &Key::from_str(key), &value.to_vec());
}

impl Clone for Cache {
    fn clone(&self) -> Self {
        Cache {
            store: Arc::clone(&self.store),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::tempdir;

    const FEED_URL: &str = "https://example.com/feed";
    const FEED_NAME: &str = "Example Feed";

    #[test]
    fn refresh_batch_inserts_articles_and_summarizes_feed() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        let summaries = cache
            .apply_refresh_batch(&[FeedRefresh {
                url: FEED_URL.to_string(),
                name: FEED_NAME.to_string(),
                title: FEED_NAME.to_string(),
                fetched_at: "2026-04-30 10:00:00".to_string(),
                articles: vec![article("a1", false)],
            }])
            .expect("refresh");

        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].new_articles, 1);
        assert_eq!(summaries[0].total, 1);
        assert_eq!(summaries[0].unread, 1);
        assert!(cache.get_article("a1").is_some());
        assert_eq!(cache.get_feed_index(FEED_URL).unwrap(), vec!["a1"]);
    }

    #[test]
    fn refresh_batch_preserves_existing_read_state() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        cache.put_articles(&[article("a1", true)]);
        cache.put_feed_index(FEED_URL, &["a1".to_string()]);

        let summaries = cache
            .apply_refresh_batch(&[FeedRefresh {
                url: FEED_URL.to_string(),
                name: FEED_NAME.to_string(),
                title: FEED_NAME.to_string(),
                fetched_at: "2026-04-30 10:00:00".to_string(),
                articles: vec![article("a1", false)],
            }])
            .expect("refresh");

        assert_eq!(summaries[0].new_articles, 0);
        assert_eq!(summaries[0].unread, 0);
        assert!(cache.get_article("a1").unwrap().read);
    }

    /// The three tables move together: a batch is one transaction, and what
    /// a second process opens is either all of it or none.
    #[test]
    fn a_batch_survives_being_closed_and_opened_again() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("test.tdkv");
        {
            let cache = Cache::open_at(path.clone()).expect("cache");
            cache
                .apply_refresh_batch(&[FeedRefresh {
                    url: FEED_URL.to_string(),
                    name: FEED_NAME.to_string(),
                    title: FEED_NAME.to_string(),
                    fetched_at: "2026-04-30 10:00:00".to_string(),
                    articles: vec![article("a1", false), article("a2", true)],
                }])
                .expect("refresh");
        }
        let cache = Cache::open_at(path).expect("reopen");
        assert_eq!(cache.list_feed_urls(), vec![FEED_URL.to_string()]);
        assert_eq!(
            cache.get_feed_index(FEED_URL).unwrap(),
            vec!["a2".to_string(), "a1".to_string()]
        );
        assert!(cache.get_article("a2").unwrap().read);
        assert_eq!(
            cache.get_feed_meta(FEED_URL).unwrap().last_fetched,
            "2026-04-30 10:00:00"
        );
    }

    /// A file that is not this store at all — the old redb cache is one —
    /// is thrown away and replaced rather than reported. The cache is
    /// derived data; there is nothing a person could do with the news.
    /// `open_store` rather than `open_at`, because `open_at` logs, and the
    /// first test in a process to log fixes where every later one writes.
    #[test]
    fn an_unreadable_cache_is_replaced_with_an_empty_one() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("test.tdkv");
        std::fs::write(&path, b"redb\x00not this format at all").expect("write");
        let (store, replaced) = open_store(&path).expect("open");
        assert!(replaced.is_some(), "the unreadable file was read");
        let cache = Cache {
            store: Arc::new(store.into()),
        };
        assert!(cache.list_feed_urls().is_empty());
        assert!(path.is_file());
        cache.put_articles(&[article("a1", false)]);
        assert!(cache.get_article("a1").is_some());

        // A store this one wrote opens without being replaced.
        drop(cache);
        let (_, replaced) = open_store(&path).expect("reopen");
        assert!(replaced.is_none());
    }

    #[test]
    fn a_failed_folder_mark_preserves_every_article_and_can_be_retried() {
        let dir = tempdir().unwrap();
        let path = dir.join("cache.tdkv");
        let cache = Cache::open_at(path.clone()).unwrap();
        cache.put_articles(&[article("a", false), article("b", false)]);
        assert!(cache.mark_read(["a", "absent"], true).is_err());
        drop(cache);
        let cache = Cache::open_at(path.clone()).unwrap();
        assert!(!cache.get_article("a").unwrap().read);
        cache.mark_read(["a", "b"], true).unwrap();
        drop(cache);
        let cache = Cache::open_at(path).unwrap();
        assert!(cache.get_article("a").unwrap().read && cache.get_article("b").unwrap().read);
    }

    /// An article of `kib` KiB, published `day` days into June 2026.
    fn sized(hash: &str, read: bool, day: u32, kib: usize) -> Article {
        Article {
            content: "x".repeat(kib << 10),
            published: Some(format!("2026-06-{day:02} 09:00:00")),
            ..article(hash, read)
        }
    }

    fn refresh(url: &str, articles: Vec<Article>) -> FeedRefresh {
        FeedRefresh {
            url: url.to_string(),
            name: FEED_NAME.to_string(),
            title: FEED_NAME.to_string(),
            fetched_at: "2026-06-30 10:00:00".to_string(),
            articles,
        }
    }

    fn hashes(cache: &Cache, url: &str) -> Vec<String> {
        let mut hashes = cache.get_feed_index(url).unwrap();
        hashes.sort();
        hashes
    }

    /// The oldest read articles go, an unread one never does, and an
    /// article the feed still carries does not come back as unread.
    #[test]
    fn a_trim_drops_the_oldest_read_articles_and_a_refresh_leaves_them_dropped() {
        let dir = tempdir().unwrap();
        let path = dir.join("cache.tdkv");
        let cache = Cache::open_at(path.clone()).unwrap();
        let carried = || {
            vec![
                sized("new", true, 9, 10),
                sized("old", true, 2, 10),
                sized("unread", false, 1, 10),
                sized("older", true, 1, 10),
            ]
        };
        cache
            .apply_refresh_batch(&[refresh(FEED_URL, carried())])
            .unwrap();
        assert_eq!(
            cache.trim_to(64 << 10, 8).unwrap().dropped,
            0,
            "under the limit"
        );
        assert_eq!(cache.trim_to(30 << 10, 8).unwrap().dropped, 2);
        drop(cache);
        let cache = Cache::open_at(path).unwrap();
        assert_eq!(hashes(&cache, FEED_URL), ["new", "unread"]);
        assert!(cache.get_article("old").is_none() && cache.get_article("older").is_none());

        let summaries = cache
            .apply_refresh_batch(&[refresh(FEED_URL, carried())])
            .unwrap();
        assert_eq!(summaries[0].new_articles, 0);
        assert_eq!((summaries[0].total, summaries[0].unread), (2, 1));
        assert_eq!(hashes(&cache, FEED_URL), ["new", "unread"]);

        // Nothing left but what is unread: that stays, over the limit.
        assert_eq!(cache.trim_to(1 << 10, 8).unwrap().dropped, 1);
        assert_eq!(cache.trim_to(1 << 10, 8).unwrap().dropped, 0);
        assert_eq!(hashes(&cache, FEED_URL), ["unread"]);
    }

    /// The feed that holds the most gives first, so a busy one does not
    /// push out what a quiet one published long ago.
    #[test]
    fn a_trim_takes_from_the_feed_that_holds_the_most() {
        const QUIET: &str = "https://example.com/quiet";
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
        let busy = (10..20)
            .map(|day| sized(&format!("busy{day}"), true, day, 10))
            .collect();
        cache
            .apply_refresh_batch(&[
                refresh(QUIET, vec![sized("quiet", true, 1, 10)]),
                refresh(FEED_URL, busy),
            ])
            .unwrap();
        assert_eq!(cache.trim_to(60 << 10, 64).unwrap().dropped, 6);
        assert_eq!(hashes(&cache, QUIET), ["quiet"]);
        assert_eq!(
            hashes(&cache, FEED_URL),
            ["busy16", "busy17", "busy18", "busy19"]
        );
    }

    /// An article of two feeds whose text went through the one counts for
    /// the other no more, which would give more of its own for it.
    #[test]
    fn a_shortened_article_counts_for_neither_of_its_feeds() {
        const OTHER: &str = "https://example.com/other";
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
        cache
            .apply_refresh_batch(&[
                refresh(
                    FEED_URL,
                    vec![
                        sized("both", false, 1, 10),
                        sized("a2", false, 2, 10),
                        sized("a3", false, 3, 10),
                        sized("a4", false, 4, 10),
                        sized("a5", false, 5, 5),
                    ],
                ),
                refresh(
                    OTHER,
                    vec![sized("b2", false, 2, 10), sized("b3", false, 3, 10)],
                ),
            ])
            .unwrap();
        // A refresh gives an article to one feed; an index may name it twice.
        cache.put_feed_index(OTHER, &["b3", "b2", "both"].map(String::from));
        // 45 and 30 KiB: `both` and a2 go, then a3 of the 25 left before
        // b2 of the 20.
        assert_eq!(cache.trim_to(46 << 10, 8).unwrap().shortened, 3);
        for (hash, short) in [("both", true), ("a2", true), ("a3", true), ("b2", false)] {
            let article = cache.get_article(hash).unwrap();
            assert_eq!(article.content == SHORTENED, short, "{hash}");
        }
    }

    /// Undated articles of one feed go by arrival, the earliest first.
    #[test]
    fn undated_articles_go_in_the_order_they_arrived() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
        for hash in ["first", "second", "third"] {
            let undated = Article {
                published: None,
                ..sized(hash, true, 1, 10)
            };
            cache
                .apply_refresh_batch(&[refresh(FEED_URL, vec![undated])])
                .unwrap();
        }
        assert_eq!(cache.trim_to(25 << 10, 8).unwrap().dropped, 1);
        assert_eq!(hashes(&cache, FEED_URL), ["second", "third"]);
    }

    /// A selection may name an article dropped since it was shown: marking
    /// it read changes nothing and refuses nothing.
    #[test]
    fn a_mark_skips_a_dropped_article_and_marks_the_rest() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
        cache
            .apply_refresh_batch(&[refresh(
                FEED_URL,
                vec![sized("gone", true, 1, 10), sized("kept", false, 2, 10)],
            )])
            .unwrap();
        assert_eq!(cache.trim_to(15 << 10, 8).unwrap().dropped, 1);
        assert_eq!(cache.mark_read(["gone", "kept"], true).unwrap(), 1);
        assert!(cache.get_article("kept").unwrap().read);
        assert_eq!(cache.mark_read(["gone"], false).unwrap_err(), NOT_KEPT);
        assert!(cache.mark_read(["never"], true).is_err());
    }

    #[test]
    fn only_the_latest_dropped_articles_are_remembered() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
        let mut txn = cache.store.write();
        for age in 1..=4i64 {
            let key = Key::from_str(&format!("gone{age}"));
            txn.insert(DROPPED, &key, &(1_000 - age).to_be_bytes());
        }
        txn.commit().unwrap();
        cache
            .apply_refresh_batch(&[refresh(FEED_URL, vec![sized("now", true, 1, 10)])])
            .unwrap();
        assert_eq!(cache.trim_to(1 << 10, 3).unwrap().dropped, 1);
        let stored = cache.store.read();
        let known: Vec<_> = stored
            .table(DROPPED)
            .unwrap()
            .iter()
            .filter_map(|(key, _)| Key::as_str(key))
            .collect();
        assert_eq!(known, ["gone1", "gone2", "now"]);
    }

    /// One trim that drops more than are remembered keeps to that too, on
    /// a store that has remembered none and on one that has.
    #[test]
    fn one_trim_remembers_no_more_than_the_latest_it_dropped() {
        for before in [0, 2] {
            let dir = tempdir().unwrap();
            let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
            let mut txn = cache.store.write();
            for n in 0..before {
                let key = Key::from_str(&format!("before{n}"));
                txn.insert(DROPPED, &key, &1i64.to_be_bytes());
            }
            txn.commit().unwrap();
            let read = (1..=5).map(|day| sized(&format!("day{day}"), true, day, 10));
            cache
                .apply_refresh_batch(&[refresh(FEED_URL, read.collect())])
                .unwrap();
            assert_eq!(cache.trim_to(1 << 10, 3).unwrap().dropped, 5);
            assert!(hashes(&cache, FEED_URL).is_empty());
            let stored = cache.store.read();
            let known: Vec<_> = stored
                .table(DROPPED)
                .unwrap()
                .iter()
                .filter_map(|(key, _)| Key::as_str(key))
                .collect();
            assert_eq!(known, ["day3", "day4", "day5"], "{before} before");
        }
    }

    /// A refresh trims by itself, to the limit the README states.
    #[test]
    fn a_refresh_over_the_limit_trims() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache.tdkv")).unwrap();
        let read = (1..=10).map(|day| sized(&format!("a{day}"), true, day, 1 << 10));
        let summaries = cache
            .apply_refresh_batch(&[refresh(FEED_URL, read.collect())])
            .unwrap();
        assert_eq!((summaries[0].new_articles, summaries[0].total), (10, 6));
        assert!(cache.over_limit().is_none());
        let unread = (1..=9).map(|day| sized(&format!("u{day}"), false, day, 1 << 10));
        cache
            .apply_refresh_batch(&[refresh(FEED_URL, unread.collect())])
            .unwrap();
        // Every unread article stays; the oldest of them give their text,
        // for good, though the feed still carries it.
        assert!(cache.over_limit().is_none());
        let unread = (1..=9).map(|day| sized(&format!("u{day}"), false, day, 1 << 10));
        let summaries = cache
            .apply_refresh_batch(&[refresh(FEED_URL, unread.collect())])
            .unwrap();
        assert_eq!((summaries[0].new_articles, summaries[0].unread), (0, 9));
        for day in 1..=9 {
            let article = cache.get_article(&format!("u{day}")).unwrap();
            assert_eq!(article.content == SHORTENED, day <= 3, "{day}");
            assert!(!article.read && !article.title.is_empty() && !article.link.is_empty());
        }
        // What has no text left to give is said at the start.
        let mut txn = cache.store.write();
        for n in 0..=(ARTICLE_BYTES >> 20) {
            let long = Article {
                title: "t".repeat(1 << 20),
                ..article(&format!("long{n}"), false)
            };
            insert_json(&mut txn, ARTICLES, &long.hash, &long.to_json());
        }
        txn.commit().unwrap();
        cache.trim();
        assert!(cache.over_limit().is_some_and(|bytes| bytes > 9 << 20));
    }

    fn article(hash: &str, read: bool) -> Article {
        Article {
            hash: hash.to_string(),
            title: format!("Article {}", hash),
            link: format!("https://example.com/{}", hash),
            description: "desc".to_string(),
            content: "content".to_string(),
            published: Some("2026-04-30 09:00:00".to_string()),
            feed_name: FEED_NAME.to_string(),
            read,
        }
    }
}
