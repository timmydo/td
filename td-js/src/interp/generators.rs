//! Generator execution contexts (§15.5, §27.5). A suspended frame has
//! no caller. Its next resumer supplies the new base and return register.
use super::natives::{Args, Native};
use super::{
    fault, off, Abrupt, Class, Engine, Entered, ErrorKind, Flow, Frame, Host, ObjRef, Piece,
    Termination, Value, I, MAX_FRAMES, NO_REG, X,
};
use crate::bytecode::{FIN_NORMAL, FIN_RETURN, FIN_THROW, FIN_YIELD};
use crate::heap::object::Requests;
use crate::value::EnvRef;
use td_alloc::{BudgetShared, BudgetVec};

pub(crate) enum Continuation {
    Executing,
    Suspended(BudgetShared<SavedFrame>),
    AwaitingReturn,
    Completed,
}

pub(crate) struct SavedFrame {
    pub(crate) code_obj: ObjRef,
    pub(crate) registers: BudgetVec<Value>,
    pub(crate) env: Option<EnvRef>,
    pub(crate) eval: Option<EnvRef>,
    env_depth: u32,
    strict_class: bool,
    pc: u32,
    pub(super) value_reg: u32,
    mode_reg: u32,
}

impl Engine {
    pub(super) fn save_frame(
        &mut self,
        h: &mut dyn Host,
        owner: ObjRef,
        value_reg: u32,
        mode_reg: u32,
    ) -> X<()> {
        let f = self.frame()?;
        let (base, n) = (f.base, f.code.nregs);
        let window = base as usize..off(base, n)? as usize;
        for _ in 0..n {
            self.charge(h, 1)?;
        }
        self.heap.safepoint()?;
        let saved = self.heap.retry(|heap| {
            let f = heap.frames.last().ok_or(crate::heap::Fault::Corrupt)?;
            let mut registers = BudgetVec::new(&heap.budget)?;
            registers.try_extend_from_slice(
                heap.registers
                    .get(window.clone())
                    .ok_or(crate::heap::Fault::Corrupt)?,
            )?;
            // Resume overwrites both slots before the next instruction.
            if value_reg != NO_REG {
                for reg in [value_reg, mode_reg] {
                    *registers
                        .get_mut(reg as usize)
                        .ok_or(crate::heap::Fault::Corrupt)? = Value::UNDEFINED;
                }
            }
            let saved = SavedFrame {
                code_obj: f.code_obj,
                registers,
                env: f.env,
                eval: f.eval,
                env_depth: f.env_depth,
                strict_class: f.strict_class,
                pc: f.pc,
                value_reg,
                mode_reg,
            };
            Ok(BudgetShared::new(&heap.budget, saved)?)
        })?;
        let Class::Continuation(state, _) = self.heap.class_mut(owner)? else {
            return Err(fault());
        };
        *state = Continuation::Suspended(saved);
        Ok(())
    }

    pub(super) fn complete_frame(&mut self, owner: ObjRef) -> Result<(), Termination> {
        let Class::Continuation(state, _) = self.heap.class_mut(owner)? else {
            return Err(crate::heap::Fault::Corrupt.into());
        };
        *state = Continuation::Completed;
        Ok(())
    }

    pub(super) fn abort_continuation(&mut self, owner: ObjRef) -> X<()> {
        self.complete_frame(owner)?;
        let Class::Continuation(_, requests) = self.heap.class_mut(owner)? else {
            return Err(fault());
        };
        match *requests {
            Requests::Function(p) => self.abandon_promise(p)?,
            Requests::Pending { first, .. } => {
                *requests = Requests::Idle;
                let mut current = Some(first);
                while let Some(request) = current {
                    let Class::AsyncRequest(r) = self.heap.class(request)? else {
                        return Err(fault());
                    };
                    current = r.next;
                    self.abandon_promise(r.promise)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Keep the owner rooted until the restored frame owns it, before
    /// overwriting any registers belonging to the resume call.
    pub(super) fn restore_frame(
        &mut self,
        h: &mut dyn Host,
        owner: ObjRef,
        base: u32,
        ret: u32,
        value: Value,
        mode: i32,
    ) -> X<()> {
        if self.heap.frames.len() >= MAX_FRAMES {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
        }
        let Class::Continuation(Continuation::Suspended(saved), _) = self.heap.class(owner)? else {
            return Err(fault());
        };
        let saved = saved.try_clone().map_err(super::oom)?;
        let Class::Code(code) = self.heap.class(saved.code_obj)? else {
            return Err(fault());
        };
        let code = code.try_clone().map_err(super::oom)?;
        let n = code.nregs;
        self.grow_registers(base, n)?;
        self.push_frame(Frame {
            continuation: Some(owner),
            eval: saved.eval,
            code_obj: saved.code_obj,
            code,
            env: saved.env,
            env_depth: saved.env_depth,
            strict_class: saved.strict_class,
            base,
            pc: saved.pc,
            ret,
            construct: false,
        })?;
        let Class::Continuation(state, _) = self.heap.class_mut(owner)? else {
            return Err(fault());
        };
        *state = Continuation::Executing;
        self.trunc(off(base, n)?);
        for r in 0..n {
            self.charge(h, 1)?;
            self.set_reg(base, r, *saved.registers.get(r as usize).ok_or_else(fault)?)?;
        }
        if saved.value_reg != NO_REG {
            self.set_reg(base, saved.value_reg, value)?;
            self.set_reg(base, saved.mode_reg, Value::int(mode))?;
        }
        Ok(())
    }

    pub(super) fn new_generator(&mut self, h: &mut dyn Host, base: u32, stop: usize) -> X<Flow> {
        let callee = self.abs(base)?;
        let (proto, requests) = if self.frame()?.code.kind.async_generator() {
            (I::AsyncGeneratorProto, Requests::Idle)
        } else {
            (I::GeneratorProto, Requests::Direct)
        };
        let owner = self.construct_from(
            h,
            callee,
            proto,
            Class::Continuation(Continuation::Executing, requests),
        )?;
        self.frame_mut()?.continuation = Some(owner);
        self.save_frame(h, owner, NO_REG, NO_REG)?;
        self.return_to_caller(owner.into(), stop)
    }

    pub(super) fn resume_generator(
        &mut self,
        h: &mut dyn Host,
        n: Native,
        a: &Args,
        base: u32,
        ret: u32,
    ) -> X<Entered> {
        let Some(owner) = a.this.object() else {
            return Err(self.type_error("Incompatible generator receiver"));
        };
        let mode = match n {
            Native::GeneratorNext => FIN_NORMAL,
            Native::GeneratorThrow => FIN_THROW,
            Native::GeneratorReturn => FIN_RETURN,
            _ => return Err(fault()),
        };
        let value = self.arg(a, 0)?;
        match self.heap.class(owner)? {
            Class::Continuation(Continuation::Executing, Requests::Direct) => {
                return Err(self.type_error("Generator is already executing"))
            }
            Class::Continuation(Continuation::Suspended(f), Requests::Direct)
                if mode == FIN_NORMAL || f.value_reg != NO_REG =>
            {
                self.restore_frame(h, owner, base, ret, value, mode)?;
                return Ok(Entered::Frame);
            }
            Class::Continuation(_, Requests::Direct) => self.complete_frame(owner)?,
            _ => return Err(self.type_error("Incompatible generator receiver")),
        }
        if mode == FIN_THROW {
            self.heap.thrown = value;
            return Err(Abrupt::Throw);
        }
        let value = if mode == FIN_RETURN {
            value
        } else {
            Value::UNDEFINED
        };
        Ok(Entered::Value(
            self.rooted(|e| e.iterator_result(h, value, true))?,
        ))
    }

    /// YieldExpression with * (§15.5.5). The incoming completion
    /// determines which method to call. A result with done:false passes
    /// through unchanged, without even observing its value property.
    pub(super) fn delegate(
        &mut self,
        h: &mut dyn Host,
        it: Value,
        next: Value,
        value: Value,
        mode: i32,
    ) -> X<(Value, i32)> {
        let method = match mode {
            FIN_NORMAL => next,
            FIN_THROW => match self.get_method(h, it, self.intr_key(I::Throw)?)? {
                Some(m) => m,
                None => {
                    self.iterator_close(h, it, false)?;
                    return Err(self.type_error("Iterator has no throw method"));
                }
            },
            FIN_RETURN => match self.get_method(h, it, self.intr_key(I::Return)?)? {
                Some(m) => m,
                None => return Ok((value, FIN_RETURN)),
            },
            _ => return Err(fault()),
        };
        let result = self.call(h, method, it, &[value])?;
        if result.object().is_none() {
            return Err(self.type_error("Iterator result is not an object"));
        }
        self.rooted(|e| {
            e.tpush(result)?;
            let done = e.get(h, result, e.intr_key(I::Done)?)?;
            if e.truthy(done)? {
                let out = e.get(h, result, e.intr_key(I::Value)?)?;
                Ok((
                    out,
                    if mode == FIN_RETURN {
                        FIN_RETURN
                    } else {
                        FIN_NORMAL
                    },
                ))
            } else {
                Ok((result, FIN_YIELD))
            }
        })
    }
}

#[cfg(test)]
#[test]
fn invalid_continuation_ends_engine() -> X<()> {
    use super::{Fault, Outcome};
    use crate::tests::run::{engine, Opts, TestHost};
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(&mut h, b"while(true){}", 1)?,
        Outcome::Suspended
    );
    e.frame_mut()?.continuation = Some(e.intr_obj(I::Global)?);
    let fault = Termination::Fault(Fault::Corrupt);
    assert_eq!(e.finish(Err(Termination::Deadline.into())), Err(fault));
    assert!(!e.suspended());
    assert!(e.heap.frames.is_empty());
    assert_eq!(e.heap.registers_len(), 0);
    assert_eq!(e.run_script(&mut h, b"1", 1), Err(fault));
    Ok(())
}
