//! Dynamic import. Only the host can admit bytes, on a later task.
use super::props::{Keys, Own};
use super::*;
use crate::heap::promise::Reaction;
use td_alloc::Budget;

struct Request {
    referrer: Option<usize>,
    specifier: Rooted,
    promise: Rooted,
}

pub(super) struct Cached {
    pub id: usize,
    pub parent: Option<usize>,
    pub rank: usize,
    pub end: usize,
    pub ambiguous: BudgetVec<Rooted>,
    pub aborted: bool,
    pub namespace: Rooted,
    pub completion: Option<Rooted>,
    pub failure: Option<Rooted>,
}

pub(super) struct Imports {
    queue: BudgetVec<Request>,
    committed: usize,
    pub barrier: Option<(usize, Option<usize>, Value)>,
    pub cache: BudgetVec<Cached>,
    pub target: Option<Rooted>,
    pub entry: Option<ObjRef>,
    pub start: Option<usize>,
}
impl Imports {
    pub fn commit_requests(&mut self) {
        self.committed = self.queue.len();
    }
    pub fn new(b: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            committed: 0,
            barrier: None,
            queue: BudgetVec::new(b).map_err(oom)?,
            cache: BudgetVec::new(b).map_err(oom)?,
            target: None,
            entry: None,
            start: None,
        })
    }
}

impl Engine {
    fn import_options(&mut self, h: &mut dyn Host, options: Value) -> X<()> {
        if options.is_undefined() {
            return Ok(());
        }
        if options.object().is_none() {
            return Err(self.type_error("Expected import options object"));
        }
        let with = self.heap.intern_str("with")?;
        self.tpush(with.into())?;
        let attrs = self.get(h, options, Key::Prop(PropertyKey::String(with)))?;
        if attrs.is_undefined() {
            return Ok(());
        }
        let Some(obj) = attrs.object() else {
            return Err(self.type_error("Expected import attributes object"));
        };
        self.tpush(attrs)?;
        let keys = self.own_keys_list(h, obj, Keys::Strings)?;
        self.tpush(keys.into())?;
        let mut invalid = false;
        let mut any = false;
        // EnumerableOwnProperties reads every value before validation.
        for i in 0..self.elements_len(keys)? {
            self.charge(h, 1)?;
            let key = Self::key_from_list(self.element(keys, i)?)?;
            match self.get_own_property(h, obj, key)? {
                Own::Data(_, a) | Own::Accessor(_, _, a) if a.has(Attrs::ENUMERABLE) => {
                    any = true;
                    invalid |= self.get(h, attrs, key)?.string().is_none();
                }
                _ => (),
            }
        }
        if invalid {
            return Err(self.type_error("Expected string import attribute"));
        }
        if any {
            return Err(self.type_error("Unsupported module attribute"));
        }
        Ok(())
    }

    pub(super) fn request_import(
        &mut self,
        h: &mut dyn Host,
        referrer: Option<usize>,
        v: Value,
        options: Value,
        op: Op,
    ) -> X<ObjRef> {
        self.rooted(|e| {
            let p = e.pending_promise()?;
            e.tpush(p.into())?;
            let queued = (|| {
                let name = e.string_of(h, v)?;
                e.tpush(name.into())?;
                e.import_options(h, options)?;
                if op == Op::ImportDefer {
                    return Err(e.type_error("Deferred evaluation unavailable"));
                }
                if !h.allow_dynamic_import() {
                    return Err(e.type_error("Module import refused"));
                }
                // This host is JavaScript-only. No supported module has a
                // source object, so never request an evaluation graph.
                if op == Op::ImportSource {
                    return Err(e.throw(
                        ErrorKind::Syntax,
                        &[Piece::S("No source object for JavaScript module")],
                    ));
                }
                e.heap.flatten(name)?;
                if e.imports.queue.len() >= 1024 {
                    return Err(e.type_error("Module import refused"));
                }
                e.heap.retry(|_| Ok(e.imports.queue.try_reserve(1)?))?;
                let request = Request {
                    referrer,
                    specifier: e.heap.root(name.into())?,
                    promise: e.heap.root(p.into())?,
                };
                e.imports
                    .queue
                    .push_within_capacity(request)
                    .map_err(|_| fault())?;
                Ok(())
            })();
            match queued {
                Err(Abrupt::Throw) => {
                    e.reject_promise(h, p, e.heap.thrown)?;
                    e.heap.thrown = Value::UNDEFINED;
                }
                other => other?,
            }
            Ok(p)
        })
    }

    /// The next import's referring module or script id (if supplied)
    /// and exact UTF-16 specifier. Does not consume the request.
    pub fn pending_import(&self) -> Result<Option<(Option<usize>, StrView<'_>)>, Termination> {
        self.idle()?;
        let Some(req) = self.imports.queue.first() else {
            return Ok(None);
        };
        let r = self
            .heap
            .rooted(&req.specifier)?
            .string()
            .ok_or(Fault::Corrupt)?;
        Ok(Some((req.referrer, self.heap.string(r)?)))
    }

    /// Complete the oldest request with an admitted identity or a
    /// refusal. Module identities must be stable across this realm.
    pub fn run_import(
        &mut self,
        host: &mut dyn Host,
        loader: &dyn ModuleLoader,
        id: Option<usize>,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.idle()?;
        let req = self.imports.queue.remove(0).ok_or(Fault::Corrupt)?;
        self.imports.commit_requests();
        self.heap.unroot(req.specifier)?;
        self.imports.target = Some(req.promise);
        if let Some(id) = id.filter(|_| host.allow_dynamic_import()) {
            return self.run_module(host, loader, id, fuel);
        }
        if let Err(e) = self.check_host(host) {
            return self.finish(Err(e));
        }
        self.begin_slice(fuel);
        let err = self.type_error("Cannot resolve module");
        let outcome = self.finish(Err(err))?;
        self.import_jobs(host, outcome)
    }

    pub(super) fn import_jobs(
        &mut self,
        h: &mut dyn Host,
        outcome: Outcome,
    ) -> Result<Outcome, Termination> {
        self.begin_jobs(h, outcome)?;
        self.run_slice(h)
    }

    pub(super) fn begin_jobs(
        &mut self,
        h: &mut dyn Host,
        mut outcome: Outcome,
    ) -> Result<(), Termination> {
        if let Some(root) = self.imports.target.take() {
            let target = self.heap.rooted(&root)?.object().ok_or(Fault::Corrupt)?;
            let settled = self.rooted(|e| {
                if outcome == Outcome::Threw {
                    return e.reject_promise(h, target, e.result()?);
                }
                let namespace = e.imports.entry.ok_or_else(fault)?;
                if let Some(root) = &e.module_result {
                    let p = e.heap.rooted(root)?.object().ok_or_else(fault)?;
                    e.attach_reaction(p, Reaction::Imported { target, namespace })
                } else {
                    e.resolve_promise(h, target, namespace.into())
                }
            });
            self.heap.unroot(root)?;
            if let Some(root) = self.module_result.take() {
                self.heap.unroot(root)?;
            }
            if let Err(err) = settled {
                self.finish(Err(err))?;
            }
            self.heap.set_rooted(&self.result, Value::UNDEFINED)?;
            outcome = Outcome::Normal;
        }
        self.imports.barrier = None;
        self.imports.entry = None;
        self.imports.start = None;
        self.draining = Some(outcome);
        self.running = true;
        Ok(())
    }

    /// Release cache roots for identities the host will never import
    /// again. Live code and pending jobs retain their own references.
    pub fn retain_modules(
        &mut self,
        mut keep: impl FnMut(usize) -> bool,
    ) -> Result<(), Termination> {
        self.idle()?;
        for i in (0..self.imports.cache.len()).rev() {
            if !keep(self.imports.cache.get(i).ok_or(Fault::Corrupt)?.id) {
                self.forget_module(i)?;
            }
        }
        Ok(())
    }

    fn forget_module(&mut self, index: usize) -> Result<(), Termination> {
        let mut cached = self.imports.cache.remove(index).ok_or(Fault::Corrupt)?;
        while let Some(root) = cached.ambiguous.pop() {
            self.heap.unroot(root)?;
        }
        self.heap.unroot(cached.namespace)?;
        for root in [cached.completion, cached.failure].into_iter().flatten() {
            self.heap.unroot(root)?;
        }
        Ok(())
    }

    pub(super) fn after_modules(&mut self, v: Value) -> X<Value> {
        let Some((rank, parent, reason)) = self.imports.barrier.take() else {
            return Ok(v);
        };
        self.heap.thrown = reason;
        self.failed_graph(rank, parent)?;
        self.release_gates(rank)?;
        Err(Abrupt::Throw)
    }

    pub(super) fn failed_graph(&mut self, rank: usize, mut failing: Option<usize>) -> X<()> {
        let Some(start) = self.imports.start else {
            return Ok(());
        };
        self.imports.barrier = None;
        // Reverse discovery order reaches each synchronous importer
        // after its failing dependency. Unvisited siblings can be
        // imported independently by a later request.
        for i in (start..self.imports.cache.len()).rev() {
            let cached = self.imports.cache.get_mut(i).ok_or_else(fault)?;
            // Earlier bodies in an open cycle fail with its root.
            if Some(cached.id) == failing || (cached.rank <= rank && cached.end >= rank) {
                if Some(cached.id) == failing {
                    failing = cached.parent;
                }
                if let Some(root) = cached.completion.take() {
                    self.heap.unroot(root)?;
                }
                cached.failure = Some(self.heap.root(self.heap.thrown)?);
            } else if cached.rank > rank {
                self.forget_module(i)?;
            }
        }
        Ok(())
    }

    fn discard_import(&mut self, root: Rooted) -> Result<(), Termination> {
        let p = self.heap.rooted(&root)?.object().ok_or(Fault::Corrupt)?;
        self.abandon_promise(p).map_err(|_| Fault::Corrupt)?;
        self.heap.unroot(root)
    }

    pub(super) fn abort_imports(&mut self) -> Result<(), Termination> {
        if let Some(start) = self.imports.start.take() {
            let current = self
                .heap
                .frames
                .iter()
                .rev()
                .find(|f| f.code.kind == CodeKind::Module)
                .and_then(|f| f.code.referrer);
            let rank = self
                .imports
                .cache
                .iter()
                .skip(start)
                .find(|c| Some(c.id) == current)
                .map_or(0, |c| c.rank);
            for i in (start..self.imports.cache.len()).rev() {
                let c = self.imports.cache.get_mut(i).ok_or(Fault::Corrupt)?;
                if self.imports.entry.is_none() || c.rank > rank || current.is_none() {
                    self.forget_module(i)?;
                } else if c.end >= rank {
                    c.aborted = true;
                }
            }
        }
        self.imports.barrier = None;
        self.imports.entry = None;
        if let Some(t) = self.imports.target.take() {
            self.discard_import(t)?;
        }
        while self.imports.queue.len() > self.imports.committed {
            let req = self.imports.queue.pop().ok_or(Fault::Corrupt)?;
            self.discard_import(req.promise)?;
            self.heap.unroot(req.specifier)?;
        }
        Ok(())
    }
}
