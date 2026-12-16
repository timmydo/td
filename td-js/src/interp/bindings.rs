//! Embedding boundary. An embedder supplies a private native function to
//! its setup closure. The returned dispatcher can run as a fresh task.
use super::{
    fault, natives::Args, Class, CodeKind, Engine, Entered, ErrorKind, Fault, Heap, Host, Native,
    Outcome, Piece, Rooted, StrView, Termination, Value, MAX_ARGUMENTS, NO_REG, X,
};

/// A function retained between tasks. Release it on its originating engine.
#[must_use]
pub struct Callback(Rooted);

/// Data copied into a callback's argument registers.
pub enum Argument<'a> {
    Number(f64),
    Text(&'a str),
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
    heap: &'a mut Heap,
    args: &'a Args,
    work: u32,
}

impl Binding<'_> {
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

    pub fn number(&self, index: u32) -> Result<f64, BindingError> {
        self.value(index)?
            .as_number()
            .ok_or(BindingError::Type("Expected a number"))
    }

    fn flat(&mut self, index: u32) -> Result<crate::value::StrRef, BindingError> {
        let s = self
            .value(index)?
            .string()
            .ok_or(BindingError::Type("Expected a string"))?;
        self.charge(self.heap.string_len(s)? as u32);
        self.heap.flatten(s)?;
        Ok(s)
    }

    pub fn text(&mut self, index: u32) -> Result<StrView<'_>, BindingError> {
        let s = self.flat(index)?;
        Ok(self.heap.string(s)?)
    }

    pub fn texts(&mut self, a: u32, b: u32) -> Result<(StrView<'_>, StrView<'_>), BindingError> {
        let a = self.flat(a)?;
        let b = self.flat(b)?;
        Ok((self.heap.string(a)?, self.heap.string(b)?))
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

    pub(super) fn binding(&mut self, host: &mut dyn Host, a: &Args) -> X<Value> {
        self.check_host(host)?;
        let mut call = Binding {
            heap: &mut self.heap,
            args: a,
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
