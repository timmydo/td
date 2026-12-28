//! Gather scripts on the navigation thread or an import worker.
use super::{blocking, cookies, fetch, Ask, Blocking, Kind, Screen, Site, Slots, Tally, Url, TICK};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_alloc::{BudgetShared, BudgetString};
use td_charset::Encoding;
use td_js_web::{
    script::{check_strict_response, resolve, LeftOut, Loss, ModuleSource},
    ImportRequest, Prepared,
};

const WAIT: Duration = Duration::from_secs(30);

/// How long each script of `page` has to come.
fn wait(page: &Url) -> Duration {
    if cfg!(test) && page.destination.host == "late.example" {
        return Duration::ZERO;
    }
    if cfg!(test) && page.destination.host == "stall.example" {
        return Duration::from_millis(750);
    }
    WAIT
}

const MAX_SOURCE: u64 = 4 << 20;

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

// Copy out the source before releasing its slot.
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
    // Imports already waited for their first slot. Dependencies start afresh.
    first: Option<Instant>,
    stopped: &'a AtomicBool,
    tally: &'a Tally,
    upgrades: bool,
}

/// Why a script is not had, and the address refused, if that is why.
type Refused = (Loss, Option<Url>);

struct Classic {
    node: td_html::document::NodeId,
    request: Option<(Url, Option<Pin>, Instant)>,
    answer: Result<fetch::Loaded, Refused>,
    // Keep the response charged until it has been copied or dropped.
    _slot: Option<super::Slot>,
}

impl Classic {
    fn run(&mut self, loader: &Loader<'_>) {
        if let Some((url, pin, deadline)) = self.request.take() {
            self.answer = loader.download(url, pin, deadline);
        }
    }
}

impl Loader<'_> {
    fn classic(
        &self,
        reference: &str,
        integrity: Option<&str>,
    ) -> Result<(Url, Option<Pin>), Refused> {
        let (url, pin) = match integrity {
            Some(value) => {
                let pin = Pin::parse(value).ok_or((Loss::Left(LeftOut::Form), None))?;
                (
                    Url::parse(reference).map_err(|_| (Loss::Failed, None))?,
                    Some(pin),
                )
            }
            None => (
                resolve(self.base, reference).ok_or((Loss::Failed, None))?,
                None,
            ),
        };
        self.admit(url, pin)
    }

    /// Reserve in document order. Never wait for another slot while
    /// holding one: another navigation may be doing the same.
    fn classic_batch(&mut self, prepared: &mut Prepared) -> bool {
        let mut batch = [const { None }; super::SCRIPT_SLOTS];
        let mut occupied = false;
        for (place, (node, reference, pin)) in batch.iter_mut().zip(prepared.pending_classics()) {
            let (request, answer, slot) = match self.classic(reference, pin) {
                Ok((url, pin)) => {
                    let deadline = Instant::now() + wait(self.page);
                    let slot = if occupied {
                        Ok(self.slots.and_then(Slots::take_script))
                    } else {
                        self.slot(deadline)
                    };
                    match slot {
                        Ok(Some(slot)) => {
                            occupied = true;
                            (
                                Some((url, pin, deadline)),
                                Err((Loss::Failed, None)),
                                Some(slot),
                            )
                        }
                        Ok(None) => break,
                        Err(why) => (None, Err(why), None),
                    }
                }
                Err(why) => (None, Err(why), None),
            };
            *place = Some(Classic {
                node,
                request,
                answer,
                _slot: slot,
            });
        }
        let Some((Some(first), rest)) = batch.split_first_mut() else {
            return false;
        };
        let loader = &*self;
        std::thread::scope(|scope| {
            let mut workers = [const { None }; super::SCRIPT_SLOTS];
            for (worker, job) in workers.iter_mut().zip(rest.iter_mut().flatten()) {
                if job.request.is_some() {
                    *worker = super::fetch_thread(prepared.budget(), "td-web script")
                        .spawn_scoped(scope, move || job.run(loader))
                        .ok();
                }
            }
            first.run(loader);
            for worker in workers.into_iter().flatten() {
                let _ = std::thread::ScopedJoinHandle::join(worker);
            }
        });
        for mut job in batch.into_iter().flatten() {
            // A refused thread leaves the request for this worker.
            job.run(self);
            if self.cancelled() || prepared.next_with_integrity().map(|r| r.0) != Some(job.node) {
                return false;
            }
            match job.answer {
                Ok(loaded) => {
                    let Some(body) = source(&loaded.reply, self.encoding) else {
                        self.lost(Loss::Failed, None);
                        continue;
                    };
                    if loaded.url.origin().len() + loaded.url.path_and_query().len() > 2048 {
                        self.lost(Loss::Failed, None);
                        continue;
                    }
                    if !blocking::page_text(&loaded.url, prepared.budget())
                        .is_ok_and(|text| prepared.supply_at(job.node, body, &text))
                    {
                        prepared.out_of_memory();
                        return false;
                    }
                }
                Err((why, at)) => self.lost(why, at.as_ref().map(Url::origin)),
            }
        }
        true
    }

    fn asked(&self, url: Url) -> Url {
        if self.upgrades {
            url.upgraded()
        } else {
            url
        }
    }

    fn admit(&self, url: Url, pin: Option<Pin>) -> Result<(Url, Option<Pin>), Refused> {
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
        Ok((url, pin))
    }

    fn slot(&self, deadline: Instant) -> Result<Option<super::Slot>, Refused> {
        loop {
            if self.cancelled() || Instant::now() >= deadline {
                return Err((Loss::Late, None));
            }
            let Some(slots) = self.slots else {
                return Ok(None);
            };
            if let Some(slot) = slots.take_script() {
                return Ok(Some(slot));
            }
            std::thread::sleep(TICK);
        }
    }

    fn download(
        &self,
        url: Url,
        pin: Option<Pin>,
        deadline: Instant,
    ) -> Result<fetch::Loaded, Refused> {
        let foreign = url.origin() != self.page.origin();
        let expired = || self.cancelled() || Instant::now() >= deadline;
        let ask = Ask {
            public: true,
            accept: "*/*",
            limit: MAX_SOURCE,
            deadline: Some(deadline),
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
            &expired,
            Some(policy.upgrading(self.upgrades)),
        ) {
            Ok((loaded, _)) => loaded,
            Err(fetch::Failure::Blocked) => return Err((Loss::Blocked, None)),
            Err(fetch::Failure::Away(url)) => {
                return Err((self.home(&url).err().unwrap_or(Loss::Failed), Some(url)))
            }
            Err(fetch::Failure::Mixed) => return Err((Loss::Left(LeftOut::Insecure), None)),
            Err(_) if expired() => return Err((Loss::Late, None)),
            Err(_) => return Err((Loss::Failed, None)),
        };
        if expired() {
            return Err((Loss::Late, None));
        }
        if pin.is_some_and(|p| !p.verifies(&loaded.reply.body)) {
            return Err((Loss::Failed, None));
        }
        Ok(loaded)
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
        let came = self.admit(at, None).and_then(|(at, _)| {
            let deadline = self
                .first
                .take()
                .unwrap_or_else(|| Instant::now() + wait(self.page));
            let _slot = self.slot(deadline)?;
            let loaded = self.download(at, None, deadline)?;
            let text = source(&loaded.reply, encoding).ok_or((Loss::Failed, None))?;
            if self.cancelled() {
                return Err((Loss::Late, None));
            }
            body.clear();
            Ok(serialize(&loaded.url, final_url) && body.try_push_str(text).is_ok())
        });
        match came {
            Ok(true) => Ok(()),
            Ok(false) => Err(Loss::Memory),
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
        self.stopped.load(Ordering::SeqCst)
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
        if !serialize(&url, out) {
            return Err(Loss::Memory);
        }
        if reference.contains('#') {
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
    let (Ok(site), Ok(text), Ok(judged)) = (
        Site::of(page, prepared.budget()),
        blocking::page_text(page, prepared.budget()),
        prepared.base().map(BudgetShared::try_clone).transpose(),
    ) else {
        prepared.out_of_memory();
        tally.scripts().memory();
        return;
    };
    let screen = Screen::subresource(
        blocking,
        Some(tally),
        Kind::Script,
        text.as_str(),
        site.host(),
    );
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
        first: None,
        stopped,
        tally,
        upgrades,
    };
    while !loader.cancelled() && loader.classic_batch(prepared) {}
    // Prepared retains any termination. Session startup checks it before
    // execution so the renderer can still fall back to the original markup.
    let gathered = prepared.gather_modules(&mut loader);
    if matches!(gathered, Err(td_js::Termination::OutOfMemory)) {
        tally.scripts().memory();
    }
    prepared.enable_dynamic_import(None);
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
        first: Some(deadline),
        stopped,
        tally,
        upgrades,
    };
    // Delivery rejects a failed import without stopping the session.
    request.gather(&mut loader).ok()
}
