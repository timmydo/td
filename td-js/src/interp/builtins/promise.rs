//! Promise resolution, jobs and chaining (§27.2).
mod combine;

use super::super::natives::{Args, Native as N};
use super::{fault, Abrupt, Class, Engine, ErrorKind, Host, ObjRef, Value, I, X};
use crate::bytecode::{FIN_NORMAL, FIN_THROW, NO_REG};
use crate::heap::promise::{Capture, Reaction, Record};
use crate::heap::{Attrs, PropertyKey};

const U: Value = Value::UNDEFINED;

#[derive(Clone, Copy)]
struct Capability {
    promise: Value,
    resolve: Value,
    reject: Value,
}

impl Engine {
    fn promise_record(&self, o: ObjRef) -> X<Record> {
        match self.heap.class(o)? {
            Class::Promise(r) => Ok(*r),
            _ => Err(fault()),
        }
    }
    fn record_mut(&mut self, o: ObjRef) -> X<&mut Record> {
        match self.heap.class_mut(o)? {
            Class::Promise(r) => Ok(r),
            _ => Err(fault()),
        }
    }

    // The queue is rooted by the realm even between slices.
    fn link(&mut self, tail: ObjRef, head: ObjRef) -> X<()> {
        let Record::Job { next, .. } = self.record_mut(tail)? else {
            return Err(fault());
        };
        *next = Some(head);
        Ok(())
    }

    fn enqueue(&mut self, first: ObjRef, last: ObjRef) -> X<()> {
        if let Some(tail) = self.intr(I::LastJob)?.object() {
            self.link(tail, first)?;
        } else {
            self.set_intr(I::FirstJob, first.into())?;
        }
        self.set_intr(I::LastJob, last.into())
    }

    fn pop_job(&mut self, job: ObjRef) -> X<(ObjRef, Reaction)> {
        let Record::Job {
            promise,
            reaction,
            next,
        } = self.promise_record(job)?
        else {
            return Err(fault());
        };
        self.set_intr(I::FirstJob, next.map_or(U, Value::from))?;
        if next.is_none() {
            self.set_intr(I::LastJob, U)?;
        }
        Ok((promise, reaction))
    }

    // Move dependent jobs onto the discard list without recursion or
    // allocation. The promise stays pending. Only follow results whose
    // sole producer we are discarding, never a user-supplied capability.
    pub(crate) fn abandon_promise(&mut self, p: ObjRef) -> X<()> {
        for c in self.imports.cache.iter_mut() {
            if let Some(root) = &c.completion {
                if self.heap.rooted(root)?.object() == Some(p) {
                    c.aborted = true;
                }
            }
        }
        if let Record::Pending {
            first: Some(first),
            last: Some(last),
        } = self.promise_record(p)?
        {
            *self.record_mut(p)? = Record::PENDING;
            self.enqueue(first, last)?;
        }
        Ok(())
    }

    fn abandon_output(&mut self, reaction: Reaction) -> X<()> {
        match reaction {
            Reaction::Module(wait) => self.abort_module(wait)?,
            Reaction::Imported { target, .. }
            | Reaction::AsyncFromSync { target, .. }
            | Reaction::RejectAfterClose { target, .. }
            | Reaction::ArrayFromAsync { target, .. } => self.abandon_promise(target)?,
            Reaction::Then {
                intrinsic,
                yes,
                resolve,
                ..
            } => {
                // The returned promise and the one adopting the source
                // may both have waiting reactions.
                if intrinsic {
                    let f = resolve.object().ok_or_else(fault)?;
                    if let Record::Function(
                        _,
                        Capture::Resolve {
                            target: Some(p), ..
                        },
                    ) = self.promise_record(f)?
                    {
                        self.abandon_promise(p)?;
                    }
                }
                if let Some(f) = yes.object() {
                    if let Class::Promise(Record::Function(
                        _,
                        Capture::Resolve {
                            target: Some(p),
                            adoption: true,
                        },
                    )) = self.heap.class(f)?
                    {
                        self.abandon_promise(*p)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn abort_jobs(&mut self) -> X<()> {
        while let Some(job) = self.intr(I::FirstJob)?.object() {
            let (promise, reaction) = self.pop_job(job)?;
            match reaction {
                Reaction::Await(owner) | Reaction::AsyncReturn(owner) => {
                    self.abort_continuation(owner)?
                }
                // Once invoked the thenable can retain its resolver.
                Reaction::Thenable { .. } => self.abandon_promise(promise)?,
                other => self.abandon_output(other)?,
            }
        }
        Ok(())
    }

    pub(crate) fn drain_jobs(&mut self, h: &mut dyn Host) -> X<()> {
        loop {
            // A restored async function can exhaust a slice just like
            // the script. Finish that job before taking the next one.
            if !self.heap.frames.is_empty() {
                self.execute(h, 0)?;
                self.trunc(0);
            }
            let Some(job) = self.intr(I::FirstJob)?.object() else {
                return Ok(());
            };
            self.checkpoint()?;
            self.charge(h, super::super::FUEL_CALL as u32)?;
            let (promise, reaction) = self.pop_job(job)?;
            let r = match reaction {
                Reaction::RejectAfterClose { target, reason } => self.rooted(|e| {
                    e.tpush(job.into())?;
                    e.reject_promise(h, target, reason)
                }),
                Reaction::ArrayFromAsync {
                    target,
                    state,
                    step,
                } => self.rooted(|e| {
                    e.tpush(job.into())?;
                    let Record::Settled { value, rejected } = e.promise_record(promise)? else {
                        return Err(fault());
                    };
                    e.resume_array(h, target, state, step, value, rejected)
                }),
                Reaction::AsyncFromSync {
                    target,
                    done,
                    close,
                } => self.rooted(|e| {
                    e.tpush(job.into())?;
                    let Record::Settled { value, rejected } = e.promise_record(promise)? else {
                        return Err(fault());
                    };
                    if rejected {
                        if let Some(it) = close {
                            e.iterator_close(h, it.into(), true)?;
                        }
                        e.reject_promise(h, target, value)
                    } else {
                        let out = e.iterator_result(h, value, done)?;
                        e.resolve_promise(h, target, out)
                    }
                }),
                Reaction::AsyncReturn(owner) => self.rooted(|e| {
                    e.tpush(job.into())?;
                    let Record::Settled { value, rejected } = e.promise_record(promise)? else {
                        return Err(fault());
                    };
                    e.complete_requests(h, owner, Some((value, rejected)))
                }),
                Reaction::Imported { target, namespace } => self.rooted(|e| {
                    e.tpush(job.into())?;
                    let Record::Settled { value, rejected } = e.promise_record(promise)? else {
                        return Err(fault());
                    };
                    if rejected {
                        e.reject_promise(h, target, value)
                    } else {
                        e.resolve_promise(h, target, namespace.into())
                    }
                }),
                Reaction::Module(wait) => {
                    let Record::Settled { value, rejected } = self.promise_record(promise)? else {
                        return Err(fault());
                    };
                    let root = self.heap.root(job.into())?;
                    let result = self.module_ready(h, wait, value, rejected);
                    self.heap.unroot(root)?;
                    result
                }
                Reaction::Await(owner) => {
                    let Record::Settled { value, rejected } = self.promise_record(promise)? else {
                        return Err(fault());
                    };
                    // The job roots both the saved frame and its input
                    // until the restored registers take over.
                    let root = self.heap.root(job.into())?;
                    let result = self.restore_frame(
                        h,
                        owner,
                        0,
                        NO_REG,
                        value,
                        if rejected { FIN_THROW } else { FIN_NORMAL },
                    );
                    self.heap.unroot(root)?;
                    result
                }
                Reaction::Thenable { receiver, then } => self.rooted(|e| {
                    e.tpush(job.into())?;
                    e.run_executor(h, promise, then, receiver)
                }),
                Reaction::Then {
                    yes,
                    no,
                    resolve,
                    reject,
                    ..
                } => self.rooted(|e| {
                    e.tpush(job.into())?;
                    let Record::Settled { value, rejected } = e.promise_record(promise)? else {
                        return Err(fault());
                    };
                    let handler = if rejected { no } else { yes };
                    let (f, arg) = if !e.callable(handler)? {
                        (if rejected { reject } else { resolve }, value)
                    } else {
                        match e.call(h, handler, U, &[value]) {
                            Ok(v) => (resolve, v),
                            Err(Abrupt::Throw) => (reject, e.take_exception()?),
                            Err(e) => return Err(e),
                        }
                    };
                    e.call(h, f, U, &[arg])?;
                    Ok(())
                }),
            };
            // A custom capability's resolving function can itself throw.
            // The job has no caller. Leave the script completion intact.
            match r {
                Err(Abrupt::Throw) => self.heap.thrown = U,
                Err(err @ Abrupt::Term(_)) => {
                    self.abandon_output(reaction)?;
                    return Err(err);
                }
                other => other?,
            }
        }
    }

    pub(crate) fn attach_reaction(&mut self, p: ObjRef, reaction: Reaction) -> X<()> {
        let job = self.heap.alloc_class(
            None,
            Class::Promise(Record::Job {
                promise: p,
                reaction,
                next: None,
            }),
        )?;
        match self.promise_record(p)? {
            Record::Pending { first, last } => {
                if let Some(tail) = last {
                    self.link(tail, job)?;
                }
                *self.record_mut(p)? = Record::Pending {
                    first: first.or(Some(job)),
                    last: Some(job),
                };
                Ok(())
            }
            Record::Settled { .. } => self.enqueue(job, job),
            _ => Err(fault()),
        }
    }

    fn settle(&mut self, p: ObjRef, value: Value, rejected: bool) -> X<()> {
        let Record::Pending { first, last } = self.promise_record(p)? else {
            return Err(fault());
        };
        *self.record_mut(p)? = Record::Settled { value, rejected };
        if let Some(first) = first {
            self.enqueue(first, last.ok_or_else(fault)?)?;
        }
        Ok(())
    }

    pub(crate) fn reject_promise(&mut self, _h: &mut dyn Host, p: ObjRef, reason: Value) -> X<()> {
        self.settle(p, reason, true)
    }

    fn take_exception(&mut self) -> X<Value> {
        let v = self.heap.thrown;
        self.tpush(v)?;
        self.heap.thrown = U;
        Ok(v)
    }

    pub(crate) fn resolve_promise(&mut self, h: &mut dyn Host, p: ObjRef, v: Value) -> X<()> {
        if v == Value::from(p) {
            let error = self.make_error(
                ErrorKind::Type,
                &[super::Piece::S("Promise cannot resolve itself")],
            )?;
            return self.reject_promise(h, p, error.into());
        }
        if v.object().is_some() {
            let then = match self.get(h, v, self.intr_key(I::Then)?) {
                Ok(then) => then,
                Err(Abrupt::Throw) => {
                    let reason = core::mem::replace(&mut self.heap.thrown, U);
                    return self.reject_promise(h, p, reason);
                }
                Err(err @ Abrupt::Term(_)) => {
                    self.abandon_promise(p)?;
                    return Err(err);
                }
                Err(e) => return Err(e),
            };
            if self.callable(then)? {
                let reaction = Reaction::Thenable { receiver: v, then };
                let job = self.heap.alloc_class(
                    None,
                    Class::Promise(Record::Job {
                        promise: p,
                        reaction,
                        next: None,
                    }),
                )?;
                return self.enqueue(job, job);
            }
        }
        self.settle(p, v, false)
    }

    pub(crate) fn pending_promise(&mut self) -> X<ObjRef> {
        let proto = self.intr_obj(I::PromiseProto)?;
        Ok(self
            .heap
            .alloc_class(Some(proto), Class::Promise(Record::PENDING))?)
    }

    fn promise_object(&self, v: Value) -> X<Option<ObjRef>> {
        if let Some(o) = v.object() {
            if matches!(
                self.heap.class(o)?,
                Class::Promise(Record::Pending { .. } | Record::Settled { .. })
            ) {
                return Ok(Some(o));
            }
        }
        Ok(None)
    }

    /// Creates a rooted builtin with internal slots, no public captures.
    fn promise_function(&mut self, n: N, capture: Capture) -> X<Value> {
        let proto = self.intr_obj(I::FunctionProto)?;
        let f = self
            .heap
            .alloc_class(Some(proto), Class::Promise(Record::Function(n, capture)))?;
        self.tpush(f.into())?;
        self.name_native(f, n)?;
        Ok(f.into())
    }

    fn resolving_functions(&mut self, p: ObjRef, adoption: bool) -> X<Capability> {
        let resolve = self.promise_function(
            N::PromiseFulfill,
            Capture::Resolve {
                target: Some(p),
                adoption,
            },
        )?;
        let reject = self.promise_function(
            N::PromiseFail,
            Capture::Reject(resolve.object().ok_or_else(fault)?),
        )?;
        Ok(Capability {
            promise: p.into(),
            resolve,
            reject,
        })
    }

    /// NewPromiseCapability (§27.2.1.5). The triple stays rooted.
    fn capability(&mut self, h: &mut dyn Host, c: Value) -> X<Capability> {
        if c == self.intr(I::PromiseCtor)? {
            let p = self.pending_promise()?;
            self.tpush(p.into())?;
            return self.resolving_functions(p, false);
        }
        if !self.constructor(h, c)? {
            return Err(self.type_error("Expected a promise constructor"));
        }
        let executor = self.promise_function(
            N::PromiseExecutor,
            Capture::Executor {
                resolve: U,
                reject: U,
            },
        )?;
        let promise = self.invoke(h, c, U, &[executor], true)?;
        self.tpush(promise)?;
        let Record::Function(_, Capture::Executor { resolve, reject }) =
            self.promise_record(executor.object().ok_or_else(fault)?)?
        else {
            return Err(fault());
        };
        if !self.callable(resolve)? || !self.callable(reject)? {
            return Err(self.type_error("Invalid promise capability"));
        }
        Ok(Capability {
            promise,
            resolve,
            reject,
        })
    }

    fn run_executor(
        &mut self,
        h: &mut dyn Host,
        p: ObjRef,
        executor: Value,
        receiver: Value,
    ) -> X<()> {
        let adoption = self.is_native(executor, N::PromiseThen)?;
        let cap = self.resolving_functions(p, adoption)?;
        match self.call(h, executor, receiver, &[cap.resolve, cap.reject]) {
            Err(Abrupt::Throw) => {
                let reason = self.take_exception()?;
                self.resolve_once(h, cap.resolve.object().ok_or_else(fault)?, reason, true)
            }
            Err(err @ Abrupt::Term(_)) if adoption => {
                self.abandon_promise(p)?;
                Err(err)
            }
            r => r.map(|_| ()),
        }
    }

    fn resolve_once(
        &mut self,
        h: &mut dyn Host,
        resolve: ObjRef,
        value: Value,
        reject: bool,
    ) -> X<()> {
        let Record::Function(_, Capture::Resolve { target: slot, .. }) =
            self.record_mut(resolve)?
        else {
            return Err(fault());
        };
        if let Some(p) = slot.take() {
            self.tpush(p.into())?;
            if reject {
                self.reject_promise(h, p, value)?;
            } else {
                self.resolve_promise(h, p, value)?;
            }
        }
        Ok(())
    }

    pub(super) fn species_constructor(
        &mut self,
        h: &mut dyn Host,
        v: Value,
        default: I,
    ) -> X<Value> {
        let c = self.get(h, v, self.intr_key(I::Constructor)?)?;
        if !c.is_undefined() {
            if c.object().is_none() {
                return Err(self.type_error("Expected a constructor object"));
            }
            self.tpush(c)?;
            let s = self.get(h, c, self.sym_key(I::SymSpecies)?)?;
            if !s.is_undefined() && !s.is_null() {
                self.tpush(s)?;
                if !self.constructor(h, s)? {
                    return Err(self.type_error("Species is not a constructor"));
                }
                return Ok(s);
            }
        }
        self.intr(default)
    }

    pub(crate) fn intrinsic_promise_resolve(
        &mut self,
        h: &mut dyn Host,
        value: Value,
    ) -> X<ObjRef> {
        self.rooted(|e| {
            let c = e.intr(I::PromiseCtor)?;
            if let Some(p) = e.promise_object(value)? {
                if e.get(h, value, e.intr_key(I::Constructor)?)? == c {
                    return Ok(p);
                }
            }
            let p = e.pending_promise()?;
            e.tpush(p.into())?;
            e.resolve_promise(h, p, value)?;
            Ok(p)
        })
    }

    fn promise_resolve(&mut self, h: &mut dyn Host, c: Value, value: Value) -> X<Value> {
        if c.object().is_none() {
            return Err(self.type_error("Expected an object"));
        }
        if c == self.intr(I::PromiseCtor)? {
            return Ok(self.intrinsic_promise_resolve(h, value)?.into());
        }
        if self.promise_object(value)?.is_some()
            && self.get(h, value, self.intr_key(I::Constructor)?)? == c
        {
            return Ok(value);
        }
        let cap = self.capability(h, c)?;
        self.call(h, cap.resolve, U, &[value])?;
        Ok(cap.promise)
    }

    fn invoke_then(&mut self, h: &mut dyn Host, v: Value, args: &[Value]) -> X<Value> {
        let then = self.get(h, v, self.intr_key(I::Then)?)?;
        self.call(h, then, v, args)
    }

    pub(crate) fn promise_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.promise_method(h, n, a))
    }

    fn promise_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let x = self.arg(a, 0)?;
        let y = self.arg(a, 1)?;
        let this = a.this;
        match n {
            N::PromiseCtor => {
                if a.new_target.is_undefined() || !self.callable(x)? {
                    return Err(self.type_error("Promise requires new and a callable executor"));
                }
                let p = self.construct_from(
                    h,
                    a.new_target,
                    I::PromiseProto,
                    Class::Promise(Record::PENDING),
                )?;
                self.tpush(p.into())?;
                self.run_executor(h, p, x, U)?;
                Ok(p.into())
            }
            N::PromiseResolve => self.promise_resolve(h, this, x),
            N::PromiseReject => {
                let cap = self.capability(h, this)?;
                self.call(h, cap.reject, U, &[x])?;
                Ok(cap.promise)
            }
            N::PromiseWithResolvers => {
                let cap = self.capability(h, this)?;
                let obj = self
                    .heap
                    .alloc_object(Some(self.intr_obj(I::ObjectProto)?))?;
                self.tpush(obj.into())?;
                for (key, v) in [
                    (I::Promise, cap.promise),
                    (I::Resolve, cap.resolve),
                    (I::Reject, cap.reject),
                ] {
                    self.heap.define_own(
                        obj,
                        PropertyKey::String(self.intr_atom(key)?),
                        v,
                        Attrs::DEFAULT,
                    )?;
                }
                Ok(obj.into())
            }
            N::PromiseTry => {
                if this.object().is_none() {
                    return Err(self.type_error("Expected an object"));
                }
                let args = self.new_array()?;
                self.tpush(args.into())?;
                for i in 1..a.argc {
                    self.charge(h, 1)?;
                    self.array_append(args, self.arg(a, i)?)?;
                }
                let result = self.call(h, self.intr(I::ApplyIntrinsic)?, x, &[U, args.into()]);
                match result {
                    Ok(v) => {
                        self.tpush(v)?;
                        self.promise_resolve(h, this, v)
                    }
                    Err(Abrupt::Throw) => {
                        let reason = self.take_exception()?;
                        let cap = self.capability(h, this)?;
                        self.call(h, cap.reject, U, &[reason])?;
                        Ok(cap.promise)
                    }
                    Err(err) => Err(err),
                }
            }
            N::PromiseAllKeyed
            | N::PromiseAllSettledKeyed
            | N::PromiseAll
            | N::PromiseAllSettled
            | N::PromiseAny
            | N::PromiseRace => self.combine(h, n, this, x),
            N::PromiseThen => {
                let Some(p) = self.promise_object(this)? else {
                    return Err(self.type_error("Expected a Promise"));
                };
                let c = self.species_constructor(h, this, I::PromiseCtor)?;
                let cap = self.capability(h, c)?;
                self.attach_reaction(
                    p,
                    Reaction::Then {
                        intrinsic: c == self.intr(I::PromiseCtor)?,
                        yes: x,
                        no: y,
                        resolve: cap.resolve,
                        reject: cap.reject,
                    },
                )?;
                Ok(cap.promise)
            }
            N::PromiseCatch => self.invoke_then(h, this, &[U, x]),
            N::PromiseFinally => {
                if this.object().is_none() {
                    return Err(self.type_error("Expected an object"));
                }
                let constructor = self.species_constructor(h, this, I::PromiseCtor)?;
                if !self.callable(x)? {
                    return self.invoke_then(h, this, &[x, x]);
                }
                let capture = Capture::Finally {
                    constructor,
                    callback: x,
                };
                let yes = self.promise_function(N::PromiseThenFinally, capture)?;
                let no = self.promise_function(N::PromiseCatchFinally, capture)?;
                self.invoke_then(h, this, &[yes, no])
            }
            _ => self.promise_callback(h, n, a.callee, x, y),
        }
    }
    fn promise_callback(
        &mut self,
        h: &mut dyn Host,
        n: N,
        callee: Value,
        x: Value,
        y: Value,
    ) -> X<Value> {
        let f = callee.object().ok_or_else(fault)?;
        let Record::Function(_, capture) = self.promise_record(f)? else {
            return Err(fault());
        };
        match capture {
            Capture::Resolve { .. } => self.resolve_once(h, f, x, false)?,
            Capture::Reject(resolve) => self.resolve_once(h, resolve, x, true)?,
            Capture::Executor { resolve, reject } => {
                if !resolve.is_undefined() || !reject.is_undefined() {
                    return Err(self.type_error("Capability already initialized"));
                }
                *self.record_mut(f)? = Record::Function(
                    n,
                    Capture::Executor {
                        resolve: x,
                        reject: y,
                    },
                );
            }
            Capture::Finally {
                constructor,
                callback,
            } => {
                let result = self.call(h, callback, U, &[])?;
                self.tpush(result)?;
                let promise = self.promise_resolve(h, constructor, result)?;
                self.tpush(promise)?;
                let thunk = if n == N::PromiseThenFinally {
                    N::PromiseValueThunk
                } else {
                    N::PromiseThrower
                };
                let handler = self.promise_function(thunk, Capture::Thunk(x))?;
                return self.invoke_then(h, promise, &[handler]);
            }
            Capture::Thunk(v) => {
                if n == N::PromiseThrower {
                    self.heap.thrown = v;
                    return Err(Abrupt::Throw);
                }
                return Ok(v);
            }
            Capture::Element { group, index } => {
                return self.combine_element(h, group, index, x, n == N::PromiseOnReason)
            }
        }
        Ok(U)
    }
}
