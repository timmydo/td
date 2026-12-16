//! Gather scripts on the navigation thread or an import worker.
use super::{
    blocking, cookies, fetch, Ask, Blocking, Kind, Reference, Screen, Site, Slots, Tally, Url, TICK,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_alloc::BudgetString;
use td_charset::Encoding;
use td_js_web::{
    script::{check_strict_response, ModuleSource},
    ImportRequest, Prepared,
};

const WAIT: Duration = Duration::from_secs(30);
pub(crate) const MAX_SOURCES: usize = 32;
const MAX_SOURCE: u64 = 4 << 20;
// Each navigation has at most one script request in flight.
const _: () = assert!(crate::app::MAX_WORKERS <= 4);

fn resolve(base: &Url, reference: &str) -> Option<Url> {
    if reference.len() > td_url::MAX_URL {
        return None;
    }
    match td_url::resolve(base, reference).ok()? {
        Reference::Fetch { url, .. } => Some(url),
        _ => None,
    }
}

pub(super) fn source(reply: &fetch::Reply, page: Encoding) -> Option<&str> {
    check_strict_response(
        reply.status,
        reply.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    )
    .ok()?;
    if reply.body.len() as u64 > MAX_SOURCE {
        return None;
    }
    let mime = reply.header("content-type")?;
    let mut utf8 = page == Encoding::Utf8;
    let mut declared = false;
    for param in mime.split(';').skip(1) {
        let param = param.trim_matches([' ', '\t']);
        if param.is_empty() {
            continue;
        }
        let (name, value) = param.split_once('=')?;
        let label = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(value);
        if declared
            || !name.eq_ignore_ascii_case("charset")
            || label.contains([' ', '\t'])
            || Encoding::for_label(label.as_bytes()) != Some(Encoding::Utf8)
        {
            return None;
        }
        declared = true;
        utf8 = true;
    }
    let body = std::str::from_utf8(&reply.body).ok()?;
    if let Some(source) = body.strip_prefix('\u{feff}') {
        return Some(source);
    }
    (utf8 || (page == Encoding::Windows1252 && body.is_ascii())).then_some(body)
}

// Classics and the entire module graph share one request counter and
// deadline. Copy out the source before letting the slot go.
struct Loader<'a> {
    screen: Screen<'a>,
    fetcher: &'a dyn fetch::Fetcher,
    cookies: &'a cookies::Cookies,
    site: &'a Site,
    // An import worker already holds one slot for its graph.
    slots: Option<&'a Slots>,
    origin: &'a str,
    base: Option<&'a Url>,
    encoding: Encoding,
    deadline: Instant,
    stopped: &'a AtomicBool,
    attempts: usize,
}

impl Loader<'_> {
    fn load(
        &mut self,
        url: Url,
        encoding: Encoding,
        supply: impl FnOnce(&Url, &str) -> bool,
    ) -> Option<bool> {
        if self.attempts >= MAX_SOURCES || url.origin() != self.origin {
            return None;
        }
        self.attempts += 1;
        let _slot = loop {
            if self.cancelled() {
                return None;
            }
            let Some(slots) = self.slots else {
                break None;
            };
            if let Some(slot) = slots.take_script() {
                break Some(slot);
            }
            std::thread::sleep(TICK);
        };
        let ask = Ask {
            public: true,
            accept: "*/*",
            limit: MAX_SOURCE,
            deadline: Some(self.deadline),
        };
        let loaded = fetch::subresource_bound(
            &self.screen,
            self.fetcher,
            self.cookies,
            self.site,
            false,
            url,
            ask,
            &|| self.cancelled(),
            Some(self.origin),
        )
        .ok()?;
        let text = source(&loaded.reply, encoding)?;
        (!self.cancelled()).then(|| supply(&loaded.url, text))
    }

    fn copy(
        &mut self,
        url: &str,
        encoding: Encoding,
        final_url: &mut BudgetString,
        body: &mut BudgetString,
    ) -> bool {
        let Ok(url) = Url::parse(url) else {
            return false;
        };
        self.load(url, encoding, |at, text| {
            body.clear();
            serialize(at, final_url) && body.try_push_str(text).is_ok()
        })
        .unwrap_or(false)
    }
}

fn serialize(url: &Url, out: &mut BudgetString) -> bool {
    out.clear();
    out.try_push_str(url.origin()).is_ok() && out.try_push_str(url.path_and_query()).is_ok()
}

impl ModuleSource for Loader<'_> {
    fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || Instant::now() >= self.deadline
    }

    fn resolve(
        &mut self,
        referrer: Option<&str>,
        reference: &str,
        _entry: bool,
        out: &mut BudgetString,
    ) -> bool {
        if self.cancelled() || reference.contains('#') {
            return false;
        }
        let parent;
        let base = match referrer {
            Some(text) => {
                let Ok(url) = Url::parse(text) else {
                    return false;
                };
                if url.origin() != self.origin {
                    return false;
                }
                parent = url;
                &parent
            }
            None => {
                let Some(base) = self.base else {
                    return false;
                };
                base
            }
        };
        resolve(base, reference)
            .is_some_and(|url| url.origin() == self.origin && serialize(&url, out))
    }

    fn fetch(&mut self, url: &str, final_url: &mut BudgetString, body: &mut BudgetString) -> bool {
        self.copy(url, Encoding::Utf8, final_url, body)
    }

    fn fetch_classic(
        &mut self,
        url: &str,
        final_url: &mut BudgetString,
        body: &mut BudgetString,
    ) -> bool {
        self.copy(url, self.encoding, final_url, body)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn gather(
    blocking: &Blocking,
    tally: &Tally,
    fetcher: &fetch::Shared,
    cookies: &cookies::Shared,
    slots: &Slots,
    page: &Url,
    prepared: &mut Prepared,
    encoding: Encoding,
    stopped: &AtomicBool,
) {
    if !page.https {
        return;
    }
    let deadline = Instant::now() + WAIT;
    let Ok(site) = Site::of(page, prepared.budget()) else {
        return;
    };
    let Ok(text) = blocking::page_text(page, prepared.budget()) else {
        return;
    };
    let screen = Screen::subresource(
        blocking,
        Some(tally),
        Kind::Script,
        text.as_str(),
        site.host(),
    );
    let resolved;
    let base = match prepared.base() {
        None => Some(page),
        Some(reference) => {
            resolved = resolve(page, reference);
            resolved.as_ref()
        }
    };
    let mut loader = Loader {
        screen,
        fetcher: fetcher.as_ref(),
        cookies,
        site: &site,
        slots: Some(slots),
        origin: page.origin(),
        base,
        encoding,
        deadline,
        stopped,
        attempts: 0,
    };
    if let Some(base) = base {
        while loader.attempts < MAX_SOURCES && !loader.cancelled() {
            let Some((node, reference)) = prepared.next_source() else {
                break;
            };
            let Some(url) = resolve(base, reference) else {
                continue;
            };
            if loader.load(url, encoding, |at, body| {
                blocking::page_text(at, prepared.budget())
                    .is_ok_and(|text| prepared.supply_at(node, body, &text))
            }) == Some(false)
            {
                break;
            }
        }
    }
    // Prepared retains any termination. Session startup checks it before
    // execution so the renderer can still fall back to the original markup.
    let _ = prepared.gather_modules(&mut loader);
    prepared.enable_dynamic_import(MAX_SOURCES.saturating_sub(loader.attempts));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn import(
    request: &mut ImportRequest,
    page: &Url,
    text: &str,
    encoding: Encoding,
    blocking: &Blocking,
    tally: &Tally,
    fetcher: &fetch::Shared,
    cookies: &cookies::Shared,
    deadline: Instant,
    stopped: &AtomicBool,
) -> Option<()> {
    if !page.https {
        return None;
    }
    let site = Site::of(page, request.budget()).ok()?;
    let screen = Screen::subresource(blocking, Some(tally), Kind::Script, text, site.host());
    let resolved;
    let base = match request.base() {
        None => Some(page),
        Some(reference) => {
            resolved = resolve(page, reference);
            resolved.as_ref()
        }
    };
    request
        .gather(&mut Loader {
            screen,
            fetcher: fetcher.as_ref(),
            cookies,
            site: &site,
            slots: None,
            origin: page.origin(),
            base,
            encoding,
            deadline,
            stopped,
            attempts: 0,
        })
        .ok()
}
