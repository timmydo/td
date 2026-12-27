//! Gather scripts on the navigation thread or an import worker.
use super::{blocking, cookies, fetch, Ask, Blocking, Kind, Screen, Site, Slots, Tally, Url, TICK};
use crate::left_out::Reason;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_alloc::{BudgetShared, BudgetString};
use td_charset::Encoding;
use td_js_web::{
    script::{check_strict_response, resolve, LeftOut, Loss, ModuleSource},
    ImportRequest, Prepared,
};

const WAIT: Duration = Duration::from_secs(30);

/// How long the scripts of `page` have to come.
fn wait(page: &Url) -> Duration {
    if cfg!(test) && page.destination.host == "late.example" {
        return Duration::ZERO;
    }
    WAIT
}

/// Whether the time ran out before all came. It can also run out just
/// after, which costs no script.
fn overdue(gathered: Result<(), td_js::Termination>, deadline: Instant) -> bool {
    gathered.is_err() && Instant::now() >= deadline
}

pub(crate) const MAX_SOURCES: usize = 32;
const MAX_SOURCE: u64 = 4 << 20;
// Each navigation has at most one script request in flight.
const _: () = assert!(crate::app::MAX_WORKERS <= 4);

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

enum Pin {
    Sha256([u8; 32]),
    Sha384([u8; 48]),
    Sha512([u8; 64]),
}

impl Pin {
    fn parse(value: &str) -> Option<Self> {
        fn decode<const N: usize>(text: &str) -> Option<[u8; N]> {
            let mut bytes = [0; N];
            (td_encoding::from_base64_into(text.as_bytes(), &mut bytes)? == N).then_some(bytes)
        }
        let (algorithm, text) = value.split_once('-')?;
        match algorithm {
            "sha256" => Some(Self::Sha256(decode(text)?)),
            "sha384" => Some(Self::Sha384(decode(text)?)),
            "sha512" => Some(Self::Sha512(decode(text)?)),
            _ => None,
        }
    }

    fn verifies(self, body: &[u8]) -> bool {
        use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};
        match self {
            Self::Sha256(expected) => Sha256::digest(body) == expected,
            Self::Sha384(expected) => Sha384::digest(body) == expected,
            Self::Sha512(expected) => Sha512::digest(body) == expected,
        }
    }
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
    page: &'a Url,
    base: &'a Url,
    encoding: Encoding,
    deadline: Instant,
    stopped: &'a AtomicBool,
    attempts: usize,
    tally: &'a Tally,
    upgrades: bool,
}

/// Why a script is not had, and the address refused, if that is why.
type Refused = (Loss, Option<Url>);

impl Loader<'_> {
    fn asked(&self, url: Url) -> Url {
        if self.upgrades {
            url.upgraded()
        } else {
            url
        }
    }

    /// Whether `supply` took the script at `url`.
    fn load(
        &mut self,
        url: Url,
        encoding: Encoding,
        pin: Option<Pin>,
        supply: impl FnOnce(&Url, &str) -> bool,
    ) -> Result<bool, Refused> {
        let url = self.asked(url);
        let foreign = url.origin() != self.page.origin();
        if let Err(why) = self.home(&url) {
            if pin.is_none() {
                return Err((why, Some(url)));
            }
        }
        if !foreign && pin.is_some() {
            return Err((Loss::Left(LeftOut::Form), None));
        }
        if self.attempts >= MAX_SOURCES {
            return Err((Loss::Many, None));
        }
        self.attempts += 1;
        let _slot = loop {
            if self.cancelled() {
                return Err((Loss::Late, None));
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
        let policy = if foreign {
            fetch::RequestPolicy::pinned_classic(self.page.origin())
        } else {
            fetch::RequestPolicy::local(self.page.origin(), false)
        };
        let loaded = match fetch::subresource_request(
            &self.screen,
            self.fetcher,
            self.cookies,
            self.site,
            foreign,
            url,
            ask,
            &|| self.cancelled(),
            Some(policy.upgrading(self.upgrades)),
        ) {
            Ok((loaded, _)) => loaded,
            Err(fetch::Failure::Blocked) => return Err((Loss::Blocked, None)),
            Err(fetch::Failure::Away(url)) => {
                return Err((self.home(&url).err().unwrap_or(Loss::Failed), Some(url)))
            }
            Err(fetch::Failure::Mixed) => return Err((Loss::Left(LeftOut::Insecure), None)),
            Err(_) if self.cancelled() => return Err((Loss::Late, None)),
            Err(_) => return Err((Loss::Failed, None)),
        };
        let text = source(&loaded.reply, encoding)
            .filter(|_| pin.is_none_or(|p| p.verifies(&loaded.reply.body)))
            .ok_or((Loss::Failed, None))?;
        if self.cancelled() {
            return Err((Loss::Late, None));
        }
        Ok(supply(&loaded.url, text))
    }

    /// Whether `url` is of the page's origin.
    fn home(&self, url: &Url) -> Result<(), Loss> {
        LeftOut::away(url, self.page).map_or(Ok(()), |why| Err(Loss::Left(why)))
    }

    fn copy(
        &mut self,
        url: &str,
        encoding: Encoding,
        final_url: &mut BudgetString,
        body: &mut BudgetString,
    ) -> Result<(), Loss> {
        let at = Url::parse(url).map_err(|_| Loss::Failed)?;
        let came = self.load(at, encoding, None, |at, text| {
            body.clear();
            serialize(at, final_url) && body.try_push_str(text).is_ok()
        });
        match came {
            Ok(true) => Ok(()),
            Ok(false) => Err(Loss::Failed),
            Err((why, at)) => {
                final_url.clear();
                if let Some(at) = at {
                    let _ = final_url.try_push_str(at.origin());
                }
                Err(why)
            }
        }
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
    ) -> Result<(), Loss> {
        if self.cancelled() {
            return Err(Loss::Late);
        }
        let parent;
        let base = match referrer {
            Some(text) => {
                // A pinned classic can have a foreign base. Check the resolved target.
                parent = Url::parse(text).map_err(|_| Loss::Failed)?;
                &parent
            }
            None => self.base,
        };
        let url = self.asked(resolve(base, reference).ok_or(Loss::Failed)?);
        if let Err(why) = self.home(&url) {
            out.clear();
            let _ = out.try_push_str(url.origin());
            return Err(why);
        }
        if reference.contains('#') || !serialize(&url, out) {
            return Err(Loss::Failed);
        }
        Ok(())
    }

    fn lost(&mut self, why: Loss, origin: Option<&str>) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        self.tally.leave(why.into(), 1, origin);
    }

    fn fetch(
        &mut self,
        url: &str,
        final_url: &mut BudgetString,
        body: &mut BudgetString,
    ) -> Result<(), Loss> {
        self.copy(url, Encoding::Utf8, final_url, body)
    }

    fn fetch_classic(
        &mut self,
        url: &str,
        final_url: &mut BudgetString,
        body: &mut BudgetString,
    ) -> Result<(), Loss> {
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
    let deadline = Instant::now() + wait(page);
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
    let Ok(judged) = prepared.base().map(BudgetShared::try_clone).transpose() else {
        return;
    };
    let base = judged.as_deref().unwrap_or(page);
    let upgrades = prepared.rules().is_some_and(|rules| rules.upgrades());
    let mut loader = Loader {
        screen,
        fetcher: fetcher.as_ref(),
        cookies,
        site: &site,
        slots: Some(slots),
        page,
        base,
        encoding,
        deadline,
        stopped,
        attempts: 0,
        tally,
        upgrades,
    };
    while !loader.cancelled() {
        let Some((node, reference, integrity)) = prepared.next_with_integrity() else {
            break;
        };
        let asked = match integrity {
            Some(value) => match (Pin::parse(value), Url::parse(reference)) {
                (Some(pin), Ok(url)) => Ok((url, Some(pin))),
                (Some(_), Err(_)) => Err(Loss::Failed),
                (None, _) => Err(Loss::Left(LeftOut::Form)),
            },
            None => resolve(base, reference)
                .map(|url| (url, None))
                .ok_or(Loss::Failed),
        };
        let came = asked.map_err(|why| (why, None)).and_then(|(url, pin)| {
            loader.load(url, encoding, pin, |at, body| {
                blocking::page_text(at, prepared.budget())
                    .is_ok_and(|text| prepared.supply_at(node, body, &text))
            })
        });
        match came {
            Ok(true) => {}
            Ok(false) => break,
            Err((why, at)) => loader.lost(why, at.as_ref().map(Url::origin)),
        }
    }
    // Prepared retains any termination. Session startup checks it before
    // execution so the renderer can still fall back to the original markup.
    let gathered = prepared.gather_modules(&mut loader);
    if overdue(gathered, deadline) {
        tally.scripts().late();
    }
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
    let upgrades = request.upgrades();
    let screen = Screen::subresource(blocking, Some(tally), Kind::Script, text, site.host());
    let judged = request.base().map(BudgetShared::try_clone);
    let judged = judged.transpose().ok()?;
    let base = judged.as_deref().unwrap_or(page);
    let mut loader = Loader {
        screen,
        fetcher: fetcher.as_ref(),
        cookies,
        site: &site,
        slots: None,
        page,
        base,
        encoding,
        deadline,
        stopped,
        attempts: 0,
        tally,
        upgrades,
    };
    let gathered = request.gather(&mut loader);
    let late = overdue(gathered, deadline);
    if late && request.unsupplied() && !stopped.load(Ordering::SeqCst) {
        tally.leave(Reason::Late, 1, None);
    }
    gathered.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_that_all_came_are_not_overdue_though_the_time_is_up() {
        let now = Instant::now();
        let failed = Err(td_js::Termination::Cancelled);
        assert!(overdue(failed, now));
        assert!(!overdue(Ok(()), now));
        assert!(!overdue(failed, now + WAIT));
    }
}
