//! Module items (ECMA-262 §16.2). Static declarations contribute
//! entries to the module record, not executable loads or stores.
use super::*;
use crate::ast::{Export, ExportBinding as Binding, Import, Module};

impl Parser<'_, '_> {
    pub(super) fn mark_meta(&mut self) -> R<()> {
        let a = self.special_atom("*import.meta*")?;
        self.linkage()?.meta = Some(a);
        Ok(())
    }
    fn linkage(&mut self) -> R<&mut Module> {
        let err = self.internal();
        self.ast.module.as_mut().ok_or(err)
    }

    fn special_atom(&mut self, text: &str) -> R<Atom> {
        let start = self.ast.units.len();
        for unit in text.encode_utf16() {
            self.ast.units.try_push(unit)?;
        }
        self.intern_cooked(start, Word::find(text.as_bytes()))
    }

    fn quoted_atom(&mut self, t: &Token) -> R<Atom> {
        let TokenKind::Str { len, .. } = t.kind else {
            return Err(self.unexpected(t));
        };
        let start = self.ast.units.len();
        self.cook(t, len, false)?;
        self.bump();
        self.intern_cooked(start, None)
    }

    fn export_name(&mut self, t: &Token) -> R<Atom> {
        if matches!(t.kind, TokenKind::Str { .. }) {
            let atom = self.quoted_atom(t)?;
            if char::decode_utf16(self.ast.atom(atom).iter().copied()).any(|v| v.is_err()) {
                return Self::fail(K::Unexpected, t.span);
            }
            Ok(atom)
        } else {
            let atom = self.intern(t)?;
            self.bump();
            Ok(atom)
        }
    }

    fn keyword(&mut self, word: Word) -> R<()> {
        let t = self.peek(DIV)?;
        if !is_word(&t, word) {
            return Err(self.unexpected(&t));
        }
        self.bump();
        Ok(())
    }

    fn request(&mut self, from: bool) -> R<Atom> {
        if from {
            self.keyword(Word::From)?;
        }
        let t = self.peek(DIV)?;
        let request = self.quoted_atom(&t)?;
        let next = self.peek(DIV)?;
        if is_word(&next, Word::With) && !next.newline_before {
            return Err(Self::not_supported(Feature::ImportAttributes, next.span));
        }
        self.linkage()?.requests.try_push(request)?;
        Ok(request)
    }

    pub(super) fn import_item(&mut self, t: Token) -> R<Step> {
        let mark = self.mark().ok_or_else(|| self.internal())?;
        self.bump();
        let next = self.peek(DIV)?;
        if is_punct(&next, Punct::LParen) || is_punct(&next, Punct::Dot) {
            self.rewind(mark);
            return Ok(Step::Start(Want::Stmt(Place::Item)));
        }
        if matches!(next.kind, TokenKind::Str { .. }) {
            self.request(false)?;
        } else {
            self.s.imports.clear();
            let mut tail = true;
            if matches!(next.kind, TokenKind::Name { .. }) {
                let local = self.binding(&next)?;
                let default = self.special_atom("default")?;
                self.s.imports.try_push((Some(default), local, next.span))?;
                tail = is_punct(&self.peek(DIV)?, Punct::Comma);
                if tail {
                    self.bump();
                }
            }
            if tail && is_punct(&self.peek(DIV)?, Punct::Star) {
                self.bump();
                self.keyword(Word::As)?;
                let n = self.peek(DIV)?;
                let local = self.binding(&n)?;
                self.s.imports.try_push((None, local, n.span))?;
            } else if tail {
                self.expect(Punct::LBrace, DIV)?;
                loop {
                    let n = self.peek(DIV)?;
                    if is_punct(&n, Punct::RBrace) {
                        break;
                    }
                    let name = self.export_name(&n)?;
                    let (local, span) = if is_word(&self.peek(DIV)?, Word::As) {
                        self.bump();
                        let alias = self.peek(DIV)?;
                        (self.binding(&alias)?, alias.span)
                    } else {
                        self.check_identifier(&n, true)?;
                        (name, n.span)
                    };
                    self.s.imports.try_push((Some(name), local, span))?;
                    if !is_punct(&self.peek(DIV)?, Punct::Comma) {
                        break;
                    }
                    self.bump();
                }
                self.expect(Punct::RBrace, DIV)?;
            }
            let request = self.request(true)?;
            for i in 0..self.s.imports.len() {
                let (name, local, span) = *self.s.imports.get(i).ok_or_else(|| self.internal())?;
                self.declare_lexical(local, LexKind::Const, span)?;
                self.linkage()?.imports.try_push(Import {
                    request,
                    name,
                    local,
                })?;
            }
        }
        self.semicolon()?;
        self.done(Kind::Empty, t.span.start)
    }

    fn add_export(&mut self, name: Option<Atom>, binding: Binding, span: Span) -> R<()> {
        if let Some(atom) = name {
            let Some(info) = self.s.info.get_mut(atom.0 as usize) else {
                return Err(self.internal());
            };
            if info.exported {
                return Self::fail(K::Redeclaration, span);
            }
            info.exported = true;
        }
        self.linkage()?.exports.try_push(Export {
            name,
            binding,
            span,
        })?;
        Ok(())
    }

    pub(super) fn check_exports(&self) -> R<()> {
        let m = self.ast.module().ok_or_else(|| self.internal())?;
        for e in m.exports() {
            if let Binding::Local(atom) = e.binding {
                let i = self.info(atom).ok_or_else(|| self.internal())?;
                if i.lex == 0 && i.var_fn == 0 {
                    return Self::fail(K::Unexpected, e.span);
                }
            }
        }
        Ok(())
    }

    fn export_list(&mut self) -> R<()> {
        self.bump();
        self.s.exports.clear();
        loop {
            let t = self.peek(DIV)?;
            if is_punct(&t, Punct::RBrace) {
                break;
            }
            let local = self.export_name(&t)?;
            let name = if is_word(&self.peek(DIV)?, Word::As) {
                self.bump();
                let alias = self.peek(DIV)?;
                self.export_name(&alias)?
            } else {
                local
            };
            self.s.exports.try_push((t, local, name))?;
            if !is_punct(&self.peek(DIV)?, Punct::Comma) {
                break;
            }
            self.bump();
        }
        self.expect(Punct::RBrace, DIV)?;
        let from = if is_word(&self.peek(DIV)?, Word::From) {
            Some(self.request(true)?)
        } else {
            None
        };
        for i in 0..self.s.exports.len() {
            let (t, local, name) = *self.s.exports.get(i).ok_or_else(|| self.internal())?;
            let binding = if let Some(request) = from {
                Binding::Indirect {
                    request,
                    name: local,
                }
            } else {
                self.check_identifier(&t, false)?;
                Binding::Local(local)
            };
            self.add_export(Some(name), binding, t.span)?;
        }
        Ok(())
    }

    pub(super) fn export_item(&mut self, t: Token) -> R<Step> {
        self.bump();
        let span = t.span;
        let first = self.peek(REGEXP)?;
        if is_punct(&first, Punct::Star) {
            self.bump();
            if is_word(&self.peek(DIV)?, Word::As) {
                self.bump();
                let alias = self.peek(DIV)?;
                let name = self.export_name(&alias)?;
                let request = self.request(true)?;
                self.add_export(Some(name), Binding::Namespace(request), span)?;
            } else {
                let request = self.request(true)?;
                self.add_export(None, Binding::Star(request), span)?;
            }
        } else if is_punct(&first, Punct::LBrace) {
            self.export_list()?;
        } else {
            let default = is_word(&first, Word::Default);
            if default {
                self.bump();
            }
            let n = self.peek(REGEXP)?;
            let mut is_async = false;
            if is_word(&n, Word::Async) {
                let mark = self.mark().ok_or_else(|| self.internal())?;
                self.bump();
                let f = self.peek(DIV)?;
                is_async = !f.newline_before && is_word(&f, Word::Function);
                if !is_async || !default {
                    self.rewind(mark);
                }
            }
            if is_async || is_word(&n, Word::Function) || is_word(&n, Word::Class) {
                self.push_frame(Frame::ExportDeclaration { default, span })?;
                if default {
                    if is_word(&n, Word::Class) {
                        return self.class_start(n, false);
                    }
                    self.bump();
                    return self.function_expression(n.span.start, is_async);
                }
            } else if default {
                self.push_frame(Frame::DefaultExpression { span })?;
                return Ok(Step::Start(Want::Assign { no_in: false }));
            } else if [Word::Var, Word::Let, Word::Const]
                .iter()
                .any(|&w| is_word(&n, w))
            {
                self.push_frame(Frame::ExportDeclaration { default, span })?;
            } else {
                return Err(self.unexpected(&n));
            }
            return Ok(Step::Start(Want::Stmt(Place::Item)));
        }
        self.semicolon()?;
        self.done(Kind::Empty, span.start)
    }

    fn export_identifier(&mut self, id: NodeId) -> R<()> {
        let Some(Kind::Identifier(a)) = self.kind(id) else {
            return Err(self.internal());
        };
        self.add_export(Some(a), Binding::Local(a), self.span_of(id))
    }

    fn default_binding(&mut self, name: Option<Atom>, span: Span) -> R<Atom> {
        let local = match name {
            Some(name) => name,
            // Unnameable as a binding. Also supplies the inferred name.
            None => self.special_atom("default")?,
        };
        self.declare_lexical(local, LexKind::Let, span)?;
        let default = self.special_atom("default")?;
        self.add_export(Some(default), Binding::Local(local), span)?;
        Ok(local)
    }

    pub(super) fn default_expression(&mut self, expr: NodeId, span: Span) -> R<Step> {
        self.semicolon()?;
        let local = self.default_binding(None, span)?;
        let name = self.node(Kind::Identifier(local), span)?;
        let item = self.node_from(
            Kind::Declarator {
                name,
                init: Some(expr),
            },
            span.start,
        )?;
        let declarators = self.list_of_one(item)?;
        self.done(
            Kind::Declaration {
                kind: DeclKind::Const,
                declarators,
            },
            span.start,
        )
    }

    pub(super) fn export_declaration(&mut self, id: NodeId, default: bool, span: Span) -> R<Step> {
        match self.kind(id) {
            Some(Kind::Declaration { declarators, .. }) => {
                for i in 0..declarators.len {
                    let d = self.list_item(declarators, i)?;
                    let Some(Kind::Declarator { name, .. }) = self.kind(d) else {
                        return Err(self.internal());
                    };
                    if let Some(Kind::Pattern { names, .. }) = self.kind(name) {
                        for j in 0..names.len {
                            self.export_identifier(self.list_item(names, j)?)?;
                        }
                    } else {
                        self.export_identifier(name)?;
                    }
                }
            }
            Some(Kind::Function(Function { name, .. }) | Kind::Class { name, .. }) => {
                if default {
                    let local = self.default_binding(name, span)?;
                    let Some(n) = self.ast.nodes.get_mut(id.0 as usize) else {
                        return Err(self.internal());
                    };
                    match &mut n.kind {
                        Kind::Function(f) => {
                            f.kind = FunctionKind::Declaration;
                            f.name = Some(local);
                        }
                        Kind::Class {
                            declaration, name, ..
                        } => {
                            *declaration = true;
                            *name = Some(local);
                        }
                        _ => return Err(self.internal()),
                    }
                } else {
                    let name = name.ok_or_else(|| self.internal())?;
                    self.add_export(Some(name), Binding::Local(name), span)?;
                }
            }
            _ => return Self::fail(K::Unexpected, span),
        }
        Ok(Step::Return(Ret::Node(id)))
    }
}
