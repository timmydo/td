//! Scope analysis (ECMA-262 §9.1, §10.2.11, §16.1.7, B.3.2): every
//! binding a function, block, `for` head, `switch` or `catch` declares,
//! where each name a script references resolves, and which bindings an
//! inner function captures, so the emitter keeps those in environments
//! and the rest in registers.
//!
//! Two walks over the tree, each over an explicit stack, never recursing:
//! the first declares (hoisting `var`s and top-level functions to their
//! function, lexical names to their block), the second resolves each
//! reference through a table from name to its innermost binding, saved
//! and restored as scopes open and close.

use super::{CompileError, NONE};
use crate::ast::{Ast, DeclKind, FunctionKind, Kind, NodeId};
use crate::bytecode::CodeKind;
use td_alloc::{Budget, BudgetVec};

type R<T> = Result<T, CompileError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BindKind {
    Var,
    Let,
    Const,
    Param,
    /// A parameter initialized by the prologue, in the TDZ until then.
    Formal,
    /// A function declared at its function's top level: a `var` the
    /// prologue initializes.
    Function,
    /// A function declared in a block: lexical, initialized as the block
    /// opens (§14.2.2, B.3.2).
    LexFunction,
    Catch,
    /// A named function expression's own name (§15.2.5): immutable.
    FuncSelf,
    Arguments,
    This,
    NewTarget,
    /// A script's top-level `var` or function: a global object property.
    Global,
    /// A script's top-level `let` or `const`: the realm's declarative
    /// record, found by name at run time.
    GlobalLex,
}

impl BindKind {
    /// Whether a read checks the TDZ.
    pub(crate) fn lexical(self) -> bool {
        matches!(self, BindKind::Let | BindKind::Const | BindKind::Formal)
    }
}

pub(crate) struct Binding {
    pub atom: u32,
    pub kind: BindKind,
    pub scope: u32,
    /// The next binding of the same scope, or NONE.
    pub next: u32,
    pub captured: bool,
    /// The function declaration that initializes it, or NONE.
    pub node: u32,
    /// A sloppy block function's function-level `var` (B.3.2.1), or NONE.
    pub annexb: u32,
    /// At least one direct (unlabelled) function in this block.
    annex_candidate: bool,
    /// A parameter's position, the last when a name repeats.
    pub pos: u32,
    /// A body var shadowing an outer parameter copies its initial value.
    pub copy_from: u32,
    /// Whether a lexical binding is `const`.
    pub konst: bool,
    /// A script-level `var` only sloppy block functions declare (B.3.2.2).
    pub annex: bool,
}

pub(crate) struct ScopeRec {
    pub func: u32,
    pub head: u32,
}

pub(crate) struct FuncRec {
    pub node: NodeId,
    pub parent: u32,
    pub kind: CodeKind,
    pub strict: bool,
    pub scope: u32,
    pub name_scope: u32,
    pub param_scope: u32,
    pub initialize: bool,
    pub this_b: u32,
    pub new_target_b: u32,
    pub arguments_b: u32,
    pub uses_arguments: bool,
}

pub(crate) struct Analysis {
    pub funcs: BudgetVec<FuncRec>,
    pub scopes: BudgetVec<ScopeRec>,
    pub bindings: BudgetVec<Binding>,
    /// Per node: the scope a block, `for`, `for`-`in`, `switch` or
    /// `catch` opens, or the function a function node or the script is.
    pub node_scope: BudgetVec<u32>,
    /// Per node: the binding a reference, declarator or declaration names.
    pub node_ref: BudgetVec<u32>,
    pub dynamic: bool,
    pub arguments_atom: u32,
}

#[derive(Clone, Copy)]
enum Item {
    Visit(NodeId),
    EnterBody(u32),
    /// A `switch`'s cases, in the scope they share.
    Cases(NodeId),
    ExitScope(u32),
    ExitFunc {
        func: u32,
        scope: u32,
        undo: u32,
    },
}

fn push<T>(v: &mut BudgetVec<T>, item: T) -> R<()> {
    v.try_push(item).map_err(|_| CompileError::OutOfMemory)
}

fn get<T>(v: &BudgetVec<T>, i: u32) -> R<&T> {
    v.get(i as usize).ok_or(CompileError::Internal)
}

fn get_mut<T>(v: &mut BudgetVec<T>, i: u32) -> R<&mut T> {
    v.get_mut(i as usize).ok_or(CompileError::Internal)
}

pub(crate) fn kind(ast: &Ast, node: NodeId) -> R<Kind> {
    Ok(ast.node(node).ok_or(CompileError::Internal)?.kind)
}

/// Looks through parentheses.
pub(super) fn bare(ast: &Ast, mut node: NodeId) -> R<NodeId> {
    while let Kind::Paren(inner) = kind(ast, node)? {
        node = inner;
    }
    Ok(node)
}

/// A possible direct call. The interpreter still checks the function
/// identity. Parentheses preserve the reference, optional calls do not.
pub(super) fn direct_eval(ast: &Ast, call: Kind) -> R<bool> {
    let Kind::Call {
        callee,
        optional: false,
        ..
    } = call
    else {
        return Ok(false);
    };
    Ok(
        matches!(kind(ast,bare(ast,callee)?)?,Kind::Identifier(atom) if ast.atom(atom).iter().copied().eq("eval".encode_utf16())),
    )
}

fn formal_target(ast: &Ast, node: NodeId) -> R<NodeId> {
    Ok(match kind(ast, node)? {
        Kind::Assign { target, .. } => target,
        Kind::Spread { argument, .. } => argument,
        _ => node,
    })
}

fn identifier(ast: &Ast, id: NodeId) -> R<u32> {
    let Kind::Identifier(atom) = kind(ast, id)? else {
        return Err(CompileError::Internal);
    };
    Ok(atom.0)
}

fn bound<'a>(ast: &'a Ast, node: &'a NodeId) -> R<&'a [NodeId]> {
    Ok(match kind(ast, *node)? {
        Kind::Pattern { names, .. } => ast.list(names),
        _ => core::slice::from_ref(node),
    })
}

fn push_declarators(ast: &Ast, list: crate::ast::List, stack: &mut BudgetVec<Item>) -> R<()> {
    for &d in ast.list(list).iter().rev() {
        if let Kind::Declarator { name, init } = kind(ast, d)? {
            push(stack, Item::Visit(name))?;
            if let Some(i) = init {
                push(stack, Item::Visit(i))?;
            }
        }
    }
    Ok(())
}

fn code_kind(kind: FunctionKind) -> CodeKind {
    match kind {
        FunctionKind::Declaration | FunctionKind::Expression => CodeKind::Normal,
        FunctionKind::Arrow | FunctionKind::ArrowExpression => CodeKind::Arrow,
        FunctionKind::Method => CodeKind::Method,
        FunctionKind::Getter => CodeKind::Getter,
        FunctionKind::Setter => CodeKind::Setter,
        FunctionKind::Constructor => CodeKind::Constructor,
        FunctionKind::Derived => CodeKind::Derived,
        FunctionKind::DefaultDerived => CodeKind::DefaultDerived,
        FunctionKind::StaticBlock => CodeKind::StaticBlock,
        FunctionKind::Field => CodeKind::Field,
    }
}

/// Pushes a node's children that are visited in its own scope, last
/// first so the first is visited first. Scope-opening nodes are the
/// walkers' own.
fn push_children(ast: &Ast, node: NodeId, stack: &mut BudgetVec<Item>) -> R<()> {
    let mut kids = [None; 4];
    let mut list = crate::ast::List::default();
    match kind(ast, node)? {
        Kind::Spread { argument: e, .. }
        | Kind::Await(e)
        | Kind::Expression(e)
        | Kind::Throw(e)
        | Kind::Paren(e)
        | Kind::Chain(e) => kids[0] = Some(e),
        Kind::ImportCall {
            argument, options, ..
        } => kids = [Some(argument), options, None, None],
        Kind::Return(e) | Kind::Yield { value: e, .. } => kids[0] = e,
        Kind::If {
            test,
            consequent,
            alternate,
        } => kids = [Some(test), Some(consequent), alternate, None],
        Kind::With { object: test, body } | Kind::While { test, body } => {
            kids = [Some(test), Some(body), None, None]
        }
        Kind::DoWhile { body, test } => kids = [Some(body), Some(test), None, None],
        Kind::Try {
            block,
            handler,
            finalizer,
        } => kids = [Some(block), handler, finalizer, None],
        Kind::Labeled { body, .. } => kids[0] = Some(body),
        Kind::Template { expressions, .. } => list = expressions,
        Kind::TaggedTemplate { tag, quasi } => kids = [Some(tag), Some(quasi), None, None],
        Kind::Pattern { items: l, .. } | Kind::Array(l) | Kind::Object(l) | Kind::Sequence(l) => {
            list = l
        }
        Kind::Class { parent, body, .. } => kids = [parent, Some(body), None, None],
        Kind::ClassBody {
            constructor,
            elements,
            ..
        } => {
            kids[0] = Some(constructor);
            list = elements;
        }
        Kind::ClassElement {
            key,
            value,
            computed,
            ..
        } => {
            kids = [
                (computed || matches!(kind(ast, key)?, Kind::Private(_))).then_some(key),
                Some(value),
                None,
                None,
            ];
        }
        Kind::Property {
            key,
            value,
            computed,
            ..
        } => {
            kids = [computed.then_some(key), Some(value), None, None];
        }
        Kind::Unary { argument, .. } | Kind::Update { argument, .. } => kids[0] = Some(argument),
        Kind::Binary { left, right, .. } => kids = [Some(left), Some(right), None, None],
        Kind::Assign { target, value, .. } => kids = [Some(target), Some(value), None, None],
        Kind::Conditional {
            test,
            consequent,
            alternate,
        } => kids = [Some(test), Some(consequent), Some(alternate), None],
        Kind::Call {
            callee, arguments, ..
        }
        | Kind::New { callee, arguments } => {
            kids[0] = Some(callee);
            list = arguments;
        }
        Kind::Member { object, .. } => kids[0] = Some(object),
        Kind::Index { object, index, .. } => kids = [Some(object), Some(index), None, None],
        _ => {}
    }
    for &child in ast.list(list).iter().rev() {
        if !matches!(kind(ast, child)?, Kind::Hole) {
            push(stack, Item::Visit(child))?;
        }
    }
    for child in kids.iter().rev().flatten() {
        push(stack, Item::Visit(*child))?;
    }
    Ok(())
}

struct Declarer<'a> {
    ast: &'a Ast,
    a: Analysis,
    /// Per atom: the current function's `var`-scoped binding of it.
    var_map: BudgetVec<u32>,
    blocks: BudgetVec<u32>,
    block_undo: BudgetVec<(u32, u32)>,
    var_undo: BudgetVec<(u32, u32)>,
    /// Sloppy block functions awaiting B.3.2.1's decision.
    annexb: BudgetVec<u32>,
    /// Per function: where its candidates begin in `annexb`.
    annexb_marks: BudgetVec<u32>,
    /// Per scope: the scope enclosing it.
    parents: BudgetVec<u32>,
    cur_func: u32,
    cur_scope: u32,
}

impl Declarer<'_> {
    fn new_scope(&mut self) -> R<u32> {
        let id = u32::try_from(self.a.scopes.len()).map_err(|_| CompileError::TooLarge)?;
        push(
            &mut self.a.scopes,
            ScopeRec {
                func: self.cur_func,
                head: NONE,
            },
        )?;
        Ok(id)
    }

    fn bind(&mut self, scope: u32, atom: u32, kind: BindKind) -> R<u32> {
        let id = u32::try_from(self.a.bindings.len()).map_err(|_| CompileError::TooLarge)?;
        let head = get(&self.a.scopes, scope)?.head;
        push(
            &mut self.a.bindings,
            Binding {
                atom,
                kind,
                scope,
                next: head,
                captured: false,
                node: NONE,
                annexb: NONE,
                annex_candidate: false,
                pos: 0,
                copy_from: NONE,
                konst: false,
                annex: false,
            },
        )?;
        get_mut(&mut self.a.scopes, scope)?.head = id;
        Ok(id)
    }

    fn func(&self) -> R<&FuncRec> {
        get(&self.a.funcs, self.cur_func)
    }

    /// The current function's `var`-scoped binding of `atom`, if any.
    fn var_of(&self, atom: u32) -> R<Option<u32>> {
        let b = self.var_map.get(atom as usize).copied().unwrap_or(NONE);
        if b == NONE {
            return Ok(None);
        }
        let scope = get(&self.a.bindings, b)?.scope;
        Ok((scope == self.func()?.scope).then_some(b))
    }

    fn declare_var(&mut self, atom: u32, kind: BindKind) -> R<u32> {
        if let Some(b) = self.var_of(atom)? {
            return Ok(b);
        }
        let scope = self.func()?.scope;
        let kind = if self.func()?.kind == CodeKind::Script {
            BindKind::Global
        } else {
            kind
        };
        let b = self.bind(scope, atom, kind)?;
        let slot = get_mut(&mut self.var_map, atom)?;
        let old = core::mem::replace(slot, b);
        if old != NONE
            && kind == BindKind::Var
            && get(&self.a.bindings, old)?.scope == self.func()?.param_scope
        {
            get_mut(&mut self.a.bindings, b)?.copy_from = old;
            if get(&self.a.bindings, old)?.kind == BindKind::Arguments {
                get_mut(&mut self.a.funcs, self.cur_func)?.uses_arguments = true;
            }
        }
        push(&mut self.var_undo, (atom, old))?;
        Ok(b)
    }

    fn declare_lexical(&mut self, atom: u32, kind: BindKind) -> R<u32> {
        let func = self.func()?;
        if self.cur_scope == func.scope {
            if func.kind == CodeKind::Script {
                let b = self.bind(self.cur_scope, atom, BindKind::GlobalLex)?;
                get_mut(&mut self.a.bindings, b)?.konst = kind == BindKind::Const;
                return Ok(b);
            }
            // A top-level lexical `arguments` takes the place of the
            // object (§10.2.11 step 18).
            if let Some(b) = self.var_of(atom)? {
                let binding = get_mut(&mut self.a.bindings, b)?;
                if binding.kind == BindKind::Arguments {
                    binding.kind = kind;
                    return Ok(b);
                }
            }
        }
        self.bind(self.cur_scope, atom, kind)
    }

    fn declare_function(&mut self, atom: u32, node: NodeId, annex: bool) -> R<u32> {
        let func = self.func()?;
        let b = if self.cur_scope == func.scope {
            let b = self.declare_var(atom, BindKind::Function)?;
            let binding = get_mut(&mut self.a.bindings, b)?;
            if matches!(binding.kind, BindKind::Var | BindKind::Arguments) {
                binding.kind = BindKind::Function;
            }
            b
        } else {
            let strict = func.strict;
            let old = *get(&self.blocks, atom)?;
            let b = if old != NONE && get(&self.a.bindings, old)?.scope == self.cur_scope {
                old
            } else {
                let b = self.bind(self.cur_scope, atom, BindKind::LexFunction)?;
                *get_mut(&mut self.blocks, atom)? = b;
                push(&mut self.block_undo, (atom, old))?;
                b
            };
            let binding = get_mut(&mut self.a.bindings, b)?;
            if !strict && annex && !binding.annex_candidate {
                binding.annex_candidate = true;
                push(&mut self.annexb, b)?;
            }
            b
        };
        get_mut(&mut self.a.bindings, b)?.node = node.0;
        Ok(b)
    }

    /// B.3.2.1: a sloppy block function also sets a function-level `var`
    /// when a `var` of its name would raise no early error there.
    fn settle_annexb(&mut self, from: usize) -> R<()> {
        let func = self.func()?;
        let outer = if func.param_scope != NONE {
            func.param_scope
        } else {
            func.scope
        };
        let mut i = from;
        while let Some(&b) = self.annexb.get(i) {
            i += 1;
            let binding = get(&self.a.bindings, b)?;
            let (atom, mut scope) = (binding.atom, binding.scope);
            let mut clash = false;
            let fresh = self.var_of(atom)?.is_none();
            // Include the parameter environment even when a declaration
            // in the body shadows a parameter. Skip the block itself.
            let mut first = true;
            loop {
                if !first {
                    let mut at = get(&self.a.scopes, scope)?.head;
                    while at != NONE {
                        let other = get(&self.a.bindings, at)?;
                        if other.atom == atom
                            && at != b
                            && (matches!(
                                other.kind,
                                BindKind::Let
                                    | BindKind::Const
                                    | BindKind::LexFunction
                                    | BindKind::GlobalLex
                                    | BindKind::Param
                                    | BindKind::Formal
                            ) || other.kind == BindKind::Arguments
                                && (fresh || other.scope == self.func()?.scope))
                        {
                            clash = true;
                        }
                        at = other.next;
                    }
                }
                first = false;
                if clash || scope == outer {
                    break;
                }
                scope = self.parent_of(scope)?;
            }
            if !clash {
                let v = self.declare_var(atom, BindKind::Var)?;
                let binding = get_mut(&mut self.a.bindings, v)?;
                // B.3.2.2: a script's var only a block function made is
                // declared at run time, unless a lexical binding has its name.
                if fresh && binding.kind == BindKind::Global {
                    binding.annex = true;
                }
                get_mut(&mut self.a.bindings, b)?.annexb = v;
            }
        }
        self.annexb.truncate(from);
        Ok(())
    }

    fn parent_of(&self, scope: u32) -> R<u32> {
        get(&self.parents, scope).copied()
    }
}

// The scope tree's parents are kept beside the records, written as each
// scope opens.
impl Declarer<'_> {
    fn open(&mut self) -> R<u32> {
        let s = self.new_scope()?;
        push(&mut self.parents, self.cur_scope)?;
        Ok(s)
    }
}

impl Declarer<'_> {
    #[allow(clippy::too_many_lines)]
    fn declare(&mut self, root: NodeId, stack: &mut BudgetVec<Item>) -> R<()> {
        let ast = self.ast;
        let Kind::Script { body, strict } = kind(ast, root)? else {
            return Err(CompileError::Internal);
        };
        let f = self.new_func(root, NONE, CodeKind::Script, strict)?;
        self.cur_func = f;
        let s = self.open()?;
        get_mut(&mut self.a.funcs, f)?.scope = s;
        *get_mut(&mut self.a.node_scope, root.0)? = f;
        self.cur_scope = s;
        let this = self.bind(s, NONE, BindKind::This)?;
        get_mut(&mut self.a.funcs, f)?.this_b = this;
        let target = self.bind(s, NONE, BindKind::NewTarget)?;
        get_mut(&mut self.a.funcs, f)?.new_target_b = target;
        push(
            stack,
            Item::ExitFunc {
                func: f,
                scope: NONE,
                undo: 0,
            },
        )?;
        for &n in ast.list(body).iter().rev() {
            push(stack, Item::Visit(n))?;
        }
        while let Some(item) = stack.pop() {
            match item {
                Item::EnterBody(scope) => self.cur_scope = scope,
                Item::ExitScope(prev) => {
                    while let Some(&(atom, old)) = self.block_undo.last() {
                        let slot = get_mut(&mut self.blocks, atom)?;
                        if get(&self.a.bindings, *slot)?.scope != self.cur_scope {
                            break;
                        }
                        *slot = old;
                        self.block_undo.pop();
                    }
                    self.cur_scope = prev;
                }
                Item::ExitFunc { func, scope, undo } => {
                    self.cur_func = func;
                    let mark = get(&self.annexb_marks, func)?;
                    self.settle_annexb(*mark as usize)?;
                    while self.var_undo.len() > undo as usize {
                        let Some((atom, old)) = self.var_undo.pop() else {
                            break;
                        };
                        *get_mut(&mut self.var_map, atom)? = old;
                    }
                    if scope != NONE {
                        self.cur_scope = scope;
                        self.cur_func = get(&self.a.funcs, func)?.parent;
                    }
                }
                Item::Cases(node) => {
                    let Kind::Switch { cases, .. } = kind(ast, node)? else {
                        return Err(CompileError::Internal);
                    };
                    let s = self.open()?;
                    *get_mut(&mut self.a.node_scope, node.0)? = s;
                    push(stack, Item::ExitScope(self.cur_scope))?;
                    self.cur_scope = s;
                    for &case in ast.list(cases).iter().rev() {
                        let Kind::Case { test, body } = kind(ast, case)? else {
                            return Err(CompileError::Internal);
                        };
                        for &n in ast.list(body).iter().rev() {
                            push(stack, Item::Visit(n))?;
                        }
                        if let Some(t) = test {
                            push(stack, Item::Visit(t))?;
                        }
                    }
                }
                Item::Visit(node) => self.declare_node(node, stack)?,
            }
        }
        Ok(())
    }

    fn new_func(&mut self, node: NodeId, parent: u32, kind: CodeKind, strict: bool) -> R<u32> {
        let id = u32::try_from(self.a.funcs.len()).map_err(|_| CompileError::TooLarge)?;
        push(
            &mut self.a.funcs,
            FuncRec {
                node,
                parent,
                kind,
                strict,
                scope: NONE,
                name_scope: NONE,
                param_scope: NONE,
                initialize: false,
                this_b: NONE,
                new_target_b: NONE,
                arguments_b: NONE,
                uses_arguments: false,
            },
        )?;
        let mark = self.annexb.len() as u32;
        push(&mut self.annexb_marks, mark)?;
        Ok(id)
    }

    fn enter_block(&mut self, node: NodeId, stack: &mut BudgetVec<Item>) -> R<()> {
        let s = self.open()?;
        *get_mut(&mut self.a.node_scope, node.0)? = s;
        push(stack, Item::ExitScope(self.cur_scope))?;
        self.cur_scope = s;
        Ok(())
    }

    fn lexical_decl(ast: &Ast, node: Option<NodeId>) -> R<bool> {
        Ok(match node {
            Some(n) => matches!(
                kind(ast, n)?,
                Kind::Declaration {
                    kind: DeclKind::Let | DeclKind::Const,
                    ..
                }
            ),
            None => false,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn declare_node(&mut self, mut node: NodeId, stack: &mut BudgetVec<Item>) -> R<()> {
        let ast = self.ast;
        let mut labelled = false;
        while let Kind::Labeled { body, .. } = kind(ast, node)? {
            node = body;
            labelled = true;
        }
        match kind(ast, node)? {
            Kind::Class {
                declaration,
                name,
                body,
                ..
            } => {
                if declaration {
                    let a = name.ok_or(CompileError::Internal)?;
                    let b = self.declare_lexical(a.0, BindKind::Let)?;
                    *get_mut(&mut self.a.node_ref, node.0)? = b;
                }
                self.enter_block(node, stack)?;
                if let Some(a) = name {
                    let b = self.bind(self.cur_scope, a.0, BindKind::Const)?;
                    *get_mut(&mut self.a.node_ref, body.0)? = b;
                }
                push_children(ast, node, stack)?;
            }
            Kind::ClassBody { private, .. } => {
                self.enter_block(node, stack)?;
                for &key in ast.list(private) {
                    let Kind::Private(a) = kind(ast, key)? else {
                        return Err(CompileError::Internal);
                    };
                    self.bind(self.cur_scope, a.0, BindKind::Const)?;
                }
                push_children(ast, node, stack)?;
            }
            Kind::Function(fun) => {
                let name = fun.name.map(|a| a.0);
                if fun.kind == FunctionKind::Declaration {
                    let atom = name.ok_or(CompileError::Internal)?;
                    let b = self.declare_function(
                        atom,
                        node,
                        !labelled && !fun.generator && !fun.is_async,
                    )?;
                    *get_mut(&mut self.a.node_ref, node.0)? = b;
                }
                let ck = if fun.is_async && fun.generator {
                    if fun.kind == FunctionKind::Method {
                        CodeKind::AsyncGeneratorMethod
                    } else {
                        CodeKind::AsyncGenerator
                    }
                } else if fun.is_async {
                    match fun.kind {
                        FunctionKind::Arrow | FunctionKind::ArrowExpression => CodeKind::AsyncArrow,
                        FunctionKind::Method => CodeKind::AsyncMethod,
                        _ => CodeKind::Async,
                    }
                } else if fun.generator {
                    if fun.kind == FunctionKind::Method {
                        CodeKind::GeneratorMethod
                    } else {
                        CodeKind::Generator
                    }
                } else {
                    code_kind(fun.kind)
                };
                let f = self.new_func(node, self.cur_func, ck, fun.strict)?;
                *get_mut(&mut self.a.node_scope, node.0)? = f;
                let outer_scope = self.cur_scope;
                push(
                    stack,
                    Item::ExitFunc {
                        func: f,
                        scope: outer_scope,
                        undo: u32::try_from(self.var_undo.len())
                            .map_err(|_| CompileError::TooLarge)?,
                    },
                )?;
                self.cur_func = f;
                if let (FunctionKind::Expression, Some(atom)) = (fun.kind, name) {
                    let ns = self.open()?;
                    self.bind(ns, atom, BindKind::FuncSelf)?;
                    get_mut(&mut self.a.funcs, f)?.name_scope = ns;
                    self.cur_scope = ns;
                }
                let s = self.open()?;
                get_mut(&mut self.a.funcs, f)?.scope = s;
                self.cur_scope = s;
                let mut split = false;
                let mut initialize = false;
                for &p in ast.list(fun.params) {
                    let target = formal_target(ast, p)?;
                    split |= matches!(kind(ast, p)?, Kind::Assign { .. });
                    if let Kind::Pattern { expressions, .. } = kind(ast, target)? {
                        split |= expressions;
                        initialize = true;
                    }
                }
                initialize |= split;
                get_mut(&mut self.a.funcs, f)?.initialize = initialize;
                let mut has_arguments_param = false;
                for (i, &p) in ast.list(fun.params).iter().enumerate() {
                    let target = formal_target(ast, p)?;
                    for &id in bound(ast, &target)? {
                        let atom = identifier(ast, id)?;
                        has_arguments_param |= atom == self.a.arguments_atom;
                        let b = self.declare_var(
                            atom,
                            if initialize {
                                BindKind::Formal
                            } else {
                                BindKind::Param
                            },
                        )?;
                        get_mut(&mut self.a.bindings, b)?.pos = i as u32;
                        *get_mut(&mut self.a.node_ref, id.0)? = b;
                    }
                }
                if !ck.arrow() {
                    if !has_arguments_param && self.a.arguments_atom != NONE {
                        let b = self.declare_var(self.a.arguments_atom, BindKind::Arguments)?;
                        get_mut(&mut self.a.funcs, f)?.arguments_b = b;
                    }
                    let this = self.bind(s, NONE, BindKind::This)?;
                    let nt = self.bind(s, NONE, BindKind::NewTarget)?;
                    if ck.method() {
                        get_mut(&mut self.a.bindings, this)?.captured = true;
                        get_mut(&mut self.a.bindings, nt)?.captured = true;
                    }
                    let rec = get_mut(&mut self.a.funcs, f)?;
                    rec.this_b = this;
                    rec.new_target_b = nt;
                }
                for &n in ast.list(fun.body).iter().rev() {
                    push(stack, Item::Visit(n))?;
                }
                if split {
                    let body = self.open()?;
                    let rec = get_mut(&mut self.a.funcs, f)?;
                    rec.param_scope = s;
                    rec.scope = body;
                    push(stack, Item::EnterBody(body))?;
                }
                if initialize {
                    for &p in ast.list(fun.params).iter().rev() {
                        push(stack, Item::Visit(p))?;
                    }
                }
            }
            Kind::Declaration {
                kind: dk,
                declarators,
            } => {
                for &d in ast.list(declarators) {
                    let Kind::Declarator { name, init: _ } = kind(ast, d)? else {
                        return Err(CompileError::Internal);
                    };
                    for &id in bound(ast, &name)? {
                        let atom = identifier(ast, id)?;
                        let b = match dk {
                            DeclKind::Var => self.declare_var(atom, BindKind::Var)?,
                            DeclKind::Let => self.declare_lexical(atom, BindKind::Let)?,
                            DeclKind::Const => self.declare_lexical(atom, BindKind::Const)?,
                        };
                        *get_mut(&mut self.a.node_ref, id.0)? = b;
                    }
                }
                push_declarators(ast, declarators, stack)?;
            }
            Kind::Block(list) => {
                self.enter_block(node, stack)?;
                for &n in ast.list(list).iter().rev() {
                    push(stack, Item::Visit(n))?;
                }
            }
            Kind::For {
                init,
                test,
                update,
                body,
            } => {
                if Self::lexical_decl(ast, init)? {
                    self.enter_block(node, stack)?;
                }
                for n in [Some(body), update, test, init].into_iter().flatten() {
                    push(stack, Item::Visit(n))?;
                }
            }
            Kind::ForIn { left, right, body }
            | Kind::ForOf {
                left, right, body, ..
            } => {
                if Self::lexical_decl(ast, Some(left))? {
                    self.enter_block(node, stack)?;
                }
                for n in [body, right, left] {
                    push(stack, Item::Visit(n))?;
                }
            }
            Kind::Switch { discriminant, .. } => {
                push(stack, Item::Cases(node))?;
                push(stack, Item::Visit(discriminant))?;
            }
            Kind::Catch { param, body } => {
                self.enter_block(node, stack)?;
                push(stack, Item::Visit(body))?;
                if let Some(p) = param {
                    let pattern = matches!(kind(ast, p)?, Kind::Pattern { .. });
                    for &id in bound(ast, &p)? {
                        let b = self.bind(
                            self.cur_scope,
                            identifier(ast, id)?,
                            if pattern {
                                BindKind::Let
                            } else {
                                BindKind::Catch
                            },
                        )?;
                        *get_mut(&mut self.a.node_ref, id.0)? = b;
                    }
                    push(stack, Item::Visit(p))?;
                }
            }
            _ => push_children(ast, node, stack)?,
        }
        Ok(())
    }
}

/// Runs both walks over the script at `root`.
pub(crate) fn analyze(ast: &Ast, root: NodeId, budget: &Budget) -> R<Analysis> {
    let nodes = ast.len();
    let atoms = ast.atom_count();
    let oom = |_| CompileError::OutOfMemory;
    let arguments_atom = (0..atoms)
        .find(|&i| {
            let units = ast.atom(crate::ast::Atom(i as u32));
            units.len() == 9 && units.iter().copied().eq("arguments".encode_utf16())
        })
        .map_or(NONE, |i| i as u32);
    let mut dynamic = false;
    for node in ast.nodes.iter() {
        if matches!(node.kind, Kind::With { .. }) || direct_eval(ast, node.kind)? {
            dynamic = true;
            break;
        }
    }
    let a = Analysis {
        dynamic,
        funcs: BudgetVec::new(budget).map_err(oom)?,
        scopes: BudgetVec::new(budget).map_err(oom)?,
        bindings: BudgetVec::new(budget).map_err(oom)?,
        node_scope: BudgetVec::filled(budget, nodes, NONE).map_err(oom)?,
        node_ref: BudgetVec::filled(budget, nodes, NONE).map_err(oom)?,
        arguments_atom,
    };
    let mut d = Declarer {
        ast,
        a,
        blocks: BudgetVec::filled(budget, atoms, NONE).map_err(oom)?,
        block_undo: BudgetVec::new(budget).map_err(oom)?,
        var_map: BudgetVec::filled(budget, atoms, NONE).map_err(oom)?,
        var_undo: BudgetVec::new(budget).map_err(oom)?,
        annexb: BudgetVec::new(budget).map_err(oom)?,
        annexb_marks: BudgetVec::new(budget).map_err(oom)?,
        parents: BudgetVec::new(budget).map_err(oom)?,
        cur_func: NONE,
        cur_scope: NONE,
    };
    let mut stack = BudgetVec::new(budget).map_err(oom)?;
    d.declare(root, &mut stack)?;
    let mut a = d.a;
    resolve(ast, root, &mut a, budget, &mut stack)?;
    if dynamic {
        for b in a.bindings.iter_mut() {
            if !matches!(b.kind, BindKind::Global | BindKind::GlobalLex)
                && !(matches!(b.kind, BindKind::This | BindKind::NewTarget)
                    && get(&a.scopes, b.scope)?.func == 0)
            {
                b.captured = true
            }
        }
        for f in a.funcs.iter_mut() {
            // A body function or lexical declaration can replace the
            // implicit arguments binding even when eval appears.
            f.uses_arguments = f.arguments_b != NONE
                && get(&a.bindings, f.arguments_b)?.kind == BindKind::Arguments;
        }
    }
    Ok(a)
}

/// The second walk: each reference to its binding, captures marked.
fn resolve(
    ast: &Ast,
    root: NodeId,
    a: &mut Analysis,
    budget: &Budget,
    stack: &mut BudgetVec<Item>,
) -> R<()> {
    let oom = |_| CompileError::OutOfMemory;
    let mut current: BudgetVec<u32> =
        BudgetVec::filled(budget, ast.atom_count(), NONE).map_err(oom)?;
    let mut undo: BudgetVec<(u32, u32)> = BudgetVec::new(budget).map_err(oom)?;
    let mut cur_func = *get(&a.node_scope, root.0)?;
    let enter = |a: &Analysis,
                 scope: u32,
                 current: &mut BudgetVec<u32>,
                 undo: &mut BudgetVec<(u32, u32)>|
     -> R<()> {
        let mut at = get(&a.scopes, scope)?.head;
        while at != NONE {
            let b = get(&a.bindings, at)?;
            if b.atom != NONE {
                let slot = get_mut(current, b.atom)?;
                let old = core::mem::replace(slot, at);
                push(undo, (b.atom, old))?;
            }
            at = b.next;
        }
        Ok(())
    };
    let leave =
        |mark: u32, current: &mut BudgetVec<u32>, undo: &mut BudgetVec<(u32, u32)>| -> R<()> {
            while undo.len() > mark as usize {
                let Some((atom, old)) = undo.pop() else { break };
                *get_mut(current, atom)? = old;
            }
            Ok(())
        };
    let Kind::Script { body, .. } = kind(ast, root)? else {
        return Err(CompileError::Internal);
    };
    enter(a, get(&a.funcs, cur_func)?.scope, &mut current, &mut undo)?;
    for &n in ast.list(body).iter().rev() {
        push(stack, Item::Visit(n))?;
    }
    let mark = |undo: &BudgetVec<(u32, u32)>| {
        u32::try_from(undo.len()).map_err(|_| CompileError::TooLarge)
    };
    while let Some(item) = stack.pop() {
        match item {
            Item::EnterBody(s) => enter(a, s, &mut current, &mut undo)?,
            Item::ExitScope(m) => leave(m, &mut current, &mut undo)?,
            Item::ExitFunc { func, undo: m, .. } => {
                leave(m, &mut current, &mut undo)?;
                cur_func = func;
            }
            Item::Cases(node) => {
                let Kind::Switch { cases, .. } = kind(ast, node)? else {
                    return Err(CompileError::Internal);
                };
                push(stack, Item::ExitScope(mark(&undo)?))?;
                enter(a, *get(&a.node_scope, node.0)?, &mut current, &mut undo)?;
                for &case in ast.list(cases).iter().rev() {
                    let Kind::Case { test, body } = kind(ast, case)? else {
                        return Err(CompileError::Internal);
                    };
                    for &n in ast.list(body).iter().rev() {
                        push(stack, Item::Visit(n))?;
                    }
                    if let Some(t) = test {
                        push(stack, Item::Visit(t))?;
                    }
                }
            }
            Item::Visit(node) => match kind(ast, node)? {
                Kind::Class { .. } | Kind::ClassBody { .. } => {
                    push(stack, Item::ExitScope(mark(&undo)?))?;
                    enter(a, *get(&a.node_scope, node.0)?, &mut current, &mut undo)?;
                    push_children(ast, node, stack)?;
                }
                Kind::Identifier(atom) | Kind::Private(atom) => {
                    let b = current.get(atom.0 as usize).copied().unwrap_or(NONE);
                    *get_mut(&mut a.node_ref, node.0)? = b;
                    if b != NONE {
                        let binding = get(&a.bindings, b)?;
                        let owner = get(&a.scopes, binding.scope)?.func;
                        let is_args = binding.kind == BindKind::Arguments;
                        if owner != cur_func {
                            get_mut(&mut a.bindings, b)?.captured = true;
                        }
                        if is_args {
                            get_mut(&mut a.funcs, owner)?.uses_arguments = true;
                        }
                    }
                }
                Kind::This | Kind::NewTarget => {
                    let this = matches!(kind(ast, node)?, Kind::This);
                    let mut f = cur_func;
                    while get(&a.funcs, f)?.kind.arrow() {
                        f = get(&a.funcs, f)?.parent;
                    }
                    let rec = get(&a.funcs, f)?;
                    let b = if this { rec.this_b } else { rec.new_target_b };
                    *get_mut(&mut a.node_ref, node.0)? = b;
                    if b != NONE && f != cur_func {
                        get_mut(&mut a.bindings, b)?.captured = true;
                    }
                }
                Kind::Function(fun) => {
                    let f = *get(&a.node_scope, node.0)?;
                    push(
                        stack,
                        Item::ExitFunc {
                            func: cur_func,
                            scope: NONE,
                            undo: mark(&undo)?,
                        },
                    )?;
                    cur_func = f;
                    let rec = get(&a.funcs, f)?;
                    let (ns, s) = (rec.name_scope, rec.scope);
                    if ns != NONE {
                        enter(a, ns, &mut current, &mut undo)?;
                    }
                    for &n in ast.list(fun.body).iter().rev() {
                        push(stack, Item::Visit(n))?;
                    }
                    if rec.param_scope != NONE {
                        enter(a, rec.param_scope, &mut current, &mut undo)?;
                        push(stack, Item::EnterBody(s))?;
                    } else {
                        enter(a, s, &mut current, &mut undo)?;
                    }
                    if rec.initialize {
                        for &p in ast.list(fun.params).iter().rev() {
                            push(stack, Item::Visit(p))?;
                        }
                    }
                }
                Kind::Declaration { declarators, .. } => {
                    push_declarators(ast, declarators, stack)?;
                }
                Kind::Block(list) => {
                    push(stack, Item::ExitScope(mark(&undo)?))?;
                    enter(a, *get(&a.node_scope, node.0)?, &mut current, &mut undo)?;
                    for &n in ast.list(list).iter().rev() {
                        push(stack, Item::Visit(n))?;
                    }
                }
                Kind::For {
                    init,
                    test,
                    update,
                    body,
                } => {
                    let s = *get(&a.node_scope, node.0)?;
                    if s != NONE {
                        push(stack, Item::ExitScope(mark(&undo)?))?;
                        enter(a, s, &mut current, &mut undo)?;
                    }
                    for n in [Some(body), update, test, init].into_iter().flatten() {
                        push(stack, Item::Visit(n))?;
                    }
                }
                Kind::ForIn { left, right, body }
                | Kind::ForOf {
                    left, right, body, ..
                } => {
                    let s = *get(&a.node_scope, node.0)?;
                    if s != NONE {
                        push(stack, Item::ExitScope(mark(&undo)?))?;
                        enter(a, s, &mut current, &mut undo)?;
                    }
                    for n in [body, right, left] {
                        push(stack, Item::Visit(n))?;
                    }
                }
                Kind::Switch { discriminant, .. } => {
                    push(stack, Item::Cases(node))?;
                    push(stack, Item::Visit(discriminant))?;
                }
                Kind::Catch { body, param } => {
                    push(stack, Item::ExitScope(mark(&undo)?))?;
                    enter(a, *get(&a.node_scope, node.0)?, &mut current, &mut undo)?;
                    push(stack, Item::Visit(body))?;
                    if let Some(p) = param {
                        push(stack, Item::Visit(p))?;
                    }
                }
                _ => push_children(ast, node, stack)?,
            },
        }
    }
    Ok(())
}
