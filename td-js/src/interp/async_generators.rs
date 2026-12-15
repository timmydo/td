//! Async generators (§27.6). A request stays at the head during
//! execution, including awaits. Further calls only append to the queue.
use super::natives::{Args, Native};
use super::{
    fault, Abrupt, Class, Continuation, Engine, Entered, ErrorKind, Flow, Host, ObjRef, Piece,
    Value, I, MAX_FRAMES, NO_REG, X,
};
use crate::bytecode::{FIN_NORMAL, FIN_RETURN, FIN_THROW, FIN_YIELD};
use crate::heap::object::{Request, Requests};
use crate::heap::promise::Reaction;

impl Engine {
    fn requests(&self, owner: ObjRef) -> X<Option<(ObjRef, ObjRef)>> {
        match self.heap.class(owner)? {
            Class::Continuation(_, Requests::Pending { first, last }) => Ok(Some((*first, *last))),
            Class::Continuation(_, Requests::Idle) => Ok(None),
            _ => Err(fault()),
        }
    }

    fn set_requests(&mut self, owner: ObjRef, requests: Requests) -> X<()> {
        let Class::Continuation(_, queue) = self.heap.class_mut(owner)? else {
            return Err(fault());
        };
        *queue = requests;
        Ok(())
    }

    pub(super) fn current_request(&self, owner: ObjRef) -> X<Request> {
        let (first, _) = self.requests(owner)?.ok_or_else(fault)?;
        let Class::AsyncRequest(r) = self.heap.class(first)? else {
            return Err(fault());
        };
        Ok(*r)
    }

    pub(super) fn async_request(
        &mut self,
        h: &mut dyn Host,
        n: Native,
        a: &Args,
        base: u32,
        ret: u32,
    ) -> X<Entered> {
        let mode = match n {
            Native::AsyncGeneratorNext => FIN_NORMAL,
            Native::AsyncGeneratorThrow => FIN_THROW,
            Native::AsyncGeneratorReturn => FIN_RETURN,
            _ => return Err(fault()),
        };
        let value = self.arg(a, 0)?;
        let promise = self.pending_promise()?;
        let resume = self.rooted(|e| {
            e.tpush(promise.into())?;
            let owner = a.this.object();
            let state = match owner {
                Some(o) => Some(e.heap.class(o)?),
                None => None,
            };
            let start = match state {
                // Even while resolving an earlier result, a completed
                // generator answers next and throw immediately (§27.6.1).
                Some(Class::Continuation(
                    Continuation::Completed,
                    Requests::Idle | Requests::Pending { .. },
                )) if mode != FIN_RETURN => {
                    if mode == FIN_THROW {
                        e.reject_promise(h, promise, value)?;
                    } else {
                        let result = e.iterator_result(h, Value::UNDEFINED, true)?;
                        e.resolve_promise(h, promise, result)?;
                    }
                    return Ok(None);
                }
                Some(Class::Continuation(_, Requests::Pending { .. })) => false,
                Some(Class::Continuation(Continuation::Suspended(f), Requests::Idle)) => {
                    mode == FIN_NORMAL || f.value_reg != NO_REG
                }
                Some(Class::Continuation(
                    Continuation::Completed | Continuation::Executing,
                    Requests::Idle,
                )) => false,
                _ => {
                    let err = e.make_error(
                        ErrorKind::Type,
                        &[Piece::S("Incompatible async generator receiver")],
                    )?;
                    e.reject_promise(h, promise, err.into())?;
                    return Ok(None);
                }
            };
            if start && e.heap.frames.len() >= MAX_FRAMES {
                let err = e.make_error(ErrorKind::Range, &[Piece::S("too much recursion")])?;
                e.reject_promise(h, promise, err.into())?;
                return Ok(None);
            }
            let owner = owner.ok_or_else(fault)?;
            let request = e.heap.alloc_class(
                None,
                Class::AsyncRequest(Request {
                    mode,
                    value,
                    promise,
                    next: None,
                }),
            )?;
            if let Some((first, last)) = e.requests(owner)? {
                let Class::AsyncRequest(r) = e.heap.class_mut(last)? else {
                    return Err(fault());
                };
                r.next = Some(request);
                e.set_requests(
                    owner,
                    Requests::Pending {
                        first,
                        last: request,
                    },
                )?;
                return Ok(None);
            }
            e.set_requests(
                owner,
                Requests::Pending {
                    first: request,
                    last: request,
                },
            )?;
            if matches!(
                e.heap.class(owner)?,
                Class::Continuation(Continuation::Executing, _)
            ) {
                // Re-entry from a yielded result's then getter. The
                // active frame will pick up the request after the getter.
                Ok(None)
            } else if start {
                Ok(Some(owner))
            } else {
                // Throw or return before the body starts skips it entirely.
                e.complete_requests(h, owner, None)?;
                Ok(None)
            }
        })?;
        if let Some(owner) = resume {
            self.restore_frame(h, owner, base, ret, value, mode)?;
            Ok(Entered::Frame)
        } else {
            Ok(Entered::Value(promise.into()))
        }
    }

    fn respond(
        &mut self,
        h: &mut dyn Host,
        owner: ObjRef,
        value: Value,
        rejected: bool,
        done: bool,
    ) -> X<()> {
        let request = self.current_request(owner)?;
        let (_, last) = self.requests(owner)?.ok_or_else(fault)?;
        let queue = match request.next {
            Some(first) => Requests::Pending { first, last },
            None => Requests::Idle,
        };
        self.rooted(|e| {
            // PromiseResolve may just have thrown a fresh object.
            e.tpush(value)?;
            e.tpush(request.promise.into())?;
            // Resolving observes the result's then getter, which may
            // immediately start a return on a completed generator.
            e.set_requests(owner, queue)?;
            if rejected {
                e.reject_promise(h, request.promise, value)
            } else {
                let result = e.iterator_result(h, value, done)?;
                e.resolve_promise(h, request.promise, result)
            }
        })
    }

    // A completed generator still awaits each return value in order.
    fn drain_requests(&mut self, h: &mut dyn Host, owner: ObjRef) -> X<()> {
        while let Class::Continuation(Continuation::Completed, Requests::Pending { .. }) =
            self.heap.class(owner)?
        {
            self.charge(h, 1)?;
            let r = self.current_request(owner)?;
            match r.mode {
                FIN_NORMAL => self.respond(h, owner, Value::UNDEFINED, false, true)?,
                FIN_THROW => self.respond(h, owner, r.value, true, true)?,
                FIN_RETURN => {
                    let Class::Continuation(state, _) = self.heap.class_mut(owner)? else {
                        return Err(fault());
                    };
                    *state = Continuation::AwaitingReturn;
                    match self.intrinsic_promise_resolve(h, r.value) {
                        Ok(p) => return self.attach_reaction(p, Reaction::AsyncReturn(owner)),
                        Err(Abrupt::Throw) => {
                            let reason =
                                core::mem::replace(&mut self.heap.thrown, Value::UNDEFINED);
                            self.complete_frame(owner)?;
                            self.respond(h, owner, reason, true, true)?;
                        }
                        Err(e) => return Err(e),
                    }
                }
                _ => return Err(fault()),
            }
        }
        Ok(())
    }

    pub(super) fn complete_requests(
        &mut self,
        h: &mut dyn Host,
        owner: ObjRef,
        result: Option<(Value, bool)>,
    ) -> X<()> {
        // A return job or a pre-start return may have no active frame
        // for abort_task to clean up if user code cancels the task.
        let outcome = (|| {
            self.complete_frame(owner)?;
            if let Some((value, rejected)) = result {
                self.respond(h, owner, value, rejected, true)?;
            }
            self.drain_requests(h, owner)
        })();
        if let Err(Abrupt::Term(_)) = outcome {
            self.abort_continuation(owner)?;
        }
        outcome
    }

    pub(super) fn finish_async_generator(
        &mut self,
        h: &mut dyn Host,
        v: Value,
        rejected: bool,
        stop: usize,
    ) -> X<Flow> {
        let owner = self.frame()?.continuation.ok_or_else(fault)?;
        let promise = self.current_request(owner)?.promise;
        self.rooted(|e| {
            e.tpush(v)?;
            e.tpush(promise.into())?;
            e.complete_requests(h, owner, Some((v, rejected)))
        })?;
        self.return_to_caller(promise.into(), stop)
    }

    pub(super) fn async_yield(
        &mut self,
        h: &mut dyn Host,
        owner: ObjRef,
        dst: u32,
        mode: u32,
        stop: usize,
    ) -> X<Flow> {
        let base = self.frame()?.base;
        self.respond(h, owner, self.reg(base, dst)?, false, false)?;
        if self.requests(owner)?.is_some() {
            // Already running in an await job. The next request continues
            // on this frame without an extra promise job.
            let r = self.current_request(owner)?;
            self.set_reg(base, dst, r.value)?;
            self.set_reg(base, mode, Value::int(r.mode))?;
            return Ok(Flow::Next);
        }
        self.save_frame(h, owner, dst, mode)?;
        self.return_to_caller(Value::UNDEFINED, stop)
    }

    /// Call the delegate, preserving the action to take after Await.
    pub(super) fn async_delegate(
        &mut self,
        h: &mut dyn Host,
        it: Value,
        next: Value,
        value: Value,
        mode: i32,
    ) -> X<(Value, i32)> {
        let (method, action) = match mode {
            FIN_NORMAL => (next, FIN_NORMAL),
            FIN_THROW => match self.get_method(h, it, self.intr_key(I::Throw)?)? {
                Some(m) => (m, FIN_NORMAL),
                None => {
                    let Some(close) = self.get_method(h, it, self.intr_key(I::Return)?)? else {
                        return Err(self.type_error("Iterator has no throw method"));
                    };
                    return Ok((self.call(h, close, it, &[])?, FIN_THROW));
                }
            },
            FIN_RETURN => match self.get_method(h, it, self.intr_key(I::Return)?)? {
                Some(m) => (m, FIN_RETURN),
                None => return Ok((value, FIN_YIELD)),
            },
            _ => return Err(fault()),
        };
        Ok((self.call(h, method, it, &[value])?, action))
    }

    pub(super) fn async_delegate_result(
        &mut self,
        h: &mut dyn Host,
        result: Value,
        action: i32,
    ) -> X<(Value, i32)> {
        // A missing return method awaits the input instead of a result.
        if action == FIN_YIELD {
            return Ok((result, FIN_RETURN));
        }
        if result.object().is_none() {
            return Err(self.type_error("Iterator result is not an object"));
        }
        if action == FIN_THROW {
            return Err(self.type_error("Iterator has no throw method"));
        }
        let done = self.get(h, result, self.intr_key(I::Done)?)?;
        let mode = if self.truthy(done)? {
            action
        } else {
            FIN_YIELD
        };
        let value = self.get(h, result, self.intr_key(I::Value)?)?;
        Ok((value, mode))
    }
}
