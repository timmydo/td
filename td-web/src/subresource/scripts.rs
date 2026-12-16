//! Gather parser-inserted classic sources on the navigation thread.
use super::{
    blocking, cookies, fetch, Ask, Blocking, Kind, Reference, Screen, Site, Slots, Tally, Url, TICK,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_charset::Encoding;
use td_js_web::{script::check_strict_response, Prepared};

const WAIT: Duration = Duration::from_secs(30);
const MAX_SOURCES: usize = 32;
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

fn source(reply: &fetch::Reply, page: Encoding) -> Option<&str> {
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
    let base = if let Some(reference) = prepared.base() {
        let Some(url) = resolve(page, reference) else {
            return;
        };
        resolved = url;
        &resolved
    } else {
        page
    };
    let ask = Ask {
        public: true,
        accept: "*/*",
        limit: MAX_SOURCE,
        deadline: Some(deadline),
    };
    let gone = || stopped.load(Ordering::SeqCst) || Instant::now() >= deadline;
    let mut attempts = 0;
    while attempts < MAX_SOURCES {
        if gone() {
            break;
        }
        let Some((node, reference)) = prepared.next_source() else {
            break;
        };
        let Some(url) = resolve(base, reference).filter(|url| url.origin() == page.origin()) else {
            continue;
        };
        attempts += 1;
        let _slot = loop {
            if gone() {
                return;
            }
            if let Some(slot) = slots.take_within(crate::pictures::PICTURE_SLOTS) {
                break slot;
            }
            std::thread::sleep(TICK);
        };
        let Ok(loaded) = fetch::subresource_bound(
            &screen,
            fetcher.as_ref(),
            cookies,
            &site,
            false,
            url,
            ask,
            &gone,
            Some(page.origin()),
        ) else {
            continue;
        };
        if let Some(body) = source(&loaded.reply, encoding).filter(|_| !gone()) {
            if !prepared.supply(node, body) {
                break;
            }
        }
    }
}
