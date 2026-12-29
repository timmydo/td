//! Gather scripts on the navigation thread or an import worker.
use super::{
    blocking, cookies, fetch, integrity, Ask, Blocking, Kind, Screen, Site, Slots, Tally, Url, TICK,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_alloc::{BudgetShared, BudgetString};
use td_charset::Encoding;
use td_js_web::{
    script::{
        check_strict_response, resolve, Digests, LeftOut, Loss, Mode, ModuleSource, ScriptAccess,
        ScriptNeeds, ScriptRules,
    },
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
    let body = original(reply, page)?;
    Some(body.strip_prefix('\u{feff}').unwrap_or(body))
}

fn original(reply: &fetch::Reply, page: Encoding) -> Option<&str> {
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
    (utf8 || body.starts_with('\u{feff}') || (page == Encoding::Windows1252 && body.is_ascii()))
        .then_some(body)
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
    rules: Option<&'a ScriptRules>,
    access: Option<ScriptAccess>,
    needs: ScriptNeeds,
}

/// Why a script is not had, and the address refused, if that is why.
type Refused = (Loss, Option<crate::address::Held<Url>>);

struct Classic {
    node: td_html::document::NodeId,
    request: Option<(Url, Instant)>,
    access: Option<ScriptAccess>,
    answer: Result<fetch::Loaded, Refused>,
    address: Option<td_alloc::Charge>,
    redirect_growth: Option<td_alloc::Charge>,
    // Keep the response charged until it has been copied or dropped.
    _slot: Option<super::Slot>,
}

impl Classic {
    fn run(&mut self, loader: &Loader<'_>) {
        if let Some((url, deadline)) = self.request.take() {
            self.answer = loader
                .download(url, deadline, self.access)
                .map(|(loaded, _)| loaded);
            let retained = match &self.answer {
                Ok(loaded) => loaded.url.retained_bytes(),
                Err((_, Some(url))) => url.retained_bytes(),
                Err((_, None)) => 0,
            };
            if let Some(room) = &self.address {
                if retained > room.bytes() {
                    self.redirect_growth = room.budget().charge(retained - room.bytes()).ok();
                    if self.redirect_growth.is_none() {
                        self.answer = Err((Loss::Memory, None));
                    }
                }
            }
        }
    }
}

impl Loader<'_> {
    fn refused(&self, why: Loss, url: Url) -> Refused {
        match self
            .fetcher
            .address_budget()
            .ok()
            .and_then(|memory| crate::address::Held::url(&memory, url, None).ok())
        {
            Some(held) => (why, Some(held)),
            None => (Loss::Memory, None),
        }
    }

    fn classic(
        &self,
        budget: &td_alloc::Budget,
        room: &mut Option<td_alloc::Charge>,
        reference: &str,
        pin: Option<&str>,
        access: Option<ScriptAccess>,
    ) -> Result<Url, Refused> {
        if pin.is_some_and(|value| !self.readable(value)) {
            return Err((Loss::Left(LeftOut::Form), None));
        }
        let (url, charge) = resolve(budget, self.base, reference, self.upgrades)
            .map_err(|_| (Loss::Memory, None))?
            .ok_or((Loss::Failed, None))?;
        *room = Some(charge);
        if let Err(why) = self.home(&url) {
            // Outside the trial only the anonymous CDN exception applies.
            if (access.is_none() && pin.is_none()) || !url.https {
                return Err(self.refused(why, url));
            }
        }
        Ok(url)
    }

    /// Reserve in document order. Never wait for another slot while
    /// holding one: another navigation may be doing the same.
    fn classic_batch(&mut self, prepared: &mut Prepared) -> bool {
        let mut batch = [const { None }; super::SCRIPT_SLOTS];
        let mut occupied = false;
        let mut exhausted = false;
        for (place, (node, reference, pin, access)) in
            batch.iter_mut().zip(prepared.pending_classics())
        {
            let mut address = None;
            let (request, answer, slot) =
                match self.classic(prepared.budget(), &mut address, reference, pin, access) {
                    Ok(url) => {
                        let deadline = Instant::now() + wait(self.page);
                        let slot = if occupied {
                            Ok(self.slots.and_then(Slots::take_script))
                        } else {
                            self.slot(deadline)
                        };
                        match slot {
                            Ok(Some(slot)) => {
                                occupied = true;
                                (Some((url, deadline)), Err((Loss::Failed, None)), Some(slot))
                            }
                            Ok(None) => break,
                            Err(why) => (None, Err(why), None),
                        }
                    }
                    Err((Loss::Memory, _)) => {
                        exhausted = true;
                        break;
                    }
                    Err(why) => (None, Err(why), None),
                };
            *place = Some(Classic {
                node,
                access,
                request,
                answer,
                address,
                redirect_growth: None,
                _slot: slot,
            });
        }
        if exhausted {
            prepared.out_of_memory();
            return false;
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
            let Some((node, _, pin)) = prepared.next_with_integrity() else {
                return false;
            };
            if self.cancelled() || node != job.node {
                return false;
            }
            match job.answer {
                Ok(loaded) => {
                    if pin.is_some_and(|value| {
                        !self.verifies(value, &loaded.reply.body, &mut Digests::default())
                    }) {
                        self.lost(Loss::Failed, None);
                        continue;
                    }
                    let Some(body) = source(&loaded.reply, self.encoding) else {
                        self.lost(Loss::Failed, None);
                        continue;
                    };
                    if loaded.url.origin().len() + loaded.url.path_and_query().len()
                        > crate::address::MAX_URL
                    {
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
                Err((Loss::Memory, _)) => {
                    prepared.out_of_memory();
                    return false;
                }
                Err((why, at)) => self.lost(why, at.as_deref().map(Url::origin)),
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
        deadline: Instant,
        access: Option<ScriptAccess>,
    ) -> Result<(fetch::Loaded, ScriptNeeds), Refused> {
        let foreign = url.origin() != self.page.origin();
        let expired = || self.cancelled() || Instant::now() >= deadline;
        let ask = Ask {
            public: true,
            accept: "*/*",
            limit: MAX_SOURCE,
            deadline: Some(deadline),
        };
        let needs = std::cell::Cell::new(ScriptNeeds::default());
        let admits = |at: &Url, redirected: bool| {
            let mut checked = needs.get();
            let admitted = self
                .rules
                .zip(access)
                .is_some_and(|(r, a)| r.check(a, at, redirected, &mut checked).is_ok());
            needs.set(checked);
            admitted
        };
        let origin = self.page.origin();
        let policy = if let Some(access) = access {
            match access.mode {
                Mode::Anonymous => fetch::RequestPolicy::granted(origin, &admits),
                Mode::NoCors if !access.integrity => fetch::RequestPolicy::passive(origin, &admits),
                // Never issue a credentialed cross-origin request or
                // grant a digest oracle over an opaque response.
                _ => fetch::RequestPolicy::local(origin, false).judged(&admits),
            }
        } else if foreign {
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
            (url, None),
            ask,
            &expired,
            Some(policy.upgrading(self.upgrades)),
        ) {
            Ok((loaded, _)) => loaded,
            Err(fetch::Failure::Blocked) => return Err((Loss::Blocked, None)),
            Err(fetch::Failure::Away(url)) => {
                return Err((self.home(&url).err().unwrap_or(Loss::Failed), Some(url)))
            }
            Err(fetch::Failure::Policy) => return Err((Loss::Left(LeftOut::Policy), None)),
            Err(fetch::Failure::Mixed) => return Err((Loss::Left(LeftOut::Insecure), None)),
            Err(_) if expired() => return Err((Loss::Late, None)),
            Err(_) => return Err((Loss::Failed, None)),
        };
        if expired() {
            return Err((Loss::Late, None));
        }
        Ok((loaded, needs.get()))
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
        let (at, room) = crate::address::parse(final_url.budget(), url)
            .map_err(script_address_error)?
            .into_charged();
        let at = self.asked(at);
        let _target = match room {
            Some(room) if room.bytes() >= at.retained_bytes() => room,
            _ => final_url
                .budget()
                .charge(at.retained_bytes())
                .map_err(|_| Loss::Memory)?,
        };
        let came = (|| {
            if self.access.is_none() {
                if let Err(why) = self.home(&at) {
                    return Err(self.refused(why, at));
                }
            }
            let deadline = self
                .first
                .take()
                .unwrap_or_else(|| Instant::now() + wait(self.page));
            let _slot = self.slot(deadline)?;
            let (loaded, needs) = self.download(at, deadline, self.access)?;
            self.needs = needs;
            let text = original(&loaded.reply, encoding).ok_or((Loss::Failed, None))?;
            if self.cancelled() {
                return Err((Loss::Late, None));
            }
            body.clear();
            Ok(serialize(&loaded.url, final_url) && body.try_push_str(text).is_ok())
        })();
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

fn script_address_error(why: td_url::AddressError) -> Loss {
    match why {
        td_url::AddressError::Storage => Loss::Memory,
        _ => Loss::Failed,
    }
}

fn serialize(url: &Url, out: &mut BudgetString) -> bool {
    out.clear();
    out.try_push_str(url.origin()).is_ok() && out.try_push_str(url.path_and_query()).is_ok()
}

impl ModuleSource for Loader<'_> {
    fn begin_script(&mut self, access: ScriptAccess) -> Result<(), Loss> {
        if self.rules.is_none() {
            return Err(Loss::Left(LeftOut::Policy));
        }
        self.access = Some(access);
        self.needs = ScriptNeeds::default();
        Ok(())
    }

    fn needs(&self) -> Option<ScriptNeeds> {
        Some(self.needs)
    }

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
                parent = crate::address::parse(out.budget(), text).map_err(script_address_error)?;
                &parent
            }
            None => self.base,
        };
        let resolved = resolve(out.budget(), base, reference, self.upgrades)
            .map_err(|_| Loss::Memory)?
            .ok_or(Loss::Failed)?;
        let url = &resolved.0;
        let admitted = if let Some((rules, access)) = self.rules.zip(self.access) {
            rules
                .check(access, url, false, &mut ScriptNeeds::default())
                .map_err(Loss::Left)
        } else {
            self.home(url)
        };
        if let Err(why) = admitted {
            out.clear();
            let _ = out.try_push_str(url.origin());
            return Err(why);
        }
        if !serialize(url, out) {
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

    fn readable(&self, value: &str) -> bool {
        integrity::script_readable(value)
    }

    fn verifies(&self, value: &str, body: &[u8], cache: &mut Digests) -> bool {
        integrity::script_matches(value, body, cache)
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
    let Ok(rules) = prepared
        .script_rules()
        .map(BudgetShared::try_clone)
        .transpose()
    else {
        prepared.out_of_memory();
        tally.scripts().memory();
        return;
    };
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
        rules: rules.as_deref(),
        access: None,
        needs: ScriptNeeds::default(),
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
    let Ok(rules) = request
        .script_rules()
        .map(BudgetShared::try_clone)
        .transpose()
    else {
        tally.scripts().memory();
        return None;
    };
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
        rules: rules.as_deref(),
        access: None,
        needs: ScriptNeeds::default(),
        stopped,
        tally,
        upgrades,
    };
    // Delivery rejects a failed import without stopping the session.
    request.gather(&mut loader).ok()
}
