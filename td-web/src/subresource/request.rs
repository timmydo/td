//! One script request handoff per displayed script session. Only the window
//! starts a worker. Only the render lane can deliver its answer.
use super::download::{Downloads, Feed};
use super::{
    blocking, cookies, fetch, fetch_thread, scripts, Ask, Blocking, BudgetShared, BudgetString,
    Kind, Reference, Screen, Site, Slot, Slots, Tally, Url,
};
use crate::document::{Dropped, Renderer};
use crate::left_out::Reason;
use std::cell::Cell;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use td_charset::Encoding;
use td_js_web::{
    FetchCredentials, FetchReply, FetchRequest, ImportRequest, PageHost, Storage, StoredSession,
    WorkerRequest, MAX_WORKER_SOURCE,
};

const WAIT: Duration = Duration::from_secs(30);
const MAX_BODY: u64 = 4 << 20;

pub struct Request {
    exchange: BudgetShared<Exchange>,
    started: bool,
    refused: bool,
    lost: bool,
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
    headers: BudgetString,
    live: Option<BudgetShared<Feed>>,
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
            // Once started, imports time each file in the graph themselves.
            || (!matches!(self.request, Job::Import(..)) && Instant::now() >= self.deadline)
    }

    fn fetch(
        &self,
        page: &BudgetString,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: &Tally,
        cookies: &cookies::Shared,
        stream: &Cell<Option<td_fetch_client::Download>>,
    ) -> Option<Response> {
        let doc = crate::address::parse(page.budget(), page).ok()?;
        let req = match &self.request {
            Job::Worker(request) => {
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
                let url = crate::address::parse(budget, request.url()).ok()?;
                if !doc.https || url.origin() != doc.origin() {
                    return None;
                }
                let (loaded, redirected) = fetch::subresource_request(
                    &screen,
                    fetcher.as_ref(),
                    cookies,
                    &site,
                    true,
                    url.into_charged(),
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
        let refused = |why: &fetch::Failure| {
            if let fetch::Failure::TooLong(length) = why {
                tally.scripts().long_address(*length);
            }
        };
        let resolved =
            crate::address::resolve(req.reference.budget(), &doc, req.reference.as_str())
                .map_err(fetch::redirect_failure)
                .inspect_err(refused)
                .ok()?;
        let (Reference::Fetch { url, .. }, target_room) = resolved.into_charged() else {
            return None;
        };
        let url = if req.upgrades { url.upgraded() } else { url };
        if !doc.https || !url.https {
            return None;
        }
        let crossed = Cell::new(false);
        let bound = fetch::RequestPolicy::script(doc.origin(), req, stream, &crossed)?;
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
            (url, target_room),
            ask,
            &|| self.gone(),
            Some(bound),
        )
        .inspect_err(refused)
        .ok()?;
        if self.gone() || loaded.reply.body.len() as u64 > ask.limit {
            return None;
        }
        let live = if let Some(body) = stream.take() {
            if matches!(loaded.reply.status, 204 | 205 | 304) {
                None
            } else {
                let feed = Feed::new(&req.ticket, self.deadline, budget)?;
                stream.set(Some(body));
                Some(feed)
            }
        } else {
            None
        };
        Some(Response::Fetch(Fetched {
            headers: fetch::response_headers(&loaded.reply, crossed.get(), budget)?,
            live,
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
            lost: false,
        }))
    }

    pub fn cancel(&self) {
        self.exchange.stopped.store(true, Ordering::SeqCst);
    }

    /// Tells once of a script element given up before its request.
    fn lose(&mut self, why: Reason, tally: Option<&Tally>) {
        let (Job::Import(import, _), Some(tally)) = (&self.exchange.request, tally) else {
            return;
        };
        if self.lost || self.exchange.stopped.load(Ordering::SeqCst) {
            return;
        }
        self.lost = true;
        let element = import
            .try_lock()
            .is_ok_and(|import| import.as_ref().is_some_and(|import| import.unsupplied()));
        if element {
            tally.leave(why, 1, None);
        }
    }

    /// Past its deadline or stopped: whether it goes back to its session
    /// now, as an import does that no worker holds.
    fn expired(&mut self, tally: Option<&Tally>) -> Option<bool> {
        if !self.exchange.gone() && (self.started || Instant::now() < self.exchange.deadline) {
            return None;
        }
        if !self.started {
            self.lose(Reason::Late, tally);
        }
        Some(!matches!(self.exchange.request, Job::Import(..)) || !self.started)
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
        if let Some(ready) = self.expired(tally) {
            return ready;
        }
        if !self.started {
            if self.refused {
                // Let a ready timer run before another immediate failure.
                self.lose(Reason::Many, tally);
                let _ = self.exchange.answer.set(None);
                return false;
            }
            let Some(slot) = slots.take_script() else {
                return false;
            };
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
                let stream = Cell::new(None);
                let response = exchange
                    .fetch(&page, &fetcher, &blocking, &tally, &cookies, &stream)
                    .filter(|_| !exchange.gone());
                if let Some(body) = stream.take() {
                    let _ = exchange.answer.set(response);
                    if let Some(Some(Response::Fetch(r))) = exchange.answer.get() {
                        if let Some(feed) = &r.live {
                            feed.run(body, &exchange.stopped, exchange.budget());
                        }
                    }
                } else {
                    // The raw body has gone. Only a budgeted copy can wait.
                    drop(slot);
                    let _ = exchange.answer.set(response);
                }
            })
            .ok()?;
        Some(())
    }

    /// Register the cancellation handle before dispatching to the renderer.
    pub fn handoff(&self, downloads: &mut Downloads) {
        let Some(answer) = self.exchange.answer.get() else {
            // An expired request can race a worker publishing its head.
            // The renderer must never resolve a body we did not attach.
            self.cancel();
            return;
        };
        if let Some(Response::Fetch(Fetched {
            live: Some(feed), ..
        })) = answer
        {
            if downloads.attach(feed).is_none() {
                self.cancel();
            }
        }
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
            Some(Some(Response::Fetch(Fetched {
                live: Some(_),
                headers,
                url,
                status,
                redirected,
                ..
            }))) if !stopped && !req.ticket.cancelled() => FetchReply::Stream {
                headers: headers.as_str(),
                url: url.as_str(),
                status: *status,
                redirected: *redirected,
            },
            Some(Some(Response::Fetch(r))) if !stopped => FetchReply::Response {
                headers: r.headers.as_str(),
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    struct Clock;
    impl td_js::Host for Clock {
        fn allow_compile_strings(&self) -> bool {
            false
        }
        fn random_u64(&mut self) -> u64 {
            25
        }
        fn print(&mut self, _: td_js::StrView<'_>) {}
        fn wall_time_ms(&mut self) -> i64 {
            0
        }
        fn now(&mut self) -> u64 {
            0
        }
        fn deadline(&self) -> Option<u64> {
            None
        }
        fn cancelled(&self) -> bool {
            false
        }
    }
    impl PageHost for Clock {}

    fn head(deadline: Instant) -> (td_js_web::Session, Request, BudgetShared<Feed>, Fetched) {
        let b = td_alloc::Budget::new(48 << 20).unwrap();
        let mut session = td_js_web::Session::load_with_fetch(
            "<script>fetch('/stream')</script>",
            &b,
            td_js::EngineOptions {
                hash_key: [5, 8],
                stress: false,
                verify: false,
                print: false,
            },
            &mut Clock,
            &b,
        )
        .unwrap()
        .unwrap();
        let req = session.take_fetch().unwrap();
        let feed = Feed::new(&req.ticket, deadline, &b).unwrap();
        let request = Request {
            exchange: BudgetShared::new(
                &b,
                Exchange {
                    request: Job::Fetch(req),
                    stopped: AtomicBool::new(false),
                    deadline,
                    answer: OnceLock::new(),
                },
            )
            .unwrap(),
            started: true,
            refused: false,
            lost: false,
        };
        let response = Fetched {
            headers: BudgetString::new(&b).unwrap(),
            url: BudgetString::copy(&b, "https://example.org/stream").unwrap(),
            status: 200,
            body: td_alloc::Buffer::copy(&b, &[]).unwrap(),
            redirected: false,
            live: Some(feed.try_clone().unwrap()),
        };
        (session, request, feed, response)
    }

    #[test]
    fn deadline_handoff_rejects_a_head_published_before_renderer_delivery() {
        let (_session, request, _feed, response) = head(Instant::now());
        assert!(request.exchange.gone());
        let mut window = Downloads::default();
        request.handoff(&mut window);
        assert!(request
            .exchange
            .answer
            .set(Some(Response::Fetch(response)))
            .is_ok());
        assert!(!window.active());
        assert!(request.exchange.stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn the_window_can_cancel_while_the_renderer_holds_the_header_task() {
        let (_session, request, feed, response) = head(Instant::now() + WAIT);
        assert!(request
            .exchange
            .answer
            .set(Some(Response::Fetch(response)))
            .is_ok());
        let mut window = Downloads::default();
        request.handoff(&mut window);
        let _renderer = (request, window.try_clone().unwrap());
        assert!(!feed.cancelled());
        window.cancel();
        assert!(feed.cancelled());
    }

    #[test]
    fn an_async_script_that_never_had_a_slot_is_told_once_as_late() {
        for (stopped, told) in [(false, 1), (true, 0)] {
            let b = td_alloc::Budget::new(48 << 20).unwrap();
            let mut prepared = td_js_web::Session::prepare_async_scripts(
                "<script async src=/a.js></script><script>1</script>",
                &b,
                &mut Clock,
                true,
                "https://example.org/",
            )
            .unwrap()
            .unwrap();
            prepared.enable_dynamic_import(4);
            let options = td_js::EngineOptions {
                hash_key: [5, 8],
                stress: false,
                verify: false,
                print: false,
            };
            let mut session = prepared.start(options, &mut Clock).unwrap();
            let import = session.take_import().unwrap().unwrap();
            let mut request = Request {
                exchange: BudgetShared::new(
                    &b,
                    Exchange {
                        request: Job::Import(Mutex::new(Some(import)), Encoding::Utf8),
                        stopped: AtomicBool::new(stopped),
                        deadline: Instant::now(),
                        answer: OnceLock::new(),
                    },
                )
                .unwrap(),
                started: false,
                refused: false,
                lost: false,
            };
            let tally = Tally::new(&b).unwrap();
            tally.scripts().step(td_js_web::script::Step::Found(2));
            for _ in 0..2 {
                assert_eq!(request.expired(Some(&tally)), Some(true));
                assert_eq!(tally.told(), told);
            }
        }
    }
}
