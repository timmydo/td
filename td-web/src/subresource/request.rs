//! One Fetch handoff per displayed script session. Only the window
//! starts a worker. Only the render lane can deliver its answer.
use super::{
    blocking, cookies, fetch, fetch_thread, Ask, Blocking, BudgetShared, BudgetString, Kind,
    Reference, Screen, Site, Slot, Slots, Tally, Url,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use std::time::{Duration, Instant};
use td_js::Host;
use td_js_web::{FetchCredentials, FetchMethod, FetchReply, FetchRequest, Storage, StoredSession};

const WAIT: Duration = Duration::from_secs(30);
const MAX_BODY: u64 = 4 << 20;

pub struct Request {
    exchange: BudgetShared<Exchange>,
    blocked_before_start: Option<usize>,
}

struct Exchange {
    request: FetchRequest,
    stopped: AtomicBool,
    deadline: Instant,
    answer: OnceLock<Option<Response>>,
}

struct Response {
    url: BudgetString,
    status: u16,
    body: BudgetString,
    redirected: bool,
}

// Also answer a refused spawn or unwinding worker.
struct Work(BudgetShared<Exchange>);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = self.0.answer.set(None);
    }
}

impl Exchange {
    fn gone(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
            || self.request.ticket.cancelled()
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
        let req = &self.request;
        let Reference::Fetch { url, .. } = td_url::resolve(&doc, req.reference.as_str()).ok()?
        else {
            return None;
        };
        if !doc.https || url.origin() != doc.origin() {
            return None;
        }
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
            limit: MAX_BODY,
            deadline: Some(self.deadline),
        };
        let (loaded, redirected) = fetch::subresource_get(
            &screen,
            fetcher.as_ref(),
            cookies,
            &site,
            req.credentials == FetchCredentials::Omit,
            url,
            ask,
            &|| self.gone(),
            Some(doc.origin()),
            req.reject_redirects,
        )
        .ok()?;
        if self.gone() || loaded.reply.body.len() as u64 > MAX_BODY {
            return None;
        }
        let text = std::str::from_utf8(&loaded.reply.body).ok()?;
        Some(Response {
            url: blocking::page_text(&loaded.url, budget).ok()?,
            status: loaded.reply.status,
            body: BudgetString::copy(budget, text.strip_prefix('\u{feff}').unwrap_or(text)).ok()?,
            redirected,
        })
    }
}

impl Request {
    pub fn take(session: &mut StoredSession) -> Option<Option<Self>> {
        let Some(request) = session.take_fetch() else {
            return Some(None);
        };
        let budget = request.reference.budget().try_clone().ok()?;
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

    pub fn ready(
        &mut self,
        page: Option<&Url>,
        slots: &Slots,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
        cookies: &cookies::Shared,
    ) -> bool {
        if self.exchange.answer.get().is_some() || self.exchange.gone() {
            return true;
        }
        if self.blocked_before_start.is_none() {
            let req = &self.exchange.request;
            if req.method != FetchMethod::Get || req.body.is_some() {
                // Let a ready timer run before another immediate failure.
                let _ = self.exchange.answer.set(None);
                return false;
            }
            let Some(slot) = slots.take_script() else {
                return false;
            };
            self.blocked_before_start = tally.map(Tally::count);
            if self
                .spawn(page, slot, fetcher, blocking, tally, cookies)
                .is_none()
            {
                let _ = self.exchange.answer.set(None);
            }
        }
        false
    }

    fn spawn(
        &self,
        page: Option<&Url>,
        slot: Slot,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
        cookies: &cookies::Shared,
    ) -> Option<()> {
        let budget = self.exchange.request.reference.budget();
        let page = blocking::page_text(page?, budget).ok()?;
        let fetcher = Arc::clone(fetcher);
        let blocking = blocking.try_clone().ok()?;
        let tally = tally?.try_clone().ok()?;
        let cookies = cookies.try_clone().ok()?;
        let work = Work(self.exchange.try_clone().ok()?);
        fetch_thread(budget, "td-web script fetch")
            .spawn(move || {
                let response = work
                    .0
                    .fetch(page.as_str(), &fetcher, &blocking, &tally, &cookies);
                // The raw body has gone. Only a budgeted copy can wait.
                drop(slot);
                let _ = work.0.answer.set(response.filter(|_| !work.0.gone()));
            })
            .ok()?;
        Some(())
    }

    pub fn deliver(
        &self,
        session: &mut StoredSession,
        storage: &mut Storage,
        host: &mut dyn Host,
    ) -> Option<bool> {
        let reply = match self.exchange.answer.get() {
            Some(Some(r)) if !self.exchange.stopped.load(Ordering::SeqCst) => {
                FetchReply::Response {
                    url: r.url.as_str(),
                    status: r.status,
                    body: r.body.as_str(),
                    redirected: r.redirected,
                }
            }
            _ => FetchReply::NetworkError,
        };
        session
            .deliver_reply(storage, host, &self.exchange.request.ticket, reply)
            .ok()
            .map(|_| false)
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.cancel();
    }
}
