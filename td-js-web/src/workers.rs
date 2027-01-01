//! Host-admitted, cooperative dedicated workers. The content thread
//! runs exactly one realm at a time. Queues carry private wire text.
use super::{bootstrap, dom, PageHost, TaskPhase};
use crate::address::MAX_URL;
use crate::isolate::{Callback, Engine, Link};
use core::sync::atomic::{AtomicBool, Ordering};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_js::{
    Argument, Binding, BindingError, EngineOptions, Fault, Host, Outcome, Reply, StrView,
    Termination,
};

const SETUP: &[u8] = concat!(
    "(native=>(",
    include_str!("worker.js"),
    ")(native,(",
    include_str!("codec.js"),
    ")(native)))"
)
.as_bytes();

const SCRIPTS: usize = 8;
const SOURCE_BYTES: usize = 512 << 10;
const WORKERS: usize = 4;
/// Four on-demand sources together fit the same catalog as fixed scripts.
pub const MAX_WORKER_SOURCE: usize = SOURCE_BYTES / WORKERS;

pub struct WorkerRequest {
    url: BudgetString,
    ticket: BudgetShared<AtomicBool>,
}

impl WorkerRequest {
    /// Canonical same-origin HTTPS URL. Recheck admission before sending.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn budget(&self) -> &Budget {
        self.url.budget()
    }

    /// Also true after termination, page destruction or delivery.
    pub fn cancelled(&self) -> bool {
        self.ticket.load(Ordering::Acquire)
    }
}

struct Pending {
    ticket: BudgetShared<AtomicBool>,
    request: Option<WorkerRequest>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.ticket.store(true, Ordering::Release);
    }
}

const REALM_BYTES: usize = 8 << 20;
const MESSAGE_BYTES: usize = 256 << 10;
const QUEUE_BYTES: usize = 1 << 20;
const MESSAGES: usize = 32;

/// A canonical HTTPS address and verified classic source. The caller
/// admits each script, including its origin, policy, type and decoding.
pub struct WorkerScript<'a> {
    pub url: &'a str,
    pub source: &'a str,
}

struct Source {
    url: Option<BudgetString>,
    body: BudgetString,
}

pub(super) struct Pool {
    site: Option<Link>,
    scripts: BudgetVec<Source>,
    origin: Option<BudgetString>,
    slots: BudgetVec<Slot>,
    cursor: usize,
    stress: bool,
    verify: bool,
}

type Queue = BudgetVec<BudgetString>;

struct Slot {
    source: Option<usize>,
    loading: Option<Pending>,
    realm: Option<Realm>,
    inbound: Queue,
    outbound: Queue,
    ending: Option<Delivery>,
}

pub(super) enum Delivery {
    Message(BudgetString),
    Error,
    Close,
}

impl Delivery {
    pub fn argument(&self) -> Argument<'_> {
        match self {
            Self::Message(wire) => Argument::Text(wire),
            Self::Error => Argument::Number(0.0),
            Self::Close => Argument::Number(1.0),
        }
    }
}

struct Realm {
    engine: Engine,
    receive: Callback,
}

struct Environment<'a> {
    host: &'a mut dyn PageHost,
    scratch: BudgetString,
    outbound: &'a mut Queue,
    closed: bool,
}

fn post(
    queue: &mut Queue,
    host: &mut dyn Host,
    call: &mut Binding<'_>,
    index: u32,
) -> Result<Reply<'static>, BindingError> {
    let limit = BindingError::Range("Worker message queue limit");
    if queue.len() >= MESSAGES {
        return Err(limit);
    }
    let left = QUEUE_BYTES.saturating_sub(queue.iter().map(|s| s.len()).sum());
    let mut wire = BudgetString::new(queue.budget()).map_err(Termination::from)?;
    if !dom::bounded_string(host, &mut wire, call.text(index)?, left.min(MESSAGE_BYTES))? {
        return Err(limit);
    }
    call.charge(wire.len() as u32);
    queue.try_push(wire).map_err(Termination::from)?;
    Ok(Reply::Bool(true))
}

impl Pool {
    pub fn loader(b: &Budget, address: &str) -> Result<Option<Self>, Termination> {
        let Some(doc) = crate::address::optional(crate::address::parse(b, address))? else {
            return Ok(None);
        };
        if !doc.https {
            return Ok(None);
        }
        Ok(Some(Self {
            origin: Some(BudgetString::copy(b, doc.origin())?),
            scripts: BudgetVec::new(b)?,
            slots: BudgetVec::new(b)?,
            cursor: 0,
            site: None,
            stress: false,
            verify: false,
        }))
    }

    pub fn take(&mut self, mut allow: impl FnMut() -> bool) -> Option<WorkerRequest> {
        for slot in self.slots.iter_mut() {
            if let Some(request) = slot.loading.as_mut().and_then(|p| p.request.take()) {
                if allow() {
                    return Some(request);
                }
                slot.fail();
            }
        }
        None
    }

    pub fn supply(
        &mut self,
        request: &WorkerRequest,
        body: Option<&str>,
    ) -> Result<bool, Termination> {
        let Some(slot) = self.slots.iter_mut().find(|slot| {
            slot.loading.as_ref().is_some_and(|p| {
                p.request.is_none() && BudgetShared::ptr_eq(&p.ticket, &request.ticket)
            })
        }) else {
            return Ok(false);
        };
        if let Some(text) = body.filter(|s| s.len() <= MAX_WORKER_SOURCE) {
            let b = self.scripts.budget();
            let index = self.scripts.len();
            self.scripts.try_push(Source {
                url: None,
                body: BudgetString::copy(b, text)?,
            })?;
            slot.source = Some(index);
            slot.loading = None;
        } else {
            slot.fail();
        }
        Ok(true)
    }

    pub fn grant(
        b: &Budget,
        address: &str,
        catalog: &[WorkerScript<'_>],
    ) -> Result<Option<Self>, Termination> {
        if catalog.is_empty() || catalog.len() > SCRIPTS || !address.starts_with("https://") {
            return Ok(None);
        }
        let Some(doc) = crate::address::optional(crate::address::parse(b, address))? else {
            return Ok(None);
        };
        let mut left = SOURCE_BYTES;
        let mut scripts = BudgetVec::<Source>::new(b)?;
        for script in catalog {
            if !crate::address::canonical(b, script.url)?
                .is_some_and(|url| url.origin() == doc.origin())
                || scripts.iter().any(|s| s.url.as_deref() == Some(script.url))
                || script.source.len() > left
            {
                return Ok(None);
            }
            left -= script.source.len();
            scripts.try_push(Source {
                url: Some(BudgetString::copy(b, script.url)?),
                body: BudgetString::copy(b, script.source)?,
            })?;
        }
        Ok(Some(Self {
            scripts,
            origin: None,
            slots: BudgetVec::new(b)?,
            cursor: 0,
            site: None,
            stress: false,
            verify: false,
        }))
    }

    pub fn configure(&mut self, options: EngineOptions, site: Option<Link>) {
        self.site = site;
        self.stress = options.stress;
        self.verify = options.verify;
    }

    pub fn binding(
        &mut self,
        host: &mut dyn PageHost,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let action = call.text(1)?;
        if action.same(StrView::Latin1(b"start")) {
            let id = self.slots.len();
            if id >= WORKERS {
                return Err(BindingError::Range("Worker limit"));
            }
            let b = self.slots.budget();
            let mut address = BudgetString::new(b).map_err(Termination::from)?;
            if !dom::bounded_string(host, &mut address, call.text(2)?, MAX_URL)? {
                return Ok(Reply::Null);
            }
            let (source, loading) = if let Some(origin) = self.origin.as_deref() {
                if !crate::address::canonical(b, &address)?.is_some_and(|u| u.origin() == origin) {
                    return Ok(Reply::Null);
                }
                let ticket =
                    BudgetShared::new(b, AtomicBool::new(false)).map_err(Termination::from)?;
                let request = WorkerRequest {
                    url: address,
                    ticket: ticket.try_clone().map_err(Termination::from)?,
                };
                (
                    None,
                    Some(Pending {
                        ticket,
                        request: Some(request),
                    }),
                )
            } else if let Some(index) = self
                .scripts
                .iter()
                .position(|s| s.url.as_ref() == Some(&address))
            {
                (Some(index), None)
            } else {
                return Ok(Reply::Null);
            };
            let slot = Slot {
                source,
                loading,
                realm: None,
                inbound: Queue::new(b).map_err(Termination::from)?,
                outbound: Queue::new(b).map_err(Termination::from)?,
                ending: None,
            };
            self.slots.try_push(slot).map_err(Termination::from)?;
            return Ok(Reply::Number(id as f64));
        }
        let terminate = action.same(StrView::Latin1(b"terminate"));
        if !terminate && !action.same(StrView::Latin1(b"post")) {
            return Err(Termination::Fault(Fault::Corrupt).into());
        }
        let number = call.number(2)?;
        let id = number as usize;
        if id as f64 != number {
            return Err(Termination::Fault(Fault::Corrupt).into());
        }
        let slot = self
            .slots
            .get_mut(id)
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        if terminate {
            slot.stop();
            slot.outbound.clear();
            slot.ending = None;
        } else if slot.live() {
            return post(&mut slot.inbound, host, call, 3);
        } else {
            return Ok(Reply::Bool(false));
        }
        Ok(Reply::Undefined)
    }

    pub fn pending(&self) -> bool {
        self.slots.iter().any(Slot::pending)
    }

    pub fn step(
        &mut self,
        host: &mut dyn PageHost,
        fuel: u64,
    ) -> Result<Option<(usize, Delivery)>, Termination> {
        let count = self.slots.len();
        for _ in 0..count {
            let id = self.cursor;
            self.cursor = (id + 1) % count;
            let slot = self.slots.get_mut(id).ok_or(Fault::Corrupt)?;
            if !slot.pending() {
                continue;
            }
            if let Some(wire) = slot.outbound.remove(0) {
                return Ok(Some((id, Delivery::Message(wire))));
            }
            if let Some(ending) = slot.ending.take() {
                return Ok(Some((id, ending)));
            }
            // A slice is one interval on the shared content thread.
            host.task_phase(TaskPhase::Started);
            let result = slot.slice(
                host,
                &self.scripts,
                self.stress,
                self.verify,
                fuel,
                self.site.map(|link| (link, id as u8 + 1)),
            );
            host.task_phase(TaskPhase::Finished);
            result?;
            return Ok(None);
        }
        Err(Fault::Corrupt.into())
    }
}

impl Slot {
    fn live(&self) -> bool {
        self.loading.is_some() || self.source.is_some() || self.realm.is_some()
    }

    fn pending(&self) -> bool {
        if self.loading.is_some() {
            return false;
        }
        self.source.is_some()
            || self.ending.is_some()
            || !self.outbound.is_empty()
            || !self.inbound.is_empty()
            || self
                .realm
                .as_ref()
                .is_some_and(|r| r.engine.suspended() || r.engine.cleanup_pending())
    }

    fn fail(&mut self) {
        self.stop();
        self.ending = Some(Delivery::Error);
    }

    fn stop(&mut self) {
        self.loading = None;
        self.source = None;
        self.realm = None;
        self.inbound.clear();
    }

    fn slice(
        &mut self,
        host: &mut dyn PageHost,
        scripts: &[Source],
        stress: bool,
        verify: bool,
        fuel: u64,
        site: Option<(Link, u8)>,
    ) -> Result<(), Termination> {
        dom::check(host)?;
        let mut env = Environment {
            host,
            scratch: BudgetString::new(self.inbound.budget())?,
            outbound: &mut self.outbound,
            closed: false,
        };
        let result = (|| {
            let outcome = if let Some(index) = self.source.take() {
                let options = EngineOptions {
                    hash_key: [env.host.random_u64(), env.host.random_u64()],
                    stress,
                    verify,
                    print: false,
                };
                let budget = self.inbound.budget().child(REALM_BYTES)?;
                let mut engine = Engine::new(&budget, options, site)?;
                bootstrap(
                    &mut engine,
                    &mut env,
                    include_bytes!("exception.js"),
                    Argument::Number(0.0),
                )?;
                bootstrap(
                    &mut engine,
                    &mut env,
                    include_bytes!("text.js"),
                    Argument::Number(0.0),
                )?;
                bootstrap(
                    &mut engine,
                    &mut env,
                    include_bytes!("intl.js"),
                    Argument::Number(0.0),
                )?;
                // Both worker grants require an HTTPS document and script.
                bootstrap(
                    &mut engine,
                    &mut env,
                    include_bytes!("navigator.js"),
                    Argument::Text("worker"),
                )?;
                bootstrap(&mut engine, &mut env, SETUP, Argument::Number(0.0))?;
                let receive = engine.retain_callback()?.ok_or(Fault::Corrupt)?;
                let source = scripts.get(index).ok_or(Fault::Corrupt)?;
                let outcome = engine.run_script(&mut env, source.body.as_bytes(), fuel)?;
                self.realm = Some(Realm { engine, receive });
                outcome
            } else {
                let realm = self.realm.as_mut().ok_or(Fault::Corrupt)?;
                if realm.engine.suspended() {
                    realm.engine.resume(&mut env, fuel)?
                } else if let Some(wire) = self.inbound.remove(0) {
                    realm.engine.run_callback(
                        &mut env,
                        &realm.receive,
                        &[Argument::Text(&wire)],
                        fuel,
                    )?
                } else {
                    realm
                        .engine
                        .run_cleanup(&mut env, fuel)?
                        .unwrap_or(Outcome::Normal)
                }
            };
            if outcome == Outcome::Normal {
                self.realm
                    .as_mut()
                    .ok_or(Fault::Corrupt)?
                    .engine
                    .clear_result()?;
            }
            Ok(outcome)
        })();
        let closed = env.closed;
        dom::check(host)?;
        match result {
            Err(Termination::Cancelled) if closed => {
                self.stop();
                self.ending = Some(Delivery::Close);
            }
            Ok(Outcome::Threw) | Err(Termination::OutOfMemory) => {
                self.fail();
            }
            Err(reason) => return Err(reason),
            Ok(_) => {}
        }
        Ok(())
    }
}

impl Host for Environment<'_> {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        self.host.random_u64()
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        self.host.wall_time_ms()
    }
    fn now(&mut self) -> u64 {
        self.host.now()
    }
    fn deadline(&self) -> Option<u64> {
        self.host.deadline()
    }
    fn cancelled(&self) -> bool {
        self.closed || self.host.cancelled()
    }
    fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        // Reply::Text borrows through the end of one binding call.
        if self.scratch.capacity() > 4096 {
            self.scratch = BudgetString::new(self.scratch.budget()).map_err(Termination::from)?;
        }
        let op = call.text(0)?;
        if op.same(StrView::Latin1(b"blob")) {
            // The worker only installs the UTF-8 binding.
            let action = call.text(1)?;
            const TEXT: &[&[u8]] = &[b"limit", b"prefix", b"encode", b"utf8"];
            if !TEXT.iter().any(|name| action.same(StrView::Latin1(name))) {
                return Err(BindingError::Type("Invalid text operation"));
            }
            return super::blob::call(self.host, call, &mut self.scratch);
        }
        if op.same(StrView::Latin1(b"userAgent")) {
            return Ok(Reply::Text(self.host.user_agent()));
        }
        if op.same(StrView::Latin1(b"randomBytes")) {
            return super::random_bytes(self.host, call);
        }
        if op.same(StrView::Latin1(b"dataKind")) {
            return Ok(call.data_kind(1)?.map_or(Reply::Null, Reply::Text));
        }
        if op.same(StrView::Latin1(b"close")) {
            self.closed = true;
            return Err(Termination::Cancelled.into());
        }
        if op.same(StrView::Latin1(b"post")) {
            return post(self.outbound, self.host, call, 1);
        }
        Err(Termination::Fault(Fault::Corrupt).into())
    }
}
