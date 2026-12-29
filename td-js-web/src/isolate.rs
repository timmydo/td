//! The page scheduler owns the document and its host grants. A route
//! moves all execution, including setup and workers, to a site child.
use td_alloc::{Budget, BudgetVec, Buffer};
use td_js::{
    Argument, Begun, EngineOptions, Fault, Host, ModuleLoader, Outcome, StrView, Termination,
};

mod child;
pub use child::{Child, Peer};
mod graph;
use graph::Graph;

pub type Service<'a> = dyn FnMut(&[u8], &mut BudgetVec<u8>) -> Option<()> + 'a;

/// A trusted renderer issues a fresh key for each document. The call
/// must reject a key outside its document's active task scope.
#[derive(Clone, Copy)]
pub struct Link {
    pub key: u64,
    pub call: fn(u64, &[u8], &mut Service<'_>) -> Option<Buffer<u8>>,
}

const BAD: Termination = Termination::Fault(Fault::Corrupt);
const CREATE: u8 = 0;
const SCRIPT: u8 = 1;
const MODULE: u8 = 2;
const IMPORT: u8 = 3;
const RESUME: u8 = 4;
const CALLBACK: u8 = 5;
const CLEANUP: u8 = 6;
const ROOT: u8 = 7;
const RELEASE: u8 = 8;
const CLEAR: u8 = 9;
const PENDING: u8 = 10;
const KEEP: u8 = 11;
const UNIT: u8 = 12;
const BODY: u8 = 13;
use crate::session::modules::{MAX_PER_UNIT, MAX_URL};

type Bytes = BudgetVec<u8>;
type Result<T> = core::result::Result<T, Termination>;

pub(crate) fn put(out: &mut Bytes, bytes: &[u8]) -> Result<()> {
    if bytes.len() > td_js::BINDING_BYTES.saturating_sub(out.len()) {
        return Err(Termination::OutOfMemory);
    }
    Ok(out.try_extend_from_slice(bytes)?)
}
pub(crate) fn word(out: &mut Bytes, n: usize) -> Result<()> {
    put(out, &u32::try_from(n).map_err(|_| BAD)?.to_le_bytes())
}
pub(crate) fn string(out: &mut Bytes, s: &[u8]) -> Result<()> {
    word(out, s.len())?;
    put(out, s)
}
pub(crate) fn units(out: &mut Bytes, view: StrView<'_>) -> Result<()> {
    word(out, view.len())?;
    for unit in view.units() {
        put(out, &unit.to_le_bytes())?;
    }
    Ok(())
}

struct Read<'a>(&'a [u8]);
impl<'a> Read<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or(BAD)?;
        self.0 = tail;
        Ok(head)
    }
    fn byte(&mut self) -> Result<u8> {
        self.take(1)?.first().copied().ok_or(BAD)
    }
    fn flag(&mut self) -> Result<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(BAD),
        }
    }
    fn word(&mut self) -> Result<usize> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| BAD)?) as usize)
    }
    fn long(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| BAD)?,
        ))
    }
    fn opt(&mut self) -> Result<Option<usize>> {
        let n = self.word()?;
        Ok(n.checked_sub(1))
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        let n = self.word()?;
        self.take(n)
    }
    fn text(&mut self) -> Result<&'a str> {
        core::str::from_utf8(self.string()?).map_err(|_| BAD)
    }
    fn units(&mut self, b: &Budget) -> Result<BudgetVec<u16>> {
        let n = self.word()?;
        let raw = self.take(n.checked_mul(2).ok_or(BAD)?)?;
        let mut out = td_alloc::BudgetVec::with_capacity(b, n)?;
        for &pair in raw.as_chunks::<2>().0 {
            out.try_push(u16::from_le_bytes(pair))?;
        }
        Ok(out)
    }
    fn end(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(BAD)
        }
    }
}
fn opt(out: &mut Bytes, id: Option<usize>) -> Result<()> {
    word(
        out,
        match id {
            None => 0,
            Some(n) => n.checked_add(1).ok_or(BAD)?,
        },
    )
}

pub(super) struct Callback(Option<td_js::Callback>);

// Keep the local engine inline as before. No second allocation for a
// non-browser embedder and no fallback after a failed remote command.
#[allow(clippy::large_enum_variant)]
pub(super) enum Engine {
    Local(td_js::Engine),
    Site(Remote),
}
pub(super) struct Remote {
    link: Link,
    slot: u8,
    sent: usize,
    budget: Budget,
    suspended: bool,
    cleanup: bool,
    yes: bool,
    begun: Begun,
    name: BudgetVec<u16>,
    parent: Option<Option<usize>>,
}

// Send a terminating reply so an orderly worker close keeps the channel
// usable. The browser also enforces that outcome independently.
struct Guard<'a> {
    host: &'a mut dyn Host,
    stop: &'a mut Option<Termination>,
}
impl Host for Guard<'_> {
    fn binding(
        &mut self,
        call: &mut td_js::Binding<'_>,
    ) -> core::result::Result<td_js::Reply<'_>, td_js::BindingError> {
        if let Err(t) = crate::dom::check(self.host) {
            *self.stop = Some(t);
            return Err(t.into());
        }
        let result = self.host.binding(call);
        if let Err(td_js::BindingError::Terminate(t)) = &result {
            *self.stop = Some(*t);
        }
        result
    }
    fn cancelled(&self) -> bool {
        self.host.cancelled()
    }
    fn deadline(&self) -> Option<u64> {
        self.host.deadline()
    }
    fn now(&mut self) -> u64 {
        self.host.now()
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        self.host.random_u64()
    }
    fn wall_time_ms(&mut self) -> i64 {
        self.host.wall_time_ms()
    }
}

impl Remote {
    fn call(
        &mut self,
        op: u8,
        mut host: Option<&mut dyn Host>,
        fuel: u64,
        write: impl FnOnce(&mut Bytes) -> Result<()>,
    ) -> Result<Option<Outcome>> {
        let mut msg = td_alloc::BudgetVec::with_capacity(&self.budget, 64)?;
        let dynamic = host.as_ref().is_some_and(|h| h.allow_dynamic_import());
        let strings = host.as_ref().is_some_and(|h| h.allow_compile_strings());
        put(&mut msg, &[self.slot, op, dynamic as u8, strings as u8])?;
        put(&mut msg, &fuel.to_le_bytes())?;
        write(&mut msg)?;
        let mut failure = None;
        let answer = (self.link.call)(self.link.key, &msg, &mut |req, out| {
            if failure.is_some() {
                return None;
            }
            let Some(h) = host.as_deref_mut() else {
                failure = Some(BAD);
                return None;
            };
            let mut guard = Guard {
                host: h,
                stop: &mut failure,
            };
            match td_js::serve_binding(&mut guard, &self.budget, req, out) {
                Ok(()) => Some(()),
                Err(e) => {
                    failure.get_or_insert(e);
                    None
                }
            }
        });
        if let Some(e) = failure {
            return Err(e);
        }
        let answer = answer.ok_or(Termination::Cancelled)?;
        drop(msg);
        if answer.len() > td_js::BINDING_BYTES {
            return Err(BAD);
        }
        let mut input = Read(&answer);
        let outcome = match input.byte()? {
            0 => None,
            1 => Some(Outcome::Normal),
            2 => Some(Outcome::Threw),
            3 => Some(Outcome::Suspended),
            4 if input.0.is_empty() => return Err(Termination::OutOfMemory),
            5 if input.0.is_empty() => return Err(Termination::Cancelled),
            6 if input.0.is_empty() => return Err(Termination::Deadline),
            _ => return Err(BAD),
        };
        if op != CLEANUP && host.is_some() != outcome.is_some() {
            return Err(BAD);
        }
        let cleanup = input.flag()?;
        let yes = input.flag()?;
        if yes && outcome != Some(Outcome::Normal) {
            return Err(BAD);
        }
        let begun = match input.byte()? {
            0 => Begun::No,
            1 => Begun::Unresolved,
            2 => Begun::Yes,
            _ => return Err(BAD),
        };
        let pending = if op == PENDING && input.flag()? {
            let parent = input.opt()?;
            if input.0.len() > 4 + 2 * MAX_URL {
                return Err(BAD);
            }
            Some((parent, input.units(&self.budget)?))
        } else {
            None
        };
        input.end()?;
        self.cleanup = cleanup;
        self.yes = yes;
        self.begun = begun;
        self.suspended = outcome == Some(Outcome::Suspended);
        if let Some((parent, name)) = pending {
            self.name = name;
            self.parent = Some(parent);
        } else if op == PENDING {
            self.parent = None;
            self.name.clear();
        }
        Ok(outcome)
    }
    fn run(
        &mut self,
        op: u8,
        host: &mut dyn Host,
        fuel: u64,
        write: impl FnOnce(&mut Bytes) -> Result<()>,
    ) -> Result<Outcome> {
        self.call(op, Some(host), fuel, write)?.ok_or(BAD)
    }
    fn simple(&mut self, op: u8, write: impl FnOnce(&mut Bytes) -> Result<()>) -> Result<()> {
        self.call(op, None, 0, write)?;
        Ok(())
    }
}

impl Engine {
    pub(super) fn new(
        b: &Budget,
        options: EngineOptions,
        site: Option<(Link, u8)>,
    ) -> Result<Self> {
        let Some((link, slot)) = site else {
            return Ok(Self::Local(td_js::Engine::new(b, options)?));
        };
        let mut remote = Remote {
            link,
            slot,
            sent: 0,
            budget: b.try_clone()?,
            suspended: false,
            cleanup: false,
            yes: false,
            begun: Begun::No,
            name: BudgetVec::new(b)?,
            parent: None,
        };
        remote.simple(CREATE, |_| Ok(()))?;
        Ok(Self::Site(remote))
    }
    pub(super) fn suspended(&self) -> bool {
        match self {
            Self::Local(e) => e.suspended(),
            Self::Site(r) => r.suspended,
        }
    }
    pub(super) fn cleanup_pending(&self) -> bool {
        match self {
            Self::Local(e) => e.cleanup_pending(),
            Self::Site(r) => r.cleanup,
        }
    }
    pub(super) fn prevented(&self) -> bool {
        match self {
            Self::Local(e) => e.result().ok().and_then(|v| v.as_bool()) == Some(true),
            Self::Site(r) => r.yes,
        }
    }
    /// Only the engine that ran it knows.
    pub(super) fn begun(&self) -> Begun {
        match self {
            Self::Local(e) => e.begun(),
            Self::Site(r) => r.begun,
        }
    }
    pub(super) fn clear_result(&mut self) -> Result<()> {
        match self {
            Self::Local(e) => e.clear_result(),
            Self::Site(r) => r.simple(CLEAR, |_| Ok(())),
        }
    }
    pub(super) fn retain_callback(&mut self) -> Result<Option<Callback>> {
        match self {
            Self::Local(e) => Ok(e.retain_callback()?.map(|v| Callback(Some(v)))),
            Self::Site(r) => {
                r.simple(ROOT, |_| Ok(()))?;
                Ok(Some(Callback(None)))
            }
        }
    }
    pub(super) fn release_callback(&mut self, cb: Callback) -> Result<()> {
        match (self, cb.0) {
            (Self::Local(e), Some(c)) => e.release_callback(c),
            (Self::Site(r), None) => r.simple(RELEASE, |_| Ok(())),
            _ => Err(BAD),
        }
    }
    pub(super) fn run_script(
        &mut self,
        h: &mut dyn Host,
        source: &[u8],
        fuel: u64,
    ) -> Result<Outcome> {
        self.run_script_at(h, source, None, fuel)
    }
    pub(super) fn run_script_at(
        &mut self,
        h: &mut dyn Host,
        source: &[u8],
        id: Option<usize>,
        fuel: u64,
    ) -> Result<Outcome> {
        match self {
            Self::Local(e) => e.run_script_at(h, source, id, fuel),
            Self::Site(r) => r.run(SCRIPT, h, fuel, |b| {
                opt(b, id)?;
                string(b, source)
            }),
        }
    }
    pub(super) fn run_cleanup(&mut self, h: &mut dyn Host, fuel: u64) -> Result<Option<Outcome>> {
        match self {
            Self::Local(e) => e.run_cleanup(h, fuel),
            Self::Site(r) => r.call(CLEANUP, Some(h), fuel, |_| Ok(())),
        }
    }
    pub(super) fn resume(&mut self, h: &mut dyn Host, fuel: u64) -> Result<Outcome> {
        match self {
            Self::Local(e) => e.resume(h, fuel),
            Self::Site(r) => r.run(RESUME, h, fuel, |_| Ok(())),
        }
    }
    pub(super) fn run_callback(
        &mut self,
        h: &mut dyn Host,
        cb: &Callback,
        args: &[Argument<'_>],
        fuel: u64,
    ) -> Result<Outcome> {
        match (self, cb.0.as_ref()) {
            (Self::Local(e), Some(c)) => e.run_callback(h, c, args, fuel),
            (Self::Site(r), None) => r.run(CALLBACK, h, fuel, |b| {
                word(b, args.len())?;
                for a in args {
                    match a {
                        Argument::Number(n) => {
                            put(b, &[0])?;
                            put(b, &n.to_le_bytes())?;
                        }
                        Argument::Text(t) => {
                            put(b, &[1])?;
                            string(b, t.as_bytes())?;
                        }
                        Argument::Bytes(s) => {
                            put(b, &[2])?;
                            string(b, s)?;
                        }
                        Argument::Binding => put(b, &[3])?,
                    }
                }
                Ok(())
            }),
            _ => Err(BAD),
        }
    }
    pub(super) fn pending_import(&mut self) -> Result<Option<(Option<usize>, StrView<'_>)>> {
        match self {
            Self::Local(e) => e.pending_import(),
            Self::Site(r) => {
                r.simple(PENDING, |_| Ok(()))?;
                Ok(r.parent.map(|p| (p, StrView::Utf16(&r.name))))
            }
        }
    }
    pub(super) fn retain_modules(
        &mut self,
        count: usize,
        mut keep: impl FnMut(usize) -> bool,
    ) -> Result<()> {
        match self {
            Self::Local(e) => e.retain_modules(keep),
            Self::Site(r) => r.simple(KEEP, |b| {
                for i in 0..count {
                    put(b, &[keep(i) as u8])?;
                }
                Ok(())
            }),
        }
    }
    pub(super) fn run_module(
        &mut self,
        h: &mut dyn Host,
        loader: &dyn ModuleLoader,
        id: usize,
        fuel: u64,
    ) -> Result<Outcome> {
        let Self::Local(e) = self else {
            return Err(BAD);
        };
        e.run_module(h, loader, id, fuel)
    }
    pub(super) fn graph(
        &mut self,
        h: &mut dyn Host,
        g: &crate::session::modules::Graph,
        id: Option<usize>,
        import: bool,
        fuel: u64,
    ) -> Result<Outcome> {
        match self {
            Self::Local(e) if import => e.run_import(h, g, id, fuel),
            Self::Local(e) => e.run_module(h, g, id.ok_or(BAD)?, fuel),
            Self::Site(r) => {
                // Identities are stable. A later import adds a suffix, and
                // rejected additions never reach this execution boundary.
                while r.sent < g.len() {
                    let next = r.sent;
                    crate::dom::check(h)?;
                    r.simple(UNIT, |b| g.transfer(next, b))?;
                    if let Some(source) = g.source(next) {
                        for chunk in source.chunks(64 << 10) {
                            crate::dom::check(h)?;
                            r.simple(BODY, |b| put(b, chunk))?;
                        }
                    }
                    r.sent += 1;
                }
                r.run(if import { IMPORT } else { MODULE }, h, fuel, |b| {
                    opt(b, id)?;
                    put(b, &[g.shared() as u8])
                })
            }
        }
    }
}
