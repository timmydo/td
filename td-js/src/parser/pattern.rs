//! Reinterpret the cover grammar as a binding or assignment pattern.
//! A nested assignment might already have checked part of the tree.
//! Visit that part again only to turn an assignment into a binding.

use super::{AssignOp, DeclKind, Kind, LexKind, List, NodeId, Parser, PropertyKind, Word, K, R};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Site {
    Parameter,
    Declaration(DeclKind),
    Catch,
    Assignment,
}

impl Parser<'_, '_> {
    pub(super) fn pattern(&mut self, root: NodeId, site: Site) -> R<()> {
        let base = self.s.stack.len();
        let first = self.ast.lists.len();
        let mut expressions = false;
        self.s.stack.try_push(root)?;
        while self.s.stack.len() > base {
            let Some(node) = self.s.stack.pop() else {
                return Err(self.internal());
            };
            let span = self.span_of(node);
            let (object, items) = match self.kind(node) {
                Some(Kind::Pattern { .. }) if site == Site::Assignment => continue,
                Some(Kind::Pattern { object, items, .. }) => (object, items),
                Some(Kind::Array(items)) => (false, items),
                Some(Kind::Object(items)) => (true, items),
                _ if site == Site::Assignment => {
                    self.simple_target(node)?;
                    continue;
                }
                Some(Kind::Identifier(atom)) => {
                    if self.strict() {
                        self.check_strict_binding(atom, span)?;
                    }
                    match site {
                        Site::Parameter => self.declare_param(atom, span)?,
                        Site::Declaration(DeclKind::Var) => self.declare_var(atom, span)?,
                        Site::Declaration(kind) => {
                            if self.word(atom) == Some(Word::Let) {
                                return Self::fail(K::LetBinding, span);
                            }
                            self.declare_lexical(
                                atom,
                                if kind == DeclKind::Let {
                                    LexKind::Let
                                } else {
                                    LexKind::Const
                                },
                                span,
                            )?;
                        }
                        Site::Catch => self.declare_lexical(atom, LexKind::Let, span)?,
                        Site::Assignment => return Err(self.internal()),
                    }
                    if node != root {
                        self.ast.lists.try_push(node)?;
                    }
                    continue;
                }
                _ => {
                    return Self::fail(
                        if site == Site::Parameter && node == root {
                            K::InvalidArrowParameters
                        } else {
                            K::InvalidAssignmentTarget
                        },
                        span,
                    )
                }
            };
            let Some(slot) = self.ast.nodes.get_mut(node.0 as usize) else {
                return Err(self.internal());
            };
            slot.kind = Kind::Pattern {
                object,
                items,
                names: List::default(),
                expressions: false,
            };
            for i in (0..items.len).rev() {
                let item = self.list_item(items, i)?;
                let value = match self.kind(item) {
                    Some(Kind::Hole) if !object => continue,
                    Some(Kind::Spread { argument, comma }) => {
                        if comma
                            || i + 1 != items.len
                            || matches!(self.kind(argument), Some(Kind::Assign { .. }))
                            || object
                                && matches!(
                                    self.kind(argument),
                                    Some(Kind::Array(_) | Kind::Object(_) | Kind::Pattern { .. })
                                )
                        {
                            return Self::fail(K::InvalidAssignmentTarget, self.span_of(item));
                        }
                        self.s.stack.try_push(argument)?;
                        continue;
                    }
                    Some(Kind::Property {
                        kind: PropertyKind::Init | PropertyKind::Shorthand,
                        value,
                        computed,
                        ..
                    }) if object => {
                        expressions |= computed;
                        value
                    }
                    _ if object => {
                        return Self::fail(K::InvalidAssignmentTarget, self.span_of(item))
                    }
                    _ => item,
                };
                let target = if let Some(Kind::Assign {
                    op: AssignOp::Assign,
                    target,
                    ..
                }) = self.kind(value)
                {
                    expressions = true;
                    target
                } else {
                    value
                };
                self.s.stack.try_push(target)?;
            }
        }
        let names = List {
            start: u32::try_from(first).map_err(|_| self.too_large())?,
            len: u32::try_from(self.ast.lists.len().saturating_sub(first))
                .map_err(|_| self.too_large())?,
        };
        if let Some(Kind::Pattern {
            names: bound,
            expressions: contains,
            ..
        }) = self.ast.nodes.get_mut(root.0 as usize).map(|n| &mut n.kind)
        {
            *bound = names;
            *contains = expressions;
        }
        Ok(())
    }
}
