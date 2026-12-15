//! Destructuring (§13.15.5, §14.3.3). For an assignment, evaluate an
//! element's reference before getting the property or advancing the
//! iterator. A nested pattern instead evaluates after that read.
use super::{
    bare, kind, len32, push, CompileError, Const, Ctl, CtlKind, Emitter, Kind, NameSrc, NodeId, Op,
    FIN_NORMAL, R, UNSUPPORTED_BIGINT, W,
};

#[derive(Clone, Copy, Debug)]
pub(in crate::compile::emit) enum Input {
    Iterator { it: u32, next: u32, done: u32 },
    Object { src: u32, excluded: Option<u32> },
    Property { src: u32, key: u32 },
}

impl Emitter<'_> {
    pub(super) fn pattern(&mut self, target: NodeId, src: u32, init: bool) -> R<()> {
        let base = self.next_reg;
        let Kind::Pattern { object, items, .. } = kind(self.ast, target)? else {
            if let Kind::Identifier(atom) = kind(self.ast, target)? {
                return self.store(self.node_ref(target)?, atom.0, src, init);
            }
            return self.store_target(target, src);
        };
        let nodes = self.ast.list(items);
        if object {
            self.op(Op::CheckCoercible, &[src])?;
            let excluded = if nodes.len() > 1
                && nodes.last().is_some_and(|&n| {
                    matches!(self.ast.node(n).map(|n| n.kind), Some(Kind::Spread { .. }))
                }) {
                let r = self.temp()?;
                self.op(Op::NewObject, &[r])?;
                Some(r)
            } else {
                None
            };
            let from = Input::Object { src, excluded };
            for &node in nodes {
                self.add(W::PatternItem { node, from, init })?;
            }
        } else {
            let (it, next, done) = (self.temp()?, self.temp()?, self.temp()?);
            self.op(Op::IterStart, &[it, next, src])?;
            self.op(Op::LoadFalse, &[done])?;
            let mut close = None;
            if !nodes.is_empty() {
                let (start, end, target, normal) =
                    (self.label()?, self.label()?, self.label()?, self.label()?);
                let ex = self.temp()?;
                // A yield in a default, key or reference can resume with
                // return. Close from outside this pattern's throw handler.
                if self
                    .an
                    .funcs
                    .get(self.func as usize)
                    .ok_or(CompileError::Internal)?
                    .kind
                    .generator()
                {
                    let fin = len32(&self.fin_return)?;
                    push(&mut self.fin_return, false)?;
                    let kind = self.temp()?;
                    let entry = self.label()?;
                    self.add(W::PushCtl(Ctl {
                        kind: CtlKind::Finally {
                            kind,
                            val: ex,
                            entry,
                            fin,
                        },
                        labels: (0, 0),
                    }))?;
                    close = Some((kind, ex, entry, fin));
                }
                self.add(W::Bind(start))?;
                let from = Input::Iterator { it, next, done };
                for &node in nodes {
                    self.add(W::PatternItem { node, from, init })?;
                }
                if close.is_some() {
                    self.add(W::PopCtl)?;
                }
                self.add(W::Bind(end))?;
                self.add_op(Op::Jump, &[normal])?;
                self.add(W::Handler {
                    start,
                    end,
                    target,
                    scope: self.state,
                })?;
                self.add(W::Bind(target))?;
                self.add_op(Op::Catch, &[ex])?;
                self.add_op(Op::IterCloseThrow, &[it, done])?;
                self.add_op(Op::Throw, &[ex])?;
                self.add(W::Bind(normal))?;
            }
            if let Some((kind, _, entry, _)) = close {
                self.add_op(Op::LoadInt, &[kind, FIN_NORMAL])?;
                self.add(W::Bind(entry))?;
            }
            self.add_op(Op::IterClose, &[it, done])?;
            if let Some((kind, val, _, fin)) = close {
                self.add(W::FinallyDispatch { kind, val, fin })?;
            }
        }
        self.add(W::FreeTo(base))
    }

    pub(super) fn pattern_item(&mut self, node: NodeId, from: Input, init: bool) -> R<()> {
        let base = self.next_reg;
        let (target, default, rest) = match kind(self.ast, node)? {
            Kind::Hole => {
                let Input::Iterator { it, next, done } = from else {
                    return Err(CompileError::Internal);
                };
                return self.add_op(Op::IterSkip, &[it, next, done]);
            }
            Kind::Property {
                key: k,
                computed,
                value,
                ..
            } => {
                let Input::Object { src, excluded } = from else {
                    return Err(CompileError::Internal);
                };
                let key = self.temp()?;
                if computed {
                    self.add(W::Expr(k, key))?;
                    self.add_op(Op::ToKey, &[key, key])?;
                } else {
                    let c = match kind(self.ast, k)? {
                        Kind::Name(a) => Const::Atom(a.0),
                        Kind::Number(n) => Const::NumKey(n),
                        Kind::String(s) => Const::Text(s),
                        Kind::BigInt { .. } => {
                            return Err(CompileError::Unsupported(UNSUPPORTED_BIGINT))
                        }
                        _ => return Err(CompileError::Internal),
                    };
                    let c = self.constant(c)?;
                    self.add_op(Op::LoadConst, &[key, c])?;
                }
                if let Some(set) = excluded {
                    self.add_op(Op::DefineElem, &[set, key, key])?;
                }
                self.add(W::PatternItem {
                    node: value,
                    from: Input::Property { src, key },
                    init,
                })?;
                return self.add(W::FreeTo(base));
            }
            Kind::Assign { target, value, .. } => (target, Some(value), false),
            Kind::Spread { argument, .. } => (argument, None, true),
            _ => (node, None, false),
        };
        let v = self.temp()?;
        let t = bare(self.ast, target)?;
        let store = if let Some((o, k, _, set)) = self.special_member(t, None)? {
            Self::op3(set, &[o, k, v])
        } else {
            match kind(self.ast, t)? {
                Kind::Identifier(atom) => {
                    if let Some(d) = default.filter(|_| t == target) {
                        self.hint(d, 0, NameSrc::Atom(atom.0))?;
                    }
                    self.prepare_store(self.node_ref(t)?, atom.0, v, init)?
                }
                Kind::Pattern { .. } => W::Pattern {
                    target: t,
                    src: v,
                    init,
                },
                Kind::Member {
                    object, property, ..
                } => {
                    let o = self.temp()?;
                    self.add(W::Expr(object, o))?;
                    let name = self.atom(property.0)?;
                    Self::op3(Op::SetProp, &[o, name, v])
                }
                Kind::Index { object, index, .. } => {
                    let (o, k) = (self.temp()?, self.temp()?);
                    self.add(W::Expr(object, o))?;
                    self.add(W::Expr(index, k))?;
                    Self::op3(Op::SetElem, &[o, k, v])
                }
                _ => return Err(CompileError::Internal),
            }
        };
        match from {
            Input::Iterator { it, next, done } if rest => {
                self.add_op(Op::NewArray, &[v])?;
                let tmp = self.temp()?;
                self.gather(v, it, next, done, tmp)?;
            }
            Input::Iterator { it, next, done } => {
                self.add_op(Op::IterStep, &[v, it, next, done])?
            }
            Input::Property { src, key } => self.add_op(Op::GetElem, &[v, src, key])?,
            Input::Object { src, excluded } if rest => {
                self.add_op(Op::NewObject, &[v])?;
                if let Some(set) = excluded {
                    self.add_op(Op::RestProps, &[v, src, set])?;
                } else {
                    self.add_op(Op::CopyProps, &[v, src])?;
                }
            }
            _ => return Err(CompileError::Internal),
        }
        if let Some(value) = default {
            let after = self.label()?;
            self.add_op(Op::JumpIfDefined, &[v, after])?;
            self.add(W::Expr(value, v))?;
            self.add(W::Bind(after))?;
        }
        self.add(store)?;
        self.add(W::FreeTo(base))
    }
}
