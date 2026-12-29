//! Embedding boundary. An embedder supplies a private native function to
//! its setup closure. The returned dispatcher can run as a fresh task.
mod wire;
use super::{
    fault, natives::Args, Class, CodeKind, Engine, Entered, ErrorKind, Fault, Heap, Host, Native,
    Outcome, Piece, Rooted, StrView, Termination, Value, MAX_ARGUMENTS, NO_REG, X,
};
pub use wire::{serve_binding, BINDING_BYTES};

/// A function retained between tasks. Release it on its originating engine.
#[must_use]
pub struct Callback(Rooted);

/// Data copied into a callback's argument registers.
pub enum Argument<'a> {
    Number(f64),
    Text(&'a str),
    /// Copy into a fresh fixed ArrayBuffer before the callback starts.
    Bytes(&'a [u8]),
    /// Grants access to Host::binding. Pass only to trusted setup code.
    Binding,
}

/// Host results cross by value. No script handles escape the call.
pub enum Reply<'a> {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Text(&'a str),
    /// Move a fresh byte vector charged to this engine's budget into
    /// a fixed ArrayBuffer. No backing bytes remain with the host.
    ArrayBuffer(td_alloc::BudgetVec<u8>),
    /// Raw code units, including unpaired surrogates.
    Utf16(&'a [u16]),
}

#[derive(Debug)]
pub enum BindingError {
    Type(&'static str),
    Range(&'static str),
    Terminate(Termination),
}

impl From<Termination> for BindingError {
    fn from(t: Termination) -> Self {
        Self::Terminate(t)
    }
}

/// A synchronous call from script. Arguments are already rooted in the
/// caller's registers. Accessors never invoke JavaScript conversions.
pub struct Binding<'a> {
    backing: Backing<'a>,
    work: u32,
}

enum Backing<'a> {
    Local(Local<'a>),
    Remote(wire::Request<'a>),
}

struct Local<'a> {
    in_jobs: bool,
    heap: &'a mut Heap,
    args: &'a Args,
}

fn byte_storage(heap: &mut Heap, size: usize) -> Result<td_alloc::BudgetVec<u8>, Termination> {
    heap.safepoint()?;
    heap.retry(|heap| Ok(td_alloc::BudgetVec::with_capacity(heap.budget(), size)?))
}

impl Local<'_> {
    fn value(&self, index: u32) -> Result<Value, BindingError> {
        if index >= self.args.argc {
            return Ok(Value::UNDEFINED);
        }
        let at = self
            .args
            .at
            .checked_add(index)
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        Ok(self.heap.register(at)?)
    }

    fn data_kind(&self, index: u32) -> Result<Option<&'static str>, BindingError> {
        let Some(o) = self.value(index)?.object() else {
            return Ok(None);
        };
        Ok(match self.heap.class(o)? {
            Class::Ordinary => Some("record"),
            Class::Array { .. } => Some("array"),
            Class::Date(_) => Some("date"),
            Class::Collection(c) if !c.kind.weak() => {
                Some(if c.kind.map() { "map" } else { "set" })
            }
            Class::ArrayBuffer(b) if b.bytes.is_some() && b.max.is_none() && !b.immutable => {
                Some("buffer")
            }
            Class::DataView(_) => Some("view"),
            Class::TypedArray(_) => Some("typed"),
            _ => None,
        })
    }

    fn buffer_source(&self, index: u32) -> Result<Option<&[u8]>, BindingError> {
        let Some(o) = self.value(index)?.object() else {
            return Ok(None);
        };
        let (buffer, range) = match self.heap.class(o)? {
            Class::ArrayBuffer(b) => (b, None),
            Class::DataView(v) => (self.heap.buffer(v.buffer)?, Some(*v)),
            Class::TypedArray(t) => (self.heap.buffer(t.view.buffer)?, Some(t.view)),
            _ => return Ok(None),
        };
        if buffer.max.is_some() {
            return Err(BindingError::Type("Expected a fixed length buffer"));
        }
        let Some(bytes) = &buffer.bytes else {
            return Ok(Some(&[]));
        };
        let Some(view) = range else {
            return Ok(Some(bytes));
        };
        let len = view
            .length(buffer)
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        let slice = bytes
            .get(view.offset..)
            .and_then(|s| s.get(..len))
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        Ok(Some(slice))
    }

    fn flat(&mut self, index: u32, work: &mut u32) -> Result<crate::value::StrRef, BindingError> {
        let s = self
            .value(index)?
            .string()
            .ok_or(BindingError::Type("Expected a string"))?;
        *work = work.saturating_add(self.heap.string_len(s)? as u32);
        self.heap.flatten(s)?;
        Ok(s)
    }

    fn collect_weak_keys(
        &mut self,
        work: &mut u32,
        map: u32,
        set: u32,
        mut check: impl FnMut() -> Result<(), Termination>,
    ) -> Result<(), BindingError> {
        use crate::heap::{collection::Kind, Edge};
        let bad = Termination::Fault(Fault::Corrupt);
        let source = self.value(map)?.object().ok_or(bad)?;
        let target = self.value(set)?.object().ok_or(bad)?;
        if !matches!(self.heap.class(source)?, Class::Collection(t) if t.kind == Kind::WeakMap)
            || !matches!(self.heap.class(target)?, Class::Collection(t) if t.kind == Kind::Set && t.len() == 0)
        {
            return Err(bad.into());
        }
        check()?;
        self.heap.collect()?;
        check()?;
        let hash = self.heap.hash_key;
        let mut i = 0;
        loop {
            let Class::Collection(t) = self.heap.class(source)? else {
                return Err(bad.into());
            };
            let Some((_, key, _)) = t.at(i) else { break };
            if i % 1024 == 0 {
                check()?;
            }
            i = i.checked_add(1).ok_or(bad)?;
            *work = work.saturating_add(1);
            if key == Value::HOLE {
                continue;
            }
            // Both collections are rooted arguments. The only new edges
            // go into the set, so a retry cannot lose a surviving key.
            self.heap.pinned(&[Edge::Value(key)], |heap| {
                heap.retry(|heap| {
                    let Class::Collection(t) = heap.class_mut(target)? else {
                        return Err(bad);
                    };
                    t.put(hash, key, Value::UNDEFINED)
                })
            })?;
        }
        Ok(())
    }
}

impl Binding<'_> {
    /// Local checkpoint state, for operations such as currentScript.
    /// Inspect before relay. It is never a transfer of authority.
    pub fn in_jobs(&self) -> bool {
        matches!(&self.backing, Backing::Local(call) if call.in_jobs)
    }

    pub fn number(&self, index: u32) -> Result<f64, BindingError> {
        match &self.backing {
            Backing::Local(call) => call.value(index)?.as_number(),
            Backing::Remote(request) => request.number(index),
        }
        .ok_or(BindingError::Type("Expected a number"))
    }

    /// Internal data brand for a binding that copies object graphs.
    /// Inspect the argument itself without traps or prototype walks.
    pub fn data_kind(&self, index: u32) -> Result<Option<&'static str>, BindingError> {
        match &self.backing {
            Backing::Local(call) => call.data_kind(index),
            Backing::Remote(request) => Ok(request.data_kind(index)),
        }
    }

    /// Borrow the visible bytes of a fixed ArrayBuffer or view. Web
    /// IDL copies a detached source as an empty sequence. A non-source
    /// returns None. No property reads or JavaScript conversions.
    pub fn buffer_source(&self, index: u32) -> Result<Option<&[u8]>, BindingError> {
        match &self.backing {
            Backing::Local(call) => call.buffer_source(index),
            Backing::Remote(request) => request.buffer_source(index),
        }
    }

    /// Reserve byte storage for Reply::ArrayBuffer, retrying after
    /// collection. Fill only with bounded host work and poll the host.
    pub fn byte_storage(&mut self, size: usize) -> Result<td_alloc::BudgetVec<u8>, BindingError> {
        if size > crate::heap::binary::MAX_BUFFER
            || (matches!(self.backing, Backing::Remote(_)) && size > wire::PAYLOAD)
        {
            return Err(BindingError::Range("Invalid buffer length"));
        }
        Ok(match &mut self.backing {
            Backing::Local(call) => byte_storage(call.heap, size)?,
            Backing::Remote(request) => td_alloc::BudgetVec::with_capacity(request.budget(), size)
                .map_err(Termination::from)?,
        })
    }

    /// Allocate UTF-8 scratch for Reply::Text, retrying after collection.
    pub fn text_storage(&mut self, size: usize) -> Result<td_alloc::BudgetString, BindingError> {
        if size > 3 * crate::MAX_STRING
            || (matches!(self.backing, Backing::Remote(_)) && size > wire::PAYLOAD)
        {
            return Err(BindingError::Range("Invalid string length"));
        }
        Ok(match &mut self.backing {
            Backing::Local(call) => {
                call.heap.safepoint()?;
                call.heap
                    .retry(|heap| Ok(td_alloc::BudgetString::with_capacity(heap.budget(), size)?))?
            }
            Backing::Remote(request) => {
                td_alloc::BudgetString::with_capacity(request.budget(), size)
                    .map_err(Termination::from)?
            }
        })
    }

    pub fn text(&mut self, index: u32) -> Result<StrView<'_>, BindingError> {
        match &mut self.backing {
            Backing::Local(call) => {
                let s = call.flat(index, &mut self.work)?;
                Ok(call.heap.string(s)?)
            }
            Backing::Remote(request) => request.text(index, &mut self.work),
        }
    }

    pub fn texts(&mut self, a: u32, b: u32) -> Result<(StrView<'_>, StrView<'_>), BindingError> {
        match &mut self.backing {
            Backing::Local(call) => {
                let a = call.flat(a, &mut self.work)?;
                let b = call.flat(b, &mut self.work)?;
                Ok((call.heap.string(a)?, call.heap.string(b)?))
            }
            Backing::Remote(request) => Ok((
                request.text(a, &mut self.work)?,
                request.text(b, &mut self.work)?,
            )),
        }
    }

    /// A private binding's collection checkpoint. Supply a private WeakMap
    /// whose values trace related wrappers, plus an empty private Set.
    /// Copy surviving keys to the set without exposing a raw object handle
    /// or calling script. Never pass page-controlled collections here.
    pub fn collect_weak_keys(
        &mut self,
        map: u32,
        set: u32,
        check: impl FnMut() -> Result<(), Termination>,
    ) -> Result<(), BindingError> {
        match &mut self.backing {
            Backing::Local(call) => call.collect_weak_keys(&mut self.work, map, set, check),
            Backing::Remote(_) => Err(Termination::Fault(Fault::Corrupt).into()),
        }
    }

    /// Debit bounded host work before returning to script. The host
    /// checks cancellation itself during long operations.
    pub fn charge(&mut self, units: u32) {
        self.work = self.work.saturating_add(units);
    }
}

impl Engine {
    fn host_text(&mut self, text: &str) -> X<Value> {
        let max = crate::MAX_STRING;
        if text.len() > max && (text.len() > 3 * max || text.encode_utf16().count() > max) {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid string length")]));
        }
        Ok(self.heap.alloc_str(text)?.into())
    }

    fn host_buffer(&mut self, bytes: td_alloc::BudgetVec<u8>) -> X<Value> {
        use crate::heap::binary::{Buffer, MAX_BUFFER};
        if !bytes.budget().ptr_eq(self.heap.budget()) || bytes.capacity() > MAX_BUFFER {
            return Err(Termination::Fault(Fault::Bound).into());
        }
        let proto = self.intr_obj(super::I::ArrayBufferProto)?;
        let class = Class::ArrayBuffer(Buffer {
            bytes: Some(bytes),
            max: None,
            immutable: false,
        });
        Ok(self.heap.alloc_class(Some(proto), class)?.into())
    }

    pub(super) fn binding(&mut self, host: &mut dyn Host, a: &Args) -> X<Value> {
        self.check_host(host)?;
        let mut call = Binding {
            backing: Backing::Local(Local {
                in_jobs: self.draining.is_some(),
                heap: &mut self.heap,
                args: a,
            }),
            work: 1,
        };
        let reply = host.binding(&mut call);
        let mut work = call.work;
        let result = match reply {
            Ok(Reply::Undefined) => Ok(Value::UNDEFINED),
            Ok(Reply::Null) => Ok(Value::NULL),
            Ok(Reply::Bool(b)) => Ok(Value::bool(b)),
            Ok(Reply::Number(n)) => Ok(Value::number(n)),
            Ok(Reply::Text(text)) => {
                work = work.saturating_add(u32::try_from(text.len()).unwrap_or(u32::MAX));
                self.host_text(text)
            }
            Ok(Reply::ArrayBuffer(bytes)) => {
                work = work.saturating_add(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
                self.host_buffer(bytes)
            }
            Ok(Reply::Utf16(units)) => {
                work = work.saturating_add(u32::try_from(units.len()).unwrap_or(u32::MAX));
                if units.len() > crate::MAX_STRING {
                    Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid string length")]))
                } else {
                    Ok(self.heap.alloc_string(StrView::Utf16(units))?.into())
                }
            }
            Err(BindingError::Terminate(t)) => return Err(t.into()),
            Err(BindingError::Type(message)) => Err(self.type_error(message)),
            Err(BindingError::Range(message)) => {
                Err(self.throw(ErrorKind::Range, &[Piece::S(message)]))
            }
        };
        if !matches!(result, Err(super::Abrupt::Term(_))) {
            self.charge(host, work)?;
        }
        result
    }

    pub(super) fn idle(&self) -> Result<(), Termination> {
        if let Some(t) = self.dead {
            return Err(t);
        }
        if self.running {
            return Err(Fault::Corrupt.into());
        }
        Ok(())
    }

    /// Let go of a task's return value or uncaught exception before a
    /// private binding runs its own collection checkpoint.
    pub fn clear_result(&mut self) -> Result<(), Termination> {
        self.idle()?;
        self.heap.set_rooted(&self.result, Value::UNDEFINED)
    }

    /// Retains a plain function or arrow returned by a completed task.
    /// The dispatcher itself owns any listeners, including exotic callables.
    pub fn retain_callback(&mut self) -> Result<Option<Callback>, Termination> {
        self.idle()?;
        let v = self.result()?;
        let Some(o) = v.object() else { return Ok(None) };
        let Class::Closure { code: Some(c), .. } = self.heap.class(o)? else {
            return Ok(None);
        };
        let Class::Code(code) = self.heap.class(*c)? else {
            return Err(Fault::Corrupt.into());
        };
        if !matches!(code.kind, CodeKind::Normal | CodeKind::Arrow) {
            return Ok(None);
        }
        match self.heap.root(v) {
            Ok(root) => Ok(Some(Callback(root))),
            Err(t) => {
                self.dead = Some(t);
                Err(t)
            }
        }
    }

    pub fn release_callback(&mut self, callback: Callback) -> Result<(), Termination> {
        self.heap.unroot(callback.0)
    }

    /// Start a task without parsing source. Like run_script, it can
    /// suspend, resume and drain the promise queue at completion.
    pub fn run_callback(
        &mut self,
        host: &mut dyn Host,
        callback: &Callback,
        args: &[Argument<'_>],
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.idle()?;
        let callee = self.heap.rooted(&callback.0)?;
        self.running = true;
        self.begin_slice(fuel);
        if let Err(e) = self.enter_callback(host, callee, args) {
            return self.finish(Err(e));
        }
        self.run_slice(host)
    }

    fn enter_callback(
        &mut self,
        host: &mut dyn Host,
        callee: Value,
        args: &[Argument<'_>],
    ) -> X<()> {
        self.check_host(host)?;
        if args.len() > MAX_ARGUMENTS {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Too many callback arguments")]));
        }
        let base = self.tpush(callee)?;
        self.tpush(Value::UNDEFINED)?;
        self.tpush(Value::UNDEFINED)?;
        for arg in args {
            self.charge(host, 1)?;
            let v = match *arg {
                Argument::Number(n) => Value::number(n),
                Argument::Binding => self.new_native(Native::HostBinding)?.into(),
                Argument::Bytes(input) => {
                    if input.len() > crate::heap::binary::MAX_BUFFER {
                        return Err(Termination::Fault(Fault::Bound).into());
                    }
                    let mut bytes = byte_storage(&mut self.heap, input.len())?;
                    for part in input.chunks(super::CHECK_EVERY as usize) {
                        self.charge(host, part.len() as u32)?;
                        bytes
                            .try_extend_from_slice(part)
                            .map_err(Termination::from)?;
                    }
                    self.host_buffer(bytes)?
                }
                Argument::Text(s) => {
                    self.charge(host, u32::try_from(s.len()).unwrap_or(u32::MAX))?;
                    self.host_text(s)?
                }
            };
            self.tpush(v)?;
        }
        match self.enter(host, base, args.len() as u32, NO_REG, false)? {
            Entered::Frame => Ok(()),
            Entered::Value(_) => Err(fault()),
        }
    }
}
