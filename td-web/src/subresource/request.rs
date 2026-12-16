//! One script request handoff per displayed script session. Only the window
//! starts a worker. Only the render lane can deliver its answer.
use super::{
    blocking, cookies, fetch, fetch_thread, scripts, Ask, Blocking, BudgetShared, BudgetString,
    Kind, Reference, Screen, Site, Slot, Slots, Tally, Url,
};
use crate::document::{Dropped, Renderer};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use td_charset::Encoding;
use td_js_web::{
    FetchCredentials, FetchMethod, FetchReply, FetchRequest, ImportRequest, PageHost, Storage,
    StoredSession, WorkerRequest, MAX_WORKER_SOURCE,
};

const WAIT: Duration = Duration::from_secs(30);
const MAX_BODY: u64 = 4 << 20;

pub struct Request {
    exchange: BudgetShared<Exchange>,
    started: bool,
    refused: bool,
    blocked_before_start: Option<usize>,
}

pub(crate) struct Exchange {
    request: Job,
    stopped: AtomicBool,
    deadline: Instant,
    answer: OnceLock<Option<Response>>,
}

// One job per session, already behind the budgeted Exchange pointer.
#[allow(clippy::large_enum_variant)]
enum Job {
    Fetch(FetchRequest),
    Worker(WorkerRequest),
    // The worker borrows the module map. The render lane takes it back
    // only after the worker has answered, including on cancellation.
    Import(Mutex<Option<ImportRequest>>, Encoding),
}

enum Response {
    Import,
    Worker(BudgetString),
    Fetch(Fetched),
}

struct Fetched {
    url: BudgetString,
    status: u16,
    body: td_alloc::Buffer<u8>,
    redirected: bool,
}

// Also answer a refused spawn or unwinding worker.
struct Work {
    exchange: Option<BudgetShared<Exchange>>,
    renderer: Option<Renderer>,
}

impl Drop for Work {
    fn drop(&mut self) {
        if let Some(exchange) = self.exchange.take() {
            let _ = exchange.answer.set(None);
            // A cancelled import can outlive the displayed session.
            if let Some(renderer) = &self.renderer {
                renderer.let_go(Dropped::Exchange(exchange));
            }
        }
    }
}

impl Exchange {
    fn gone(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
            || matches!(&self.request, Job::Fetch(r) if r.ticket.cancelled())
            || matches!(&self.request, Job::Worker(r) if r.cancelled())
            || Instant::now() >= self.deadline
    }

    fn fetch(
        &self,
        page: &str,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: &Tally,
        cookies: &cookies::Shared,
    ) -> Option<Response> {
        let doc = Url::parse(page).ok()?;
        let req = match &self.request {
            Job::Worker(request) => {
                let url = Url::parse(request.url()).ok()?;
                if !doc.https || url.origin() != doc.origin() {
                    return None;
                }
                let budget = request.budget();
                let site = Site::of(&doc, budget).ok()?;
                let screen =
                    Screen::subresource(blocking, Some(tally), Kind::Script, page, site.host());
                let ask = Ask {
                    public: true,
                    accept: "*/*",
                    limit: MAX_WORKER_SOURCE as u64,
                    deadline: Some(self.deadline),
                };
                let (loaded, redirected) = fetch::subresource_request(
                    &screen,
                    fetcher.as_ref(),
                    cookies,
                    &site,
                    true,
                    url,
                    ask,
                    &|| self.gone(),
                    Some(fetch::RequestPolicy::local(doc.origin(), true)),
                )
                .ok()?;
                if self.gone()
                    || redirected
                    || loaded.reply.body.len() > MAX_WORKER_SOURCE
                    || loaded
                        .reply
                        .headers
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("content-security-policy"))
                {
                    return None;
                }
                let source = scripts::source(&loaded.reply, Encoding::Utf8)?;
                return Some(Response::Worker(BudgetString::copy(budget, source).ok()?));
            }
            Job::Import(request, encoding) => {
                let mut request = request.try_lock().ok()?;
                scripts::import(
                    request.as_mut()?,
                    &doc,
                    page,
                    *encoding,
                    blocking,
                    tally,
                    fetcher,
                    cookies,
                    self.deadline,
                    &self.stopped,
                )?;
                return Some(Response::Import);
            }
            Job::Fetch(req) => req,
        };
        let Reference::Fetch { url, .. } = td_url::resolve(&doc, req.reference.as_str()).ok()?
        else {
            return None;
        };
        if !doc.https || !url.https {
            return None;
        }
        let bound = fetch::RequestPolicy::script(doc.origin(), req)?;
        let sent = req.body.as_ref().map_or(0, |b| b.as_bytes().len() as u64);
        let budget = req.reference.budget();
        let site = Site::of(&doc, budget).ok()?;
        let screen = Screen::subresource(
            blocking,
            Some(tally),
            Kind::XmlHttpRequest,
            page,
            site.host(),
        );
        let ask = Ask {
            public: true,
            accept: "*/*",
            limit: MAX_BODY.checked_sub(sent)?,
            deadline: Some(self.deadline),
        };
        let (loaded, redirected) = fetch::subresource_request(
            &screen,
            fetcher.as_ref(),
            cookies,
            &site,
            req.credentials == FetchCredentials::Omit,
            url,
            ask,
            &|| self.gone(),
            Some(bound),
        )
        .ok()?;
        if self.gone() || loaded.reply.body.len() as u64 > ask.limit {
            return None;
        }
        Some(Response::Fetch(Fetched {
            url: blocking::page_text(&loaded.url, budget).ok()?,
            status: loaded.reply.status,
            body: td_alloc::Buffer::copy(budget, &loaded.reply.body).ok()?,
            redirected,
        }))
    }
}

impl Request {
    // Keep a renderer-owned reference until delivery or session drop,
    // even if the window cancels or fails to post the delivery task.
    pub fn retain(&self) -> Result<BudgetShared<Exchange>, td_alloc::BudgetError> {
        self.exchange.try_clone()
    }

    pub fn was_fetch(&self) -> bool {
        matches!(self.exchange.request, Job::Fetch(_))
    }

    // Alternate when both queues are ready so neither can starve the other.
    pub fn take(
        session: &mut StoredSession,
        import_first: bool,
        encoding: Encoding,
    ) -> Option<Option<Self>> {
        // At most four worker starts can precede the other queues.
        let mut request = if let Some(job) = session.take_worker() {
            Some((job.budget().try_clone().ok()?, Job::Worker(job)))
        } else {
            None
        };
        let mut refused = false;
        for import in [import_first, !import_first] {
            if request.is_some() {
                break;
            }
            if import {
                if let Some(r) = session.take_import().ok()? {
                    refused = r.is_rejected();
                    let budget = r.budget().try_clone().ok()?;
                    request = Some((budget, Job::Import(Mutex::new(Some(r)), encoding)));
                    break;
                }
            } else if let Some(r) = session.take_fetch() {
                refused = !matches!(r.method, FetchMethod::Get | FetchMethod::Post);
                request = Some((r.reference.budget().try_clone().ok()?, Job::Fetch(r)));
                break;
            }
        }
        let Some((budget, request)) = request else {
            return Some(None);
        };
        let exchange = BudgetShared::new(
            &budget,
            Exchange {
                request,
                stopped: AtomicBool::new(false),
                deadline: Instant::now() + WAIT,
                answer: OnceLock::new(),
            },
        )
        .ok()?;
        Some(Some(Self {
            exchange,
            started: false,
            refused,
            blocked_before_start: None,
        }))
    }

    pub fn cancel(&self) {
        self.exchange.stopped.store(true, Ordering::SeqCst);
    }

    pub fn tally_changed(&self, tally: Option<&Tally>) -> bool {
        self.blocked_before_start
            .zip(tally)
            .is_some_and(|(before, now)| before != now.count())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ready(
        &mut self,
        renderer: &Renderer,
        page: Option<&Url>,
        slots: &Slots,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
        cookies: &cookies::Shared,
    ) -> bool {
        if self.exchange.answer.get().is_some() {
            return true;
        }
        if self.exchange.gone() {
            return !matches!(self.exchange.request, Job::Import(..)) || !self.started;
        }
        if !self.started {
            if self.refused {
                // Let a ready timer run before another immediate failure.
                let _ = self.exchange.answer.set(None);
                return false;
            }
            let Some(slot) = slots.take_script() else {
                return false;
            };
            self.blocked_before_start = tally.map(Tally::count);
            self.started = true;
            if self
                .spawn(renderer, page, slot, fetcher, blocking, tally, cookies)
                .is_none()
            {
                let _ = self.exchange.answer.set(None);
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        &self,
        renderer: &Renderer,
        page: Option<&Url>,
        slot: Slot,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
        cookies: &cookies::Shared,
    ) -> Option<()> {
        let budget = self.exchange.budget();
        let page = blocking::page_text(page?, budget).ok()?;
        let fetcher = Arc::clone(fetcher);
        let blocking = blocking.try_clone().ok()?;
        let tally = tally?.try_clone().ok()?;
        let cookies = cookies.try_clone().ok()?;
        let work = Work {
            exchange: Some(self.exchange.try_clone().ok()?),
            renderer: if !matches!(self.exchange.request, Job::Import(..)) {
                None
            } else {
                Some(renderer.try_clone().ok()?)
            },
        };
        let name = match self.exchange.request {
            Job::Fetch(_) => "td-web script fetch",
            Job::Import(..) => "td-web import",
            Job::Worker(..) => "td-web worker source",
        };
        fetch_thread(budget, name)
            .spawn(move || {
                let Some(exchange) = work.exchange.as_ref() else {
                    return;
                };
                let response = exchange.fetch(page.as_str(), &fetcher, &blocking, &tally, &cookies);
                // The raw body has gone. Only a budgeted copy can wait.
                drop(slot);
                let _ = exchange.answer.set(response.filter(|_| !exchange.gone()));
            })
            .ok()?;
        Some(())
    }

    pub fn deliver(
        &self,
        session: &mut StoredSession,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Option<bool> {
        let stopped = self.exchange.stopped.load(Ordering::SeqCst);
        let answer = self.exchange.answer.get();
        let req = match &self.exchange.request {
            Job::Worker(request) => {
                let source = match answer {
                    Some(Some(Response::Worker(body))) if !stopped => Some(body.as_str()),
                    _ => None,
                };
                return session.deliver_worker(request, source).ok().map(|_| false);
            }
            Job::Import(request, _) => {
                let mut request = request.try_lock().ok()?.take()?;
                if stopped || !matches!(answer, Some(Some(Response::Import))) {
                    request.reject();
                }
                return session
                    .deliver_import(storage, host, request)
                    .ok()
                    .map(|_| false);
            }
            Job::Fetch(req) => req,
        };
        let reply = match answer {
            Some(Some(Response::Fetch(r))) if !stopped => FetchReply::Response {
                url: r.url.as_str(),
                status: r.status,
                body: &r.body,
                redirected: r.redirected,
            },
            _ => FetchReply::NetworkError,
        };
        session
            .deliver_reply(storage, host, &req.ticket, reply)
            .ok()
            .map(|_| false)
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.cancel();
    }
}
