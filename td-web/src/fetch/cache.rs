//! A small history cache for explicitly fresh public documents. Every hit
//! goes back through normal page admission, parsing and script policy.
use super::*;
use std::sync::Mutex;
use std::time::Duration;
use td_alloc::{Budget, BudgetShared};

const LIMIT: usize = 4 << 20;
const PER_PAGE: usize = 1 << 20;
const ENTRIES: usize = 8;

pub(crate) type Shared = BudgetShared<Cache>;

pub(crate) struct Access {
    shared: Shared,
    history: bool,
}

impl Access {
    pub(crate) fn new(cache: &Shared, history: bool) -> Option<Self> {
        Some(Self {
            shared: cache.try_clone().ok()?,
            history,
        })
    }

    pub(super) fn get(
        &self,
        url: &str,
        request: (Resent, u64),
        anonymous: bool,
        stopped: &dyn Fn() -> bool,
        load: impl FnOnce() -> Result<Reply, String>,
    ) -> Result<Reply, String> {
        self.shared
            .get(url, request, self.history, anonymous, stopped, load)
    }
}

pub(crate) struct Cache {
    memory: Budget,
    entries: Mutex<Option<[Option<Page>; ENTRIES]>>,
}

struct Page {
    url: td_alloc::BudgetString,
    request: (Resent, u64),
    expires: Instant,
    since: u64,
    until: u64,
    reply: Reply,
    _charge: td_alloc::Charge,
}

fn seconds(text: &str) -> Option<u64> {
    text.bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| text.parse().ok())?
}

fn freshness(reply: &Reply, now: u64) -> Option<Duration> {
    // A cached hit would need its own long header allowance.
    if reply.status != 200 || reply.location_room.is_some() || reply.header_room.is_some() {
        return None;
    }
    let mut lifetime = None;
    let mut public = false;
    let mut age = None;
    let mut date = None;
    for (name, value) in &reply.headers {
        match name.as_str() {
            "cache-control" => {
                for token in value.split(',').map(str::trim) {
                    if token.eq_ignore_ascii_case("public") {
                        public = true;
                    } else if token.eq_ignore_ascii_case("immutable")
                        || token.eq_ignore_ascii_case("must-revalidate")
                    {
                        continue;
                    } else {
                        let (key, value) = token.split_once('=')?;
                        if !key.eq_ignore_ascii_case("max-age") || lifetime.is_some() {
                            return None;
                        }
                        lifetime = Some(seconds(value)?);
                    }
                }
            }
            // A paused navigation may have only its first frame.
            "content-length" if seconds(value.trim())? != reply.body.len() as u64 => return None,
            "age" if age.is_none() => age = Some(seconds(value.trim())?),
            "date" if date.is_none() => {
                date = Some(u64::try_from(cookies::cookie_date(value)?).ok()?)
            }
            "age"
            | "date"
            | "vary"
            | "pragma"
            | "set-cookie"
            | "content-range"
            | "www-authenticate"
            | "content-disposition"
            | "clear-site-data" => return None,
            _ => {}
        }
    }
    let age = age
        .unwrap_or(0)
        .max(now.saturating_sub(date.unwrap_or(now)));
    let left = lifetime?.saturating_sub(age).min(300);
    (public && left > 0).then(|| Duration::from_secs(left))
}

fn copy(budget: &Budget, source: &Reply) -> Option<Reply> {
    let mut headers = td_alloc::with_capacity_in(budget, source.headers.len()).ok()?;
    for (name, value) in &source.headers {
        td_alloc::push_in(
            budget,
            &mut headers,
            (
                td_alloc::string_in(budget, name).ok()?,
                td_alloc::string_in(budget, value).ok()?,
            ),
        )
        .ok()?;
    }
    Some(Reply {
        status: source.status,
        headers,
        body: td_alloc::copy_vec(budget, &source.body).ok()?,
        location_room: None,
        header_room: None,
    })
}

impl Cache {
    // A superseded worker may still own an Access while blocked in I/O.
    pub(crate) fn retire(slot: &mut Option<Shared>) {
        if let Some(cache) = slot.take() {
            if let Ok(mut entries) = cache.entries.lock() {
                *entries = None;
            }
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(rows) = entries.as_mut() {
                *rows = [const { None }; ENTRIES];
            }
        }
    }

    pub(crate) fn new(root: &Budget) -> Option<Shared> {
        let memory = root.child(LIMIT).ok()?;
        BudgetShared::new(
            root,
            Self {
                memory,
                entries: Mutex::new(Some([const { None }; ENTRIES])),
            },
        )
        .ok()
    }

    pub(super) fn get(
        &self,
        url: &str,
        request: (Resent, u64),
        history: bool,
        anonymous: bool,
        stopped: &dyn Fn() -> bool,
        load: impl FnOnce() -> Result<Reply, String>,
    ) -> Result<Reply, String> {
        let start = (Instant::now(), cookies::now());
        if let Ok(mut rows) = self.entries.lock() {
            for row in rows.iter_mut().flatten() {
                if let Some(page) = row.as_ref().filter(|page| page.url.as_str() == url) {
                    if history
                        && anonymous
                        && page.request == request
                        && start.0 < page.expires
                        && (page.since..page.until).contains(&start.1)
                    {
                        if let Some(hit) = copy(&self.memory, &page.reply) {
                            return Ok(hit);
                        }
                    }
                    *row = None;
                }
            }
        }
        let reply = load()?;
        if anonymous && url.starts_with("https://") {
            self.store(url, request, &reply, start, stopped);
        }
        Ok(reply)
    }

    fn store(
        &self,
        url: &str,
        request: (Resent, u64),
        reply: &Reply,
        start: (Instant, u64),
        stopped: &dyn Fn() -> bool,
    ) -> Option<()> {
        let lifetime = freshness(reply, cookies::now())?;
        let expires = start.0.checked_add(lifetime)?;
        let until = start.1.checked_add(lifetime.as_secs())?;
        let now = Instant::now();
        let size = reply
            .headers
            .iter()
            .fold(reply.body.len(), |size, (key, value)| {
                size.saturating_add(key.len())
                    .saturating_add(value.len())
                    .saturating_add(128)
            });
        if size > PER_PAGE || now >= expires {
            return None;
        }
        let mut entries = self.entries.lock().ok()?;
        let rows = entries.as_mut()?;
        if stopped() {
            return None;
        }
        for row in rows.iter_mut() {
            if row
                .as_ref()
                .is_some_and(|page| page.expires <= now || page.url.as_str() == url)
            {
                *row = None;
            }
        }
        rows.rotate_right(1);
        let slot = rows.first_mut()?;
        *slot = None;
        let need = size.saturating_add(url.len());
        for row in rows.iter_mut().rev() {
            if self.memory.limit().saturating_sub(self.memory.used()) >= need {
                break;
            }
            *row = None;
        }
        let page = Page {
            _charge: self.memory.charge(size).ok()?,
            url: td_alloc::BudgetString::copy(&self.memory, url).ok()?,
            request,
            expires,
            since: start.1,
            until,
            reply: copy(&self.memory, reply)?,
        };
        *rows.first_mut()? = Some(page);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn browser_response_charges_excess_bytes_and_short_field_count() {
        use td_fetch_client::ReplySink;
        for (count, size, charged) in [
            (8, 8000, false),
            (32, 8000, true),
            (63, 1, false),
            (64, 1, true),
        ] {
            let budget = Budget::new(1 << 20).unwrap();
            let before = budget.used();
            let mut reply = Reply {
                status: 200,
                ..Reply::default()
            };
            let mut sink = BrowserSink::new(&mut reply, &budget);
            sink.header("cache-control", "public, max-age=300").unwrap();
            let value = "x".repeat(size);
            for _ in 0..count {
                sink.header("x", &value).unwrap();
            }
            assert_eq!(freshness(&reply, 0).is_none(), charged, "{count} by {size}");
            assert_eq!(budget.used() > before, charged);
            assert!(budget.used() - before >= (count * size).saturating_sub(64 << 10));
            drop(reply);
            assert_eq!(budget.used(), before);
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_late_worker_cannot_repopulate_retired_entries() {
        let root = Budget::new(8 << 20).unwrap();
        let mut slot = Cache::new(&root);
        let cache = slot.as_ref().unwrap().try_clone().unwrap();
        let worker = Access::new(&cache, false).unwrap();
        let reply = worker.get(
            "https://a.example/",
            (Context::SameSite.into(), 0),
            true,
            &|| false,
            || {
                Cache::retire(&mut slot);
                Ok(Reply {
                    status: 200,
                    headers: vec![("cache-control".into(), "public, max-age=300".into())],
                    ..Reply::default()
                })
            },
        );
        assert!(reply.is_ok() && slot.is_none());
        assert!(cache.entries.lock().unwrap().is_none());
    }

    #[test]
    fn explicit_freshness_accounts_for_age_and_refuses_ambiguous_responses() {
        let reply = |name: &str, value: &str| Reply {
            status: 200,
            headers: vec![
                ("cache-control".into(), "PUBLIC, max-age=90".into()),
                (name.into(), value.into()),
            ],
            ..Reply::default()
        };
        assert_eq!(
            freshness(&reply("age", "10"), 50),
            Some(Duration::from_secs(80))
        );
        for (name, value) in [
            ("date", "Sun, 06 Nov 1994 08:49:37 GMT"),
            ("age", "90"),
            ("cache-control", "private"),
            ("cache-control", "max-age=1"),
            ("vary", "Accept"),
            ("set-cookie", "x=1"),
            ("content-length", "104857600"),
            ("age", "bad"),
        ] {
            assert!(
                freshness(&reply(name, value), 2_000_000_000).is_none(),
                "{name}"
            );
        }
    }
}
