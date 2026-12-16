//! GetIterator with hint async (§7.4) and Async-from-Sync (§27.1.4).
use super::super::natives::{Args, Native as N};
use super::{fault, Abrupt, Class, Engine, Host, ObjRef, Value, I, X};
use crate::heap::promise::Reaction;

impl Engine {
    /// Both record components are rooted until the caller saves them.
    pub(crate) fn async_iterator_record(
        &mut self,
        h: &mut dyn Host,
        src: Value,
    ) -> X<(Value, Value)> {
        if let Some(f) = self.get_method(h, src, self.sym_key(I::SymAsyncIterator)?)? {
            return self.iterator_record(h, src, f);
        }
        let f = self.iterator_method(h, src)?;
        self.adapt_iterator(h, src, f)
    }

    pub(super) fn adapt_iterator(
        &mut self,
        h: &mut dyn Host,
        src: Value,
        f: Value,
    ) -> X<(Value, Value)> {
        let (it, next) = self.iterator_record(h, src, f)?;
        let adapter = self.heap.alloc_class(
            Some(self.intr_obj(I::AsyncFromSyncIteratorProto)?),
            Class::AsyncFromSync {
                iterator: it.object().ok_or_else(fault)?,
                next,
            },
        )?;
        self.tpush(adapter.into())?;
        let method = self.get(h, adapter.into(), self.intr_key(I::Next)?)?;
        self.tpush(method)?;
        Ok((adapter.into(), method))
    }

    pub(crate) fn async_from_sync(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| {
            let target = e.pending_promise()?;
            e.tpush(target.into())?;
            match e.adapt_step(h, n, a, target) {
                Err(Abrupt::Throw) => {
                    let reason = core::mem::replace(&mut e.heap.thrown, Value::UNDEFINED);
                    e.reject_promise(h, target, reason)?;
                }
                other => other?,
            }
            Ok(target.into())
        })
    }

    fn adapt_step(&mut self, h: &mut dyn Host, n: N, a: &Args, target: ObjRef) -> X<()> {
        let (it, next) = match a.this.object().map(|o| self.heap.class(o)).transpose()? {
            Some(Class::AsyncFromSync { iterator, next }) => (*iterator, *next),
            _ => return Err(self.type_error("Expected an async-from-sync iterator")),
        };
        let arg = self.arg(a, 0)?;
        let method = match n {
            N::AsyncFromSyncNext => next,
            N::AsyncFromSyncReturn => {
                let Some(f) = self.get_method(h, it.into(), self.intr_key(I::Return)?)? else {
                    let out = self.iterator_result(h, arg, true)?;
                    return self.resolve_promise(h, target, out);
                };
                f
            }
            N::AsyncFromSyncThrow => {
                let Some(f) = self.get_method(h, it.into(), self.intr_key(I::Throw)?)? else {
                    self.iterator_close(h, it.into(), false)?;
                    return Err(self.type_error("Iterator has no throw method"));
                };
                f
            }
            _ => return Err(fault()),
        };
        let args = [arg];
        let result = self.call(h, method, it.into(), if a.argc == 0 { &[] } else { &args })?;
        self.check_iter_result(result)?;
        self.tpush(result)?;
        let done = self.get(h, result, self.intr_key(I::Done)?)?;
        let done = self.truthy(done)?;
        let value = self.get(h, result, self.intr_key(I::Value)?)?;
        self.tpush(value)?;

        // A rejected value from next or throw closes an unfinished
        // source. A failure to read the result properties does not.
        let close = (!done && n != N::AsyncFromSyncReturn).then_some(it);
        let promise = match self.intrinsic_promise_resolve(h, value) {
            Err(Abrupt::Throw) if close.is_some() => {
                self.iterator_close(h, it.into(), true)?;
                return Err(Abrupt::Throw);
            }
            other => other?,
        };
        self.attach_reaction(
            promise,
            Reaction::AsyncFromSync {
                target,
                done,
                close,
            },
        )
    }
}
