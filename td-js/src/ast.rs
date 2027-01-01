//! The syntax tree the parser builds: indexed blocks of nodes, each with
//! its byte span, children named by index, lists of children in one
//! shared array, and every name and literal value as UTF-16 code units in
//! one pool, all charged to the caller's budget (td-js/DESIGN.md,
//! "Parser").

use crate::token::{Flags, Span};
use td_alloc::{Budget, BudgetError, BudgetVec};

/// A node, by its index in `Ast`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NodeId(pub u32);

/// A run of children in `Ast`'s list array.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct List {
    pub start: u32,
    pub len: u32,
}

/// An interned name: equal names are equal atoms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Atom(pub u32);

/// A run of UTF-16 code units in `Ast`'s pool: a cooked value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Text {
    pub start: u32,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Node {
    pub kind: Kind,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportPhase {
    Evaluation,
    Source,
    Defer,
}

/// What a node is. Statements, expressions and the pieces of both;
/// `Paren` keeps a parenthesized expression's parentheses, which early
/// errors and `Function.prototype.toString` need and the compiler looks
/// through.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// A Script (§16.1): its statements and whether a directive made it
    /// strict.
    Script {
        body: List,
        strict: bool,
    },

    /// An ExpressionStatement; a directive (§11.2.1) is one whose
    /// expression is a `String`.
    Expression(NodeId),
    /// A VariableStatement or LexicalDeclaration: `Declarator`s.
    Declaration {
        kind: DeclKind,
        declarators: List,
    },
    Declarator {
        name: NodeId,
        init: Option<NodeId>,
    },
    Empty,
    Block(List),
    If {
        test: NodeId,
        consequent: NodeId,
        alternate: Option<NodeId>,
    },
    For {
        init: Option<NodeId>,
        test: Option<NodeId>,
        update: Option<NodeId>,
        body: NodeId,
    },
    /// `for (left in right)`; `left` is a one-declarator `Declaration`
    /// without initializer, or an assignment target.
    ForIn {
        left: NodeId,
        right: NodeId,
        body: NodeId,
    },
    /// `for (left of right)` or `for await (left of right)`.
    /// The right side is an AssignmentExpression.
    ForOf {
        asynchronous: bool,
        left: NodeId,
        right: NodeId,
        body: NodeId,
    },
    With {
        object: NodeId,
        body: NodeId,
    },
    While {
        test: NodeId,
        body: NodeId,
    },
    DoWhile {
        body: NodeId,
        test: NodeId,
    },
    Continue(Option<Atom>),
    Break(Option<Atom>),
    Return(Option<NodeId>),
    Throw(NodeId),
    /// `block` and `finalizer` are `Block`s, `handler` a `Catch`.
    Try {
        block: NodeId,
        handler: Option<NodeId>,
        finalizer: Option<NodeId>,
    },
    /// A Catch clause; its parameter is optional (§14.15).
    Catch {
        param: Option<NodeId>,
        body: NodeId,
    },
    Switch {
        discriminant: NodeId,
        cases: List,
    },
    /// A CaseClause, or the DefaultClause when `test` is `None`.
    Case {
        test: Option<NodeId>,
        body: List,
    },
    Labeled {
        label: Atom,
        body: NodeId,
    },
    Debugger,

    /// A function of any kind, declaration or expression.
    Function(Function),

    /// An IdentifierReference, or a BindingIdentifier where the place
    /// says (a parameter).
    Identifier(Atom),
    /// An IdentifierName as a property's key, not a reference.
    Name(Atom),
    /// A class's name is in scope even in the heritage expression.
    Class {
        declaration: bool,
        name: Option<Atom>,
        parent: Option<NodeId>,
        body: NodeId,
    },
    /// Private names are in scope only within the class body.
    ClassBody {
        constructor: NodeId,
        elements: List,
        private: List,
    },
    ClassElement {
        key: NodeId,
        computed: bool,
        static_: bool,
        value: NodeId,
    },
    Private(Atom),
    Super,
    This,
    Null,
    Boolean(bool),
    Number(f64),
    String(Text),
    /// Prefix and digits without separators or the trailing n.
    BigInt {
        radix: u8,
        digits: Text,
    },
    /// A regular expression literal: its body's span and its flags.
    RegExp {
        index: u32,
        body: Span,
        flags: Flags,
    },
    /// `quasis` are `TemplateElement`s, one more than `expressions`.
    Template {
        quasis: List,
        expressions: List,
    },
    /// A template's piece: its template value, absent in a tagged
    /// template where an escape has none (§13.2.8.6), and its raw value.
    TemplateElement {
        cooked: Option<Text>,
        raw: Text,
    },
    TaggedTemplate {
        tag: NodeId,
        quasi: NodeId,
    },
    /// Elements, a `Hole` for each elision.
    Array(List),
    Hole,
    /// A spread element, or a rest binding in a pattern.
    Spread {
        argument: NodeId,
        comma: bool,
    },
    /// `Property` nodes.
    Object(List),
    /// Reinterpreted literal. A binding pattern's root records its bound
    /// identifiers and whether it contains expressions (§8.2, §8.3).
    Pattern {
        object: bool,
        items: List,
        names: List,
        expressions: bool,
    },
    /// A PropertyDefinition: its key is a `Name`, `String`, `Number` or
    /// `BigInt`, or any expression when `computed`.
    Property {
        kind: PropertyKind,
        key: NodeId,
        value: NodeId,
        computed: bool,
    },
    Paren(NodeId),
    Sequence(List),
    Await(NodeId),
    Unary {
        op: UnaryOp,
        argument: NodeId,
    },
    Update {
        op: UpdateOp,
        prefix: bool,
        argument: NodeId,
    },
    Binary {
        op: BinaryOp,
        left: NodeId,
        right: NodeId,
    },
    Assign {
        op: AssignOp,
        target: NodeId,
        value: NodeId,
    },
    Conditional {
        test: NodeId,
        consequent: NodeId,
        alternate: NodeId,
    },
    /// A call; `optional` when it is `?.(…)`.
    Call {
        callee: NodeId,
        arguments: List,
        optional: bool,
    },
    /// `new callee(arguments)`; `new callee` has no arguments.
    New {
        callee: NodeId,
        arguments: List,
    },
    /// `object.property`, or `object?.property` when `optional`.
    Member {
        object: NodeId,
        property: Atom,
        optional: bool,
    },
    /// `object[index]`, or `object?.[index]` when `optional`.
    Index {
        object: NodeId,
        index: NodeId,
        optional: bool,
    },
    /// An OptionalChain's whole extent (§13.3.9): a `?.` inside it
    /// short-circuits to its end.
    Chain(NodeId),
    NewTarget,
    ImportMeta,
    ImportCall {
        phase: ImportPhase,
        argument: NodeId,
        options: Option<NodeId>,
    },
    Yield {
        value: Option<NodeId>,
        delegate: bool,
    },
    /// `()`, which stands only before `=>`; never in a finished tree.
    EmptyParens,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Function {
    pub kind: FunctionKind,
    pub generator: bool,
    pub is_async: bool,
    pub name: Option<Atom>,
    /// Formal parameters, including initializers and a final rest binding.
    pub params: List,
    /// The body's statements; an arrow's concise body is one expression.
    pub body: List,
    /// Whether the function's code is strict (§11.2.2).
    pub strict: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FunctionKind {
    Declaration,
    Expression,
    /// An arrow function whose body is a block.
    Arrow,
    /// An arrow function whose body is one expression (ConciseBody).
    ArrowExpression,
    Method,
    Getter,
    Setter,
    Constructor,
    Derived,
    DefaultDerived,
    Field,
    StaticBlock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeclKind {
    Var,
    Let,
    Const,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PropertyKind {
    /// `key: value`.
    Init,
    /// `key`, an IdentifierReference standing for `key: key`.
    Shorthand,
    /// `key() {}`; the value is a `Function`.
    Method,
    Get,
    Set,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnaryOp {
    Delete,
    Void,
    Typeof,
    Plus,
    Minus,
    BitNot,
    Not,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateOp {
    Increment,
    Decrement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BinaryOp {
    Coalesce,
    Or,
    And,
    BitOr,
    BitXor,
    BitAnd,
    Eq,
    NotEq,
    StrictEq,
    StrictNotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    Instanceof,
    In,
    Shl,
    Shr,
    UShr,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
}

impl BinaryOp {
    /// Binding power, higher binding tighter (§13.6 to §13.13); `??`
    /// shares `||`'s and may not mix with it or `&&` (§13.13).
    #[must_use]
    pub fn precedence(self) -> u8 {
        match self {
            BinaryOp::Coalesce | BinaryOp::Or => 1,
            BinaryOp::And => 2,
            BinaryOp::BitOr => 3,
            BinaryOp::BitXor => 4,
            BinaryOp::BitAnd => 5,
            BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::StrictEq | BinaryOp::StrictNotEq => 6,
            BinaryOp::Lt
            | BinaryOp::Gt
            | BinaryOp::LtEq
            | BinaryOp::GtEq
            | BinaryOp::Instanceof
            | BinaryOp::In => 7,
            BinaryOp::Shl | BinaryOp::Shr | BinaryOp::UShr => 8,
            BinaryOp::Add | BinaryOp::Sub => 9,
            BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => 10,
            BinaryOp::Exp => 11,
        }
    }

    /// The operator's spelling.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            BinaryOp::Coalesce => "??",
            BinaryOp::Or => "||",
            BinaryOp::And => "&&",
            BinaryOp::BitOr => "|",
            BinaryOp::BitXor => "^",
            BinaryOp::BitAnd => "&",
            BinaryOp::Eq => "==",
            BinaryOp::NotEq => "!=",
            BinaryOp::StrictEq => "===",
            BinaryOp::StrictNotEq => "!==",
            BinaryOp::Lt => "<",
            BinaryOp::Gt => ">",
            BinaryOp::LtEq => "<=",
            BinaryOp::GtEq => ">=",
            BinaryOp::Instanceof => "instanceof",
            BinaryOp::In => "in",
            BinaryOp::Shl => "<<",
            BinaryOp::Shr => ">>",
            BinaryOp::UShr => ">>>",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Rem => "%",
            BinaryOp::Exp => "**",
        }
    }
}

impl UnaryOp {
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            UnaryOp::Delete => "delete",
            UnaryOp::Void => "void",
            UnaryOp::Typeof => "typeof",
            UnaryOp::Plus => "+",
            UnaryOp::Minus => "-",
            UnaryOp::BitNot => "~",
            UnaryOp::Not => "!",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    And,
    Or,
    Coalesce,
}

impl AssignOp {
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            AssignOp::Assign => "=",
            AssignOp::Add => "+=",
            AssignOp::Sub => "-=",
            AssignOp::Mul => "*=",
            AssignOp::Div => "/=",
            AssignOp::Rem => "%=",
            AssignOp::Exp => "**=",
            AssignOp::Shl => "<<=",
            AssignOp::Shr => ">>=",
            AssignOp::UShr => ">>>=",
            AssignOp::BitAnd => "&=",
            AssignOp::BitOr => "|=",
            AssignOp::BitXor => "^=",
            AssignOp::And => "&&=",
            AssignOp::Or => "||=",
            AssignOp::Coalesce => "??=",
        }
    }
}

/// Static linkage attached to the strict body of a Module (§16.2).
pub struct Module {
    pub(crate) meta: Option<Atom>,
    pub(crate) requests: BudgetVec<Atom>,
    pub(crate) imports: BudgetVec<Import>,
    pub(crate) exports: BudgetVec<Export>,
}

impl Module {
    pub(crate) fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            meta: None,
            requests: BudgetVec::new(budget)?,
            imports: BudgetVec::new(budget)?,
            exports: BudgetVec::new(budget)?,
        })
    }
    /// Source order, including side-effect imports and repeated requests.
    #[must_use]
    pub fn requests(&self) -> &[Atom] {
        &self.requests
    }
    #[must_use]
    pub fn imports(&self) -> &[Import] {
        &self.imports
    }
    #[must_use]
    pub fn exports(&self) -> &[Export] {
        &self.exports
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Import {
    pub request: Atom,
    /// None imports the whole namespace.
    pub name: Option<Atom>,
    pub local: Atom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Export {
    /// None for a star export.
    pub name: Option<Atom>,
    pub binding: ExportBinding,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportBinding {
    Local(Atom),
    Indirect { request: Atom, name: Atom },
    Namespace(Atom),
    Star(Atom),
}

// Parser IDs stay flat. Only the directory and a partial block need
// replacement storage during growth.
const NODE_BLOCK: usize = 1024;

pub(crate) struct Nodes {
    blocks: BudgetVec<BudgetVec<Node>>,
    len: usize,
}

impl Nodes {
    pub(crate) fn budget(&self) -> &Budget {
        self.blocks.budget()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn capacity(&self) -> usize {
        self.blocks.split_last().map_or(0, |(last, full)| {
            full.len() * NODE_BLOCK + last.capacity().min(NODE_BLOCK)
        })
    }

    pub(crate) fn try_push(&mut self, node: Node) -> Result<(), BudgetError> {
        if self.len.is_multiple_of(NODE_BLOCK) && self.len == self.capacity() {
            let b = self.budget();
            let mut block = if self.blocks.is_empty() {
                BudgetVec::new(b)?
            } else {
                match td_alloc::BudgetVec::with_capacity(b, NODE_BLOCK) {
                    Ok(block) => block,
                    Err(BudgetError::Limit) => BudgetVec::new(b)?,
                    Err(e) => return Err(e),
                }
            };
            block.try_push(node)?;
            self.blocks.try_push(block)?;
        } else {
            self.blocks
                .get_mut(self.len / NODE_BLOCK)
                .ok_or(BudgetError::Overflow)?
                .try_push(node)?;
        }
        self.len += 1;
        Ok(())
    }

    fn clear(&mut self) {
        for block in self.blocks.iter_mut().take(self.len.div_ceil(NODE_BLOCK)) {
            block.clear();
        }
        self.len = 0;
    }

    fn get(&self, i: usize) -> Option<&Node> {
        self.blocks.get(i / NODE_BLOCK)?.get(i % NODE_BLOCK)
    }

    pub(crate) fn get_mut(&mut self, i: usize) -> Option<&mut Node> {
        self.blocks.get_mut(i / NODE_BLOCK)?.get_mut(i % NODE_BLOCK)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Node> {
        self.blocks
            .iter()
            .take(self.len.div_ceil(NODE_BLOCK))
            .flat_map(|b| b.iter())
    }
}

/// The tree's storage, the caller's to make, reuse and drop: each parse
/// clears it and fills it again, its growth charged to the budget it was
/// made from.
pub struct Ast {
    pub(crate) module: Option<Module>,
    pub(crate) regexes: BudgetVec<td_alloc::BudgetShared<RegExp>>,
    pub(crate) nodes: Nodes,
    pub(crate) lists: BudgetVec<NodeId>,
    pub(crate) units: BudgetVec<u16>,
    pub(crate) atoms: BudgetVec<Text>,
}

/// Immutable compiled literal or constructor result. No heap handles.
pub(crate) struct RegExp {
    pub source: BudgetVec<u16>,
    pub pattern: td_ecma_regex::Program,
}

impl Ast {
    /// Empty storage charged to `budget`.
    pub fn new(budget: &Budget) -> Result<Ast, BudgetError> {
        Ok(Ast {
            module: None,
            regexes: BudgetVec::new(budget)?,
            nodes: Nodes {
                blocks: BudgetVec::new(budget)?,
                len: 0,
            },
            lists: BudgetVec::new(budget)?,
            units: BudgetVec::new(budget)?,
            atoms: BudgetVec::new(budget)?,
        })
    }

    pub(crate) fn clear(&mut self) {
        self.module = None;
        self.regexes.clear();
        self.nodes.clear();
        self.lists.clear();
        self.units.clear();
        self.atoms.clear();
    }

    #[must_use]
    pub fn module(&self) -> Option<&Module> {
        self.module.as_ref()
    }

    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0 as usize)
    }

    /// The children a list names; empty when its run lies outside this
    /// tree (a list of another tree may name unrelated nodes).
    #[must_use]
    pub fn list(&self, list: List) -> &[NodeId] {
        let start = list.start as usize;
        self.lists
            .get(start..start.saturating_add(list.len as usize))
            .unwrap_or(&[])
    }

    /// A cooked value's code units.
    #[must_use]
    pub fn text(&self, text: Text) -> &[u16] {
        let start = text.start as usize;
        self.units
            .get(start..start.saturating_add(text.len as usize))
            .unwrap_or(&[])
    }

    /// An atom's name, as UTF-16 code units.
    #[must_use]
    pub fn atom(&self, atom: Atom) -> &[u16] {
        self.atoms
            .get(atom.0 as usize)
            .map_or(&[], |text| self.text(*text))
    }

    /// How many nodes the tree holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.len() == 0
    }

    /// How many distinct names the tree holds.
    #[must_use]
    pub fn atom_count(&self) -> usize {
        self.atoms.len()
    }
}
