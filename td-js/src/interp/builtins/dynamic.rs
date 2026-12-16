//! PerformEval and CreateDynamicFunction (§19.2.1, §20.2.1).
use super::super::natives::Args;
use super::super::props::Key;
use super::super::{
    fault, off, oom, Engine, ErrorKind, Host, Piece, Prepared, I, MAX_FRAMES, MAX_NATIVE_DEPTH, X,
};
use crate::ast::{Kind, NodeId};
use crate::bytecode::{CodeKind, Op, REG_NEW_TARGET, REG_THIS};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey};
use crate::value::EnvRef;
use crate::{ObjRef, StrView, Termination, Value};
use td_alloc::BudgetVec;

struct Source {
    bytes: BudgetVec<u8>,
    lone: BudgetVec<(usize, u16)>,
}

impl Engine {
    fn encode_text(&mut self, h: &mut dyn Host, units: &[u16]) -> X<Source> {
        let mut bytes = BudgetVec::new(&self.heap.budget).map_err(oom)?;
        let mut lone = BudgetVec::new(&self.heap.budget).map_err(oom)?;
        for ch in char::decode_utf16(units.iter().copied()) {
            self.charge(h, 1)?;
            let c = match ch {
                Ok(c) => c,
                Err(err) => {
                    self.heap
                        .retry(|_| Ok(lone.try_push((bytes.len(), err.unpaired_surrogate()))?))?;
                    char::REPLACEMENT_CHARACTER
                }
            };
            let mut buf = [0; 4];
            let text = c.encode_utf8(&mut buf);
            self.heap
                .retry(|_| Ok(bytes.try_extend_from_slice(text.as_bytes())?))?;
            if bytes.len() > crate::token::MAX_SOURCE {
                return Err(self.throw(ErrorKind::Syntax, &[Piece::S("Source too long")]));
            }
        }
        Ok(Source { bytes, lone })
    }

    // The source retained with a closure includes three-byte surrogates.
    pub(crate) fn source_string(&mut self, mut bytes: &[u8]) -> X<Value> {
        if let Ok(s) = core::str::from_utf8(bytes) {
            return Ok(self.heap.alloc_str(s)?.into());
        }
        let mut text = self.text_buffer()?;
        self.text_room(&mut text, bytes.len())?;
        loop {
            let n = core::str::from_utf8(bytes).map_or_else(|e| e.valid_up_to(), str::len);
            let s = core::str::from_utf8(bytes.get(..n).ok_or_else(fault)?).map_err(|_| fault())?;
            for u in s.encode_utf16() {
                text.push_within_capacity(u).map_err(|_| fault())?
            }
            bytes = bytes.get(n..).ok_or_else(fault)?;
            if bytes.is_empty() {
                break;
            }
            let [0xed, b @ 0xa0..=0xbf, c @ 0x80..=0xbf, tail @ ..] = bytes else {
                return Err(fault());
            };
            text.push_within_capacity(0xd000 | (u16::from(b & 63) << 6) | u16::from(c & 63))
                .map_err(|_| fault())?;
            bytes = tail;
        }
        Ok(self.heap.alloc_string(StrView::Utf16(&text))?.into())
    }

    // Only accept a single parenthesized function occupying the entire
    // wrapper. Its display name is not a binding in the function body.
    pub(crate) fn constructor_name(&mut self, root: NodeId, len: usize) -> Option<u32> {
        let Kind::Script { body, .. } = self.ast.node(root)?.kind else {
            return None;
        };
        let &[stmt] = self.ast.list(body) else {
            return None;
        };
        let Kind::Expression(expr) = self.ast.node(stmt)?.kind else {
            return None;
        };
        let Kind::Paren(id) = self.ast.node(expr)?.kind else {
            return None;
        };
        let node = self.ast.nodes.get_mut(id.0 as usize)?;
        if node.span.start != 1 || node.span.end as usize + 1 != len {
            return None;
        }
        let Kind::Function(f) = &mut node.kind else {
            return None;
        };
        Some(f.name.take()?.0)
    }

    fn compile_dynamic(
        &mut self,
        source: &Source,
        strict: bool,
        eval: crate::parser::EvalContext,
        constructor: bool,
    ) -> X<crate::compile::Program> {
        let compile =
            |e: &mut Self| e.compile_text(&source.bytes, strict, &source.lone, eval, constructor);
        let result = match compile(self) {
            Err(Termination::OutOfMemory) => {
                self.heap.collect()?;
                compile(self)
            }
            result => result,
        }?;
        match result {
            Prepared::Program(p) => Ok(p),
            Prepared::EarlyError(msg) => Err(self.throw(ErrorKind::Syntax, &[Piece::S(msg)])),
        }
    }

    fn allow_dynamic(&mut self, h: &dyn Host) -> X<()> {
        if !h.allow_compile_strings() {
            return Err(self.throw(ErrorKind::Eval, &[Piece::S("String compilation disabled")]));
        }
        if self.native_depth >= MAX_NATIVE_DEPTH || self.heap.frames.len() >= MAX_FRAMES {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
        }
        Ok(())
    }

    fn run_nested(&mut self, h: &mut dyn Host, stop: usize) -> X<Value> {
        self.native_depth += 1;
        let result = self.execute(h, stop);
        self.native_depth -= 1;
        result
    }

    pub(crate) fn dynamic_function(
        &mut self,
        h: &mut dyn Host,
        a: &Args,
        prefix: &str,
        default: I,
    ) -> X<Value> {
        self.rooted(|e| {
            let mut text = e.text_buffer()?;
            e.text_room(&mut text, prefix.len())?;
            for u in prefix.encode_utf16() {
                text.push_within_capacity(u).map_err(|_| fault())?
            }
            let args = a.argc.saturating_sub(1);
            for i in 0..args {
                e.charge(h, 1)?;
                if i != 0 {
                    e.heap.retry(|_| Ok(text.try_push(44)?))?
                }
                let s = e.flat_string(h, e.arg(a, i)?)?;
                e.append_string(h, &mut text, s)?;
            }
            let body = if a.argc > 0 {
                Some(e.flat_string(h, e.arg(a, args)?)?)
            } else {
                None
            };
            e.allow_dynamic(h)?;
            e.text_room(&mut text, 8)?;
            text.try_extend_from_slice(&[10, 41, 32, 123, 10, 10, 125, 41])
                .map_err(oom)?;
            // Parse the parameters separately. A comment or delimiter in
            // one input cannot consume tokens in the other.
            let parameters = e.encode_text(h, &text)?;
            drop(e.compile_dynamic(&parameters, false, Default::default(), true)?);
            drop(parameters);
            text.truncate(text.len().saturating_sub(3));
            if let Some(s) = body {
                e.append_string(h, &mut text, s)?
            }
            e.heap
                .retry(|_| Ok(text.try_extend_from_slice(&[10, 125, 41])?))?;
            let source = e.encode_text(h, &text)?;
            let program = e.compile_dynamic(&source, false, Default::default(), true)?;
            let stop = e.heap.frames.len();
            e.install(program)?;
            let f = e.run_nested(h, stop)?;
            e.tpush(f)?;
            let proto = e.proto_from_ctor(h, a.new_target, default)?;
            e.heap
                .set_proto(f.object().ok_or_else(fault)?, Some(proto))?;
            Ok(f)
        })
    }

    #[cfg(test)]
    pub(crate) fn test_script(&mut self, h: &mut dyn Host, v: Value) -> X<Value> {
        self.allow_dynamic(h)?;
        self.rooted(|e| {
            let s = e.flat_string(h, v)?;
            let mut text = e.text_buffer()?;
            e.append_string(h, &mut text, s)?;
            let source = e.encode_text(h, &text)?;
            let program = e.compile_dynamic(&source, false, Default::default(), false)?;
            let stop = e.heap.frames.len();
            e.install(program)?;
            e.run_nested(h, stop)
        })
    }

    pub(crate) fn perform_eval(
        &mut self,
        h: &mut dyn Host,
        value: Value,
        direct: bool,
    ) -> X<Value> {
        let Some(s) = value.string() else {
            return Ok(value);
        };
        self.allow_dynamic(h)?;
        self.rooted(|e| {
            let strict = direct && e.strict()?;
            let parent = if direct { e.frame()?.env } else { None };
            let mut cur = parent;
            let mut context = None;
            let mut eval = crate::parser::EvalContext {
                direct,
                ..Default::default()
            };
            while let Some(env) = cur {
                e.charge(h, 1)?;
                let record = e.heap.env(env)?;
                if let Some(names) = record.names {
                    if matches!(e.heap.class(names)?, Class::ModuleRecord) {
                        context = Some((Value::UNDEFINED, Value::UNDEFINED));
                        break;
                    }
                }
                if let [Some(this), Some(target)] = record.context {
                    eval.target = true;
                    if let Some(method) = record.method {
                        eval.method = true;
                        let kind = e.closure_kind(method)?;
                        eval.derived = kind.derived();
                        eval.no_arguments = matches!(kind, CodeKind::Field | CodeKind::StaticBlock);
                    }
                    context = Some((e.heap.env_get(env, this)?, e.heap.env_get(env, target)?));
                    break;
                }
                cur = record.parent;
            }
            let mut text = e.text_buffer()?;
            e.append_string(h, &mut text, s)?;
            let source = e.encode_text(h, &text)?;
            drop(text);
            let program = e.compile_dynamic(&source, strict, eval, false)?;
            // These must resolve even in dead code, before installation.
            'private: while let Some(a) = e.scratch.take_required_private() {
                if let Some(key) = e.heap.lookup_atom(StrView::Utf16(e.ast.atom(a))) {
                    let mut cur = parent;
                    while let Some(env) = cur {
                        e.charge(h, 1)?;
                        let record = e.heap.env(env)?;
                        if let Some(names) = record.names {
                            if e.heap.get_own(names, PropertyKey::String(key))?.is_some() {
                                continue 'private;
                            }
                        }
                        cur = record.parent;
                    }
                }
                return Err(e.throw(ErrorKind::Syntax, &[Piece::S("Undeclared private name")]));
            }
            let stop = e.heap.frames.len();
            e.install(program)?;
            let base = e.frame()?.base;
            let env = e.heap.alloc_env(parent, 0)?;
            e.frame_mut()?.env = Some(env);
            e.frame_mut()?.eval = Some(env);
            e.heap.env_mut(env)?.variable = e.frame()?.code.strict;
            if let Some((this, target)) = context {
                e.set_abs(off(base, REG_THIS)?, this)?;
                e.set_abs(off(base, REG_NEW_TARGET)?, target)?;
            }
            e.run_nested(h, stop)
        })
    }

    pub(crate) fn env_names(&mut self, env: EnvRef) -> X<ObjRef> {
        if let Some(o) = self.heap.env(env)?.names {
            return Ok(o);
        }
        let o = self.heap.alloc_object(None)?;
        self.heap.env_mut(env)?.names = Some(o);
        Ok(o)
    }

    // In a private record, enumerable entries point at compiled slots
    // (low bits encode var, lexical, constant, function name). Other
    // entries store eval declarations directly. Only vars are deletable.
    pub(crate) fn dynamic_op(
        &mut self,
        h: &mut dyn Host,
        base: u32,
        op: Op,
        key: PropertyKey,
        a: u32,
        b: u32,
    ) -> X<bool> {
        let receiver = (op == Op::GetCallee).then_some(b);
        let read_target = op == Op::GetResolved;
        let op = if receiver.is_some() || read_target {
            Op::GetGlobal
        } else {
            op
        };
        let eval = self.frame()?.eval;
        let access = matches!(
            op,
            Op::GetGlobal
                | Op::SetGlobal
                | Op::TypeofGlobal
                | Op::DeleteGlobal
                | Op::Resolve
                | Op::PutResolved
        );
        if !access && eval.is_none() {
            return Ok(false);
        }
        if let Some(root) = eval {
            if matches!(op, Op::CheckLex | Op::DeclLex | Op::InitLex) {
                let names = self.env_names(root)?;
                if op == Op::DeclLex {
                    self.heap.define_own(
                        names,
                        key,
                        Value::HOLE,
                        Attrs::new(if b == 0 { Attrs::WRITABLE } else { 0 }),
                    )?;
                } else if op == Op::InitLex && !self.heap.set_own(names, key, self.reg(base, a)?)? {
                    return Err(fault());
                }
                return Ok(true);
            }
        }
        // During an RHS a nested eval can add or delete bindings but the
        // caller's environment chain itself cannot change.
        let mut depth = 0u32;
        let target = if op == Op::PutResolved || read_target {
            let d = self.reg(base, b)?.as_number().ok_or_else(fault)? as u32;
            if d == 0 {
                return Ok(false);
            }
            Some(d)
        } else {
            None
        };
        let mut cur = if access { self.frame()?.env } else { eval };
        while let Some(env) = cur {
            self.charge(h, 1)?;
            let record = self.heap.env(env)?;
            let variable = record.variable;
            cur = record.parent;
            depth = depth.checked_add(1).ok_or_else(fault)?;
            if target.is_some_and(|t| t != depth) {
                continue;
            }
            if let Some(object) = record.with_object {
                // Declarations skip object environments. A write or
                // read through a captured reference skips HasBinding.
                if !access {
                    continue;
                }
                let k = Key::Prop(key);
                if target.is_none() {
                    if !self.has(h, object, k)? {
                        continue;
                    }
                    let list = self.get(h, object.into(), self.sym_key(I::SymUnscopables)?)?;
                    if list.object().is_some()
                        && self.rooted(|e| {
                            e.tpush(list)?;
                            let blocked = e.get(h, list, k)?;
                            e.truthy(blocked)
                        })?
                    {
                        continue;
                    }
                }
                match op {
                    Op::Resolve => self.set_reg(base, a, Value::number(f64::from(depth)))?,
                    Op::PutResolved | Op::SetGlobal => {
                        if !self.has(h, object, k)? && self.strict()? {
                            return Err(self.throw(
                                ErrorKind::Reference,
                                &[Piece::S("Binding no longer exists")],
                            ));
                        }
                        self.set(h, object.into(), k, self.reg(base, a)?, self.strict()?)?
                    }
                    Op::DeleteGlobal => {
                        let done = self.delete(h, object.into(), k, false)?;
                        self.set_reg(base, a, Value::bool(done))?;
                    }
                    Op::GetGlobal | Op::TypeofGlobal => {
                        let v = if self.has(h, object, k)? {
                            self.get(h, object.into(), k)?
                        } else if self.strict()? {
                            return Err(self.throw(
                                ErrorKind::Reference,
                                &[Piece::S("Binding no longer exists")],
                            ));
                        } else {
                            Value::UNDEFINED
                        };
                        let v = if op == Op::TypeofGlobal {
                            self.type_of(v)?
                        } else {
                            v
                        };
                        self.set_reg(base, a, v)?;
                        if let Some(reg) = receiver {
                            self.set_reg(base, reg, object.into())?;
                        }
                    }
                    _ => return Err(fault()),
                }
                return Ok(true);
            }
            let names = record.names;
            let entry = match names {
                Some(o) => self.heap.get_own(o, key)?,
                None => None,
            };
            if entry.is_none() && target.is_some() {
                if read_target || self.strict()? {
                    return Err(self.throw(
                        ErrorKind::Reference,
                        &[Piece::S("Binding no longer exists")],
                    ));
                }
                let value = self.reg(base, a)?;
                self.heap.define_own(
                    names.ok_or_else(fault)?,
                    key,
                    value,
                    Attrs::new(Attrs::CONFIGURABLE | Attrs::WRITABLE),
                )?;
                return Ok(true);
            }
            if let Some((data, attrs)) = entry {
                if op == Op::Resolve {
                    self.set_reg(base, a, Value::number(f64::from(depth)))?;
                    return Ok(true);
                }
                let names = names.ok_or_else(fault)?;
                if let Some((record, name)) = self.module_binding(data)? {
                    // A statically linked module import.
                    match op {
                        Op::GetGlobal | Op::TypeofGlobal => {
                            let value = self.module_get(record, name)?;
                            let value = if op == Op::TypeofGlobal {
                                self.type_of(value)?
                            } else {
                                value
                            };
                            self.set_reg(base, a, value)?;
                        }
                        Op::DeleteGlobal => self.set_reg(base, a, Value::bool(false))?,
                        _ => return Err(self.type_error("Cannot assign to import")),
                    }
                    return Ok(true);
                }
                let tag = if attrs.has(Attrs::ENUMERABLE) {
                    Some(data.as_number().ok_or_else(fault)? as u32)
                } else {
                    None
                };
                let mode = tag.map_or_else(
                    || {
                        if attrs.has(Attrs::CONFIGURABLE) {
                            0
                        } else if attrs.has(Attrs::WRITABLE) {
                            1
                        } else {
                            2
                        }
                    },
                    |v| v % 4,
                );
                if !access && mode != 0 {
                    if matches!(op, Op::DeclAnnex | Op::SetAnnex) {
                        return Ok(true);
                    }
                    return Err(self.throw(
                        ErrorKind::Syntax,
                        &[Piece::S("Identifier already declared")],
                    ));
                }
                if !access && !variable {
                    continue;
                }
                let slot = tag.map(|n| n / 4);
                let old = if let Some(slot) = slot {
                    self.heap.env_get(env, slot)?
                } else {
                    data
                };
                if op == Op::DeleteGlobal {
                    let done =
                        attrs.has(Attrs::CONFIGURABLE) && self.heap.delete_own(names, key)?;
                    self.set_reg(base, a, Value::bool(done))?;
                } else if access && old == Value::HOLE {
                    return Err(self.throw(
                        ErrorKind::Reference,
                        &[Piece::S("Cannot access binding before initialization")],
                    ));
                } else if matches!(
                    op,
                    Op::SetGlobal | Op::PutResolved | Op::DeclFunc | Op::SetAnnex
                ) {
                    if mode == 3 && !self.strict()? {
                        return Ok(true);
                    }
                    if mode >= 2 {
                        return Err(self.throw(
                            ErrorKind::Type,
                            &[Piece::S("Assignment to constant variable.")],
                        ));
                    }
                    let value = self.reg(base, if op == Op::DeclFunc { b } else { a })?;
                    if let Some(slot) = slot {
                        self.heap.env_set(env, slot, value)?
                    } else {
                        self.heap.set_own(names, key, value)?;
                    }
                } else if access {
                    let value = if op == Op::TypeofGlobal {
                        self.type_of(old)?
                    } else {
                        old
                    };
                    self.set_reg(base, a, value)?;
                }
                return Ok(true);
            }
            if variable && !access {
                if matches!(op, Op::DeclVar | Op::DeclFunc | Op::DeclAnnex) {
                    let names = self.env_names(env)?;
                    let value = if op == Op::DeclFunc {
                        self.reg(base, b)?
                    } else {
                        Value::UNDEFINED
                    };
                    self.heap.define_own(
                        names,
                        key,
                        value,
                        Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE),
                    )?;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}
