//! Class definition, initialization and member evaluation (§15.7).
use super::*;
use crate::ast::FunctionKind;

impl Emitter<'_> {
    pub(super) fn hint_ctor(&mut self, ctor: NodeId, name: NameSrc) -> R<()> {
        let f = get(&self.an.node_scope, ctor.0)?;
        *self
            .func_name
            .get_mut(f as usize)
            .ok_or(CompileError::Internal)? = (0, name);
        Ok(())
    }

    pub(super) fn closure_expr(&mut self, node: NodeId, dst: u32) -> R<()> {
        let child = self.child(node)?;
        self.op(Op::MakeClosure, &[dst, child])?;
        // A class can observe its inferred name from a static block.
        let f = get(&self.an.node_scope, node.0)?;
        match get(&self.func_name, f)?.1 {
            NameSrc::Computed(k) => self.op(Op::ComputedName, &[dst, k]),
            NameSrc::Field => self.op(Op::FieldName, &[dst]),
            _ => Ok(()),
        }
    }

    pub(super) fn class_expr(&mut self, node: NodeId, dst: u32) -> R<()> {
        let Kind::Class {
            parent, name, body, ..
        } = kind(self.ast, node)?
        else {
            return Err(CompileError::Internal);
        };
        if let Some(name) = name {
            let Kind::ClassBody { constructor, .. } = kind(self.ast, body)? else {
                return Err(CompileError::Internal);
            };
            self.hint_ctor(constructor, NameSrc::Atom(name.0))?;
        }
        let mark = self.next_reg;
        let strict = self.strict;
        if !strict {
            self.strict = true;
            self.op(Op::StrictClass, &[])?;
        }
        let scope = get(&self.an.node_scope, node.0)?;
        self.enter(scope)?;
        let heritage = self.temp()?;
        if let Some(p) = parent {
            self.add(W::Expr(p, heritage))?;
        } else {
            self.add_op(Op::LoadHole, &[heritage])?;
        }
        self.add(W::ClassBody {
            node: body,
            dst,
            parent: heritage,
        })?;
        self.add(W::Exit(scope))?;
        if !strict {
            self.add(W::EndStrictClass)?;
        }
        self.add(W::FreeTo(mark))
    }

    pub(super) fn class_body(&mut self, node: NodeId, dst: u32, parent: u32) -> R<()> {
        let Kind::ClassBody {
            constructor,
            elements,
            private,
        } = kind(self.ast, node)?
        else {
            return Err(CompileError::Internal);
        };
        let scope = get(&self.an.node_scope, node.0)?;
        self.enter(scope)?;
        let proto = self.temp()?;
        for &key in self.ast.list(private) {
            let Kind::Private(a) = kind(self.ast, key)? else {
                return Err(CompileError::Internal);
            };
            let c = self.atom(a.0)?;
            self.op(Op::PrivateName, &[proto, c])?;
            self.write(self.node_ref(key)?, proto)?;
        }
        self.closure_expr(constructor, dst)?;
        self.op(Op::Class, &[dst, parent, proto])?;
        let (fields, statics) = (self.temp()?, self.temp()?);
        self.op(Op::NewArray, &[fields])?;
        self.op(Op::NewArray, &[statics])?;
        for &element in self.ast.list(elements) {
            self.add(W::Element {
                node: element,
                ctor: dst,
                proto,
                fields,
                statics,
            })?;
        }
        self.add_op(Op::SetFields, &[dst, fields])?;
        let b = self.node_ref(node)?;
        if b != NONE {
            self.add(W::Store {
                b,
                atom: NONE,
                src: dst,
                init: true,
            })?;
        }
        self.add(W::Initialize {
            list: statics,
            this: dst,
        })?;
        self.add(W::Exit(scope))
    }

    pub(super) fn class_element(
        &mut self,
        node: NodeId,
        ctor: u32,
        proto: u32,
        fields: u32,
        statics: u32,
    ) -> R<()> {
        let Kind::ClassElement {
            key,
            value,
            static_,
            computed,
        } = kind(self.ast, node)?
        else {
            return Err(CompileError::Internal);
        };
        let Kind::Function(f) = kind(self.ast, value)? else {
            return Err(CompileError::Internal);
        };
        let mark = self.next_reg;
        let (k, v) = (self.temp()?, self.temp()?);
        let private = matches!(kind(self.ast, key)?, Kind::Private(_));
        if computed || private {
            self.add(W::Expr(key, k))?;
            if computed {
                self.add_op(Op::ToKey, &[k, k])?;
            }
        } else if f.kind == FunctionKind::StaticBlock {
            self.add_op(Op::LoadUndef, &[k])?;
        } else {
            let c = match kind(self.ast, key)? {
                Kind::Name(a) => Const::Atom(a.0),
                Kind::String(t) => Const::Text(t),
                Kind::Number(n) => Const::NumKey(n),
                Kind::BigInt { .. } => return Err(CompileError::Unsupported(UNSUPPORTED_BIGINT)),
                _ => return Err(CompileError::Internal),
            };
            let c = self.constant(c)?;
            self.add_op(Op::LoadConst, &[k, c])?;
        }
        if f.kind == FunctionKind::Field {
            if let Some(&initializer) = self.ast.list(f.body).first() {
                self.hint(initializer, 0, NameSrc::Field)?;
            }
        }
        let home = if static_ { ctor } else { proto };
        let list = if static_ { statics } else { fields };
        self.add(W::Expr(value, v))?;
        self.add_op(Op::SetHome, &[v, home])?;
        self.add_op(
            if private {
                Op::PrivateElement
            } else {
                Op::PublicElement
            },
            &[list, k, v],
        )?;
        self.add(W::FreeTo(mark))
    }

    // The initializer is a normal bytecode call. This keeps deep
    // construction and recursive static blocks off the Rust stack.
    pub(super) fn initializers(&mut self, list: u32, this: u32) -> R<()> {
        let mark = self.next_reg;
        let (i, f, result) = (self.temp()?, self.temp()?, self.temp()?);
        let call = self.temps(3)?;
        let (again, done) = (self.label()?, self.label()?);
        self.add_op(Op::PrivateMethods, &[list, this])?;
        self.add_op(Op::LoadInt, &[i, 0])?;
        self.add(W::Bind(again))?;
        self.add_op(Op::NextField, &[f, list, i])?;
        self.add_op(Op::JumpIfNullish, &[f, done])?;
        self.add_op(Op::Move, &[call, f])?;
        self.add_op(Op::Move, &[call + 1, this])?;
        self.add_op(Op::Call, &[result, call, 0])?;
        self.add_op(Op::FieldValue, &[this, f, result])?;
        self.add_op(Op::Jump, &[again])?;
        self.add(W::Bind(done))?;
        self.add(W::FreeTo(mark))
    }

    pub(in crate::compile::emit) fn base_fields(&mut self) -> R<()> {
        let list = self.temp()?;
        self.op(Op::Fields, &[list])?;
        self.initializers(list, REG_THIS)?;
        self.add(W::FreeTo(list))?;
        self.flush()?;
        while let Some(item) = self.work.pop() {
            self.step(item)?;
        }
        Ok(())
    }

    pub(in crate::compile::emit) fn forward_super(&mut self) -> R<()> {
        let t = self.temp()?;
        let call = self.temps(3)?;
        self.op(Op::SuperCtor, &[call])?;
        self.op(Op::SuperCall, &[t, call, crate::bytecode::FORWARD_ARGS])?;
        self.after_super(t)?;
        self.add(W::FreeTo(t))?;
        self.flush()?;
        while let Some(item) = self.work.pop() {
            self.step(item)?;
        }
        Ok(())
    }

    pub(super) fn after_super(&mut self, dst: u32) -> R<()> {
        self.add_op(Op::BindThis, &[dst])?;
        let list = self.temp()?;
        self.add_op(Op::Fields, &[list])?;
        self.add(W::Initialize { list, this: dst })
    }

    pub(super) fn special_get(&mut self, n: NodeId, dst: u32, receiver: Option<u32>) -> R<bool> {
        let Some((o, k, get, _)) = self.special_member(n, receiver)? else {
            return Ok(false);
        };
        self.add_op(get, &[dst, o, k])?;
        Ok(true)
    }

    /// Resolve the receiver before the key, and the super base after
    /// computing the key. Keep it through a compound assignment.
    pub(super) fn special_member(
        &mut self,
        n: NodeId,
        receiver: Option<u32>,
    ) -> R<Option<(u32, u32, Op, Op)>> {
        let ast = self.ast;
        let (object, name, index, optional) = match kind(ast, n)? {
            Kind::Index {
                object,
                index,
                optional,
            } => (object, None, Some(index), optional),
            Kind::Member {
                object,
                property,
                optional,
            } => (object, Some(property), None, optional),
            _ => return Ok(None),
        };
        if let Some(idx) = index {
            if matches!(kind(ast, idx)?, Kind::Private(_)) {
                let o = if let Some(r) = receiver {
                    r
                } else {
                    self.temp()?
                };
                let k = self.temp()?;
                self.add(W::Expr(object, o))?;
                if optional {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[o, short])?;
                }
                self.add(W::Expr(idx, k))?;
                return Ok(Some((o, k, Op::GetPrivate, Op::SetPrivate)));
            }
        }
        if !matches!(kind(ast, object)?, Kind::Super) {
            return Ok(None);
        }
        let (o, k) = (self.temp()?, self.temp()?);
        self.add_op(Op::SuperThis, &[receiver.unwrap_or(o)])?;
        if let Some(a) = name {
            let c = self.atom(a.0)?;
            self.add_op(Op::LoadConst, &[k, c])?;
        } else if let Some(idx) = index {
            self.add(W::Expr(idx, k))?;
        }
        self.add_op(Op::SuperBase, &[o])?;
        Ok(Some((o, k, Op::GetSuper, Op::SetSuper)))
    }
}
