//! Class declarations and expressions (§15.7). Heritage, computed
//! names, initializers and bodies resume through the parser's stack.
use super::*;

#[derive(Clone, Copy, Debug)]
pub(crate) struct State {
    start: u32,
    name: Option<Atom>,
    declaration: bool,
    outer_strict: bool,
    parent: Option<NodeId>,
    constructor: Option<NodeId>,
    base: u32,
    event: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Element {
    start: u32,
    static_: bool,
    computed: bool,
    kind: FunctionKind,
    unsupported: Option<Feature>,
    generator: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Continuation {
    Heritage(State),
    Key(State, Element),
    Value(State, Element, NodeId),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum PrivateEvent {
    Enter(NodeId),
    Leave,
    Use(Atom, Span),
    Outer(Atom),
}

impl Scratch {
    /// The syntax pass has finished. Direct eval still has to match
    /// unresolved private references against the caller's environments.
    pub(crate) fn take_required_private(&mut self) -> Option<Atom> {
        while let Some(event) = self.private.pop() {
            if let PrivateEvent::Outer(a) = event {
                return Some(a);
            }
        }
        None
    }
}

impl Parser<'_, '_> {
    pub(super) fn class_start(&mut self, t: Token, declaration: bool) -> R<Step> {
        self.bump();
        let outer_strict = self.strict();
        self.class_strict(true)?;
        let next = self.peek(DIV)?;
        let name =
            if declaration || (!is_word(&next, Word::Extends) && !is_punct(&next, Punct::LBrace)) {
                if !matches!(next.kind, TokenKind::Name { .. }) {
                    return Err(self.unexpected(&next));
                }
                let a = self.binding(&next)?;
                if declaration {
                    self.declare_lexical(a, LexKind::Let, next.span)?;
                }
                Some(a)
            } else {
                None
            };
        let state = State {
            start: t.span.start,
            name,
            declaration,
            outer_strict,
            parent: None,
            constructor: None,
            base: self.stack_len()?,
            event: 0,
        };
        if is_word(&self.peek(DIV)?, Word::Extends) {
            self.bump();
            self.push_frame(Frame::Class(Continuation::Heritage(state)))?;
            self.start_lhs()
        } else {
            self.class_body(state)
        }
    }

    fn class_strict(&mut self, strict: bool) -> R<()> {
        let Some(f) = self.s.fns.last_mut() else {
            return Err(self.internal());
        };
        f.strict = strict;
        self.set_strict(strict);
        Ok(())
    }

    fn class_body(&mut self, mut state: State) -> R<Step> {
        self.expect(Punct::LBrace, DIV)?;
        state.event = self.s.private.len();
        self.s.private.try_push(PrivateEvent::Enter(NodeId(0)))?;
        self.class_next(state)
    }

    pub(super) fn resume_class(&mut self, c: Continuation, value: NodeId) -> R<Step> {
        match c {
            Continuation::Heritage(mut s) => {
                if matches!(self.kind(value), Some(Kind::Update { .. })) {
                    return Self::fail(K::Unexpected, self.span_of(value));
                }
                s.parent = Some(value);
                self.class_body(s)
            }
            Continuation::Key(s, e) => {
                self.expect(Punct::RBracket, DIV)?;
                if let Some(step) = self.class_key(s, e, value)? {
                    Ok(step)
                } else {
                    self.class_next(s)
                }
            }
            Continuation::Value(mut s, e, key) => {
                let function = if e.kind == FunctionKind::Field {
                    self.leave_function()?;
                    let body = self.list_of_one(value)?;
                    let node = self.class_function(e.start, e.kind, body)?;
                    self.semicolon()?;
                    node
                } else {
                    value
                };
                if matches!(e.kind, FunctionKind::Constructor | FunctionKind::Derived) {
                    s.constructor = Some(function);
                } else {
                    self.class_push(e, key, function)?;
                }
                self.class_next(s)
            }
        }
    }

    fn class_function(&mut self, start: u32, kind: FunctionKind, body: List) -> R<NodeId> {
        self.node_from(
            Kind::Function(Function {
                kind,
                name: None,
                params: List::default(),
                body,
                strict: true,
                generator: false,
            }),
            start,
        )
    }

    fn class_push(&mut self, e: Element, key: NodeId, value: NodeId) -> R<()> {
        let node = self.node_from(
            Kind::ClassElement {
                key,
                value,
                computed: e.computed,
                static_: e.static_,
            },
            e.start,
        )?;
        self.s.stack.try_push(node)?;
        Ok(())
    }

    fn class_end(&mut self, s: State) -> R<Step> {
        self.bump();
        let elements = self.finish_list(s.base)?;
        let constructor = if let Some(c) = s.constructor {
            let span = Span {
                start: s.start,
                end: self.prev_end,
            };
            let Some(n) = self.ast.nodes.get_mut(c.0 as usize) else {
                return Err(self.internal());
            };
            n.span = span;
            c
        } else {
            let k = if s.parent.is_some() {
                FunctionKind::DefaultDerived
            } else {
                FunctionKind::Constructor
            };
            self.class_function(s.start, k, List::default())?
        };
        let body = self.node_from(
            Kind::ClassBody {
                constructor,
                elements,
                private: List::default(),
            },
            s.start,
        )?;
        let Some(slot) = self.s.private.get_mut(s.event) else {
            return Err(self.internal());
        };
        *slot = PrivateEvent::Enter(body);
        self.s.private.try_push(PrivateEvent::Leave)?;
        self.class_strict(s.outer_strict)?;
        self.done(
            Kind::Class {
                declaration: s.declaration,
                name: s.name,
                parent: s.parent,
                body,
            },
            s.start,
        )
    }

    fn class_next(&mut self, s: State) -> R<Step> {
        loop {
            let mut t = self.peek(DIV)?;
            if is_punct(&t, Punct::Semicolon) {
                self.bump();
                continue;
            }
            if is_punct(&t, Punct::RBrace) {
                return self.class_end(s);
            }
            let mut e = Element {
                start: t.span.start,
                static_: false,
                computed: false,
                kind: FunctionKind::Method,
                unsupported: None,
                generator: false,
            };
            let mut taken = false;
            if is_word(&t, Word::Static) {
                self.bump();
                let next = self.peek(DIV)?;
                if is_punct(&next, Punct::LBrace) {
                    self.bump();
                    e.kind = FunctionKind::StaticBlock;
                    e.static_ = true;
                    let key = self.node(Kind::Hole, t.span)?;
                    self.push_frame(Frame::Class(Continuation::Value(s, e, key)))?;
                    self.enter_function(Some(e.kind), None)?;
                    self.push_frame(Frame::FnBody {
                        start: e.start,
                        kind: e.kind,
                        name: None,
                        params: List::default(),
                    })?;
                    return Ok(Step::Start(Want::List(ListKind::Block)));
                }
                if starts_key(next) {
                    t = next;
                    e.static_ = true;
                    e.start = t.span.start;
                } else {
                    taken = true;
                }
            }
            if is_word(&t, Word::Get) || is_word(&t, Word::Set) || is_word(&t, Word::Async) {
                self.bump();
                let next = self.peek(DIV)?;
                let async_ = is_word(&t, Word::Async);
                let star = is_punct(&next, Punct::Star);
                if starts_key(next) && !(next.newline_before && (async_ || star)) {
                    if async_ {
                        e.unsupported = Some(Feature::Async);
                    } else if star {
                        return Err(self.unexpected(&next));
                    } else {
                        e.kind = if is_word(&t, Word::Get) {
                            FunctionKind::Getter
                        } else {
                            FunctionKind::Setter
                        };
                    }
                    t = next;
                } else {
                    taken = true;
                }
            }
            if is_punct(&t, Punct::Star) {
                self.bump();
                e.generator = true;
                t = self.peek(DIV)?;
            }
            let key = match t.kind {
                TokenKind::PrivateName { .. } => self.private_name(t, false)?,
                TokenKind::Punct(Punct::LBracket) => {
                    self.bump();
                    e.computed = true;
                    self.push_frame(Frame::Class(Continuation::Key(s, e)))?;
                    return Ok(Step::Start(Want::Assign { no_in: false }));
                }
                _ => {
                    let k = match t.kind {
                        TokenKind::Name { .. } => Kind::Name(self.intern(&t)?),
                        TokenKind::Str { len, .. } => Kind::String(self.cook(&t, len, false)?),
                        TokenKind::Number { value, .. } => Kind::Number(value),
                        TokenKind::BigInt { radix } => Kind::BigInt { radix },
                        _ => return Err(self.unexpected(&t)),
                    };
                    if !taken {
                        self.bump();
                    }
                    self.node(k, t.span)?
                }
            };
            if let Some(step) = self.class_key(s, e, key)? {
                return Ok(step);
            }
        }
    }

    fn class_key(&mut self, s: State, mut e: Element, key: NodeId) -> R<Option<Step>> {
        let named = |name: &str| {
            !e.computed
                && match self.kind(key) {
                    Some(Kind::Name(a)) => self.atom_is(a, name),
                    Some(Kind::String(t)) => {
                        self.ast.text(t).iter().copied().eq(name.encode_utf16())
                    }
                    _ => false,
                }
        };
        let constructor = named("constructor");
        if e.static_ && named("prototype") {
            return Self::fail(K::Unexpected, self.span_of(key));
        }
        let next = self.peek(DIV)?;
        if let Some(feature) = e.unsupported {
            if constructor && !e.static_ || !is_punct(&next, Punct::LParen) {
                return Self::fail(K::Unexpected, self.span_of(key));
            }
            return Err(Self::not_supported(feature, self.span_of(key)));
        }
        if is_punct(&next, Punct::LParen) {
            if constructor && !e.static_ {
                if e.generator || e.kind != FunctionKind::Method || s.constructor.is_some() {
                    return Self::fail(K::Unexpected, self.span_of(key));
                }
                e.kind = if s.parent.is_some() {
                    FunctionKind::Derived
                } else {
                    FunctionKind::Constructor
                };
            }
            self.push_frame(Frame::Class(Continuation::Value(s, e, key)))?;
            return self
                .function_rest(e.kind, e.start, None, e.generator)
                .map(Some);
        }
        if e.generator || constructor || e.kind != FunctionKind::Method {
            return Self::fail(K::Unexpected, self.span_of(key));
        }
        e.kind = FunctionKind::Field;
        if is_punct(&next, Punct::Eq) {
            self.bump();
            self.push_frame(Frame::Class(Continuation::Value(s, e, key)))?;
            self.enter_function(Some(e.kind), None)?;
            return Ok(Some(Step::Start(Want::Assign { no_in: false })));
        }
        let f = self.class_function(e.start, e.kind, List::default())?;
        self.semicolon()?;
        self.class_push(e, key, f)?;
        Ok(None)
    }

    pub(super) fn super_expr(&mut self, t: Token) -> R<Step> {
        self.bump();
        let next = self.peek(DIV)?;
        let ok = self.fn_ctx().is_some_and(|c| match next.kind {
            TokenKind::Punct(Punct::LParen) => c.derived,
            TokenKind::Punct(Punct::Dot | Punct::LBracket) => c.method,
            _ => false,
        });
        if !ok {
            return Self::fail(K::Unexpected, t.span);
        }
        self.done(Kind::Super, t.span.start)
    }

    pub(super) fn private_name(&mut self, t: Token, used: bool) -> R<NodeId> {
        let TokenKind::PrivateName { len, .. } = t.kind else {
            return Err(self.internal());
        };
        let start = self.ast.units.len();
        self.ast.units.try_push(u16::from(b'#'))?;
        self.cook(&t, len, false)?;
        let a = self.intern_cooked(start, None)?;
        if self.atom_is(a, "#constructor") {
            return Self::fail(K::Unexpected, t.span);
        }
        if used {
            self.s.private.try_push(PrivateEvent::Use(a, t.span))?;
        }
        self.bump();
        self.node(Kind::Private(a), t.span)
    }

    pub(super) fn private_in(&mut self, t: Token) -> R<Step> {
        let Some(Frame::Binary {
            no_in: false,
            ops_base,
            ..
        }) = self.s.frames.last()
        else {
            return Err(self.unexpected(&t));
        };
        if self.s.ops.len() > *ops_base as usize
            && self
                .s
                .ops
                .last()
                .is_some_and(|op| op.op.precedence() >= BinaryOp::In.precedence())
        {
            return Err(self.unexpected(&t));
        }
        let n = self.private_name(t, true)?;
        if !is_word(&self.peek(DIV)?, Word::In) {
            return Err(self.unexpected(&t));
        }
        Ok(Step::Return(Ret::Node(n)))
    }

    // Resolve private references after the last declaration in each
    // body is known. Reuse the lexical scope stack with disjoint atoms.
    pub(super) fn check_private(&mut self) -> R<()> {
        for i in 0..self.s.private.len() {
            match self
                .s
                .private
                .get(i)
                .copied()
                .ok_or_else(|| self.internal())?
            {
                PrivateEvent::Use(a, span) => {
                    if !self.info(a).is_some_and(|info| info.lex != 0) {
                        if !self.eval.direct {
                            return Self::fail(K::Unexpected, span);
                        }
                        let Some(info) = self.s.info.get_mut(a.0 as usize) else {
                            return Err(self.internal());
                        };
                        if info.eval_private {
                            continue;
                        }
                        info.eval_private = true;
                        let Some(event) = self.s.private.get_mut(i) else {
                            return Err(self.internal());
                        };
                        *event = PrivateEvent::Outer(a);
                    }
                }
                PrivateEvent::Outer(_) => return Err(self.internal()),
                PrivateEvent::Leave => self.close_scope()?,
                PrivateEvent::Enter(body) => {
                    let Some(Kind::ClassBody { elements: list, .. }) = self.kind(body) else {
                        return Err(self.internal());
                    };
                    let base = self.stack_len()?;
                    self.open_scope()?;
                    for j in 0..list.len {
                        let Some(Kind::ClassElement {
                            key,
                            value,
                            static_,
                            ..
                        }) = self.kind(self.list_item(list, j)?)
                        else {
                            return Err(self.internal());
                        };
                        let Some(Kind::Private(a)) = self.kind(key) else {
                            continue;
                        };
                        let Some(Kind::Function(f)) = self.kind(value) else {
                            return Err(self.internal());
                        };
                        let span = self.span_of(key);
                        let k = match f.kind {
                            FunctionKind::Getter => LexKind::PrivateGetter(static_),
                            FunctionKind::Setter => LexKind::PrivateSetter(static_),
                            _ => LexKind::Private,
                        };
                        let depth = self.s.scopes.len();
                        let Some(info) = self.s.info.get_mut(a.0 as usize) else {
                            return Err(self.internal());
                        };
                        if info.lex as usize == depth {
                            use LexKind::*;
                            if !matches!(
                                (info.lex_kind, k),
                                (PrivateGetter(x), PrivateSetter(y)) | (PrivateSetter(x), PrivateGetter(y)) if x == y
                            ) {
                                return Self::fail(K::Redeclaration, span);
                            }
                            info.lex_kind = Private;
                        } else {
                            self.declare_lexical(a, k, span)?;
                            self.s.stack.try_push(key)?;
                        }
                    }
                    let names = self.finish_list(base)?;
                    let Some(Node {
                        kind: Kind::ClassBody { private, .. },
                        ..
                    }) = self.ast.nodes.get_mut(body.0 as usize)
                    else {
                        return Err(self.internal());
                    };
                    *private = names;
                }
            }
        }
        Ok(())
    }
}

fn starts_key(t: Token) -> bool {
    matches!(
        t.kind,
        TokenKind::Name { .. }
            | TokenKind::PrivateName { .. }
            | TokenKind::Str { .. }
            | TokenKind::Number { .. }
            | TokenKind::BigInt { .. }
            | TokenKind::Punct(Punct::LBracket | Punct::Star)
    )
}
