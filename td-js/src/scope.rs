//! Names, scopes, labels and function contexts: what the early errors
//! about declarations, labels and strict code read (§8.2, §14.2.1,
//! §14.13.1, §15.2.1).
//!
//! Every check is constant time. Each atom carries its innermost open
//! lexical declaration, its innermost open one by `let`, `const` or a
//! block function, its last `var` declaration in a function still
//! open, and its innermost open label; a scope, function or label
//! leaving restores what it overwrote from an undo log. A `var` conflicts
//! with an open lexical declaration of its function; a lexical
//! declaration conflicts with a `var` of its function made since its
//! scope opened, which a clock stamping scopes and `var`s tells.

use crate::ast::{Atom, FunctionKind, Text};
use crate::parser::Parser;
use crate::syntax_error::{Feature, ParseError, ParseErrorKind as K};
use crate::token::{Span, Word, WordClass, MAX_SOURCE};

// The clock, and the scope, atom and label indices plus one, grow by at
// most about one per source byte, so their saturating steps never
// saturate while the source bound stays this far below u32's.
const _: () = assert!(MAX_SOURCE <= u32::MAX as usize / 4);

#[derive(Clone, Copy, Debug)]
pub(crate) struct AtomInfo {
    pub hash: u64,
    pub word: Option<Word>,
    /// An unresolved private use already queued for direct eval.
    pub eval_private: bool,
    pub exported: bool,
    /// The innermost open scope declaring the atom lexically, plus one.
    pub lex: u32,
    pub lex_kind: LexKind,
    /// The innermost open scope declaring the atom by `let`, `const` or a
    /// block function, plus one: what a `var` of its function conflicts
    /// with, though a catch parameter inside shadows it.
    pub decl: u32,
    /// The function of the atom's last `var` among open functions, plus
    /// one, and the clock at that `var`.
    pub var_fn: u32,
    pub var_stamp: u32,
    /// The innermost open label naming the atom, plus one.
    pub label: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LexKind {
    Let,
    Const,
    /// A function declaration in a block.
    Function,
    Param,
    CatchParam,
    PrivateGetter(bool),
    PrivateSetter(bool),
    Private,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Scope {
    pub stamp: u32,
    pub undo_base: u32,
    pub fn_index: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LexUndo {
    pub atom: u32,
    pub lex: u32,
    pub kind: LexKind,
    pub decl: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct VarUndo {
    pub atom: u32,
    pub var_fn: u32,
    pub var_stamp: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LabelKind {
    /// Its statement has not begun yet.
    Pending,
    /// It labels an iteration statement, directly or through labels.
    Loop,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Label {
    pub atom: u32,
    pub prev: u32,
    pub kind: LabelKind,
    pub fn_index: u32,
}

/// A name a later "use strict" may refuse: a function's name or one of
/// its parameters (§11.2.2 counts both as the function's code).
#[derive(Clone, Copy, Debug)]
pub(crate) struct NameRec {
    pub atom: Atom,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mode {
    Ordinary,
    Generator,
    Async,
    AsyncGenerator,
}

impl Mode {
    pub(crate) fn is_generator(self) -> bool {
        matches!(self, Self::Generator | Self::AsyncGenerator)
    }

    pub(crate) fn is_async(self) -> bool {
        matches!(self, Self::Async | Self::AsyncGenerator)
    }
}

/// One function being parsed, or the script.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FnCtx {
    pub strict: bool,
    /// `return` is allowed: not the script.
    pub function: bool,
    pub new_target: bool,
    pub method: bool,
    pub derived: bool,
    pub no_arguments: bool,
    pub mode: Mode,
    // A cover becomes an arrow head only at `=>`. Record these uses
    // per function so nested bodies do not count against its parameters.
    pub last_yield: Option<Span>,
    pub last_await: Option<Span>,
    pub await_reserved: bool,
    /// Parameters must be unique whatever the strictness: arrows and
    /// methods (UniqueFormalParameters).
    pub unique: bool,
    pub non_simple: bool,
    pub loops: u32,
    pub breakables: u32,
    pub scope: u32,
    pub var_undo_base: u32,
    pub params_base: u32,
    pub covers_base: usize,
    pub name: Option<NameRec>,
    /// The first duplicate parameter, refused once the code is strict.
    pub duplicate: Option<Span>,
    /// The first legacy escape in a directive, refused by a later "use
    /// strict" (§12.9.4.1).
    pub legacy: Option<Span>,
}

impl Parser<'_, '_> {
    pub(crate) fn fn_ctx(&self) -> Option<&FnCtx> {
        self.s.fns.last()
    }

    pub(crate) fn strict(&self) -> bool {
        self.fn_ctx().is_some_and(|f| f.strict)
    }

    fn fn_index(&self) -> u32 {
        u32::try_from(self.s.fns.len().saturating_sub(1)).unwrap_or(u32::MAX)
    }

    fn scope_index(&self) -> u32 {
        u32::try_from(self.s.scopes.len().saturating_sub(1)).unwrap_or(u32::MAX)
    }

    fn tick(&mut self) -> u32 {
        self.clock = self.clock.saturating_add(1);
        self.clock
    }

    pub(crate) fn info(&self, atom: Atom) -> Option<&AtomInfo> {
        self.s.info.get(atom.0 as usize)
    }

    fn info_mut(&mut self, atom: Atom) -> Result<&mut AtomInfo, ParseError> {
        let missing = self.internal();
        self.s.info.get_mut(atom.0 as usize).ok_or(missing)
    }

    pub(crate) fn word(&self, atom: Atom) -> Option<Word> {
        self.info(atom).and_then(|i| i.word)
    }

    /// Enters a function (or the script): its context and its top scope,
    /// strict when its parent is.
    pub(crate) fn enter_function(
        &mut self,
        kind: Option<FunctionKind>,
        name: Option<NameRec>,
        mode: Mode,
    ) -> Result<(), ParseError> {
        let parent = self.fn_ctx().copied();
        let strict = parent.map_or(self.options_strict, |p| p.strict);
        let arrow = matches!(
            kind,
            Some(FunctionKind::Arrow | FunctionKind::ArrowExpression)
        );
        let new_target = match kind {
            None => self.eval.target,
            Some(_) if arrow => parent.is_some_and(|p| p.new_target),
            Some(_) => true,
        };
        let method = matches!(
            kind,
            Some(
                FunctionKind::Method
                    | FunctionKind::Getter
                    | FunctionKind::Setter
                    | FunctionKind::Constructor
                    | FunctionKind::Derived
                    | FunctionKind::Field
                    | FunctionKind::StaticBlock
            )
        );
        let unique = method || arrow;
        let ctx = FnCtx {
            strict,
            function: kind.is_some() && kind != Some(FunctionKind::StaticBlock),
            method: method
                || kind.is_none() && self.eval.method
                || arrow && parent.is_some_and(|p| p.method),
            derived: kind == Some(FunctionKind::Derived)
                || kind.is_none() && self.eval.derived
                || arrow && parent.is_some_and(|p| p.derived),
            no_arguments: matches!(kind, Some(FunctionKind::Field | FunctionKind::StaticBlock))
                || kind.is_none() && self.eval.no_arguments
                || arrow && parent.is_some_and(|p| p.no_arguments),
            mode,
            last_yield: None,
            last_await: None,
            await_reserved: mode.is_async()
                || kind == Some(FunctionKind::StaticBlock)
                || kind == Some(FunctionKind::Field) && parent.is_some_and(|p| p.await_reserved),
            new_target,
            unique,
            non_simple: false,
            loops: 0,
            breakables: 0,
            scope: u32::try_from(self.s.scopes.len()).map_err(|_| self.too_large())?,
            var_undo_base: u32::try_from(self.s.var_undo.len()).map_err(|_| self.too_large())?,
            covers_base: self.s.covers.len(),
            params_base: u32::try_from(self.s.params.len()).map_err(|_| self.too_large())?,
            name,
            duplicate: None,
            legacy: None,
        };
        self.s.fns.try_push(ctx)?;
        self.open_scope()
    }

    /// Leaves the innermost function, returning its context; the lexer
    /// takes the parent's strictness again.
    pub(crate) fn leave_function(&mut self) -> Result<FnCtx, ParseError> {
        self.settle_covers()?;
        let Some(ctx) = self.s.fns.last().copied() else {
            return Err(self.internal());
        };
        while self.s.scopes.len() > ctx.scope as usize {
            self.close_scope()?;
        }
        while self.s.var_undo.len() > ctx.var_undo_base as usize {
            let Some(undo) = self.s.var_undo.pop() else {
                break;
            };
            let info = self.info_mut(Atom(undo.atom))?;
            info.var_fn = undo.var_fn;
            info.var_stamp = undo.var_stamp;
        }
        self.s.params.truncate(ctx.params_base as usize);
        self.s.fns.pop();
        let strict = self.strict();
        self.set_strict(strict);
        Ok(ctx)
    }

    pub(crate) fn open_scope(&mut self) -> Result<(), ParseError> {
        let stamp = self.tick();
        let scope = Scope {
            stamp,
            undo_base: u32::try_from(self.s.lex_undo.len()).map_err(|_| self.too_large())?,
            fn_index: self.fn_index(),
        };
        self.s.scopes.try_push(scope)?;
        Ok(())
    }

    pub(crate) fn close_scope(&mut self) -> Result<(), ParseError> {
        let Some(scope) = self.s.scopes.pop() else {
            return Err(self.internal());
        };
        while self.s.lex_undo.len() > scope.undo_base as usize {
            let Some(undo) = self.s.lex_undo.pop() else {
                break;
            };
            let info = self.info_mut(Atom(undo.atom))?;
            info.lex = undo.lex;
            info.lex_kind = undo.kind;
            info.decl = undo.decl;
        }
        Ok(())
    }

    /// Whether the innermost scope is its function's top one, where a
    /// function declaration is var-scoped (§8.2.6, §8.2.9).
    pub(crate) fn at_function_top(&self) -> bool {
        self.fn_ctx()
            .is_some_and(|f| f.scope as usize + 1 == self.s.scopes.len())
    }

    /// Declares a name lexically in the innermost scope.
    pub(crate) fn declare_lexical(
        &mut self,
        atom: Atom,
        kind: LexKind,
        span: Span,
    ) -> Result<(), ParseError> {
        let scope_index = self.scope_index();
        let Some(scope) = self.s.scopes.last().copied() else {
            return Err(self.internal());
        };
        let fn_index = self.fn_index();
        let strict = self.strict();
        let info = *self.info(atom).ok_or_else(|| self.internal())?;
        if info.lex == scope_index.saturating_add(1) {
            // Two parameters are the caller's to judge; sloppy code's
            // duplicate block functions are Annex B's (B.3.2.4).
            let both_functions = kind == LexKind::Function && info.lex_kind == LexKind::Function;
            return Err(if both_functions && !strict {
                ParseError {
                    kind: K::NotSupported(Feature::AnnexB),
                    span,
                }
            } else {
                ParseError {
                    kind: K::Redeclaration,
                    span,
                }
            });
        }
        if info.var_fn == fn_index.saturating_add(1) && info.var_stamp > scope.stamp {
            return Err(ParseError {
                kind: K::Redeclaration,
                span,
            });
        }
        self.s.lex_undo.try_push(LexUndo {
            atom: atom.0,
            lex: info.lex,
            kind: info.lex_kind,
            decl: info.decl,
        })?;
        let info = self.info_mut(atom)?;
        info.lex = scope_index.saturating_add(1);
        info.lex_kind = kind;
        if matches!(kind, LexKind::Let | LexKind::Const | LexKind::Function) {
            info.decl = info.lex;
        }
        Ok(())
    }

    /// Declares a parameter in the function's top scope; a duplicate is
    /// refused now where parameters must be unique, else remembered for a
    /// "use strict" to refuse.
    pub(crate) fn declare_param(&mut self, atom: Atom, span: Span) -> Result<(), ParseError> {
        let scope_index = self.scope_index();
        let info = *self.info(atom).ok_or_else(|| self.internal())?;
        let fn_index = self.s.fns.len().saturating_sub(1);
        if info.lex == scope_index.saturating_add(1) {
            let Some(ctx) = self.s.fns.get_mut(fn_index) else {
                return Err(self.internal());
            };
            if ctx.unique || ctx.strict {
                return Err(ParseError {
                    kind: K::DuplicateParameter,
                    span,
                });
            }
            if ctx.duplicate.is_none() {
                ctx.duplicate = Some(span);
            }
        } else {
            self.s.lex_undo.try_push(LexUndo {
                atom: atom.0,
                lex: info.lex,
                kind: info.lex_kind,
                decl: info.decl,
            })?;
            let info = self.info_mut(atom)?;
            info.lex = scope_index.saturating_add(1);
            info.lex_kind = LexKind::Param;
        }
        self.s.params.try_push(NameRec { atom, span })?;
        Ok(())
    }

    /// Declares a `var` (or a function declaration at its function's
    /// top level).
    pub(crate) fn declare_var(&mut self, atom: Atom, span: Span) -> Result<(), ParseError> {
        let fn_index = self.fn_index();
        let info = *self.info(atom).ok_or_else(|| self.internal())?;
        let in_function = |entry: u32| {
            entry
                .checked_sub(1)
                .and_then(|i| self.s.scopes.get(i as usize))
                .is_some_and(|scope| scope.fn_index == fn_index)
        };
        // A catch parameter between does not excuse a conflict with a
        // declaration around it (§14.2.1; B.3.4 relaxes only §14.15.1).
        if in_function(info.decl) {
            return Err(ParseError {
                kind: K::Redeclaration,
                span,
            });
        }
        if in_function(info.lex) && info.lex_kind == LexKind::CatchParam {
            // A `var` redeclaring a catch parameter is Annex B's (B.3.4).
            return Err(ParseError {
                kind: K::NotSupported(Feature::AnnexB),
                span,
            });
        }
        let stamp = self.tick();
        self.s.var_undo.try_push(VarUndo {
            atom: atom.0,
            var_fn: info.var_fn,
            var_stamp: info.var_stamp,
        })?;
        let info = self.info_mut(atom)?;
        info.var_fn = fn_index.saturating_add(1);
        info.var_stamp = stamp;
        Ok(())
    }

    /// Opens a label over the statement that follows.
    pub(crate) fn push_label(&mut self, atom: Atom, span: Span) -> Result<(), ParseError> {
        let fn_index = self.fn_index();
        let info = *self.info(atom).ok_or_else(|| self.internal())?;
        if self.label_in_reach(info.label, fn_index).is_some() {
            return Err(ParseError {
                kind: K::DuplicateLabel,
                span,
            });
        }
        let index = u32::try_from(self.s.labels.len()).map_err(|_| self.too_large())?;
        self.s.labels.try_push(Label {
            atom: atom.0,
            prev: info.label,
            kind: LabelKind::Pending,
            fn_index,
        })?;
        self.info_mut(atom)?.label = index.saturating_add(1);
        Ok(())
    }

    pub(crate) fn pop_label(&mut self) -> Result<(), ParseError> {
        let Some(label) = self.s.labels.pop() else {
            return Err(self.internal());
        };
        self.info_mut(Atom(label.atom))?.label = label.prev;
        Ok(())
    }

    fn label_in_reach(&self, label: u32, fn_index: u32) -> Option<&Label> {
        let label = self.s.labels.get(label.checked_sub(1)? as usize)?;
        (label.fn_index == fn_index).then_some(label)
    }

    /// The kind of the label `atom` names in the current function, if
    /// one is open.
    pub(crate) fn find_label(&self, atom: Atom) -> Option<LabelKind> {
        let info = self.info(atom)?;
        self.label_in_reach(info.label, self.fn_index())
            .map(|l| l.kind)
    }

    /// Gives the labels directly over the statement now beginning their
    /// kind: whether that statement is a loop (§14.13, §8.3.1).
    pub(crate) fn resolve_labels(&mut self, kind: LabelKind) {
        let fn_index = self.fn_index();
        for label in self.s.labels.iter_mut().rev() {
            if label.kind != LabelKind::Pending || label.fn_index != fn_index {
                break;
            }
            label.kind = kind;
        }
    }

    pub(crate) fn enter_loop(&mut self, breakable_only: bool) -> Result<(), ParseError> {
        let Some(ctx) = self.s.fns.last_mut() else {
            return Err(self.internal());
        };
        if !breakable_only {
            ctx.loops = ctx.loops.saturating_add(1);
        }
        ctx.breakables = ctx.breakables.saturating_add(1);
        Ok(())
    }

    pub(crate) fn leave_loop(&mut self, breakable_only: bool) -> Result<(), ParseError> {
        let Some(ctx) = self.s.fns.last_mut() else {
            return Err(self.internal());
        };
        if !breakable_only {
            ctx.loops = ctx.loops.saturating_sub(1);
        }
        ctx.breakables = ctx.breakables.saturating_sub(1);
        Ok(())
    }

    /// Refuses, in strict code, a binding a reserved word or `eval` or
    /// `arguments` names (§13.1.1).
    pub(crate) fn check_strict_binding(&self, atom: Atom, span: Span) -> Result<(), ParseError> {
        match self.word(atom) {
            Some(Word::Eval | Word::Arguments) => Err(ParseError {
                kind: K::StrictEvalOrArguments,
                span,
            }),
            Some(word) if word.class() == WordClass::StrictReserved || word == Word::Yield => {
                Err(ParseError {
                    kind: K::StrictReservedWord,
                    span,
                })
            }
            _ => Ok(()),
        }
    }

    /// A "use strict" directive in the current function's prologue
    /// (§11.2.1): the code becomes strict from here, and what the
    /// function's code held before it is judged again as strict code.
    pub(crate) fn use_strict(&mut self) -> Result<(), ParseError> {
        let Some(ctx) = self.s.fns.last_mut() else {
            return Err(self.internal());
        };
        if ctx.non_simple {
            return Err(ParseError {
                kind: K::Unexpected,
                span: self
                    .s
                    .params
                    .get(ctx.params_base as usize)
                    .map(|p| p.span)
                    .unwrap_or_default(),
            });
        }
        if ctx.strict {
            return Ok(());
        }
        ctx.strict = true;
        let ctx = *ctx;
        self.set_strict(true);
        if let Some(span) = ctx.legacy {
            return Err(ParseError {
                kind: K::Lex(crate::token::ErrorKind::LegacyInStrict),
                span,
            });
        }
        if let Some(name) = ctx.name {
            self.check_strict_binding(name.atom, name.span)?;
        }
        let params = self.s.params.get(ctx.params_base as usize..).unwrap_or(&[]);
        for param in params {
            self.check_strict_binding(param.atom, param.span)?;
        }
        if let Some(span) = ctx.duplicate {
            return Err(ParseError {
                kind: K::DuplicateParameter,
                span,
            });
        }
        Ok(())
    }

    /// Interns the name just cooked into the pool at `start`: an equal
    /// name gives its atom back and the pool drops the copy.
    pub(crate) fn intern_cooked(
        &mut self,
        start: usize,
        word: Option<Word>,
    ) -> Result<Atom, ParseError> {
        if self.s.table.is_empty() {
            self.s.table = td_alloc::BudgetVec::filled(self.s.table.budget(), 64, 0)?;
        }
        let units = self.ast.units.get(start..).unwrap_or(&[]);
        let hash = siphash13(self.key, units);
        let mask = self.s.table.len().saturating_sub(1);
        let mut slot = (hash as usize) & mask;
        loop {
            self.s.work.probes = self.s.work.probes.saturating_add(1);
            let Some(&entry) = self.s.table.get(slot) else {
                return Err(self.internal());
            };
            let Some(atom) = entry.checked_sub(1) else {
                break;
            };
            let same = self
                .s
                .info
                .get(atom as usize)
                .is_some_and(|i| i.hash == hash)
                && self.ast.atom(Atom(atom)) == units;
            if same {
                // A quoted module name can precede its first use as a word.
                if word.is_some() {
                    self.info_mut(Atom(atom))?.word = word;
                }
                self.ast.units.truncate(start);
                return Ok(Atom(atom));
            }
            slot = (slot + 1) & mask;
        }
        let len = u32::try_from(units.len()).map_err(|_| self.too_large())?;
        let atom = u32::try_from(self.ast.atoms.len()).map_err(|_| self.too_large())?;
        let text_start = u32::try_from(start).map_err(|_| self.too_large())?;
        self.ast.atoms.try_push(Text {
            start: text_start,
            len,
        })?;
        self.s.info.try_push(AtomInfo {
            hash,
            word,
            lex: 0,
            lex_kind: LexKind::Let,
            eval_private: false,
            exported: false,
            decl: 0,
            var_fn: 0,
            var_stamp: 0,
            label: 0,
        })?;
        if let Some(entry) = self.s.table.get_mut(slot) {
            *entry = atom.saturating_add(1);
        }
        // Keep the table at most half full.
        if self.ast.atoms.len().saturating_mul(2) > self.s.table.len() {
            self.grow_table()?;
        }
        Ok(Atom(atom))
    }

    fn grow_table(&mut self) -> Result<(), ParseError> {
        let size = self.s.table.len().saturating_mul(2);
        let mut table = td_alloc::BudgetVec::filled(self.s.table.budget(), size, 0u32)?;
        let mask = size.saturating_sub(1);
        let mut probes = 0u64;
        for (atom, info) in self.s.info.iter().enumerate() {
            let mut slot = (info.hash as usize) & mask;
            probes = probes.saturating_add(1);
            while table.get(slot).is_some_and(|e| *e != 0) {
                slot = (slot + 1) & mask;
                probes = probes.saturating_add(1);
            }
            if let Some(entry) = table.get_mut(slot) {
                *entry = u32::try_from(atom).unwrap_or(u32::MAX).saturating_add(1);
            }
        }
        self.s.table = table;
        self.s.work.probes = self.s.work.probes.saturating_add(probes);
        Ok(())
    }
}

/// SipHash-1-3 of a name's UTF-16LE bytes under the caller's key, so a
/// page cannot choose names that collide (td-js/DESIGN.md, "Bounded
/// work", "Determinism").
pub(crate) fn siphash13(key: [u64; 2], units: &[u16]) -> u64 {
    siphash::<1, 3>(key, units)
}

/// SipHash-c-d over UTF-16LE bytes; 2-4 is the instance a test checks
/// against the standard library's.
pub(crate) fn siphash<const C: usize, const D: usize>(key: [u64; 2], units: &[u16]) -> u64 {
    siphash_units::<C, D>(key, units.iter().copied())
}

/// SipHash-c-d over the UTF-16LE bytes of any run of code units, so a
/// Latin-1 string and a UTF-16 one holding the same units hash alike.
pub(crate) fn siphash_units<const C: usize, const D: usize>(
    key: [u64; 2],
    units: impl Iterator<Item = u16>,
) -> u64 {
    let [k0, k1] = key;
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    fn round(v: &mut [u64; 4]) {
        let [mut v0, mut v1, mut v2, mut v3] = *v;
        v0 = v0.wrapping_add(v1);
        v1 = v1.rotate_left(13) ^ v0;
        v0 = v0.rotate_left(32);
        v2 = v2.wrapping_add(v3);
        v3 = v3.rotate_left(16) ^ v2;
        v0 = v0.wrapping_add(v3);
        v3 = v3.rotate_left(21) ^ v0;
        v2 = v2.wrapping_add(v1);
        v1 = v1.rotate_left(17) ^ v2;
        v2 = v2.rotate_left(32);
        *v = [v0, v1, v2, v3];
    }
    let mut m = 0u64;
    let mut count = 0u64;
    for unit in units {
        m |= u64::from(unit) << (16 * (count % 4));
        count = count.wrapping_add(1);
        if count.is_multiple_of(4) {
            v[3] ^= m;
            (0..C).for_each(|_| round(&mut v));
            v[0] ^= m;
            m = 0;
        }
    }
    let last = m | ((count.wrapping_mul(2) & 0xff) << 56);
    v[3] ^= last;
    (0..C).for_each(|_| round(&mut v));
    v[0] ^= last;
    v[2] ^= 0xff;
    (0..D).for_each(|_| round(&mut v));
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::siphash;

    // The 2-4 instance is SipHash-2-4 as the standard library computes it
    // over the same bytes, so the structure the 1-3 instance shares is
    // SipHash's.
    #[test]
    #[allow(deprecated)]
    fn siphash_matches_the_reference() {
        use std::hash::Hasher;
        for (key, text) in [
            ([0, 0], ""),
            ([1, 2], "a"),
            ([0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908], "abc"),
            ([u64::MAX, 7], "abcd"),
            ([3, 4], "abcdefgh"),
            ([5, 6], "a much longer name with \u{1F600} in it"),
        ] {
            let units: Vec<u16> = text.encode_utf16().collect();
            let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
            let mut reference = std::hash::SipHasher::new_with_keys(key[0], key[1]);
            reference.write(&bytes);
            assert_eq!(siphash::<2, 4>(key, &units), reference.finish(), "{text:?}");
        }
    }
}
