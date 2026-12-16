//! One work item at a time: statements (§14) and expressions (§13) as
//! the items that emit them, control transfers through the `finally`
//! blocks they leave (§14.15.3), and the function's end.

mod classes;
mod pattern;
use super::{
    anonymous_function, bare, get, len32, push, Ctl, CtlKind, Emitter, FinJump, NameSrc, FIN_JUMPS,
    FIN_NORMAL, FIN_RETURN, FIN_THROW, R, W,
};
use crate::ast::{AssignOp, BinaryOp, DeclKind, Kind, NodeId, PropertyKind, UnaryOp, UpdateOp};
use crate::bytecode::{Handler, Op, NO_REG, REG_NEW_TARGET, REG_THIS};
use crate::compile::analyze::{kind, BindKind};
use crate::compile::emit::Const;
use crate::compile::{CompileError, NONE};
pub(super) use pattern::Input;

fn binary_op(op: BinaryOp) -> Option<Op> {
    Some(match op {
        BinaryOp::BitOr => Op::BitOr,
        BinaryOp::BitXor => Op::BitXor,
        BinaryOp::BitAnd => Op::BitAnd,
        BinaryOp::Eq => Op::Eq,
        BinaryOp::NotEq => Op::Ne,
        BinaryOp::StrictEq => Op::StrictEq,
        BinaryOp::StrictNotEq => Op::StrictNe,
        BinaryOp::Lt => Op::Lt,
        BinaryOp::Gt => Op::Gt,
        BinaryOp::LtEq => Op::Le,
        BinaryOp::GtEq => Op::Ge,
        BinaryOp::Instanceof => Op::Instanceof,
        BinaryOp::In => Op::In,
        BinaryOp::Shl => Op::Shl,
        BinaryOp::Shr => Op::Shr,
        BinaryOp::UShr => Op::UShr,
        BinaryOp::Add => Op::Add,
        BinaryOp::Sub => Op::Sub,
        BinaryOp::Mul => Op::Mul,
        BinaryOp::Div => Op::Div,
        BinaryOp::Rem => Op::Rem,
        BinaryOp::Exp => Op::Exp,
        BinaryOp::Coalesce | BinaryOp::Or | BinaryOp::And => return None,
    })
}

fn assign_op(op: AssignOp) -> Option<Op> {
    Some(match op {
        AssignOp::Add => Op::Add,
        AssignOp::Sub => Op::Sub,
        AssignOp::Mul => Op::Mul,
        AssignOp::Div => Op::Div,
        AssignOp::Rem => Op::Rem,
        AssignOp::Exp => Op::Exp,
        AssignOp::Shl => Op::Shl,
        AssignOp::Shr => Op::Shr,
        AssignOp::UShr => Op::UShr,
        AssignOp::BitAnd => Op::BitAnd,
        AssignOp::BitOr => Op::BitOr,
        AssignOp::BitXor => Op::BitXor,
        AssignOp::Assign | AssignOp::And | AssignOp::Or | AssignOp::Coalesce => return None,
    })
}

/// The jump that skips a logical assignment's right side.
fn logical_jump(op: AssignOp) -> Option<Op> {
    match op {
        AssignOp::And => Some(Op::JumpIfFalse),
        AssignOp::Or => Some(Op::JumpIfTrue),
        AssignOp::Coalesce => Some(Op::JumpIfNotNullish),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Iteration {
    In,
    Of,
    AwaitOf,
}

impl Emitter<'_> {
    fn add(&mut self, item: W) -> R<()> {
        push(&mut self.pending, item)
    }

    fn add_op(&mut self, op: Op, args: &[u32]) -> R<()> {
        if args.len() != op.operands().len() || args.len() > 4 {
            return Err(CompileError::Internal);
        }
        self.add(Self::op3(op, args))
    }

    /// Pushes the pending items, the first to run first.
    fn flush(&mut self) -> R<()> {
        while let Some(item) = self.pending.pop() {
            push(&mut self.work, item)?;
        }
        Ok(())
    }

    fn bind_now(&mut self, label: u32) -> R<()> {
        let at = len32(&self.ops)?;
        *self
            .labels
            .get_mut(label as usize)
            .ok_or(CompileError::Internal)? = at;
        Ok(())
    }

    fn short(&self) -> R<u32> {
        self.chain.last().copied().ok_or(CompileError::Internal)
    }

    fn node_ref(&self, node: NodeId) -> R<u32> {
        get(&self.an.node_ref, node.0)
    }

    fn binding_kind(&self, b: u32) -> R<Option<BindKind>> {
        if b == NONE {
            return Ok(None);
        }
        Ok(Some(
            self.an
                .bindings
                .get(b as usize)
                .ok_or(CompileError::Internal)?
                .kind,
        ))
    }

    /// Names an anonymous function by where it is defined (§8.4.5
    /// NamedEvaluation).
    fn hint(&mut self, value: NodeId, prefix: u8, src: NameSrc) -> R<()> {
        if let Kind::Class {
            name: None, body, ..
        } = kind(self.ast, bare(self.ast, value)?)?
        {
            let Kind::ClassBody { constructor, .. } = kind(self.ast, body)? else {
                return Err(CompileError::Internal);
            };
            return self.hint_ctor(constructor, src);
        }
        if !anonymous_function(self.ast, value)? {
            return Ok(());
        }
        let f = get(&self.an.node_scope, bare(self.ast, value)?.0)?;
        *self
            .func_name
            .get_mut(f as usize)
            .ok_or(CompileError::Internal)? = (prefix, src);
        Ok(())
    }

    pub(super) fn step(&mut self, item: W) -> R<()> {
        match item {
            W::Stmt(n) => self.stmt(n, (0, 0))?,
            W::Expr(n, dst) => self.expr(n, dst)?,
            W::Callee(n, reg) => {
                let base = self.next_reg;
                self.callee(n, reg)?;
                self.add(W::FreeTo(base))?;
            }
            W::Discard(n) => {
                let base = self.next_reg;
                let t = self.temp()?;
                self.add(W::Expr(n, t))?;
                self.add(W::FreeTo(base))?;
            }
            W::Op(op, a) => self.emit_w(op, a)?,
            W::Bind(l) => self.bind_now(l)?,
            W::FreeTo(r) => self.next_reg = r,
            W::Enter(s) => self.enter(s)?,
            W::With(value) => {
                self.push_env(0)?;
                self.op(Op::WithObject, &[value])?;
                push(
                    &mut self.ctl,
                    Ctl {
                        kind: CtlKind::Scope,
                        labels: (0, 0),
                    },
                )?;
            }
            W::EndWith => {
                self.ctl.pop().ok_or(CompileError::Internal)?;
                self.pop_env()?;
            }
            W::Exit(s) => self.exit(s)?,
            W::PushCtl(c) => push(&mut self.ctl, c)?,
            W::PopCtl => {
                self.ctl.pop().ok_or(CompileError::Internal)?;
            }
            W::PushChain(l) => push(&mut self.chain, l)?,
            W::PopChain => {
                self.chain.pop().ok_or(CompileError::Internal)?;
            }
            W::Cond(n, label, when) => {
                let base = self.next_reg;
                let t = self.temp()?;
                let jump = if when {
                    Op::JumpIfTrue
                } else {
                    Op::JumpIfFalse
                };
                self.add(W::Expr(n, t))?;
                self.add_op(jump, &[t, label])?;
                self.add(W::FreeTo(base))?;
            }
            W::Store { b, atom, src, init } => self.store(b, atom, src, init)?,
            W::Pattern { target, src, init } => self.pattern(target, src, init)?,
            W::PatternItem { node, from, init } => self.pattern_item(node, from, init)?,
            W::Handler {
                start,
                end,
                target,
                scope,
            } => push(
                &mut self.handlers,
                Handler {
                    start,
                    end,
                    target,
                    scope,
                },
            )?,
            W::SetCompletion(r) => self.completion = r,
            W::FinallyDispatch { kind, val, fin } => self.dispatch(kind, val, fin)?,
            W::CaseTest { test, disc, label } => {
                let base = self.next_reg;
                let t = self.temp()?;
                self.add(W::Expr(test, t))?;
                self.add_op(Op::StrictEq, &[t, disc, t])?;
                self.add_op(Op::JumpIfTrue, &[t, label])?;
                self.add(W::FreeTo(base))?;
            }
            W::TemplatePart { expr, quasi, dst } => {
                let base = self.next_reg;
                let t = self.temp()?;
                self.add(W::Expr(expr, t))?;
                self.add_op(Op::ToStr, &[t, t])?;
                self.add_op(Op::Add, &[dst, dst, t])?;
                if let Kind::TemplateElement {
                    cooked: Some(text), ..
                } = kind(self.ast, quasi)?
                {
                    if text.len > 0 {
                        let c = self.constant(Const::Text(text))?;
                        self.add_op(Op::LoadConst, &[t, c])?;
                        self.add_op(Op::Add, &[dst, dst, t])?;
                    }
                }
                self.add(W::FreeTo(base))?;
            }
            W::ArrayElem { expr, dst } => {
                let base = self.next_reg;
                let t = self.temp()?;
                if let Kind::Spread { argument, .. } = kind(self.ast, expr)? {
                    let it = self.temp()?;
                    let next = self.temp()?;
                    let done = self.temp()?;
                    self.add(W::Expr(argument, t))?;
                    self.add_op(Op::IterStart, &[it, next, t])?;
                    self.add_op(Op::LoadFalse, &[done])?;
                    self.gather(dst, it, next, done, t)?;
                } else {
                    self.add(W::Expr(expr, t))?;
                    self.add_op(Op::ArrayPush, &[dst, t])?;
                }
                self.add(W::FreeTo(base))?;
            }
            W::EndStrictClass => {
                self.strict = false;
                self.op(Op::EndStrictClass, &[])?;
            }
            W::ClassBody { node, dst, parent } => self.class_body(node, dst, parent)?,
            W::Element {
                node,
                ctor,
                proto,
                fields,
                statics,
            } => self.class_element(node, ctor, proto, fields, statics)?,
            W::Initialize { list, this } => self.initializers(list, this)?,
            W::Prop { prop, dst } => self.property(prop, dst)?,
            W::Declare(d, dk) => self.declarator(d, dk)?,
            W::DeleteIn(n, dst) => self.delete(n, dst)?,
            W::Ret(t) => self.emit_return(t, self.ctl.len())?,
            W::End => {
                if self.completion != NO_REG && self.ast.module().is_none() {
                    self.op(Op::Return, &[self.completion])?;
                } else {
                    let t = self.temp()?;
                    self.op(Op::LoadUndef, &[t])?;
                    self.op(Op::Return, &[t])?;
                }
            }
        }
        self.flush()
    }

    // Statements.

    #[allow(clippy::too_many_lines)]
    fn stmt(&mut self, node: NodeId, labels: (u32, u32)) -> R<()> {
        let ast = self.ast;
        match kind(ast, node)? {
            Kind::Expression(e) => {
                if self.completion == NO_REG {
                    self.add(W::Discard(e))?;
                } else {
                    let base = self.next_reg;
                    let t = self.temp()?;
                    self.add(W::Expr(e, t))?;
                    self.add_op(Op::Move, &[self.completion, t])?;
                    self.add(W::FreeTo(base))?;
                }
            }
            Kind::Class {
                declaration: true,
                name: Some(a),
                ..
            } => {
                let t = self.temp()?;
                self.add(W::Expr(node, t))?;
                self.add(W::Store {
                    b: self.node_ref(node)?,
                    atom: a.0,
                    src: t,
                    init: true,
                })?;
                self.add(W::FreeTo(t))?;
            }
            Kind::Declaration {
                kind: dk,
                declarators,
            } => {
                for &d in ast.list(declarators) {
                    self.add(W::Declare(d, dk))?;
                }
            }
            Kind::Function(_) => {
                // B.3.2.1: the block function's value reaches its `var`
                // where the declaration stands.
                let b = self.node_ref(node)?;
                if b != NONE {
                    let annexb = self
                        .an
                        .bindings
                        .get(b as usize)
                        .ok_or(CompileError::Internal)?
                        .annexb;
                    if annexb != NONE {
                        let var = self
                            .an
                            .bindings
                            .get(annexb as usize)
                            .ok_or(CompileError::Internal)?;
                        let (annex, atom) = (var.annex || var.kind == BindKind::Global, var.atom);
                        let t = self.temp()?;
                        self.load(b, NONE, t)?;
                        if annex {
                            let c = self.atom(atom)?;
                            self.op(Op::SetAnnex, &[t, c])?;
                        } else {
                            self.store(annexb, NONE, t, false)?;
                        }
                        self.next_reg = t;
                    }
                }
            }
            Kind::Empty | Kind::Debugger => {}
            Kind::Block(list) => {
                let s = get(&self.an.node_scope, node.0)?;
                self.add(W::Enter(s))?;
                for &n in ast.list(list) {
                    self.add(W::Stmt(n))?;
                }
                self.add(W::Exit(s))?;
                self.add(W::FreeTo(self.next_reg))?;
            }
            Kind::If {
                test,
                consequent,
                alternate,
            } => {
                self.undef_completion()?;
                let (els, end) = (self.label()?, self.label()?);
                self.add(W::Cond(test, els, false))?;
                self.add(W::Stmt(consequent))?;
                self.add_op(Op::Jump, &[end])?;
                self.add(W::Bind(els))?;
                if let Some(a) = alternate {
                    self.add(W::Stmt(a))?;
                }
                self.add(W::Bind(end))?;
            }
            Kind::With { object, body } => {
                self.undef_completion()?;
                let t = self.temp()?;
                self.add(W::Expr(object, t))?;
                self.add(W::With(t))?;
                self.add(W::FreeTo(t))?;
                self.add(W::Stmt(body))?;
                self.add(W::EndWith)?;
            }
            Kind::While { test, body } => {
                self.undef_completion()?;
                let (brk, cont) = (self.label()?, self.label()?);
                self.add(W::PushCtl(Ctl {
                    kind: CtlKind::Loop { brk, cont },
                    labels,
                }))?;
                self.add(W::Bind(cont))?;
                self.add(W::Cond(test, brk, false))?;
                self.add(W::Stmt(body))?;
                self.add_op(Op::Jump, &[cont])?;
                self.add(W::PopCtl)?;
                self.add(W::Bind(brk))?;
            }
            Kind::DoWhile { body, test } => {
                self.undef_completion()?;
                let (top, brk, cont) = (self.label()?, self.label()?, self.label()?);
                self.add(W::PushCtl(Ctl {
                    kind: CtlKind::Loop { brk, cont },
                    labels,
                }))?;
                self.add(W::Bind(top))?;
                self.add(W::Stmt(body))?;
                self.add(W::PopCtl)?;
                self.add(W::Bind(cont))?;
                self.add(W::Cond(test, top, true))?;
                self.add(W::Bind(brk))?;
            }
            Kind::For {
                init,
                test,
                update,
                body,
            } => self.for_stmt(node, init, test, update, body, labels)?,
            Kind::ForIn { left, right, body } => {
                self.for_each(node, left, right, body, labels, Iteration::In)?
            }
            Kind::ForOf {
                left,
                right,
                body,
                asynchronous,
            } => {
                let iteration = if asynchronous {
                    Iteration::AwaitOf
                } else {
                    Iteration::Of
                };
                self.for_each(node, left, right, body, labels, iteration)?
            }
            Kind::Labeled { .. } => {
                let start = len32(&self.label_atoms)?;
                let mut at = node;
                while let Kind::Labeled { label, body } = kind(ast, at)? {
                    push(&mut self.label_atoms, label.0)?;
                    at = body;
                }
                let labels = (start, len32(&self.label_atoms)? - start);
                match kind(ast, at)? {
                    // A LabelledItem never copies the block binding to a var.
                    Kind::Function(_) => {}
                    Kind::While { .. }
                    | Kind::DoWhile { .. }
                    | Kind::For { .. }
                    | Kind::ForIn { .. }
                    | Kind::ForOf { .. }
                    | Kind::Switch { .. } => self.stmt(at, labels)?,
                    _ => {
                        let brk = self.label()?;
                        self.add(W::PushCtl(Ctl {
                            kind: CtlKind::Label { brk },
                            labels,
                        }))?;
                        self.add(W::Stmt(at))?;
                        self.add(W::PopCtl)?;
                        self.add(W::Bind(brk))?;
                    }
                }
            }
            Kind::Break(label) => self.jump(label.map(|a| a.0), false)?,
            Kind::Continue(label) => self.jump(label.map(|a| a.0), true)?,
            Kind::Return(e) => {
                let base = self.next_reg;
                let t = self.temp()?;
                match e {
                    Some(e) => self.add(W::Expr(e, t))?,
                    None => self.add_op(Op::LoadUndef, &[t])?,
                }
                if e.is_some() && self.async_generator()? {
                    let mode = self.temp()?;
                    self.await_value(t, mode)?;
                }
                self.add(W::Ret(t))?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Throw(e) => {
                let base = self.next_reg;
                let t = self.temp()?;
                self.add(W::Expr(e, t))?;
                self.add_op(Op::Throw, &[t])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Try {
                block,
                handler,
                finalizer,
            } => self.try_stmt(block, handler, finalizer)?,
            Kind::Switch {
                discriminant,
                cases,
            } => {
                self.undef_completion()?;
                let base = self.next_reg;
                let d = self.temp()?;
                let s = get(&self.an.node_scope, node.0)?;
                let brk = self.label()?;
                self.add(W::Expr(discriminant, d))?;
                self.add(W::PushCtl(Ctl {
                    kind: CtlKind::Breakable { brk },
                    labels,
                }))?;
                self.add(W::Enter(s))?;
                // No case matched and no default: out through the
                // scope's exit, as a break leaves it.
                let done = self.label()?;
                let first = len32(&self.labels)?;
                let mut default = done;
                for &case in ast.list(cases) {
                    let l = self.label()?;
                    let Kind::Case { test, .. } = kind(ast, case)? else {
                        return Err(CompileError::Internal);
                    };
                    match test {
                        Some(test) => self.add(W::CaseTest {
                            test,
                            disc: d,
                            label: l,
                        })?,
                        None => default = l,
                    }
                }
                self.add_op(Op::Jump, &[default])?;
                for (i, &case) in ast.list(cases).iter().enumerate() {
                    let Kind::Case { body, .. } = kind(ast, case)? else {
                        return Err(CompileError::Internal);
                    };
                    let l = first + u32::try_from(i).map_err(|_| CompileError::TooLarge)?;
                    self.add(W::Bind(l))?;
                    for &n in ast.list(body) {
                        self.add(W::Stmt(n))?;
                    }
                }
                self.add(W::Bind(done))?;
                self.add(W::Exit(s))?;
                self.add(W::PopCtl)?;
                self.add(W::Bind(brk))?;
                self.add(W::FreeTo(base))?;
            }
            _ => return Err(CompileError::Internal),
        }
        Ok(())
    }

    fn completion_reset(&mut self) -> R<()> {
        if self.completion != NO_REG {
            self.add_op(Op::LoadUndef, &[self.completion])?;
        }
        Ok(())
    }

    fn for_stmt(
        &mut self,
        node: NodeId,
        init: Option<NodeId>,
        test: Option<NodeId>,
        update: Option<NodeId>,
        body: NodeId,
        labels: (u32, u32),
    ) -> R<()> {
        let s = get(&self.an.node_scope, node.0)?;
        let mut copy = false;
        if s != NONE {
            self.add(W::Enter(s))?;
            // §14.7.4.4: `let` bindings, not `const`, copied per iteration.
            if let Some(Kind::Declaration {
                kind: DeclKind::Let,
                ..
            }) = init.map(|i| kind(self.ast, i)).transpose()?
            {
                copy = self.scope_has_env(s)?;
            }
        }
        if let Some(i) = init {
            match kind(self.ast, i)? {
                Kind::Declaration { .. } => self.add(W::Stmt(i))?,
                _ => self.add(W::Discard(i))?,
            }
        }
        self.completion_reset()?;
        if copy {
            self.add_op(Op::CopyEnv, &[])?;
        }
        let (top, brk, cont) = (self.label()?, self.label()?, self.label()?);
        self.add(W::PushCtl(Ctl {
            kind: CtlKind::Loop { brk, cont },
            labels,
        }))?;
        self.add(W::Bind(top))?;
        if let Some(t) = test {
            self.add(W::Cond(t, brk, false))?;
        }
        self.add(W::Stmt(body))?;
        self.add(W::PopCtl)?;
        self.add(W::Bind(cont))?;
        if copy {
            self.add_op(Op::CopyEnv, &[])?;
        }
        if let Some(u) = update {
            self.add(W::Discard(u))?;
        }
        self.add_op(Op::Jump, &[top])?;
        self.add(W::Bind(brk))?;
        if s != NONE {
            self.add(W::Exit(s))?;
            self.add(W::FreeTo(self.next_reg))?;
        }
        Ok(())
    }

    // The head's TDZ environment stays alive for closures created on
    // the right. The left gets fresh uninitialized bindings on each pass.
    fn fresh_iteration(&mut self, scope: u32) -> R<()> {
        if self.scope_has_env(scope)? {
            self.add_op(Op::CopyEnv, &[])?;
        }
        let hole = self.temp()?;
        self.add_op(Op::LoadHole, &[hole])?;
        let mut b = self.scope_bindings(scope)?;
        while b != NONE {
            self.add(W::Store {
                b,
                atom: NONE,
                src: hole,
                init: true,
            })?;
            b = self
                .an
                .bindings
                .get(b as usize)
                .ok_or(CompileError::Internal)?
                .next;
        }
        self.next_reg = hole;
        Ok(())
    }

    fn for_each(
        &mut self,
        node: NodeId,
        left: NodeId,
        right: NodeId,
        body: NodeId,
        labels: (u32, u32),
        iteration: Iteration,
    ) -> R<()> {
        self.undef_completion()?;
        let s = get(&self.an.node_scope, node.0)?;
        let base = self.next_reg;
        if s != NONE {
            self.enter(s)?;
        }
        let (obj, it, key) = (self.temp()?, self.temp()?, self.temp()?);
        let (brk, top) = (self.label()?, self.label()?);
        if let Kind::Declaration {
            kind: DeclKind::Var,
            declarators,
        } = kind(self.ast, left)?
        {
            let &[d] = self.ast.list(declarators) else {
                return Err(CompileError::Internal);
            };
            if matches!(kind(self.ast, d)?, Kind::Declarator { init: Some(_), .. }) {
                self.add(W::Declare(d, DeclKind::Var))?;
            }
        }
        self.add(W::Expr(right, obj))?;
        // A local continue resumes directly. A local break enters the
        // close path below. Other jumps and returns use finally dispatch.
        let asynchronous = iteration == Iteration::AwaitOf;
        let close = if iteration != Iteration::In {
            let (next, done) = (self.temp()?, self.temp()?);
            let (kind, val) = (self.temp()?, self.temp()?);
            let (start, entry, after) = (self.label()?, self.label()?, self.label()?);
            let fin = len32(&self.fin_return)?;
            push(&mut self.fin_return, false)?;
            if asynchronous {
                self.add_op(Op::AsyncIterStart, &[it, next, obj])?;
                self.add(W::Bind(top))?;
                self.add_op(Op::AsyncIterNext, &[key, it, next])?;
                self.await_value(key, done)?;
                self.add_op(Op::AsyncIterUnpack, &[key, done])?;
            } else {
                self.add_op(Op::IterStart, &[it, next, obj])?;
                self.add_op(Op::LoadFalse, &[done])?;
                self.add(W::Bind(top))?;
                self.add_op(Op::IterStep, &[key, it, next, done])?;
            }
            self.add_op(Op::JumpIfTrue, &[done, after])?;
            self.add(W::PushCtl(Ctl {
                kind: CtlKind::Finally {
                    kind,
                    val,
                    entry,
                    fin,
                },
                labels: (0, 0),
            }))?;
            self.add(W::Bind(start))?;
            Some((start, entry, after, kind, val, fin, done))
        } else {
            self.add_op(Op::ForInStart, &[it, obj])?;
            self.add(W::Bind(top))?;
            self.add_op(Op::ForInNext, &[key, it, brk])?;
            None
        };
        self.add(W::PushCtl(Ctl {
            kind: CtlKind::Loop { brk, cont: top },
            labels,
        }))?;
        if s != NONE {
            self.fresh_iteration(s)?;
        }
        match kind(self.ast, left)? {
            Kind::Declaration {
                kind: dk,
                declarators,
            } => {
                let &[d] = self.ast.list(declarators) else {
                    return Err(CompileError::Internal);
                };
                let Kind::Declarator { name, .. } = kind(self.ast, d)? else {
                    return Err(CompileError::Internal);
                };
                self.add(W::Pattern {
                    target: name,
                    src: key,
                    init: dk != DeclKind::Var,
                })?;
            }
            _ => self.add(W::Pattern {
                init: false,
                target: left,
                src: key,
            })?,
        }
        self.add(W::Stmt(body))?;
        self.add_op(Op::Jump, &[top])?;
        self.add(W::PopCtl)?;
        if let Some((start, entry, after, kind, val, fin, done)) = close {
            let end = self.label()?;
            self.add(W::PopCtl)?;
            self.add(W::Bind(end))?;
            self.add(W::Handler {
                start,
                end,
                target: end,
                scope: self.state,
            })?;
            self.add_op(Op::Catch, &[val])?;
            if asynchronous {
                self.add_op(Op::LoadInt, &[kind, FIN_THROW])?;
                self.add_op(Op::Jump, &[entry])?;
            } else {
                self.add_op(Op::IterCloseThrow, &[it, done])?;
                self.add_op(Op::Throw, &[val])?;
            }
            self.add(W::Bind(brk))?;
            self.add_op(Op::LoadInt, &[kind, FIN_NORMAL])?;
            self.add(W::Bind(entry))?;
            if asynchronous {
                self.async_close(entry, it, key, done, kind)?;
            } else {
                self.add_op(Op::IterClose, &[it, done])?;
            }
            self.add(W::FinallyDispatch { kind, val, fin })?;
            self.add(W::Bind(after))?;
        } else {
            self.add(W::Bind(brk))?;
        }
        if s != NONE {
            self.add(W::Exit(s))?;
        }
        self.add(W::FreeTo(base))?;
        Ok(())
    }

    fn async_generator(&self) -> R<bool> {
        Ok(self
            .an
            .funcs
            .get(self.func as usize)
            .ok_or(CompileError::Internal)?
            .kind
            .async_generator())
    }

    // A delegated yield resumes with the next request. Await a return
    // input before forwarding it. A rejection, even a synchronous throw
    // in PromiseResolve, goes to the delegate's throw method.
    fn delegate_resume(&mut self, dst: u32, mode: u32, top: u32) -> R<()> {
        let (start, catch) = (self.label()?, self.label()?);
        self.add_op(Op::JumpIfInt, &[mode, FIN_RETURN, start])?;
        self.add_op(Op::Jump, &[top])?;
        self.add(W::Bind(start))?;
        self.add_op(Op::Await, &[dst, mode])?;
        self.add_op(Op::JumpIfInt, &[mode, FIN_THROW, top])?;
        self.add_op(Op::LoadInt, &[mode, FIN_RETURN])?;
        self.add_op(Op::Jump, &[top])?;
        self.add(W::Bind(catch))?;
        self.add(W::Handler {
            start,
            end: catch,
            target: catch,
            scope: self.state,
        })?;
        self.add_op(Op::Catch, &[dst])?;
        if self.strict {
            self.add_op(Op::StrictClass, &[])?;
        }
        self.add_op(Op::LoadInt, &[mode, FIN_THROW])?;
        self.add_op(Op::Jump, &[top])
    }

    fn await_value(&mut self, value: u32, mode: u32) -> R<()> {
        let done = self.label()?;
        self.add_op(Op::Await, &[value, mode])?;
        self.add_op(Op::JumpIfInt, &[mode, FIN_NORMAL, done])?;
        self.add_op(Op::Throw, &[value])?;
        self.add(W::Bind(done))
    }

    // AsyncIteratorClose saves the original throw across both the
    // return call and the await. Other exits propagate close failures.
    fn async_close(&mut self, start: u32, it: u32, result: u32, mode: u32, kind: u32) -> R<()> {
        let (end, catch, closed) = (self.label()?, self.label()?, self.label()?);
        self.add_op(Op::AsyncIterReturn, &[result, it, closed])?;
        self.await_value(result, mode)?;
        self.add(W::Bind(end))?;
        self.add_op(Op::JumpIfInt, &[kind, FIN_THROW, closed])?;
        self.add_op(Op::CheckIterResult, &[result])?;
        self.add_op(Op::Jump, &[closed])?;
        self.add(W::Bind(catch))?;
        self.add(W::Handler {
            start,
            end,
            target: catch,
            scope: self.state,
        })?;
        self.add_op(Op::Catch, &[result])?;
        self.add_op(Op::JumpIfInt, &[kind, FIN_THROW, closed])?;
        self.add_op(Op::Throw, &[result])?;
        self.add(W::Bind(closed))
    }

    fn try_stmt(
        &mut self,
        block: NodeId,
        handler: Option<NodeId>,
        finalizer: Option<NodeId>,
    ) -> R<()> {
        self.undef_completion()?;
        let scope = self.state;
        let base = self.next_reg;
        let (start, end, after) = (self.label()?, self.label()?, self.label()?);
        let mut fin = None;
        if finalizer.is_some() {
            let kind = self.temp()?;
            let val = self.temp()?;
            let entry = self.label()?;
            let id = len32(&self.fin_return)?;
            push(&mut self.fin_return, false)?;
            fin = Some((kind, val, entry, id));
            self.add(W::PushCtl(Ctl {
                kind: CtlKind::Finally {
                    kind,
                    val,
                    entry,
                    fin: id,
                },
                labels: (0, 0),
            }))?;
        }
        let normal = if fin.is_some() { self.label()? } else { after };
        self.add(W::Bind(start))?;
        self.add(W::Stmt(block))?;
        self.add(W::Bind(end))?;
        self.add_op(Op::Jump, &[normal])?;
        let mut covered = end;
        if let Some(h) = handler {
            let Kind::Catch { param, body } = kind(self.ast, h)? else {
                return Err(CompileError::Internal);
            };
            let (catch, cend) = (self.label()?, self.label()?);
            let t = self.temp()?;
            let s = get(&self.an.node_scope, h.0)?;
            self.add(W::Handler {
                start,
                end,
                target: catch,
                scope,
            })?;
            self.add(W::Bind(catch))?;
            self.add_op(Op::Catch, &[t])?;
            self.add(W::Enter(s))?;
            if let Some(target) = param {
                self.add(W::Pattern {
                    target,
                    src: t,
                    init: true,
                })?;
            }
            self.completion_reset()?;
            self.add(W::Stmt(body))?;
            self.add(W::Exit(s))?;
            self.add(W::Bind(cend))?;
            self.add_op(Op::Jump, &[normal])?;
            covered = cend;
        }
        if let (Some((kind, val, entry, id)), Some(f)) = (fin, finalizer) {
            let thrown = self.label()?;
            let inner = if self.completion == NO_REG {
                NO_REG
            } else {
                self.temp()?
            };
            self.add(W::Handler {
                start,
                end: covered,
                target: thrown,
                scope,
            })?;
            self.add(W::Bind(thrown))?;
            self.add_op(Op::Catch, &[val])?;
            self.add_op(Op::LoadInt, &[kind, FIN_THROW])?;
            self.add_op(Op::Jump, &[entry])?;
            self.add(W::Bind(normal))?;
            self.add_op(Op::LoadInt, &[kind, FIN_NORMAL])?;
            self.add(W::Bind(entry))?;
            self.add(W::PopCtl)?;
            self.add(W::PushCtl(Ctl {
                kind: CtlKind::FinallyBody {
                    inner,
                    outer: self.completion,
                },
                labels: (0, 0),
            }))?;
            if inner != NO_REG {
                self.add_op(Op::LoadUndef, &[inner])?;
                self.add(W::SetCompletion(inner))?;
            }
            self.add(W::Stmt(f))?;
            if inner != NO_REG {
                self.add(W::SetCompletion(self.completion))?;
            }
            self.add(W::PopCtl)?;
            self.add(W::FinallyDispatch { kind, val, fin: id })?;
        }
        self.add(W::Bind(after))?;
        self.add(W::FreeTo(base))?;
        Ok(())
    }

    /// After a `finally` block: on to what entered it.
    fn dispatch(&mut self, kind: u32, val: u32, fin: u32) -> R<()> {
        let from = self.ctl.len();
        let done = self.label()?;
        self.op(Op::JumpIfInt, &[kind, FIN_NORMAL, done])?;
        let first = len32(&self.labels)?;
        let mut jumps = 0u32;
        for i in 0..self.fin_jumps.len() {
            let j = *self.fin_jumps.get(i).ok_or(CompileError::Internal)?;
            if j.fin == fin {
                let l = self.label()?;
                self.op(Op::JumpIfInt, &[kind, j.code, l])?;
                jumps += 1;
            }
        }
        let ret = get(&self.fin_return, fin)?;
        let ret_label = if ret {
            let l = self.label()?;
            self.op(Op::JumpIfInt, &[kind, FIN_RETURN, l])?;
            Some(l)
        } else {
            None
        };
        self.op(Op::Throw, &[val])?;
        let mut n = 0u32;
        for i in 0..self.fin_jumps.len() {
            let j = *self.fin_jumps.get(i).ok_or(CompileError::Internal)?;
            if j.fin == fin {
                self.bind_now(first + n)?;
                n += 1;
                self.jump_out(j.target as usize, j.cont, from)?;
            }
        }
        if n != jumps {
            return Err(CompileError::Internal);
        }
        if let Some(l) = ret_label {
            self.bind_now(l)?;
            self.emit_return(val, from)?;
        }
        self.bind_now(done)
    }

    fn labelled(&self, i: usize, label: u32) -> R<bool> {
        let c = self.ctl.get(i).ok_or(CompileError::Internal)?;
        let (start, len) = c.labels;
        for at in start..start.saturating_add(len) {
            if get(&self.label_atoms, at)? == label {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn jump(&mut self, label: Option<u32>, cont: bool) -> R<()> {
        for i in (0..self.ctl.len()).rev() {
            let c = *self.ctl.get(i).ok_or(CompileError::Internal)?;
            let found = match (c.kind, label) {
                (CtlKind::Loop { .. }, None) => true,
                (CtlKind::Breakable { .. }, None) => !cont,
                (CtlKind::Loop { .. }, Some(l)) => self.labelled(i, l)?,
                (CtlKind::Breakable { .. } | CtlKind::Label { .. }, Some(l)) => {
                    !cont && self.labelled(i, l)?
                }
                _ => false,
            };
            if found {
                return self.jump_out(i, cont, self.ctl.len());
            }
        }
        Err(CompileError::Internal)
    }

    /// A `break` or `continue` to the control at `target`, leaving the
    /// environments and through the `finally` blocks between.
    fn jump_out(&mut self, target: usize, cont: bool, from: usize) -> R<()> {
        for i in (target.saturating_add(1)..from).rev() {
            let c = *self.ctl.get(i).ok_or(CompileError::Internal)?;
            match c.kind {
                CtlKind::Scope => self.op(Op::PopEnv, &[])?,
                CtlKind::Finally {
                    kind, entry, fin, ..
                } => {
                    let count = self.fin_jumps.iter().filter(|j| j.fin == fin).count();
                    let code = FIN_JUMPS
                        .checked_add(u32::try_from(count).map_err(|_| CompileError::TooLarge)?)
                        .ok_or(CompileError::TooLarge)?;
                    push(
                        &mut self.fin_jumps,
                        FinJump {
                            fin,
                            code,
                            target: u32::try_from(target).map_err(|_| CompileError::TooLarge)?,
                            cont,
                        },
                    )?;
                    self.op(Op::LoadInt, &[kind, code])?;
                    return self.op(Op::Jump, &[entry]);
                }
                CtlKind::FinallyBody { inner, outer } if inner != NO_REG => {
                    self.op(Op::Move, &[outer, inner])?;
                }
                _ => {}
            }
        }
        let c = *self.ctl.get(target).ok_or(CompileError::Internal)?;
        let label = match (c.kind, cont) {
            (CtlKind::Loop { cont: l, .. }, true) => l,
            (CtlKind::Loop { brk, .. }, false)
            | (CtlKind::Breakable { brk }, false)
            | (CtlKind::Label { brk }, false) => brk,
            _ => return Err(CompileError::Internal),
        };
        self.op(Op::Jump, &[label])
    }

    fn emit_return(&mut self, val: u32, from: usize) -> R<()> {
        let mut fin_at = None;
        for i in (0..from).rev() {
            if let Some(Ctl {
                kind: CtlKind::Finally { .. },
                ..
            }) = self.ctl.get(i)
            {
                fin_at = Some(i);
                break;
            }
        }
        let Some(fi) = fin_at else {
            return self.op(Op::Return, &[val]);
        };
        for i in (fi + 1..from).rev() {
            if let Some(Ctl {
                kind: CtlKind::Scope,
                ..
            }) = self.ctl.get(i)
            {
                self.op(Op::PopEnv, &[])?;
            }
        }
        let Some(Ctl {
            kind:
                CtlKind::Finally {
                    kind,
                    val: v,
                    entry,
                    fin,
                },
            ..
        }) = self.ctl.get(fi).copied()
        else {
            return Err(CompileError::Internal);
        };
        *self
            .fin_return
            .get_mut(fin as usize)
            .ok_or(CompileError::Internal)? = true;
        if v != val {
            self.op(Op::Move, &[v, val])?;
        }
        self.op(Op::LoadInt, &[kind, FIN_RETURN])?;
        self.op(Op::Jump, &[entry])
    }

    // Capture a reference before evaluating an initializer, RHS or
    // coercion. Global operations also serve code compiled inside eval.
    fn resolve_store(&mut self, b: u32, atom: u32) -> R<Option<(u32, u32)>> {
        if self.an.dynamic
            || matches!(
                self.binding_kind(b)?,
                None | Some(BindKind::Global | BindKind::GlobalLex)
            )
        {
            let depth = self.temp()?;
            let name = self.atom(atom)?;
            self.op(Op::Resolve, &[depth, name])?;
            Ok(Some((name, depth)))
        } else {
            Ok(None)
        }
    }

    fn prepare_store(&mut self, b: u32, atom: u32, src: u32, init: bool) -> R<W> {
        if !init {
            if let Some((name, depth)) = self.resolve_store(b, atom)? {
                return Ok(Self::op3(Op::PutResolved, &[src, name, depth]));
            }
        }
        Ok(W::Store { b, atom, src, init })
    }

    pub(super) fn formal(&mut self, p: NodeId, r: u32) -> R<()> {
        let target = match kind(self.ast, p)? {
            Kind::Assign { target, value, .. } => {
                if let Kind::Identifier(atom) = kind(self.ast, target)? {
                    self.hint(value, 0, NameSrc::Atom(atom.0))?;
                }
                let after = self.label()?;
                self.op(Op::JumpIfDefined, &[r, after])?;
                self.add(W::Expr(value, r))?;
                self.add(W::Bind(after))?;
                target
            }
            Kind::Spread { argument, .. } => argument,
            _ => p,
        };
        self.add(W::Pattern {
            target,
            src: r,
            init: true,
        })?;
        self.flush()
    }

    fn declarator(&mut self, d: NodeId, dk: DeclKind) -> R<()> {
        let Kind::Declarator { name, init } = kind(self.ast, d)? else {
            return Err(CompileError::Internal);
        };
        let lexical = dk != DeclKind::Var;
        let base = self.next_reg;
        let b = self.node_ref(name)?;
        let Kind::Identifier(name) = kind(self.ast, name)? else {
            let t = self.temp()?;
            self.add(W::Expr(init.ok_or(CompileError::Internal)?, t))?;
            self.add(W::Pattern {
                target: name,
                src: t,
                init: lexical,
            })?;
            return self.add(W::FreeTo(base));
        };
        match init {
            Some(i) => {
                self.hint(i, 0, NameSrc::Atom(name.0))?;
                let t = self.temp()?;
                let store = self.prepare_store(b, name.0, t, lexical)?;
                self.add(W::Expr(i, t))?;
                self.add(store)?;
                self.add(W::FreeTo(base))?;
            }
            None if lexical => {
                let t = self.temp()?;
                self.op(Op::LoadUndef, &[t])?;
                self.store(b, name.0, t, true)?;
                self.next_reg = base;
            }
            None => {}
        }
        Ok(())
    }

    // Assignment targets.

    fn store_target(&mut self, target: NodeId, src: u32) -> R<()> {
        let t = bare(self.ast, target)?;
        let base = self.next_reg;
        if let Some((o, k, _, set)) = self.special_member(t, None)? {
            self.add_op(set, &[o, k, src])?;
            return self.add(W::FreeTo(base));
        }
        match kind(self.ast, t)? {
            Kind::Identifier(atom) => {
                let b = self.node_ref(t)?;
                self.store(b, atom.0, src, false)?;
            }
            Kind::Member {
                object, property, ..
            } => {
                let o = self.temp()?;
                let c = self.atom(property.0)?;
                self.add(W::Expr(object, o))?;
                self.add_op(Op::SetProp, &[o, c, src])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Index { object, index, .. } => {
                let o = self.temp()?;
                let k = self.temp()?;
                self.add(W::Expr(object, o))?;
                self.add(W::Expr(index, k))?;
                self.add_op(Op::SetElem, &[o, k, src])?;
                self.add(W::FreeTo(base))?;
            }
            _ => return Err(CompileError::Internal),
        }
        Ok(())
    }

    // Parentheses end short circuiting but preserve a member reference.
    fn callee(&mut self, c: NodeId, call: u32) -> R<()> {
        let ast = self.ast;
        match kind(ast, c)? {
            Kind::Chain(inner) => {
                let (short, end) = (self.label()?, self.label()?);
                self.add(W::PushChain(short))?;
                self.add(W::Callee(inner, call))?;
                self.add(W::PopChain)?;
                self.add_op(Op::Jump, &[end])?;
                self.add(W::Bind(short))?;
                self.add_op(Op::LoadUndef, &[call])?;
                self.add_op(Op::LoadUndef, &[call + 1])?;
                self.add(W::Bind(end))?;
            }
            Kind::Super => self.add_op(Op::SuperCtor, &[call])?,
            Kind::Identifier(atom)
                if self.an.dynamic
                    || matches!(
                        self.binding_kind(self.node_ref(c)?)?,
                        None | Some(BindKind::Global)
                    ) =>
            {
                let k = self.atom(atom.0)?;
                self.add_op(Op::GetCallee, &[call, k, call + 1])?;
            }
            _ if self.special_get(c, call, Some(call + 1))? => {}
            Kind::Member {
                object,
                property,
                optional: o,
            } => {
                self.add(W::Expr(object, call + 1))?;
                if o {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[call + 1, short])?;
                }
                let k = self.atom(property.0)?;
                self.add_op(Op::GetProp, &[call, call + 1, k])?;
            }
            Kind::Index {
                object,
                index,
                optional: o,
            } => {
                self.add(W::Expr(object, call + 1))?;
                if o {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[call + 1, short])?;
                }
                let k = self.temp()?;
                self.add(W::Expr(index, k))?;
                self.add_op(Op::GetElem, &[call, call + 1, k])?;
            }
            _ => {
                self.add(W::Expr(c, call))?;
                self.add_op(Op::LoadUndef, &[call + 1])?;
            }
        }

        Ok(())
    }

    // Expressions.

    #[allow(clippy::too_many_lines)]
    fn expr(&mut self, node: NodeId, dst: u32) -> R<()> {
        let ast = self.ast;
        let base = self.next_reg;
        match kind(ast, node)? {
            Kind::Paren(e) => self.add(W::Expr(e, dst))?,
            Kind::Number(n) => self.load_number(dst, n)?,
            Kind::String(text) => {
                let c = self.constant(Const::Text(text))?;
                self.op(Op::LoadConst, &[dst, c])?;
            }
            Kind::Boolean(true) => self.op(Op::LoadTrue, &[dst])?,
            Kind::Boolean(false) => self.op(Op::LoadFalse, &[dst])?,
            Kind::Null => self.op(Op::LoadNull, &[dst])?,
            Kind::Class { .. } => self.class_expr(node, dst)?,
            Kind::Private(atom) | Kind::Identifier(atom) => {
                let b = self.node_ref(node)?;
                self.load(b, atom.0, dst)?;
            }
            Kind::ImportCall {
                phase,
                argument,
                options,
            } => {
                let t = self.temp()?;
                self.add(W::Expr(argument, dst))?;
                match options {
                    Some(options) => self.add(W::Expr(options, t))?,
                    None => self.add_op(Op::LoadUndef, &[t])?,
                }
                let op = match phase {
                    crate::ImportPhase::Evaluation => Op::Import,
                    crate::ImportPhase::Source => Op::ImportSource,
                    crate::ImportPhase::Defer => Op::ImportDefer,
                };
                self.add_op(op, &[dst, t])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::ImportMeta => {
                let a = ast
                    .module()
                    .and_then(|m| m.meta)
                    .ok_or(CompileError::Internal)?;
                let c = self.atom(a.0)?;
                self.add_op(Op::GetGlobal, &[dst, c])?;
            }
            Kind::This | Kind::NewTarget => {
                let b = self.node_ref(node)?;
                let binding = self
                    .an
                    .bindings
                    .get(b as usize)
                    .ok_or(CompileError::Internal)?;
                let owner = self
                    .an
                    .scopes
                    .get(binding.scope as usize)
                    .ok_or(CompileError::Internal)?
                    .func;
                if owner == self.func && !binding.captured {
                    let r = if binding.kind == BindKind::This {
                        REG_THIS
                    } else {
                        REG_NEW_TARGET
                    };
                    self.op(Op::Move, &[dst, r])?;
                } else {
                    self.load(b, NONE, dst)?;
                }
                if binding.kind == BindKind::This {
                    self.op(Op::CheckThis, &[dst])?;
                }
            }
            Kind::Template {
                quasis,
                expressions,
            } => {
                let qs = ast.list(quasis);
                let first = *qs.first().ok_or(CompileError::Internal)?;
                let Kind::TemplateElement {
                    cooked: Some(text), ..
                } = kind(ast, first)?
                else {
                    return Err(CompileError::Internal);
                };
                let c = self.constant(Const::Text(text))?;
                self.op(Op::LoadConst, &[dst, c])?;
                for (i, &e) in ast.list(expressions).iter().enumerate() {
                    let quasi = *qs.get(i + 1).ok_or(CompileError::Internal)?;
                    self.add(W::TemplatePart {
                        expr: e,
                        quasi,
                        dst,
                    })?;
                }
            }
            Kind::Array(list) => {
                self.op(Op::NewArray, &[dst])?;
                for &e in ast.list(list) {
                    if matches!(kind(ast, e)?, Kind::Hole) {
                        self.add_op(Op::ArrayHole, &[dst])?;
                    } else {
                        self.add(W::ArrayElem { expr: e, dst })?;
                    }
                }
            }
            Kind::Object(list) => {
                self.op(Op::NewObject, &[dst])?;
                for &p in ast.list(list) {
                    self.add(W::Prop { prop: p, dst })?;
                }
            }
            Kind::Yield { value, delegate } => {
                let asynchronous = self.async_generator()?;
                let mode = self.temp()?;
                let done = self.label()?;
                if let Some(e) = value {
                    self.add(W::Expr(e, dst))?;
                } else {
                    self.add_op(Op::LoadUndef, &[dst])?;
                }
                if delegate {
                    // Delegate returns normal or return on completion,
                    // and an iterator result object otherwise (§15.5.5).
                    let (it, next) = (self.temp()?, self.temp()?);
                    let (top, finished) = (self.label()?, self.label()?);
                    let start = if asynchronous {
                        Op::AsyncIterStart
                    } else {
                        Op::IterStart
                    };
                    self.add_op(start, &[it, next, dst])?;
                    self.add_op(Op::LoadUndef, &[dst])?;
                    self.add_op(Op::LoadInt, &[mode, FIN_NORMAL])?;
                    self.add(W::Bind(top))?;
                    self.add_op(Op::Delegate, &[it, next, dst, mode])?;
                    if asynchronous {
                        let completion = self.temp()?;
                        self.await_value(dst, completion)?;
                        self.add_op(Op::AsyncDelegateResult, &[dst, mode])?;
                    }
                    self.add_op(Op::JumpIfInt, &[mode, FIN_NORMAL, done])?;
                    self.add_op(Op::JumpIfInt, &[mode, FIN_RETURN, finished])?;
                    if asynchronous {
                        self.add_op(Op::Yield, &[dst, mode])?;
                        self.delegate_resume(dst, mode, top)?;
                    } else {
                        self.add_op(Op::YieldResult, &[dst, mode])?;
                        self.add_op(Op::Jump, &[top])?;
                    }
                    self.add(W::Bind(finished))?;
                } else {
                    let returning = self.label()?;
                    if asynchronous {
                        self.await_value(dst, mode)?;
                    }
                    self.add_op(Op::Yield, &[dst, mode])?;
                    self.add_op(Op::JumpIfInt, &[mode, FIN_NORMAL, done])?;
                    self.add_op(Op::JumpIfInt, &[mode, FIN_RETURN, returning])?;
                    self.add_op(Op::Throw, &[dst])?;
                    self.add(W::Bind(returning))?;
                    if asynchronous {
                        self.await_value(dst, mode)?;
                    }
                }
                // A return exits any enclosing class expression.
                if self.strict {
                    self.add_op(Op::EndStrictClass, &[])?;
                }
                self.add(W::Ret(dst))?;
                self.add(W::Bind(done))?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Await(argument) => {
                let mode = self.temp()?;
                self.add(W::Expr(argument, dst))?;
                self.await_value(dst, mode)?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Function(_) => self.closure_expr(node, dst)?,
            Kind::Unary { op, argument } => match op {
                UnaryOp::Typeof => {
                    let a = bare(ast, argument)?;
                    let global = match kind(ast, a)? {
                        Kind::Identifier(atom) => {
                            let b = self.node_ref(a)?;
                            match self.binding_kind(b)? {
                                None | Some(BindKind::Global | BindKind::GlobalLex) => Some(atom.0),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(atom) = global {
                        let c = self.atom(atom)?;
                        self.op(Op::TypeofGlobal, &[dst, c])?;
                    } else {
                        self.add(W::Expr(argument, dst))?;
                        self.add_op(Op::Typeof, &[dst, dst])?;
                    }
                }
                UnaryOp::Delete => self.add(W::DeleteIn(argument, dst))?,
                UnaryOp::Void => {
                    self.add(W::Discard(argument))?;
                    self.add_op(Op::LoadUndef, &[dst])?;
                }
                _ => {
                    let o = match op {
                        UnaryOp::Plus => Op::Pos,
                        UnaryOp::Minus => Op::Neg,
                        UnaryOp::BitNot => Op::BitNot,
                        _ => Op::Not,
                    };
                    self.add(W::Expr(argument, dst))?;
                    self.add_op(o, &[dst, dst])?;
                }
            },
            Kind::Update {
                op,
                prefix,
                argument,
            } => self.update(op, prefix, argument, dst)?,
            Kind::Binary {
                op: BinaryOp::In,
                left,
                right,
            } if matches!(kind(ast, left)?, Kind::Private(_)) => {
                let t = self.temp()?;
                self.add(W::Expr(left, dst))?;
                self.add(W::Expr(right, t))?;
                self.add_op(Op::HasPrivate, &[dst, dst, t])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Binary { op, left, right } => match binary_op(op) {
                Some(o) => {
                    let t = self.temp()?;
                    self.add(W::Expr(left, dst))?;
                    self.add(W::Expr(right, t))?;
                    self.add_op(o, &[dst, dst, t])?;
                    self.add(W::FreeTo(base))?;
                }
                None => {
                    let end = self.label()?;
                    let jump = match op {
                        BinaryOp::And => Op::JumpIfFalse,
                        BinaryOp::Or => Op::JumpIfTrue,
                        _ => Op::JumpIfNotNullish,
                    };
                    self.add(W::Expr(left, dst))?;
                    self.add_op(jump, &[dst, end])?;
                    self.add(W::Expr(right, dst))?;
                    self.add(W::Bind(end))?;
                }
            },
            Kind::Assign { op, target, value } => self.assign(op, target, value, dst)?,
            Kind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                let (els, end) = (self.label()?, self.label()?);
                self.add(W::Cond(test, els, false))?;
                self.add(W::Expr(consequent, dst))?;
                self.add_op(Op::Jump, &[end])?;
                self.add(W::Bind(els))?;
                self.add(W::Expr(alternate, dst))?;
                self.add(W::Bind(end))?;
            }
            Kind::Sequence(list) => {
                for &e in ast.list(list) {
                    self.add(W::Expr(e, dst))?;
                }
            }
            k @ (Kind::Call { .. } | Kind::TaggedTemplate { .. }) => {
                let (callee, arguments, optional, site) = match k {
                    Kind::Call {
                        callee,
                        arguments,
                        optional,
                    } => (callee, arguments, optional, None),
                    Kind::TaggedTemplate { tag, quasi } => {
                        let Kind::Template {
                            quasis,
                            expressions,
                        } = kind(ast, quasi)?
                        else {
                            return Err(CompileError::Internal);
                        };
                        (
                            tag,
                            expressions,
                            false,
                            Some(self.constant(Const::Template(quasis))?),
                        )
                    }
                    _ => return Err(CompileError::Internal),
                };
                let args = ast.list(arguments);
                let first = u32::from(site.is_some());
                let (call, argc) = self.call_space(args, first)?;
                let c = bare(ast, callee)?;
                self.callee(c, call)?;
                if optional {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[call, short])?;
                }
                if let Some(c) = site {
                    self.add_op(Op::LoadConst, &[call + 3, c])?;
                }
                self.arguments(args, call, argc, first)?;
                let direct = !optional
                    && site.is_none()
                    && matches!(kind(ast,c)?,Kind::Identifier(atom) if ast.atom(atom).iter().copied().eq("eval".encode_utf16()));
                if matches!(kind(ast, c)?, Kind::Super) {
                    self.add_op(Op::SuperCall, &[dst, call, argc])?;
                    self.after_super(dst)?;
                } else {
                    self.add_op(if direct { Op::Eval } else { Op::Call }, &[dst, call, argc])?;
                }
                self.add(W::FreeTo(base))?;
            }
            Kind::New { callee, arguments } => {
                let args = ast.list(arguments);
                let (call, argc) = self.call_space(args, 0)?;
                self.add(W::Expr(callee, call))?;
                self.arguments(args, call, argc, 0)?;
                self.add_op(Op::New, &[dst, call, argc])?;
                self.add(W::FreeTo(base))?;
            }
            _ if self.special_get(node, dst, None)? => {
                self.add(W::FreeTo(base))?;
            }
            Kind::Member {
                object,
                property,
                optional,
            } => {
                self.add(W::Expr(object, dst))?;
                if optional {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[dst, short])?;
                }
                let k = self.atom(property.0)?;
                self.add_op(Op::GetProp, &[dst, dst, k])?;
            }
            Kind::Index {
                object,
                index,
                optional,
            } => {
                let t = self.temp()?;
                self.add(W::Expr(object, dst))?;
                if optional {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[dst, short])?;
                }
                self.add(W::Expr(index, t))?;
                self.add_op(Op::GetElem, &[dst, dst, t])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Chain(e) => {
                let (short, end) = (self.label()?, self.label()?);
                self.add(W::PushChain(short))?;
                self.add(W::Expr(e, dst))?;
                self.add(W::PopChain)?;
                self.add_op(Op::Jump, &[end])?;
                self.add(W::Bind(short))?;
                self.add_op(Op::LoadUndef, &[dst])?;
                self.add(W::Bind(end))?;
            }
            Kind::RegExp { index, .. } => {
                let c = self.constant(Const::RegExp(index))?;
                self.op(Op::NewRegExp, &[dst, c])?;
            }
            Kind::BigInt { digits, .. } => {
                let c = self.constant(Const::Text(digits))?;
                self.op(Op::LoadConst, &[dst, c])?;
                self.op(Op::BigLiteral, &[dst, dst])?;
            }
            _ => return Err(CompileError::Internal),
        }
        Ok(())
    }

    fn delete(&mut self, arg: NodeId, dst: u32) -> R<()> {
        let ast = self.ast;
        let base = self.next_reg;
        let a = bare(ast, arg)?;
        match kind(ast, a)? {
            Kind::Index { object, .. } | Kind::Member { object, .. }
                if matches!(kind(ast, object)?, Kind::Super) =>
            {
                self.special_member(a, None)?;
                self.add_op(Op::DeleteSuper, &[])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Chain(inner) => {
                let (short, end) = (self.label()?, self.label()?);
                self.add(W::PushChain(short))?;
                self.add(W::DeleteIn(inner, dst))?;
                self.add(W::PopChain)?;
                self.add_op(Op::Jump, &[end])?;
                self.add(W::Bind(short))?;
                self.add_op(Op::LoadTrue, &[dst])?;
                self.add(W::Bind(end))?;
            }
            Kind::Member {
                object,
                property,
                optional,
            } => {
                let o = self.temp()?;
                self.add(W::Expr(object, o))?;
                if optional {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[o, short])?;
                }
                let k = self.atom(property.0)?;
                self.add_op(Op::DeleteProp, &[dst, o, k])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Index {
                object,
                index,
                optional,
            } => {
                let o = self.temp()?;
                let k = self.temp()?;
                self.add(W::Expr(object, o))?;
                if optional {
                    let short = self.short()?;
                    self.add_op(Op::JumpIfNullish, &[o, short])?;
                }
                self.add(W::Expr(index, k))?;
                self.add_op(Op::DeleteElem, &[dst, o, k])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Identifier(atom) => {
                let b = self.node_ref(a)?;
                if self.an.dynamic || matches!(self.binding_kind(b)?, None | Some(BindKind::Global))
                {
                    let c = self.atom(atom.0)?;
                    self.op(Op::DeleteGlobal, &[dst, c])?;
                } else {
                    self.op(Op::LoadFalse, &[dst])?;
                }
            }
            _ => {
                self.add(W::Discard(arg))?;
                self.add_op(Op::LoadTrue, &[dst])?;
            }
        }
        Ok(())
    }

    fn update(&mut self, op: UpdateOp, prefix: bool, argument: NodeId, dst: u32) -> R<()> {
        let ast = self.ast;
        let base = self.next_reg;
        let step = if op == UpdateOp::Increment {
            Op::Inc
        } else {
            Op::Dec
        };
        let t = bare(ast, argument)?;
        if let Some((o, k, get, set)) = self.special_member(t, None)? {
            if get == Op::GetSuper {
                self.element_key_once(o, k)?;
            }
            let (old, new) = (self.temp()?, self.temp()?);
            self.add_op(get, &[old, o, k])?;
            self.add_op(Op::ToNumeric, &[old, old])?;
            self.add_op(step, &[new, old])?;
            self.add_op(set, &[o, k, new])?;
            self.add_op(Op::Move, &[dst, if prefix { new } else { old }])?;
            return self.add(W::FreeTo(base));
        }
        match kind(ast, t)? {
            Kind::Identifier(atom) => {
                let b = self.node_ref(t)?;
                let old = self.temp()?;
                let new = self.temp()?;
                let target = self.resolve_store(b, atom.0)?;
                if let Some((name, depth)) = target {
                    self.op(Op::GetResolved, &[old, name, depth])?;
                } else {
                    self.load(b, atom.0, old)?;
                }
                self.op(Op::ToNumeric, &[old, old])?;
                self.op(step, &[new, old])?;
                if let Some((name, depth)) = target {
                    self.op(Op::PutResolved, &[new, name, depth])?;
                } else {
                    self.store(b, atom.0, new, false)?;
                }
                self.op(Op::Move, &[dst, if prefix { new } else { old }])?;
                self.next_reg = base;
            }
            Kind::Member {
                object, property, ..
            } => {
                let (o, old, new) = (self.temp()?, self.temp()?, self.temp()?);
                let c = self.atom(property.0)?;
                self.add(W::Expr(object, o))?;
                self.add_op(Op::GetProp, &[old, o, c])?;
                self.add_op(Op::ToNumeric, &[old, old])?;
                self.add_op(step, &[new, old])?;
                self.add_op(Op::SetProp, &[o, c, new])?;
                self.add_op(Op::Move, &[dst, if prefix { new } else { old }])?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Index { object, index, .. } => {
                let (o, k, old, new) = (self.temp()?, self.temp()?, self.temp()?, self.temp()?);
                self.add(W::Expr(object, o))?;
                self.add(W::Expr(index, k))?;
                self.element_key_once(o, k)?;
                self.add_op(Op::GetElem, &[old, o, k])?;
                self.add_op(Op::ToNumeric, &[old, old])?;
                self.add_op(step, &[new, old])?;
                self.add_op(Op::SetElem, &[o, k, new])?;
                self.add_op(Op::Move, &[dst, if prefix { new } else { old }])?;
                self.add(W::FreeTo(base))?;
            }
            _ => return Err(CompileError::Internal),
        }
        Ok(())
    }

    fn assign(&mut self, op: AssignOp, target: NodeId, value: NodeId, dst: u32) -> R<()> {
        let ast = self.ast;
        let base = self.next_reg;
        let t = bare(ast, target)?;
        let arith = assign_op(op);
        let logical = logical_jump(op);
        if let Some((o, k, get, set)) = self.special_member(t, None)? {
            if get == Op::GetSuper && op != AssignOp::Assign {
                self.element_key_once(o, k)?;
            }
            self.member_assign(op, value, dst, (get, set), o, k)?;
            return self.add(W::FreeTo(base));
        }
        match kind(ast, t)? {
            Kind::Pattern { .. } => {
                self.add(W::Expr(value, dst))?;
                self.add(W::Pattern {
                    target: t,
                    src: dst,
                    init: false,
                })?;
            }
            Kind::Identifier(atom) => {
                let b = self.node_ref(t)?;
                // §13.15.2: named only by an IdentifierRef, which a
                // parenthesized target is not.
                if (op == AssignOp::Assign || logical.is_some()) && t == target {
                    self.hint(value, 0, NameSrc::Atom(atom.0))?;
                }
                let resolved = self.resolve_store(b, atom.0)?;
                let store = if let Some((name, depth)) = resolved {
                    Self::op3(Op::PutResolved, &[dst, name, depth])
                } else {
                    W::Store {
                        b,
                        atom: atom.0,
                        src: dst,
                        init: false,
                    }
                };
                if logical.is_some() || arith.is_some() {
                    if let Some((name, depth)) = resolved {
                        self.op(Op::GetResolved, &[dst, name, depth])?;
                    } else {
                        self.load(b, atom.0, dst)?;
                    }
                }
                if let Some(jump) = logical {
                    let end = self.label()?;
                    self.add_op(jump, &[dst, end])?;
                    self.add(W::Expr(value, dst))?;
                    self.add(store)?;
                    self.add(W::Bind(end))?;
                } else if let Some(o) = arith {
                    let v = self.temp()?;
                    self.add(W::Expr(value, v))?;
                    self.add_op(o, &[dst, dst, v])?;
                    self.add(store)?;
                } else {
                    self.add(W::Expr(value, dst))?;
                    self.add(store)?;
                }
                self.add(W::FreeTo(base))?;
            }
            Kind::Member {
                object, property, ..
            } => {
                let o = self.temp()?;
                let c = self.atom(property.0)?;
                self.add(W::Expr(object, o))?;
                self.member_assign(op, value, dst, (Op::GetProp, Op::SetProp), o, c)?;
                self.add(W::FreeTo(base))?;
            }
            Kind::Index { object, index, .. } => {
                let o = self.temp()?;
                let k = self.temp()?;
                self.add(W::Expr(object, o))?;
                self.add(W::Expr(index, k))?;
                if op != AssignOp::Assign {
                    self.element_key_once(o, k)?;
                }
                self.member_assign(op, value, dst, (Op::GetElem, Op::SetElem), o, k)?;
                self.add(W::FreeTo(base))?;
            }
            _ => return Err(CompileError::Internal),
        }
        Ok(())
    }

    /// Converts `o[k]`'s key once, for a compound assignment or an update
    /// that reads and writes it, after a nullish base has thrown: GetValue
    /// (§6.2.5.5) takes ToObject of the base before ToPropertyKey of the
    /// key, as a plain read does. The read here is reached only for a
    /// nullish base, and throws there before touching the key.
    fn element_key_once(&mut self, o: u32, k: u32) -> R<()> {
        let ok = self.label()?;
        self.add_op(Op::JumpIfNotNullish, &[o, ok])?;
        self.add_op(Op::GetElem, &[k, o, k])?;
        self.add(W::Bind(ok))?;
        self.add_op(Op::ToKey, &[k, k])
    }

    /// The rest of an assignment to `o[key]` or `o.key`, the key a name
    /// constant or a register as the ops take it.
    fn member_assign(
        &mut self,
        op: AssignOp,
        value: NodeId,
        dst: u32,
        (get_op, set_op): (Op, Op),
        o: u32,
        key: u32,
    ) -> R<()> {
        if let Some(jump) = logical_jump(op) {
            let end = self.label()?;
            self.add_op(get_op, &[dst, o, key])?;
            self.add_op(jump, &[dst, end])?;
            self.add(W::Expr(value, dst))?;
            self.add_op(set_op, &[o, key, dst])?;
            self.add(W::Bind(end))?;
        } else if let Some(arith) = assign_op(op) {
            let v = self.temp()?;
            self.add_op(get_op, &[dst, o, key])?;
            self.add(W::Expr(value, v))?;
            self.add_op(arith, &[dst, dst, v])?;
            self.add_op(set_op, &[o, key, dst])?;
        } else {
            self.add(W::Expr(value, dst))?;
            self.add_op(set_op, &[o, key, dst])?;
        }
        Ok(())
    }

    fn call_space(&mut self, args: &[NodeId], first: u32) -> R<(u32, u32)> {
        if args.iter().any(|&arg| {
            matches!(
                self.ast.node(arg).map(|n| n.kind),
                Some(Kind::Spread { .. })
            )
        }) {
            return Ok((self.temps(3)?, crate::bytecode::SPREAD_ARGS));
        }
        let argc = u32::try_from(args.len())
            .ok()
            .and_then(|n| n.checked_add(first))
            .ok_or(CompileError::TooLarge)?;
        Ok((
            self.temps(argc.checked_add(3).ok_or(CompileError::TooLarge)?)?,
            argc,
        ))
    }
    fn arguments(&mut self, args: &[NodeId], call: u32, argc: u32, first: u32) -> R<()> {
        if argc == crate::bytecode::SPREAD_ARGS {
            let dst = call + REG_NEW_TARGET;
            self.add_op(Op::NewArray, &[dst])?;
            for &expr in args {
                self.add(W::ArrayElem { expr, dst })?;
            }
        } else {
            for (i, &a) in args.iter().enumerate() {
                self.add(W::Expr(a, call + 3 + first + i as u32))?;
            }
        }
        Ok(())
    }

    fn gather(&mut self, dst: u32, it: u32, next: u32, done: u32, t: u32) -> R<()> {
        let top = self.label()?;
        let end = self.label()?;
        self.add(W::Bind(top))?;
        self.add_op(Op::IterStep, &[t, it, next, done])?;
        self.add_op(Op::JumpIfTrue, &[done, end])?;
        self.add_op(Op::ArrayPush, &[dst, t])?;
        self.add_op(Op::Jump, &[top])?;
        self.add(W::Bind(end))
    }

    fn property(&mut self, prop: NodeId, dst: u32) -> R<()> {
        let ast = self.ast;
        if let Kind::Spread { argument, .. } = kind(ast, prop)? {
            let t = self.temp()?;
            self.add(W::Expr(argument, t))?;
            self.add_op(Op::CopyProps, &[dst, t])?;
            return self.add(W::FreeTo(t));
        }
        let Kind::Property {
            kind: pk,
            key,
            value,
            computed,
        } = kind(ast, prop)?
        else {
            return Err(CompileError::Internal);
        };
        let base = self.next_reg;
        let computed = computed || matches!(kind(ast, key)?, Kind::BigInt { .. });
        let (key_const, src) = if computed {
            (None, NameSrc::None)
        } else {
            match kind(ast, key)? {
                Kind::Name(a) => (Some(Const::Atom(a.0)), NameSrc::Atom(a.0)),
                Kind::String(t) => (Some(Const::Text(t)), NameSrc::Text(t)),
                Kind::Number(n) => (Some(Const::NumKey(n)), NameSrc::Number(n)),
                _ => return Err(CompileError::Internal),
            }
        };
        let proto_key = match kind(ast, key)? {
            Kind::Name(a) if !computed => {
                ast.atom(a).iter().copied().eq("__proto__".encode_utf16())
            }
            Kind::String(t) if !computed => {
                ast.text(t).iter().copied().eq("__proto__".encode_utf16())
            }
            _ => false,
        };
        match pk {
            PropertyKind::Init if proto_key => {
                let t = self.temp()?;
                self.add(W::Expr(value, t))?;
                self.add_op(Op::SetProtoLiteral, &[dst, t])?;
            }
            PropertyKind::Init | PropertyKind::Shorthand | PropertyKind::Method => {
                let t = self.temp()?;
                match key_const {
                    Some(c) => {
                        if pk != PropertyKind::Shorthand {
                            self.hint(value, 0, src)?;
                        }
                        let c = self.constant(c)?;
                        self.add(W::Expr(value, t))?;
                        if pk == PropertyKind::Method {
                            self.add_op(Op::SetHome, &[t, dst])?;
                        }
                        self.add_op(Op::DefineField, &[dst, c, t])?;
                    }
                    None => {
                        let k = self.temp()?;
                        self.hint(value, 0, NameSrc::Computed(k))?;
                        self.add(W::Expr(key, k))?;
                        self.add_op(Op::ToKey, &[k, k])?;
                        self.add(W::Expr(value, t))?;
                        if pk == PropertyKind::Method {
                            self.add_op(Op::SetHome, &[t, dst])?;
                        }
                        self.add_op(Op::DefineElem, &[dst, k, t])?;
                    }
                }
            }
            PropertyKind::Get | PropertyKind::Set => {
                let getter = pk == PropertyKind::Get;
                let k = self.temp()?;
                if computed {
                    self.hint(value, 0, NameSrc::Computed(k))?;
                } else {
                    self.hint(value, if getter { 1 } else { 2 }, src)?;
                }
                let f = self.temp()?;
                match key_const {
                    Some(c) => {
                        let c = self.constant(c)?;
                        self.add_op(Op::LoadConst, &[k, c])?;
                    }
                    None => {
                        self.add(W::Expr(key, k))?;
                        self.add_op(Op::ToKey, &[k, k])?;
                    }
                }
                self.add(W::Expr(value, f))?;
                self.add_op(Op::SetHome, &[f, dst])?;
                let op = if getter {
                    Op::DefineGetter
                } else {
                    Op::DefineSetter
                };
                self.add_op(op, &[dst, k, f])?;
            }
        }
        self.add(W::FreeTo(base))?;
        Ok(())
    }
}
