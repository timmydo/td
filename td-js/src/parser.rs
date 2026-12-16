//! The parser (ECMA-262 §13 to §16.1, for the core subset td-js/DESIGN.md
//! names in "Parser"): tokens in, an `Ast` out, the early errors of that
//! subset found on the way.
//!
//! It never recurses. Each production that recursive descent would call
//! is a `Want` the loop starts, and what it would do on return is a
//! `Frame` pushed on an explicit stack, resumed with the child's result.
//! Binary operators are reduced over a stack of their own by precedence,
//! so a long chain of them is iterated, not nested. `depth` counts what
//! nests (brackets of every kind, prefix operators, the right of a
//! right-associative operator, statements inside statements) and refuses
//! past `MAX_NESTING`. Each token is lexed once under the goal the
//! grammar wants where it stands, and again at most a constant number of
//! times (td-js/DESIGN.md, "Parser", lists when); each step does constant
//! work beyond the tokens it takes and the list it finishes, so a parse
//! is linear in the source.

mod classes;
mod modules;
mod pattern;
use crate::ast::{
    AssignOp, Ast, Atom, BinaryOp, DeclKind, Function, FunctionKind, ImportPhase, Kind, List, Node,
    NodeId, PropertyKind, Text, UnaryOp, UpdateOp,
};
use crate::lexer::{Checkpoint, Goal, Lexer, Options};
use crate::scope::{
    AtomInfo, FnCtx, Label, LabelKind, LexKind, LexUndo, Mode, NameRec, Scope, VarUndo,
};
use crate::syntax_error::{Feature, ParseError, ParseErrorKind as K};
use crate::token::{Cooked, Part, Punct, Span, Token, TokenKind, Word, WordClass};
use pattern::Site;
use td_alloc::{Budget, BudgetError, BudgetVec};

/// How deeply constructs may nest (td-js/DESIGN.md, "Bounded work").
pub const MAX_NESTING: u32 = 1024;

type R<T> = Result<T, ParseError>;

/// What the caller says about the source. No default: the hash key is
/// the caller's to supply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParseOptions {
    /// The code is strict from its start (§11.2.2).
    pub strict: bool,
    /// The key of the name table's hash, from the host's random bits
    /// (td-js/DESIGN.md, "Bounded work", "Determinism"): a known key
    /// lets a source choose names that collide.
    pub hash_key: [u64; 2],
}

impl ParseOptions {
    /// Sloppy code, names hashed under `hash_key`.
    #[must_use]
    pub fn new(hash_key: [u64; 2]) -> ParseOptions {
        ParseOptions {
            strict: false,
            hash_key,
        }
    }
}

/// The parser's working storage, the caller's to make and reuse; each
/// parse clears it, its growth charged to the budget it was made from.
pub struct Scratch {
    private: BudgetVec<classes::PrivateEvent>,
    imports: BudgetVec<(Option<Atom>, Atom, Span)>,
    exports: BudgetVec<(Token, Atom, Atom)>,
    pub(crate) frames: BudgetVec<Frame>,
    pub(crate) stack: BudgetVec<NodeId>,
    pub(crate) ops: BudgetVec<OpEntry>,
    pub(crate) news: BudgetVec<u32>,
    pub(crate) table: BudgetVec<u32>,
    pub(crate) info: BudgetVec<AtomInfo>,
    pub(crate) scopes: BudgetVec<Scope>,
    pub(crate) lex_undo: BudgetVec<LexUndo>,
    pub(crate) var_undo: BudgetVec<VarUndo>,
    pub(crate) labels: BudgetVec<Label>,
    pub(crate) fns: BudgetVec<FnCtx>,
    pub(crate) params: BudgetVec<NameRec>,
    pub(crate) covers: BudgetVec<(NodeId, ParseError)>,
    pub(crate) work: Work,
}

/// What the last parse cost: tokens lexed (each re-lex counted), steps
/// of the parser's loop, and slots of the name table visited (probes and
/// rehashing).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Work {
    pub tokens: u64,
    pub steps: u64,
    pub probes: u64,
}

impl Scratch {
    pub fn new(budget: &Budget) -> Result<Scratch, BudgetError> {
        Ok(Scratch {
            private: BudgetVec::new(budget)?,
            imports: BudgetVec::new(budget)?,
            exports: BudgetVec::new(budget)?,
            frames: BudgetVec::new(budget)?,
            stack: BudgetVec::new(budget)?,
            ops: BudgetVec::new(budget)?,
            news: BudgetVec::new(budget)?,
            table: BudgetVec::new(budget)?,
            info: BudgetVec::new(budget)?,
            scopes: BudgetVec::new(budget)?,
            lex_undo: BudgetVec::new(budget)?,
            var_undo: BudgetVec::new(budget)?,
            labels: BudgetVec::new(budget)?,
            fns: BudgetVec::new(budget)?,
            params: BudgetVec::new(budget)?,
            covers: BudgetVec::new(budget)?,
            work: Work::default(),
        })
    }

    /// The last parse's cost.
    #[must_use]
    pub fn work(&self) -> Work {
        self.work
    }

    /// Clears the last parse's state in time proportional to what that
    /// parse built: a name table grown for more names than it held is let
    /// go, so a large parse does not make every later one zero it.
    fn clear(&mut self) {
        self.private.clear();
        self.imports.clear();
        self.exports.clear();
        self.frames.clear();
        self.stack.clear();
        self.ops.clear();
        self.news.clear();
        if self.table.len() > self.info.len().saturating_mul(4).max(64) {
            if let Ok(empty) = BudgetVec::new(self.table.budget()) {
                self.table = empty;
            }
        }
        for slot in self.table.iter_mut() {
            *slot = 0;
        }
        self.info.clear();
        self.scopes.clear();
        self.lex_undo.clear();
        self.var_undo.clear();
        self.labels.clear();
        self.fns.clear();
        self.params.clear();
        self.covers.clear();
        self.work = Work::default();
    }
}

/// Parses `source` as a Script (§16.1), filling `ast`; returns the
/// `Script` node.
pub fn parse_script(
    source: &[u8],
    options: &ParseOptions,
    ast: &mut Ast,
    scratch: &mut Scratch,
) -> Result<NodeId, ParseError> {
    parse_dynamic(source, options, ast, scratch, &[], EvalContext::default())
}

/// Parse a Module (§16.2). Its strict body is a Script node and
/// `ast.module()` holds its module requests and binding entries.
pub fn parse_module(
    source: &[u8],
    options: &ParseOptions,
    ast: &mut Ast,
    scratch: &mut Scratch,
) -> Result<NodeId, ParseError> {
    parse_dynamic(
        source,
        &ParseOptions {
            strict: true,
            ..*options
        },
        ast,
        scratch,
        &[],
        EvalContext {
            module: true,
            ..Default::default()
        },
    )
}

#[derive(Default, Clone, Copy)]
pub(crate) struct EvalContext {
    pub module: bool,
    pub direct: bool,
    pub target: bool,
    pub method: bool,
    pub derived: bool,
    pub no_arguments: bool,
}

pub(crate) fn parse_dynamic(
    source: &[u8],
    options: &ParseOptions,
    ast: &mut Ast,
    scratch: &mut Scratch,
    lone: &[(usize, u16)],
    eval: EvalContext,
) -> Result<NodeId, ParseError> {
    let previous = ast.module.take();
    ast.clear();
    scratch.clear();
    if eval.module {
        ast.module = Some(match previous {
            Some(mut m) => {
                m.requests.clear();
                m.imports.clear();
                m.exports.clear();
                m.meta = None;
                m
            }
            None => crate::ast::Module::new(ast.nodes.budget())?,
        });
    }
    let mut lexer = Lexer::new(
        source,
        Options {
            module: eval.module,
            strict: options.strict,
            hashbang: true,
        },
    )
    .map_err(|e| ParseError {
        kind: K::Lex(e.kind),
        span: e.span,
    })?;
    lexer.lone = lone;
    let mut parser = Parser {
        eval,
        lexer,
        ast,
        s: scratch,
        peeked: None,
        prev_end: 0,
        depth: 0,
        clock: 0,
        key: options.hash_key,
        options_strict: options.strict,
        trailing_comma: false,
        last_legacy: None,
        lex_strict: options.strict,
    };
    let result = parser.script(source.len()).and_then(|root| {
        // Direct eval can name the enclosing function's implicit binding.
        if (0..parser.ast.atom_count()).any(|i| parser.atom_is(Atom(i as u32), "eval")) {
            let start = parser.ast.units.len();
            for u in "arguments".encode_utf16() {
                parser.ast.units.try_push(u)?
            }
            parser.intern_cooked(start, Some(Word::Arguments))?;
        }
        Ok(root)
    });
    result.map_err(|mut e| {
        if e.kind == K::OutOfMemory && e.span.is_empty() {
            e.span = parser.here();
        }
        e
    })
}

/// The parser's state over one source.
pub(crate) struct Parser<'a, 's> {
    lexer: Lexer<'s>,
    pub(crate) ast: &'a mut Ast,
    pub(crate) s: &'a mut Scratch,
    peeked: Option<Peeked>,
    prev_end: u32,
    depth: u32,
    pub(crate) clock: u32,
    pub(crate) key: [u64; 2],
    pub(crate) eval: EvalContext,
    pub(crate) options_strict: bool,
    /// A cover's parenthesized list ended with a comma (§13.2.1).
    trailing_comma: bool,
    /// The legacy escape of the last string literal taken.
    last_legacy: Option<Span>,
    /// What the lexer was last told about strictness.
    lex_strict: bool,
}

#[derive(Clone, Copy)]
struct Peeked {
    token: Token,
    at: Checkpoint,
    goal: Goal,
    prev_end: u32,
}

/// A place to rewind to: the start of a token peeked.
#[derive(Clone, Copy)]
struct Mark {
    at: Checkpoint,
    prev_end: u32,
}

impl From<BudgetError> for ParseError {
    fn from(_: BudgetError) -> ParseError {
        ParseError {
            kind: K::OutOfMemory,
            span: Span::default(),
        }
    }
}

/// What to parse next.
#[derive(Clone, Copy, Debug)]
enum Want {
    /// Expression (§13.16): a comma list of AssignmentExpressions;
    /// `cover` inside a parenthesized cover (§13.2), where a trailing
    /// comma may close it.
    Expr { no_in: bool, cover: bool },
    /// AssignmentExpression (§13.15).
    Assign { no_in: bool },
    /// UnaryExpression and what it holds (§13.4, §13.5).
    Unary,
    /// PrimaryExpression (§13.2).
    Primary,
    /// A statement or, at `Place::Item`, a declaration.
    Stmt(Place),
    /// A list of statements up to its terminator.
    List(ListKind),
}

/// A child's result.
#[derive(Clone, Copy, Debug)]
enum Ret {
    Node(NodeId),
    List(List),
}

enum Step {
    Start(Want),
    Return(Ret),
}

/// Where a statement stands, which decides what declarations it may be.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Place {
    /// A StatementListItem.
    Item,
    /// An `if` statement's branch.
    IfBody,
    /// An iteration statement's body.
    LoopBody,
    /// A labelled statement's body, where the labelled statement is an
    /// item.
    LabelItem,
    /// A labelled statement's body inside a statement body.
    LabelBody,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ListKind {
    Script,
    Function,
    Block,
    Case,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Prefix {
    Await,
    Unary(UnaryOp),
    Update(UpdateOp),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OpEntry {
    left: NodeId,
    op: BinaryOp,
}

/// A member or call chain being extended (§13.3).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Suffix {
    /// Where this chain's pending `new`s start on `news`.
    news_base: u32,
    node: NodeId,
    /// A `?.` occurred: the chain is an OptionalChain.
    chain: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CallKind {
    New,
    Call { optional: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PropertyHead {
    Plain,
    Get,
    Set,
    Method(Mode),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ObjectState {
    start: u32,
    base: u32,
    proto: bool,
    cover: Option<ParseError>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DeclState {
    start: u32,
    kind: DeclKind,
    base: u32,
    in_for: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SwitchState {
    start: u32,
    discriminant: NodeId,
    base: u32,
    default_seen: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ForState {
    start: u32,
    asynchronous: bool,
    scoped: bool,
    starts_let: bool,
}

/// What a parent does with its child's result.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Frame {
    Class(classes::Continuation),
    Seq {
        start: u32,
        base: u32,
        no_in: bool,
        cover: bool,
    },
    Binary {
        start: u32,
        no_in: bool,
        ops_base: u32,
    },
    CondThen {
        start: u32,
        no_in: bool,
        test: NodeId,
    },
    CondElse {
        start: u32,
        test: NodeId,
        consequent: NodeId,
    },
    Yield {
        start: u32,
        delegate: bool,
    },
    AssignRhs {
        start: u32,
        op: AssignOp,
        target: NodeId,
    },
    Prefix {
        start: u32,
        op: Prefix,
    },
    ImportCall {
        start: u32,
        phase: ImportPhase,
    },
    ImportOptions {
        start: u32,
        phase: ImportPhase,
        argument: NodeId,
    },
    SuffixPrimary {
        news_base: u32,
    },
    Args {
        s: Suffix,
        base: u32,
        call: CallKind,
    },
    Index {
        s: Suffix,
        optional: bool,
    },
    Tagged {
        s: Suffix,
    },
    Paren {
        start: u32,
    },
    Array {
        start: u32,
        base: u32,
    },
    ObjectSpread {
        o: ObjectState,
    },
    PropKey {
        o: ObjectState,
        start: u32,
        kind: PropertyHead,
    },
    PropValue {
        o: ObjectState,
        start: u32,
        key: NodeId,
        computed: bool,
    },
    PropMethod {
        o: ObjectState,
        start: u32,
        key: NodeId,
        computed: bool,
        kind: PropertyKind,
    },
    Template {
        start: u32,
        base: u32,
        tagged: bool,
    },
    Spread {
        start: u32,
    },
    Formal {
        rest: Option<u32>,
    },
    Param {
        start: u32,
        base: u32,
        kind: FunctionKind,
        name: Option<Atom>,
    },
    FnBody {
        start: u32,
        kind: FunctionKind,
        name: Option<Atom>,
        params: List,
    },
    ArrowConcise {
        start: u32,
        params: List,
    },
    List {
        kind: ListKind,
        base: u32,
        prologue: bool,
    },
    LegacyBranch {
        start: u32,
    },
    BlockEnd {
        start: u32,
        scoped: bool,
    },
    ExprStmt {
        start: u32,
        place: Place,
    },
    Labeled {
        start: u32,
        label: Atom,
    },
    DeclPattern(DeclState),
    CatchPattern {
        start: u32,
        block: NodeId,
        catch_start: u32,
    },
    CoverName {
        o: ObjectState,
        key: NodeId,
        target: NodeId,
    },
    VarInit {
        d: DeclState,
        name: NodeId,
        name_start: u32,
    },
    IfTest {
        start: u32,
    },
    IfThen {
        start: u32,
        test: NodeId,
    },
    IfElse {
        start: u32,
        test: NodeId,
        consequent: NodeId,
    },
    WithObject {
        start: u32,
    },
    WithBody {
        start: u32,
        object: NodeId,
    },
    WhileTest {
        start: u32,
    },
    WhileBody {
        start: u32,
        test: NodeId,
    },
    DoBody {
        start: u32,
    },
    DoTest {
        start: u32,
        body: NodeId,
    },
    ForInit {
        f: ForState,
    },
    ForTest {
        f: ForState,
        init: Option<NodeId>,
    },
    ForUpdate {
        f: ForState,
        init: Option<NodeId>,
        test: Option<NodeId>,
    },
    ForBody {
        f: ForState,
        init: Option<NodeId>,
        test: Option<NodeId>,
        update: Option<NodeId>,
    },
    ForInRight {
        of: bool,
        f: ForState,
        left: NodeId,
    },
    ForInBody {
        of: bool,
        f: ForState,
        left: NodeId,
        right: NodeId,
    },
    ReturnArg {
        start: u32,
    },
    ThrowArg {
        start: u32,
    },
    TryBlock {
        start: u32,
    },
    CatchBody {
        start: u32,
        block: NodeId,
        catch_start: u32,
        param: Option<NodeId>,
    },
    Finally {
        start: u32,
        block: NodeId,
        handler: Option<NodeId>,
    },
    SwitchDisc {
        start: u32,
    },
    CaseTest {
        sw: SwitchState,
        start: u32,
    },
    ExportDeclaration {
        default: bool,
        span: Span,
    },
    DefaultExpression {
        span: Span,
    },
    CaseBody {
        sw: SwitchState,
        start: u32,
        test: Option<NodeId>,
    },
}

impl Frame {
    /// Whether the frame is a level of nesting `MAX_NESTING` counts.
    fn nests(&self) -> bool {
        matches!(
            self,
            Frame::Class(_)
                | Frame::CondThen { .. }
                | Frame::CondElse { .. }
                | Frame::Yield { .. }
                | Frame::AssignRhs { .. }
                | Frame::Prefix { .. }
                | Frame::ImportCall { .. }
                | Frame::ImportOptions { .. }
                | Frame::Args { .. }
                | Frame::Index { .. }
                | Frame::Paren { .. }
                | Frame::Array { .. }
                | Frame::ObjectSpread { .. }
                | Frame::PropKey { .. }
                | Frame::CoverName { .. }
                | Frame::PropValue { .. }
                | Frame::Template { .. }
                | Frame::Param { .. }
                | Frame::FnBody { .. }
                | Frame::ArrowConcise { .. }
                | Frame::LegacyBranch { .. }
                | Frame::BlockEnd { .. }
                | Frame::Labeled { .. }
                | Frame::IfThen { .. }
                | Frame::IfElse { .. }
                | Frame::WithBody { .. }
                | Frame::WhileBody { .. }
                | Frame::DoBody { .. }
                | Frame::ForBody { .. }
                | Frame::ForInBody { .. }
                | Frame::CaseBody { .. }
        )
    }
}

fn is_word(token: &Token, word: Word) -> bool {
    matches!(token.kind, TokenKind::Name { word: Some(w), escaped: false, .. } if w == word)
}

fn is_punct(token: &Token, punct: Punct) -> bool {
    token.kind == TokenKind::Punct(punct)
}

/// A Name that can be an Identifier in sloppy script code: not a
/// ReservedWord, except `yield` and `await` (§13.1).
fn is_identifier_name(token: &Token) -> bool {
    match token.kind {
        TokenKind::Name { word: None, .. } => true,
        TokenKind::Name { word: Some(w), .. } => {
            w.class() != WordClass::Reserved || matches!(w, Word::Yield | Word::Await)
        }
        _ => false,
    }
}

fn binary_op(token: &Token, no_in: bool) -> Option<BinaryOp> {
    Some(match token.kind {
        TokenKind::Punct(p) => match p {
            Punct::QuestionQuestion => BinaryOp::Coalesce,
            Punct::PipePipe => BinaryOp::Or,
            Punct::AmpAmp => BinaryOp::And,
            Punct::Pipe => BinaryOp::BitOr,
            Punct::Caret => BinaryOp::BitXor,
            Punct::Amp => BinaryOp::BitAnd,
            Punct::EqEq => BinaryOp::Eq,
            Punct::NotEq => BinaryOp::NotEq,
            Punct::EqEqEq => BinaryOp::StrictEq,
            Punct::NotEqEq => BinaryOp::StrictNotEq,
            Punct::Lt => BinaryOp::Lt,
            Punct::Gt => BinaryOp::Gt,
            Punct::LtEq => BinaryOp::LtEq,
            Punct::GtEq => BinaryOp::GtEq,
            Punct::Shl => BinaryOp::Shl,
            Punct::Shr => BinaryOp::Shr,
            Punct::UShr => BinaryOp::UShr,
            Punct::Plus => BinaryOp::Add,
            Punct::Minus => BinaryOp::Sub,
            Punct::Star => BinaryOp::Mul,
            Punct::Slash => BinaryOp::Div,
            Punct::Percent => BinaryOp::Rem,
            Punct::StarStar => BinaryOp::Exp,
            _ => return None,
        },
        TokenKind::Name {
            word: Some(Word::Instanceof),
            escaped: false,
            ..
        } => BinaryOp::Instanceof,
        TokenKind::Name {
            word: Some(Word::In),
            escaped: false,
            ..
        } if !no_in => BinaryOp::In,
        _ => return None,
    })
}

fn assign_op(token: &Token) -> Option<AssignOp> {
    let TokenKind::Punct(p) = token.kind else {
        return None;
    };
    Some(match p {
        Punct::Eq => AssignOp::Assign,
        Punct::PlusEq => AssignOp::Add,
        Punct::MinusEq => AssignOp::Sub,
        Punct::StarEq => AssignOp::Mul,
        Punct::SlashEq => AssignOp::Div,
        Punct::PercentEq => AssignOp::Rem,
        Punct::StarStarEq => AssignOp::Exp,
        Punct::ShlEq => AssignOp::Shl,
        Punct::ShrEq => AssignOp::Shr,
        Punct::UShrEq => AssignOp::UShr,
        Punct::AmpEq => AssignOp::BitAnd,
        Punct::PipeEq => AssignOp::BitOr,
        Punct::CaretEq => AssignOp::BitXor,
        Punct::AmpAmpEq => AssignOp::And,
        Punct::PipePipeEq => AssignOp::Or,
        Punct::QuestionQuestionEq => AssignOp::Coalesce,
        _ => return None,
    })
}

/// Whether a token lexed under `had` could lex otherwise under `want`.
fn goal_sensitive(kind: TokenKind, had: Goal, want: Goal) -> bool {
    (had.regexp != want.regexp
        && matches!(
            kind,
            TokenKind::Punct(Punct::Slash | Punct::SlashEq) | TokenKind::RegExp { .. }
        ))
        || (had.template_tail != want.template_tail
            && matches!(
                kind,
                TokenKind::Punct(Punct::RBrace)
                    | TokenKind::Template {
                        part: Part::Middle | Part::Tail,
                        ..
                    }
            ))
}

const DIV: Goal = Goal::DIV;
const REGEXP: Goal = Goal::REGEXP;

impl Parser<'_, '_> {
    // ---- the loop ----

    fn script(&mut self, len: usize) -> R<NodeId> {
        self.enter_function(
            None,
            None,
            if self.eval.module {
                Mode::Async
            } else {
                Mode::Ordinary
            },
        )?;
        let body = match self.run(Want::List(ListKind::Script))? {
            Ret::List(list) => list,
            Ret::Node(_) => return Err(self.internal()),
        };
        self.check_private()?;
        if self.eval.module {
            self.check_exports()?;
        }
        let strict = self.strict();
        let end = u32::try_from(len).map_err(|_| self.too_large())?;
        self.node(Kind::Script { body, strict }, Span { start: 0, end })
    }

    fn run(&mut self, first: Want) -> R<Ret> {
        let mut step = Step::Start(first);
        loop {
            self.s.work.steps = self.s.work.steps.saturating_add(1);
            step = match step {
                Step::Start(want) => self.start(want)?,
                Step::Return(ret) => {
                    let Some(frame) = self.s.frames.pop() else {
                        return Ok(ret);
                    };
                    if frame.nests() {
                        self.depth = self.depth.saturating_sub(1);
                    }
                    self.resume(frame, ret)?
                }
            };
        }
    }

    fn push_frame(&mut self, frame: Frame) -> R<()> {
        if frame.nests() {
            self.deeper()?;
        }
        self.s.frames.try_push(frame)?;
        Ok(())
    }

    fn deeper(&mut self) -> R<()> {
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_NESTING {
            return Err(self.error_here(K::TooDeep));
        }
        Ok(())
    }

    fn start(&mut self, want: Want) -> R<Step> {
        match want {
            Want::Expr { no_in, cover } => {
                let start = self.peek(REGEXP)?.span.start;
                let base = self.stack_len()?;
                self.push_frame(Frame::Seq {
                    start,
                    base,
                    no_in,
                    cover,
                })?;
                if cover {
                    self.cover_item(no_in)
                } else {
                    Ok(Step::Start(Want::Assign { no_in }))
                }
            }
            Want::Assign { no_in } => {
                let t = self.peek(REGEXP)?;
                let start = t.span.start;
                if is_word(&t, Word::Yield) && self.fn_ctx().is_some_and(|c| c.mode.is_generator())
                {
                    self.bump();
                    let Some(ctx) = self.s.fns.last_mut() else {
                        return Err(self.internal());
                    };
                    ctx.last_yield = Some(t.span);
                    let next = self.peek(REGEXP)?;
                    if next.newline_before
                        || matches!(
                            next.kind,
                            TokenKind::Eof
                                | TokenKind::Punct(
                                    Punct::Comma
                                        | Punct::Semicolon
                                        | Punct::RBrace
                                        | Punct::RBracket
                                        | Punct::RParen
                                        | Punct::Colon
                                )
                        )
                    {
                        return self.done(
                            Kind::Yield {
                                value: None,
                                delegate: false,
                            },
                            start,
                        );
                    }
                    let delegate = is_punct(&next, Punct::Star);
                    if delegate {
                        self.bump();
                    }
                    self.push_frame(Frame::Yield { start, delegate })?;
                    return Ok(Step::Start(Want::Assign { no_in }));
                }
                let ops_base = u32::try_from(self.s.ops.len()).map_err(|_| self.too_large())?;
                self.push_frame(Frame::Binary {
                    start,
                    no_in,
                    ops_base,
                })?;
                Ok(Step::Start(Want::Unary))
            }
            Want::Unary => self.start_unary(),
            Want::Primary => self.start_primary(),
            Want::Stmt(place) => self.start_statement(place),
            Want::List(kind) => {
                let base = self.stack_len()?;
                let prologue = matches!(kind, ListKind::Script | ListKind::Function);
                self.list_next(kind, base, prologue)
            }
        }
    }

    fn resume(&mut self, frame: Frame, ret: Ret) -> R<Step> {
        let value = match ret {
            Ret::Node(node) => node,
            Ret::List(list) => return self.resume_list(frame, list),
        };
        match frame {
            Frame::Yield { start, delegate } => self.done(
                Kind::Yield {
                    value: Some(value),
                    delegate,
                },
                start,
            ),
            Frame::Class(c) => self.resume_class(c, value),
            Frame::Seq {
                start,
                base,
                no_in,
                cover,
            } => self.resume_seq(start, base, no_in, cover, value),
            Frame::Binary {
                start,
                no_in,
                ops_base,
            } => self.resume_binary(start, no_in, ops_base, value),
            Frame::CondThen { start, no_in, test } => {
                self.expect(Punct::Colon, DIV)?;
                self.push_frame(Frame::CondElse {
                    start,
                    test,
                    consequent: value,
                })?;
                Ok(Step::Start(Want::Assign { no_in }))
            }
            Frame::CondElse {
                start,
                test,
                consequent,
            } => self.done(
                Kind::Conditional {
                    test,
                    consequent,
                    alternate: value,
                },
                start,
            ),
            Frame::AssignRhs { start, op, target } => {
                self.done(Kind::Assign { op, target, value }, start)
            }
            Frame::Prefix { start, op } => self.resume_prefix(start, op, value),
            Frame::ImportCall { start, phase } => {
                if is_punct(&self.peek(DIV)?, Punct::Comma) {
                    self.bump();
                    let next = self.peek(REGEXP)?;
                    if !is_punct(&next, Punct::RParen) {
                        self.push_frame(Frame::ImportOptions {
                            start,
                            phase,
                            argument: value,
                        })?;
                        return Ok(Step::Start(Want::Assign { no_in: false }));
                    }
                }
                self.expect(Punct::RParen, DIV)?;
                self.done(
                    Kind::ImportCall {
                        phase,
                        argument: value,
                        options: None,
                    },
                    start,
                )
            }
            Frame::ImportOptions {
                start,
                phase,
                argument,
            } => {
                if is_punct(&self.peek(DIV)?, Punct::Comma) {
                    self.bump();
                }
                self.expect(Punct::RParen, DIV)?;
                self.done(
                    Kind::ImportCall {
                        phase,
                        argument,
                        options: Some(value),
                    },
                    start,
                )
            }
            Frame::SuffixPrimary { news_base } => self.suffix_loop(Suffix {
                news_base,
                node: value,
                chain: false,
            }),
            Frame::Args { s, base, call } => self.resume_args(s, base, call, value),
            Frame::Index { s, optional } => {
                self.expect(Punct::RBracket, DIV)?;
                let start = self.start_of(s.node);
                let node = self.node_from(
                    Kind::Index {
                        object: s.node,
                        index: value,
                        optional,
                    },
                    start,
                )?;
                self.suffix_loop(Suffix { node, ..s })
            }
            Frame::Tagged { s } => {
                let start = self.start_of(s.node);
                let node = self.node_from(
                    Kind::TaggedTemplate {
                        tag: s.node,
                        quasi: value,
                    },
                    start,
                )?;
                self.suffix_loop(Suffix { node, ..s })
            }
            Frame::Spread { start } => {
                let comma = is_punct(&self.peek(DIV)?, Punct::Comma);
                self.done(
                    Kind::Spread {
                        argument: value,
                        comma,
                    },
                    start,
                )
            }
            Frame::Formal { rest } => {
                let next = self.peek(DIV)?;
                if let Some(start) = rest {
                    if !is_punct(&next, Punct::RParen) {
                        return Err(self.unexpected(&next));
                    }
                    return self.done(
                        Kind::Spread {
                            argument: value,
                            comma: false,
                        },
                        start,
                    );
                }
                if is_punct(&next, Punct::Eq) {
                    self.bump();
                    self.push_frame(Frame::AssignRhs {
                        start: self.span_of(value).start,
                        op: AssignOp::Assign,
                        target: value,
                    })?;
                    return Ok(Step::Start(Want::Assign { no_in: false }));
                }
                Ok(Step::Return(Ret::Node(value)))
            }
            Frame::Param {
                start,
                base,
                kind,
                name,
            } => {
                self.s.stack.try_push(value)?;
                let next = self.peek(DIV)?;
                if is_punct(&next, Punct::Comma) {
                    self.bump();
                    self.parameters(start, base, kind, name, true)
                } else {
                    self.parameters(start, base, kind, name, false)
                }
            }
            Frame::Paren { start } => self.resume_paren(start, value),
            Frame::Array { start, base } => {
                self.s.stack.try_push(value)?;
                let t = self.peek(DIV)?;
                if is_punct(&t, Punct::Comma) {
                    self.bump();
                    self.array_next(start, base)
                } else if is_punct(&t, Punct::RBracket) {
                    self.bump();
                    self.array_finish(start, base)
                } else {
                    Err(self.unexpected(&t))
                }
            }
            Frame::ObjectSpread { o } => {
                self.s.stack.try_push(value)?;
                self.object_after(o, None)
            }
            Frame::PropKey { o, start, kind } => {
                self.expect(Punct::RBracket, DIV)?;
                let step = self.after_key(o, start, kind, value, true, None)?;
                self.object_after(o, step)
            }
            Frame::PropValue {
                mut o,
                start,
                key,
                computed,
            } => {
                if !computed && self.is_proto(key) {
                    if o.proto && o.cover.is_none() {
                        o.cover = Some(ParseError {
                            kind: K::DuplicateProto,
                            span: self.span_of(key),
                        })
                    }
                    o.proto = true;
                }
                self.property(start, PropertyKind::Init, key, value, computed)?;
                self.object_after(o, None)
            }
            Frame::PropMethod {
                o,
                start,
                key,
                computed,
                kind,
            } => {
                self.property(start, kind, key, value, computed)?;
                self.object_after(o, None)
            }
            Frame::Template {
                start,
                base,
                tagged,
            } => {
                self.s.stack.try_push(value)?;
                let t = self.peek(Goal::TEMPLATE_TAIL)?;
                let part = match t.kind {
                    TokenKind::Template {
                        part: part @ (Part::Middle | Part::Tail),
                        ..
                    } => part,
                    _ => return Err(self.unexpected(&t)),
                };
                self.template_piece(&t, tagged)?;
                if part == Part::Middle {
                    self.push_frame(Frame::Template {
                        start,
                        base,
                        tagged,
                    })?;
                    Ok(Step::Start(Want::Expr {
                        no_in: false,
                        cover: false,
                    }))
                } else {
                    self.template_finish(start, base)
                }
            }
            Frame::ArrowConcise { start, params } => {
                let ctx = self.leave_function()?;
                let body = self.list_of_one(value)?;
                self.done(
                    Kind::Function(Function {
                        kind: FunctionKind::ArrowExpression,
                        name: None,
                        params,
                        body,
                        strict: ctx.strict,
                        generator: ctx.mode.is_generator(),
                        is_async: ctx.mode.is_async(),
                    }),
                    start,
                )
            }
            Frame::List {
                kind,
                base,
                prologue,
            } => self.resume_statement_list(kind, base, prologue, value),
            Frame::ExportDeclaration { default, span } => {
                self.export_declaration(value, default, span)
            }
            Frame::DefaultExpression { span } => self.default_expression(value, span),
            Frame::LegacyBranch { start } => {
                self.close_scope()?;
                let list = self.list_of_one(value)?;
                self.done(Kind::Block(list), start)
            }
            Frame::ExprStmt { start, place } => {
                self.resume_expression_statement(start, place, value)
            }
            Frame::Labeled { start, label } => {
                self.pop_label()?;
                self.done(Kind::Labeled { label, body: value }, start)
            }
            Frame::CoverName { o, key, target } => {
                let start = self.start_of(key);
                let init = self.node_from(
                    Kind::Assign {
                        target,
                        value,
                        op: AssignOp::Assign,
                    },
                    start,
                )?;
                self.property(start, PropertyKind::Init, key, init, false)?;
                self.object_after(o, None)
            }
            Frame::DeclPattern(d) => {
                self.pattern(value, Site::Declaration(d.kind))?;
                let t = self.peek(DIV)?;
                if is_punct(&t, Punct::Eq) {
                    self.bump();
                    self.push_frame(Frame::VarInit {
                        d,
                        name: value,
                        name_start: self.start_of(value),
                    })?;
                    Ok(Step::Start(Want::Assign { no_in: d.in_for }))
                } else if d.in_for && (is_word(&t, Word::In) || is_word(&t, Word::Of)) {
                    let decl = self.node(
                        Kind::Declarator {
                            name: value,
                            init: None,
                        },
                        self.span_of(value),
                    )?;
                    self.s.stack.try_push(decl)?;
                    self.declaration_end(d)
                } else {
                    Self::fail(K::MissingInitializer, self.span_of(value))
                }
            }
            Frame::CatchPattern {
                start,
                block,
                catch_start,
            } => {
                self.pattern(value, Site::Catch)?;
                self.expect(Punct::RParen, DIV)?;
                self.block(
                    Frame::CatchBody {
                        start,
                        block,
                        catch_start,
                        param: Some(value),
                    },
                    false,
                )
            }
            Frame::VarInit {
                d,
                name,
                name_start,
            } => {
                let declarator = self.node_from(
                    Kind::Declarator {
                        name,
                        init: Some(value),
                    },
                    name_start,
                )?;
                self.s.stack.try_push(declarator)?;
                self.declaration_next(d)
            }
            Frame::IfTest { start } => {
                self.expect(Punct::RParen, DIV)?;
                self.push_frame(Frame::IfThen { start, test: value })?;
                Ok(Step::Start(Want::Stmt(Place::IfBody)))
            }
            Frame::IfThen { start, test } => {
                let t = self.peek(REGEXP)?;
                if is_word(&t, Word::Else) {
                    self.bump();
                    self.push_frame(Frame::IfElse {
                        start,
                        test,
                        consequent: value,
                    })?;
                    Ok(Step::Start(Want::Stmt(Place::IfBody)))
                } else {
                    self.done(
                        Kind::If {
                            test,
                            consequent: value,
                            alternate: None,
                        },
                        start,
                    )
                }
            }
            Frame::IfElse {
                start,
                test,
                consequent,
            } => self.done(
                Kind::If {
                    test,
                    consequent,
                    alternate: Some(value),
                },
                start,
            ),
            Frame::WithObject { start } => {
                self.expect(Punct::RParen, DIV)?;
                self.push_frame(Frame::WithBody {
                    start,
                    object: value,
                })?;
                Ok(Step::Start(Want::Stmt(Place::LabelBody)))
            }
            Frame::WithBody { start, object } => self.done(
                Kind::With {
                    object,
                    body: value,
                },
                start,
            ),
            Frame::WhileTest { start } => {
                self.expect(Punct::RParen, DIV)?;
                self.enter_loop(false)?;
                self.push_frame(Frame::WhileBody { start, test: value })?;
                Ok(Step::Start(Want::Stmt(Place::LoopBody)))
            }
            Frame::WhileBody { start, test } => {
                self.leave_loop(false)?;
                self.done(Kind::While { test, body: value }, start)
            }
            Frame::DoBody { start } => {
                self.leave_loop(false)?;
                let t = self.peek(REGEXP)?;
                if !is_word(&t, Word::While) {
                    return Err(self.unexpected(&t));
                }
                self.bump();
                self.expect(Punct::LParen, DIV)?;
                self.push_frame(Frame::DoTest { start, body: value })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Frame::DoTest { start, body } => {
                self.expect(Punct::RParen, DIV)?;
                // §12.10 rule 1, its third case: a semicolon is inserted
                // after a do-while's `)` whatever follows.
                if is_punct(&self.peek(DIV)?, Punct::Semicolon) {
                    self.bump();
                }
                self.done(Kind::DoWhile { body, test: value }, start)
            }
            Frame::ForInit { f } => self.resume_for_init(f, value),
            Frame::ForTest { f, init } => self.for_after_test(f, init, Some(value)),
            Frame::ForUpdate { f, init, test } => self.for_body(f, init, test, Some(value)),
            Frame::ForBody {
                f,
                init,
                test,
                update,
            } => {
                self.leave_loop(false)?;
                if f.scoped {
                    self.close_scope()?;
                }
                self.done(
                    Kind::For {
                        init,
                        test,
                        update,
                        body: value,
                    },
                    f.start,
                )
            }
            Frame::ForInRight { f, left, of } => {
                self.expect(Punct::RParen, DIV)?;
                self.enter_loop(false)?;
                self.push_frame(Frame::ForInBody {
                    of,
                    f,
                    left,
                    right: value,
                })?;
                Ok(Step::Start(Want::Stmt(Place::LoopBody)))
            }
            Frame::ForInBody { f, left, right, of } => {
                self.leave_loop(false)?;
                if f.scoped {
                    self.close_scope()?;
                }
                let kind = if of {
                    Kind::ForOf {
                        asynchronous: f.asynchronous,
                        left,
                        right,
                        body: value,
                    }
                } else {
                    Kind::ForIn {
                        left,
                        right,
                        body: value,
                    }
                };
                self.done(kind, f.start)
            }
            Frame::ReturnArg { start } => {
                self.semicolon()?;
                self.done(Kind::Return(Some(value)), start)
            }
            Frame::ThrowArg { start } => {
                self.semicolon()?;
                self.done(Kind::Throw(value), start)
            }
            Frame::TryBlock { start } => self.resume_try(start, value),
            Frame::CatchBody {
                start,
                block,
                catch_start,
                param,
            } => {
                self.close_scope()?;
                let handler = self.node_from(Kind::Catch { param, body: value }, catch_start)?;
                if is_word(&self.peek(REGEXP)?, Word::Finally) {
                    self.finally(start, block, Some(handler))
                } else {
                    self.done(
                        Kind::Try {
                            block,
                            handler: Some(handler),
                            finalizer: None,
                        },
                        start,
                    )
                }
            }
            Frame::Finally {
                start,
                block,
                handler,
            } => self.done(
                Kind::Try {
                    block,
                    handler,
                    finalizer: Some(value),
                },
                start,
            ),
            Frame::SwitchDisc { start } => {
                self.expect(Punct::RParen, DIV)?;
                self.expect(Punct::LBrace, DIV)?;
                self.open_scope()?;
                self.enter_loop(true)?;
                let base = self.stack_len()?;
                self.cases_next(SwitchState {
                    start,
                    discriminant: value,
                    base,
                    default_seen: false,
                })
            }
            Frame::CaseTest { sw, start } => {
                self.expect(Punct::Colon, DIV)?;
                self.push_frame(Frame::CaseBody {
                    sw,
                    start,
                    test: Some(value),
                })?;
                Ok(Step::Start(Want::List(ListKind::Case)))
            }
            Frame::FnBody { .. } | Frame::BlockEnd { .. } | Frame::CaseBody { .. } => {
                Err(self.internal())
            }
        }
    }

    fn resume_list(&mut self, frame: Frame, list: List) -> R<Step> {
        match frame {
            Frame::FnBody {
                start,
                kind,
                name,
                params,
            } => {
                self.expect(Punct::RBrace, DIV)?;
                let ctx = self.leave_function()?;
                self.done(
                    Kind::Function(Function {
                        kind,
                        name,
                        params,
                        body: list,
                        strict: ctx.strict,
                        generator: ctx.mode.is_generator(),
                        is_async: ctx.mode.is_async(),
                    }),
                    start,
                )
            }
            Frame::BlockEnd { start, scoped } => {
                self.expect(Punct::RBrace, DIV)?;
                if scoped {
                    self.close_scope()?;
                }
                self.done(Kind::Block(list), start)
            }
            Frame::CaseBody { sw, start, test } => {
                let case = self.node_from(Kind::Case { test, body: list }, start)?;
                self.s.stack.try_push(case)?;
                self.cases_next(sw)
            }
            _ => Err(self.internal()),
        }
    }

    // ---- tokens ----

    /// The next token under `goal`, lexed again if it was lexed under a
    /// goal that reads it otherwise.
    fn peek(&mut self, goal: Goal) -> R<Token> {
        if let Some(p) = self.peeked {
            if p.goal == goal || !goal_sensitive(p.token.kind, p.goal, goal) {
                return Ok(p.token);
            }
            self.lexer.restore(p.at);
        }
        let at = self.lexer.checkpoint();
        self.s.work.tokens = self.s.work.tokens.saturating_add(1);
        let token = self.lexer.next_token(goal).map_err(|e| ParseError {
            kind: K::Lex(e.kind),
            span: e.span,
        })?;
        self.peeked = Some(Peeked {
            token,
            at,
            goal,
            prev_end: self.prev_end,
        });
        Ok(token)
    }

    /// Takes the token peeked.
    fn bump(&mut self) {
        if let Some(p) = self.peeked.take() {
            self.prev_end = p.token.span.end;
        }
    }

    /// Where the token peeked starts, to come back to it.
    fn mark(&self) -> Option<Mark> {
        self.peeked.map(|p| Mark {
            at: p.at,
            prev_end: p.prev_end,
        })
    }

    fn rewind(&mut self, mark: Mark) {
        self.lexer.restore(mark.at);
        self.prev_end = mark.prev_end;
        self.peeked = None;
    }

    /// Changes what the lexer refuses as strict code; a token already
    /// peeked is lexed again under it.
    pub(crate) fn set_strict(&mut self, strict: bool) {
        if strict == self.lex_strict {
            return;
        }
        if let Some(p) = self.peeked.take() {
            self.lexer.restore(p.at);
            self.prev_end = p.prev_end;
        }
        self.lex_strict = strict;
        self.lexer.set_strict(strict);
    }

    fn expect(&mut self, punct: Punct, goal: Goal) -> R<Token> {
        let t = self.peek(goal)?;
        if !is_punct(&t, punct) {
            return Err(self.unexpected(&t));
        }
        self.bump();
        Ok(t)
    }

    /// Ends a statement at `;`, or where §12.10 inserts one: before `}`,
    /// at the end, or before a token on a later line.
    fn semicolon(&mut self) -> R<()> {
        let t = self.peek(DIV)?;
        match t.kind {
            TokenKind::Punct(Punct::Semicolon) => {
                self.bump();
                Ok(())
            }
            TokenKind::Punct(Punct::RBrace) | TokenKind::Eof => Ok(()),
            _ if t.newline_before => Ok(()),
            _ => Err(self.unexpected(&t)),
        }
    }

    // ---- errors ----

    pub(crate) fn here(&self) -> Span {
        self.peeked.map_or(
            Span {
                start: self.prev_end,
                end: self.prev_end,
            },
            |p| p.token.span,
        )
    }

    fn error_here(&self, kind: K) -> ParseError {
        ParseError {
            kind,
            span: self.here(),
        }
    }

    fn unexpected(&self, t: &Token) -> ParseError {
        ParseError {
            kind: if t.kind == TokenKind::Eof {
                K::UnexpectedEnd
            } else {
                K::Unexpected
            },
            span: t.span,
        }
    }

    fn not_supported(feature: Feature, span: Span) -> ParseError {
        ParseError {
            kind: K::NotSupported(feature),
            span,
        }
    }

    fn fail<T>(kind: K, span: Span) -> R<T> {
        Err(ParseError { kind, span })
    }

    /// An invariant of the parser found broken; never expected, and an
    /// engine fault to the host, not a SyntaxError.
    pub(crate) fn internal(&self) -> ParseError {
        self.error_here(K::Internal)
    }

    pub(crate) fn too_large(&self) -> ParseError {
        self.error_here(K::TooLarge)
    }

    // ---- nodes ----

    fn node(&mut self, kind: Kind, span: Span) -> R<NodeId> {
        let id = u32::try_from(self.ast.nodes.len()).map_err(|_| self.too_large())?;
        self.ast.nodes.try_push(Node { kind, span })?;
        Ok(NodeId(id))
    }

    /// A node from `start` to the end of the last token taken.
    fn node_from(&mut self, kind: Kind, start: u32) -> R<NodeId> {
        let span = Span {
            start,
            end: self.prev_end,
        };
        self.node(kind, span)
    }

    fn done(&mut self, kind: Kind, start: u32) -> R<Step> {
        Ok(Step::Return(Ret::Node(self.node_from(kind, start)?)))
    }

    fn kind(&self, id: NodeId) -> Option<Kind> {
        self.ast.node(id).map(|n| n.kind)
    }

    fn span_of(&self, id: NodeId) -> Span {
        self.ast.node(id).map_or(Span::default(), |n| n.span)
    }

    fn start_of(&self, id: NodeId) -> u32 {
        self.span_of(id).start
    }

    fn stack_len(&self) -> R<u32> {
        u32::try_from(self.s.stack.len()).map_err(|_| self.too_large())
    }

    /// Moves the stack's entries from `base` up into a list.
    fn finish_list(&mut self, base: u32) -> R<List> {
        let start = u32::try_from(self.ast.lists.len()).map_err(|_| self.too_large())?;
        let items = self.s.stack.get(base as usize..).unwrap_or(&[]);
        let len = u32::try_from(items.len()).map_err(|_| self.too_large())?;
        self.ast.lists.try_extend_from_slice(items)?;
        self.s.stack.truncate(base as usize);
        Ok(List { start, len })
    }

    fn list_item(&self, list: List, i: u32) -> R<NodeId> {
        let index = list.start.saturating_add(i) as usize;
        match self.ast.lists.get(index) {
            Some(item) if i < list.len => Ok(*item),
            _ => Err(self.internal()),
        }
    }

    fn list_of_one(&mut self, node: NodeId) -> R<List> {
        let base = self.stack_len()?;
        self.s.stack.try_push(node)?;
        self.finish_list(base)
    }

    fn big_literal(&mut self, t: &Token, radix: u8) -> R<Kind> {
        let start = self.ast.units.len();
        let raw = self.lexer.text(t.span);
        self.ast.units.try_reserve(raw.len())?;
        for byte in raw.bytes().filter(|b| !matches!(b, b'_' | b'n')) {
            self.ast.units.try_push(u16::from(byte))?;
        }
        let digits = Text {
            start: u32::try_from(start).map_err(|_| self.too_large())?,
            len: u32::try_from(self.ast.units.len() - start).map_err(|_| self.too_large())?,
        };
        Ok(Kind::BigInt { radix, digits })
    }

    /// Writes a token's cooked value (or its raw one) into the pool.
    fn cook(&mut self, token: &Token, len: u32, raw: bool) -> R<Text> {
        let start = self.ast.units.len();
        let mut left = len as usize;
        while left > 0 {
            let n = left.min(64);
            self.ast
                .units
                .try_extend_from_slice([0u16; 64].get(..n).unwrap_or(&[]))?;
            left -= n;
        }
        let Some(out) = self.ast.units.get_mut(start..) else {
            return Err(self.internal());
        };
        let written = if raw {
            self.lexer.cook_raw(token, out)
        } else {
            self.lexer.cook(token, out)
        }
        .map_err(|e| ParseError {
            kind: K::Lex(e.kind),
            span: e.span,
        })?;
        self.ast.units.truncate(start.saturating_add(written));
        Ok(Text {
            start: u32::try_from(start).map_err(|_| self.too_large())?,
            len: u32::try_from(written).map_err(|_| self.too_large())?,
        })
    }

    fn regexp(&mut self, body: Span, flags: crate::Flags) -> R<u32> {
        use td_ecma_regex::{Error, Program, MAX_PATTERN};
        let budget = self.ast.regexes.budget();
        let mut source = BudgetVec::new(budget)?;
        for unit in self.lexer.pattern_units(body) {
            if source.len() == MAX_PATTERN {
                return Self::fail(K::TooLarge, body);
            }
            source.try_push(unit)?;
        }
        // Compile literals once. Limit the work spent resolving group names.
        let mut left = (source.len() + 1) * 64;
        let pattern = Program::compile(&source, flags, budget, &mut || {
            left = left.saturating_sub(1);
            left != 0
        })
        .map_err(|e| ParseError {
            span: body,
            kind: match e {
                Error::Storage(_) => K::OutOfMemory,
                Error::Syntax => K::InvalidRegExp,
                Error::TooLong | Error::Fuel => K::TooLarge,
                Error::InvalidState => K::Internal,
            },
        })?;
        let re = td_alloc::BudgetShared::new(budget, crate::ast::RegExp { source, pattern })?;
        let index = u32::try_from(self.ast.regexes.len()).map_err(|_| self.too_large())?;
        self.ast.regexes.try_push(re)?;
        Ok(index)
    }

    /// Interns a Name token's StringValue.
    fn intern(&mut self, token: &Token) -> R<Atom> {
        let (word, len) = match token.kind {
            TokenKind::Name { word, len, .. } => (word, len),
            _ => return Err(self.unexpected(token)),
        };
        let start = self.ast.units.len();
        self.cook(token, len, false)?;
        self.intern_cooked(start, word)
    }

    fn atom_is(&self, atom: Atom, text: &str) -> bool {
        let units = self.ast.atom(atom);
        units.len() == text.len()
            && units
                .iter()
                .zip(text.bytes())
                .all(|(&u, b)| u == u16::from(b))
    }

    fn is_proto(&self, key: NodeId) -> bool {
        const PROTO: &str = "__proto__";
        match self.kind(key) {
            Some(Kind::Name(atom)) => self.atom_is(atom, PROTO),
            Some(Kind::String(text)) => {
                let units = self.ast.text(text);
                units.len() == PROTO.len()
                    && units
                        .iter()
                        .zip(PROTO.bytes())
                        .all(|(&u, b)| u == u16::from(b))
            }
            _ => false,
        }
    }

    // ---- identifiers ----

    /// Checks a Name as an Identifier (§13.1.1); `binding` adds the rules
    /// of a BindingIdentifier.
    fn check_identifier(&mut self, t: &Token, binding: bool) -> R<()> {
        let TokenKind::Name { word, escaped, .. } = t.kind else {
            return Err(self.unexpected(t));
        };
        let Some(word) = word else {
            return Ok(());
        };
        let strict = self.strict();
        if self.fn_ctx().is_some_and(|c| {
            c.mode.is_generator() && word == Word::Yield
                || c.no_arguments && word == Word::Arguments
                || c.await_reserved && word == Word::Await
        }) {
            return Self::fail(K::Unexpected, t.span);
        }
        if word == Word::Await && self.eval.module {
            return Self::fail(K::Unexpected, t.span);
        }
        if word == Word::Await {
            // The cover may turn out to be an async arrow's parameters.
            self.note_await(t.span)?;
        }
        let kind = match word.class() {
            WordClass::Reserved => match word {
                Word::Yield if strict => Some(K::StrictReservedWord),
                Word::Yield | Word::Await => None,
                _ if escaped => Some(K::EscapedKeyword),
                _ if binding => Some(K::ReservedWord),
                _ => Some(K::Unexpected),
            },
            WordClass::StrictReserved if strict => Some(K::StrictReservedWord),
            WordClass::StrictReserved => None,
            WordClass::Contextual => {
                (binding && strict && matches!(word, Word::Eval | Word::Arguments))
                    .then_some(K::StrictEvalOrArguments)
            }
        };
        match kind {
            Some(kind) => Self::fail(kind, t.span),
            None => Ok(()),
        }
    }

    fn note_await(&mut self, span: Span) -> R<()> {
        let Some(ctx) = self.s.fns.last_mut() else {
            return Err(self.internal());
        };
        ctx.last_await = Some(span);
        Ok(())
    }

    /// Takes a BindingIdentifier (§13.1).
    fn binding(&mut self, t: &Token) -> R<Atom> {
        self.check_identifier(t, true)?;
        let atom = self.intern(t)?;
        self.bump();
        Ok(atom)
    }

    // ---- expressions ----

    fn resume_seq(
        &mut self,
        start: u32,
        base: u32,
        no_in: bool,
        cover: bool,
        value: NodeId,
    ) -> R<Step> {
        self.s.stack.try_push(value)?;
        let t = self.peek(DIV)?;
        let rest = cover && matches!(self.kind(value), Some(Kind::Spread { .. }));
        if rest && !is_punct(&t, Punct::RParen) {
            return Self::fail(K::InvalidArrowParameters, t.span);
        }
        if is_punct(&t, Punct::Comma) {
            self.bump();
            let next = self.peek(REGEXP)?;
            let finish = cover && is_punct(&next, Punct::RParen);
            if !finish {
                self.push_frame(Frame::Seq {
                    start,
                    base,
                    no_in,
                    cover,
                })?;
                return if cover {
                    self.cover_item(no_in)
                } else {
                    Ok(Step::Start(Want::Assign { no_in }))
                };
            }
            self.trailing_comma = true;
        }
        if rest {
            self.trailing_comma = true;
        }
        if self.s.stack.len() == base as usize + 1 {
            self.s.stack.pop();
            return Ok(Step::Return(Ret::Node(value)));
        }
        let list = self.finish_list(base)?;
        self.done(Kind::Sequence(list), start)
    }

    fn resume_binary(&mut self, start: u32, no_in: bool, ops_base: u32, value: NodeId) -> R<Step> {
        let t = self.peek(DIV)?;
        let Some(op) = binary_op(&t, no_in) else {
            let value = self.reduce(ops_base, 0, value)?;
            return self.after_binary(start, no_in, value);
        };
        if op == BinaryOp::Exp
            && matches!(self.kind(value), Some(Kind::Unary { .. } | Kind::Await(_)))
        {
            return Self::fail(K::UnaryBeforeExponent, self.span_of(value));
        }
        let left = self.reduce(ops_base, op.precedence(), value)?;
        self.s.ops.try_push(OpEntry { left, op })?;
        if op == BinaryOp::Exp {
            self.deeper()?;
        }
        self.bump();
        self.push_frame(Frame::Binary {
            start,
            no_in,
            ops_base,
        })?;
        Ok(Step::Start(Want::Unary))
    }

    /// Reduces the operators above `ops_base` that bind at least as
    /// tightly as one of `precedence` coming next (`**` binds to the
    /// right).
    fn reduce(&mut self, ops_base: u32, precedence: u8, mut right: NodeId) -> R<NodeId> {
        while self.s.ops.len() > ops_base as usize {
            let Some(top) = self.s.ops.last().copied() else {
                break;
            };
            let top_precedence = top.op.precedence();
            let right_assoc = top.op == BinaryOp::Exp && precedence == top_precedence;
            if top_precedence < precedence || right_assoc {
                break;
            }
            self.s.ops.pop();
            if top.op == BinaryOp::Exp {
                self.depth = self.depth.saturating_sub(1);
            }
            right = self.binary_node(top.op, top.left, right)?;
        }
        Ok(right)
    }

    fn binary_node(&mut self, op: BinaryOp, left: NodeId, right: NodeId) -> R<NodeId> {
        let mixes = |k: Option<Kind>, ops: &[BinaryOp]| matches!(k, Some(Kind::Binary { op, .. }) if ops.contains(&op));
        let (l, r) = (self.kind(left), self.kind(right));
        let bad = match op {
            BinaryOp::Coalesce => {
                mixes(l, &[BinaryOp::Or, BinaryOp::And]) || mixes(r, &[BinaryOp::Or, BinaryOp::And])
            }
            BinaryOp::Or | BinaryOp::And => {
                mixes(l, &[BinaryOp::Coalesce]) || mixes(r, &[BinaryOp::Coalesce])
            }
            _ => false,
        };
        let span = Span {
            start: self.start_of(left),
            end: self.span_of(right).end,
        };
        if bad {
            return Self::fail(K::MixedCoalesce, span);
        }
        self.node(Kind::Binary { op, left, right }, span)
    }

    fn after_binary(&mut self, start: u32, no_in: bool, value: NodeId) -> R<Step> {
        let t = self.peek(DIV)?;
        if is_punct(&t, Punct::Question) {
            self.bump();
            self.push_frame(Frame::CondThen {
                start,
                no_in,
                test: value,
            })?;
            return Ok(Step::Start(Want::Assign { no_in: false }));
        }
        if is_punct(&t, Punct::Arrow) {
            return self.arrow(start, no_in, value, &t);
        }
        if !t.newline_before && is_identifier_name(&t) && self.async_identifier(value) {
            let name = self.binding(&t)?;
            let param = self.node(Kind::Identifier(name), t.span)?;
            let params = self.list_of_one(param)?;
            let arrow = self.peek(DIV)?;
            if !is_punct(&arrow, Punct::Arrow) {
                return Err(self.unexpected(&arrow));
            }
            return self.arrow_body(start, no_in, params, Mode::Async, &arrow);
        }
        if let Some(op) = assign_op(&t) {
            self.check_target(value, op == AssignOp::Assign)?;
            self.bump();
            self.push_frame(Frame::AssignRhs {
                start,
                op,
                target: value,
            })?;
            return Ok(Step::Start(Want::Assign { no_in }));
        }
        Ok(Step::Return(Ret::Node(value)))
    }

    /// Refuses what cannot be assigned to (§13.15.1, §13.4.1): a target
    /// is a name, possibly parenthesized, or a property access outside
    /// an optional chain. An object or array literal before `=` is a
    /// destructuring pattern.
    fn check_target(&mut self, target: NodeId, plain: bool) -> R<()> {
        if plain && matches!(self.kind(target), Some(Kind::Object(_) | Kind::Array(_))) {
            return self.pattern(target, Site::Assignment);
        }
        self.simple_target(target)
    }

    fn simple_target(&self, target: NodeId) -> R<()> {
        let span = self.span_of(target);
        let mut id = target;
        loop {
            match self.kind(id) {
                Some(Kind::Paren(inner)) => {
                    id = inner;
                }
                Some(Kind::Identifier(atom)) => {
                    if self.strict()
                        && matches!(self.word(atom), Some(Word::Eval | Word::Arguments))
                    {
                        return Self::fail(K::StrictEvalOrArguments, span);
                    }
                    return Ok(());
                }
                Some(Kind::Member { .. } | Kind::Index { .. }) => return Ok(()),
                _ => return Self::fail(K::InvalidAssignmentTarget, span),
            }
        }
    }

    fn async_identifier(&self, id: NodeId) -> bool {
        matches!(self.kind(id), Some(Kind::Identifier(_)))
            && self.lexer.text(self.span_of(id)) == "async"
    }

    /// Read the cover as ArrowFormalParameters or AsyncArrowHead
    /// (§15.3, §15.9). Only an unescaped `async` with no intervening
    /// line break may introduce a parenthesized async arrow head.
    fn arrow(&mut self, start: u32, no_in: bool, value: NodeId, arrow: &Token) -> R<Step> {
        let (params, mode) = match self.kind(value) {
            Some(Kind::Call {
                callee,
                arguments,
                optional: false,
            }) if self.async_identifier(callee)
                && !self.lexer.newline_at(self.span_of(callee).end) =>
            {
                (arguments, Mode::Async)
            }
            Some(Kind::Identifier(_)) => (self.list_of_one(value)?, Mode::Ordinary),
            Some(Kind::EmptyParens) => (List::default(), Mode::Ordinary),
            Some(Kind::Paren(inner)) => {
                let params = match self.kind(inner) {
                    Some(Kind::Sequence(list)) => list,
                    _ => self.list_of_one(inner)?,
                };
                (params, Mode::Ordinary)
            }
            _ => return Self::fail(K::InvalidArrowParameters, self.span_of(value)),
        };
        self.arrow_body(start, no_in, params, mode, arrow)
    }

    fn arrow_body(
        &mut self,
        start: u32,
        no_in: bool,
        params: List,
        mode: Mode,
        arrow: &Token,
    ) -> R<Step> {
        if arrow.newline_before {
            return Self::fail(K::LineBreakBeforeArrow, arrow.span);
        }
        let parent = self.fn_ctx().ok_or_else(|| self.internal())?;
        let in_head = |s: &Span| s.start >= start;
        if let Some(span) = parent.last_yield.filter(in_head).or_else(|| {
            parent
                .last_await
                .filter(|s| in_head(s) && (mode.is_async() || parent.mode.is_async()))
        }) {
            return Self::fail(K::InvalidArrowParameters, span);
        }
        self.bump();
        self.enter_function(Some(FunctionKind::Arrow), None, mode)?;
        self.declare_parameters(params)?;
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::LBrace) {
            self.bump();
            self.push_frame(Frame::FnBody {
                start,
                kind: FunctionKind::Arrow,
                name: None,
                params,
            })?;
            Ok(Step::Start(Want::List(ListKind::Function)))
        } else {
            self.push_frame(Frame::ArrowConcise { start, params })?;
            Ok(Step::Start(Want::Assign { no_in }))
        }
    }

    fn spread_or_assignment(&mut self, no_in: bool) -> R<Step> {
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::Ellipsis) {
            self.bump();
            self.push_frame(Frame::Spread {
                start: t.span.start,
            })?;
        }
        Ok(Step::Start(Want::Assign { no_in }))
    }

    fn cover_item(&mut self, no_in: bool) -> R<Step> {
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::Ellipsis) {
            self.bump();
            self.push_frame(Frame::Spread {
                start: t.span.start,
            })?;
            let token = self.peek(REGEXP)?;
            if matches!(
                token.kind,
                TokenKind::Punct(Punct::LBracket | Punct::LBrace)
            ) {
                return Ok(Step::Start(Want::Primary));
            }
            let atom = self.binding(&token)?;
            return self.done(Kind::Identifier(atom), token.span.start);
        }
        Ok(Step::Start(Want::Assign { no_in }))
    }

    fn declare_parameters(&mut self, params: List) -> R<()> {
        let simple = self
            .ast
            .list(params)
            .iter()
            .all(|&n| matches!(self.kind(n), Some(Kind::Identifier(_))));
        let Some(ctx) = self.s.fns.last_mut() else {
            return Err(self.internal());
        };
        ctx.unique |= !simple;
        ctx.non_simple = !simple;
        for i in 0..params.len {
            let item = self.list_item(params, i)?;
            let target = match self.kind(item) {
                Some(Kind::Assign {
                    op: AssignOp::Assign,
                    target,
                    ..
                }) => target,
                Some(Kind::Spread {
                    argument,
                    comma: false,
                }) if i + 1 == params.len => argument,
                _ => item,
            };
            self.pattern(target, Site::Parameter)?;
        }
        Ok(())
    }

    fn resume_prefix(&mut self, start: u32, op: Prefix, argument: NodeId) -> R<Step> {
        match op {
            Prefix::Await => self.done(Kind::Await(argument), start),
            Prefix::Unary(op) => {
                if op == UnaryOp::Delete {
                    let mut id = argument;
                    while let Some(Kind::Paren(inner) | Kind::Chain(inner)) = self.kind(id) {
                        id = inner;
                    }
                    if matches!(self.kind(id), Some(Kind::Index {index,..}) if matches!(self.kind(index),Some(Kind::Private(_))))
                    {
                        return Self::fail(K::Unexpected, self.span_of(id));
                    }
                }
                if op == UnaryOp::Delete && self.strict() {
                    let mut id = argument;
                    while let Some(Kind::Paren(inner)) = self.kind(id) {
                        id = inner;
                    }
                    if matches!(self.kind(id), Some(Kind::Identifier(_))) {
                        return Self::fail(
                            K::StrictDelete,
                            Span {
                                start,
                                end: self.prev_end,
                            },
                        );
                    }
                }
                self.done(Kind::Unary { op, argument }, start)
            }
            Prefix::Update(op) => {
                self.check_target(argument, false)?;
                self.done(
                    Kind::Update {
                        op,
                        prefix: true,
                        argument,
                    },
                    start,
                )
            }
        }
    }

    fn start_unary(&mut self) -> R<Step> {
        let t = self.peek(REGEXP)?;
        if matches!(t.kind, TokenKind::PrivateName { .. }) {
            return self.private_in(t);
        }
        let op = match t.kind {
            TokenKind::Punct(Punct::Bang) => Some(Prefix::Unary(UnaryOp::Not)),
            TokenKind::Punct(Punct::Tilde) => Some(Prefix::Unary(UnaryOp::BitNot)),
            TokenKind::Punct(Punct::Plus) => Some(Prefix::Unary(UnaryOp::Plus)),
            TokenKind::Punct(Punct::Minus) => Some(Prefix::Unary(UnaryOp::Minus)),
            TokenKind::Punct(Punct::PlusPlus) => Some(Prefix::Update(UpdateOp::Increment)),
            TokenKind::Punct(Punct::MinusMinus) => Some(Prefix::Update(UpdateOp::Decrement)),
            TokenKind::Name {
                word: Some(w),
                escaped: false,
                ..
            } => match w {
                Word::Await if self.fn_ctx().is_some_and(|c| c.mode.is_async()) => {
                    self.note_await(t.span)?;
                    Some(Prefix::Await)
                }
                Word::Delete => Some(Prefix::Unary(UnaryOp::Delete)),
                Word::Void => Some(Prefix::Unary(UnaryOp::Void)),
                Word::Typeof => Some(Prefix::Unary(UnaryOp::Typeof)),
                _ => None,
            },
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            self.push_frame(Frame::Prefix {
                start: t.span.start,
                op,
            })?;
            return Ok(Step::Start(Want::Unary));
        }
        self.start_lhs()
    }

    /// LeftHandSideExpression (§13.3): the `new`s before its primary,
    /// then the primary, then the suffix loop.
    fn start_lhs(&mut self) -> R<Step> {
        let news_base = u32::try_from(self.s.news.len()).map_err(|_| self.too_large())?;
        loop {
            let t = self.peek(REGEXP)?;
            if !is_word(&t, Word::New) {
                break;
            }
            self.bump();
            let next = self.peek(DIV)?;
            if is_punct(&next, Punct::Dot) {
                self.bump();
                let target = self.peek(DIV)?;
                match target.kind {
                    TokenKind::Name {
                        word: Some(Word::Target),
                        escaped: false,
                        ..
                    } => self.bump(),
                    TokenKind::Name {
                        word: Some(Word::Target),
                        escaped: true,
                        ..
                    } => return Self::fail(K::EscapedKeyword, target.span),
                    _ => return Err(self.unexpected(&target)),
                }
                let span = Span {
                    start: t.span.start,
                    end: target.span.end,
                };
                if !self.fn_ctx().is_some_and(|f| f.new_target) {
                    return Self::fail(K::NewTargetOutside, span);
                }
                let node = self.node(Kind::NewTarget, span)?;
                return self.suffix_loop(Suffix {
                    news_base,
                    node,
                    chain: false,
                });
            }
            self.s.news.try_push(t.span.start)?;
            self.deeper()?;
        }
        self.push_frame(Frame::SuffixPrimary { news_base })?;
        Ok(Step::Start(Want::Primary))
    }

    fn start_primary(&mut self) -> R<Step> {
        let t = self.peek(REGEXP)?;
        let kind = match t.kind {
            TokenKind::Name { word, escaped, .. } => {
                if let (Some(w), false) = (word, escaped) {
                    let literal = match w {
                        Word::This => Some(Kind::This),
                        Word::Null => Some(Kind::Null),
                        Word::True => Some(Kind::Boolean(true)),
                        Word::False => Some(Kind::Boolean(false)),
                        Word::Function => {
                            self.bump();
                            return self.function_expression(t.span.start, false);
                        }
                        Word::Class => return self.class_start(t, false),
                        Word::Super => return self.super_expr(t),
                        Word::Import => {
                            // Only a module admits the meta-property.
                            self.bump();
                            let next = self.peek(DIV)?;
                            let phase = if is_punct(&next, Punct::Dot) {
                                self.bump();
                                let name = self.peek(DIV)?;
                                if self.eval.module
                                    && matches!(name.kind, TokenKind::Name { escaped: true, .. })
                                {
                                    let atom = self.intern(&name)?;
                                    if self.atom_is(atom, "meta") {
                                        return Self::fail(K::EscapedKeyword, name.span);
                                    }
                                }
                                let phase = match self.lexer.text(name.span) {
                                    "meta" if self.eval.module => {
                                        self.bump();
                                        self.mark_meta()?;
                                        return self.done(Kind::ImportMeta, t.span.start);
                                    }
                                    "source" => ImportPhase::Source,
                                    "defer" => ImportPhase::Defer,
                                    _ => return Err(self.unexpected(&name)),
                                };
                                self.bump();
                                phase
                            } else {
                                ImportPhase::Evaluation
                            };
                            let next = self.peek(DIV)?;
                            if is_punct(&next, Punct::LParen) {
                                if matches!(self.s.frames.last(), Some(Frame::SuffixPrimary { news_base })
                                    if self.s.news.len() > *news_base as usize)
                                {
                                    return Err(self.unexpected(&t));
                                }
                                self.bump();
                                self.push_frame(Frame::ImportCall {
                                    phase,
                                    start: t.span.start,
                                })?;
                                return Ok(Step::Start(Want::Assign { no_in: false }));
                            }
                            return Err(self.unexpected(&next));
                        }
                        _ => None,
                    };
                    if let Some(kind) = literal {
                        self.bump();
                        return self.done(kind, t.span.start);
                    }
                }
                self.check_identifier(&t, false)?;
                let atom = self.intern(&t)?;
                self.bump();
                if word == Some(Word::Async) && !escaped {
                    let next = self.peek(DIV)?;
                    if !next.newline_before && is_word(&next, Word::Function) {
                        self.bump();
                        return self.function_expression(t.span.start, true);
                    }
                }
                Kind::Identifier(atom)
            }
            TokenKind::Number { value, .. } => {
                self.bump();
                Kind::Number(value)
            }
            TokenKind::Str { len, legacy } => {
                let text = self.cook(&t, len, false)?;
                self.bump();
                self.last_legacy = legacy;
                Kind::String(text)
            }
            TokenKind::BigInt { radix } => {
                self.bump();
                self.big_literal(&t, radix)?
            }
            TokenKind::RegExp { body, flags } => {
                self.bump();
                let index = self.regexp(body, flags)?;
                Kind::RegExp { index, body, flags }
            }
            TokenKind::Template { .. } => return self.start_template(&t, false),
            TokenKind::Punct(Punct::LParen) => return self.start_paren(&t),
            TokenKind::Punct(Punct::LBracket) => {
                self.bump();
                let base = self.stack_len()?;
                return self.array_next(t.span.start, base);
            }
            TokenKind::Punct(Punct::LBrace) => {
                self.bump();
                let base = self.stack_len()?;
                return self.object_next(ObjectState {
                    start: t.span.start,
                    base,
                    proto: false,
                    cover: None,
                });
            }
            _ => return Err(self.unexpected(&t)),
        };
        self.done(kind, t.span.start)
    }

    fn start_paren(&mut self, open: &Token) -> R<Step> {
        self.bump();
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::RParen) {
            self.bump();
            // `()` stands only before `=>`.
            if !is_punct(&self.peek(DIV)?, Punct::Arrow) {
                return Self::fail(K::Unexpected, t.span);
            }
            return self.done(Kind::EmptyParens, open.span.start);
        }
        self.trailing_comma = false;
        self.push_frame(Frame::Paren {
            start: open.span.start,
        })?;
        Ok(Step::Start(Want::Expr {
            no_in: false,
            cover: true,
        }))
    }

    fn resume_paren(&mut self, start: u32, inner: NodeId) -> R<Step> {
        let close = self.expect(Punct::RParen, DIV)?;
        let trailing = core::mem::take(&mut self.trailing_comma);
        if trailing && !is_punct(&self.peek(DIV)?, Punct::Arrow) {
            return Self::fail(K::Unexpected, close.span);
        }
        self.done(Kind::Paren(inner), start)
    }

    fn array_next(&mut self, start: u32, base: u32) -> R<Step> {
        loop {
            let t = self.peek(REGEXP)?;
            match t.kind {
                TokenKind::Punct(Punct::RBracket) => {
                    self.bump();
                    return self.array_finish(start, base);
                }
                TokenKind::Punct(Punct::Comma) => {
                    self.bump();
                    let hole = self.node(Kind::Hole, t.span)?;
                    self.s.stack.try_push(hole)?;
                }
                _ => {
                    self.push_frame(Frame::Array { start, base })?;
                    return self.spread_or_assignment(false);
                }
            }
        }
    }

    fn array_finish(&mut self, start: u32, base: u32) -> R<Step> {
        let list = self.finish_list(base)?;
        self.done(Kind::Array(list), start)
    }

    /// The properties of an object literal up to its end (§13.2.5),
    /// iterated: a property that needs no nested parse is taken here.
    fn object_next(&mut self, o: ObjectState) -> R<Step> {
        loop {
            let t = self.peek(DIV)?;
            if is_punct(&t, Punct::RBrace) {
                self.bump();
                let list = self.finish_list(o.base)?;
                let node = self.node_from(Kind::Object(list), o.start)?;
                if let Some(error) = o.cover {
                    self.s.covers.try_push((node, error))?;
                }
                return Ok(Step::Return(Ret::Node(node)));
            }
            if let Some(step) = self.object_property(o, &t)? {
                return Ok(step);
            }
            self.object_separator()?;
        }
    }

    /// After a property: a `,`, or the `}` the loop takes.
    fn object_separator(&mut self) -> R<()> {
        let t = self.peek(DIV)?;
        match t.kind {
            TokenKind::Punct(Punct::Comma) => {
                self.bump();
                Ok(())
            }
            TokenKind::Punct(Punct::RBrace) => Ok(()),
            _ => Err(self.unexpected(&t)),
        }
    }

    /// One PropertyDefinition at `t`: the step that parses its nested
    /// part, or `None` when it is complete on the stack.
    fn object_property(&mut self, o: ObjectState, t: &Token) -> R<Option<Step>> {
        let start = t.span.start;
        match t.kind {
            TokenKind::Punct(Punct::Ellipsis) => {
                self.push_frame(Frame::ObjectSpread { o })?;
                self.spread_or_assignment(false).map(Some)
            }
            TokenKind::Punct(Punct::Star) => {
                self.bump();
                self.key(o, start, PropertyHead::Method(Mode::Generator))
            }
            TokenKind::Name {
                word: Some(w @ (Word::Get | Word::Set | Word::Async)),
                escaped: false,
                ..
            } => {
                let atom = self.intern(t)?;
                self.bump();
                let next = self.peek(DIV)?;
                let plain = matches!(
                    next.kind,
                    TokenKind::Punct(
                        Punct::Colon | Punct::LParen | Punct::Comma | Punct::RBrace | Punct::Eq
                    )
                );
                if plain || (w == Word::Async && next.newline_before) {
                    let key = self.node(Kind::Name(atom), t.span)?;
                    return self.after_key(o, start, PropertyHead::Plain, key, false, Some(*t));
                }
                match w {
                    Word::Get => self.key(o, start, PropertyHead::Get),
                    Word::Set => self.key(o, start, PropertyHead::Set),
                    _ => {
                        let mode = self.function_mode(true)?;
                        self.key(o, start, PropertyHead::Method(mode))
                    }
                }
            }
            _ => self.key(o, start, PropertyHead::Plain),
        }
    }

    /// A PropertyName (§13.2.5) and what follows it.
    fn key(&mut self, o: ObjectState, start: u32, kind: PropertyHead) -> R<Option<Step>> {
        let t = self.peek(DIV)?;
        let key = match t.kind {
            TokenKind::Name { .. } => {
                let atom = self.intern(&t)?;
                Kind::Name(atom)
            }
            TokenKind::Str { len, .. } => Kind::String(self.cook(&t, len, false)?),
            TokenKind::Number { value, .. } => Kind::Number(value),
            TokenKind::BigInt { radix } => self.big_literal(&t, radix)?,
            TokenKind::Punct(Punct::LBracket) => {
                self.bump();
                self.push_frame(Frame::PropKey { o, start, kind })?;
                return Ok(Some(Step::Start(Want::Assign { no_in: false })));
            }
            _ => return Err(self.unexpected(&t)),
        };
        self.bump();
        let key = self.node(key, t.span)?;
        let ident = matches!(t.kind, TokenKind::Name { .. }).then_some(t);
        self.after_key(o, start, kind, key, false, ident)
    }

    /// What follows a property's key: its value, its method or accessor,
    /// or nothing for a shorthand (`None`, the property on the stack).
    fn after_key(
        &mut self,
        o: ObjectState,
        start: u32,
        kind: PropertyHead,
        key: NodeId,
        computed: bool,
        ident: Option<Token>,
    ) -> R<Option<Step>> {
        let t = self.peek(DIV)?;
        if kind != PropertyHead::Plain || is_punct(&t, Punct::LParen) {
            let (kind, fkind, mode) = match kind {
                PropertyHead::Get => (PropertyKind::Get, FunctionKind::Getter, Mode::Ordinary),
                PropertyHead::Set => (PropertyKind::Set, FunctionKind::Setter, Mode::Ordinary),
                PropertyHead::Method(mode) => (PropertyKind::Method, FunctionKind::Method, mode),
                PropertyHead::Plain => (PropertyKind::Method, FunctionKind::Method, Mode::Ordinary),
            };
            self.push_frame(Frame::PropMethod {
                o,
                start,
                key,
                computed,
                kind,
            })?;
            return self.function_rest(fkind, start, None, mode).map(Some);
        }
        match t.kind {
            TokenKind::Punct(Punct::Colon) => {
                self.bump();
                self.push_frame(Frame::PropValue {
                    o,
                    start,
                    key,
                    computed,
                })?;
                Ok(Some(Step::Start(Want::Assign { no_in: false })))
            }
            TokenKind::Punct(Punct::Comma | Punct::RBrace) => {
                let Some(ident) = ident else {
                    return Err(self.unexpected(&t));
                };
                self.check_identifier(&ident, false)?;
                let Some(Kind::Name(atom)) = self.kind(key) else {
                    return Err(self.internal());
                };
                let value = self.node(Kind::Identifier(atom), ident.span)?;
                self.property(start, PropertyKind::Shorthand, key, value, false)?;
                Ok(None)
            }
            TokenKind::Punct(Punct::Eq) => {
                // CoverInitializedName: an IdentifierReference (§13.2.5),
                // which only a destructuring pattern takes (§13.2.5.1).
                let Some(ident) = ident else {
                    return Err(self.unexpected(&t));
                };
                self.check_identifier(&ident, false)?;
                let Some(Kind::Name(atom)) = self.kind(key) else {
                    return Err(self.internal());
                };
                let target = self.node(Kind::Identifier(atom), ident.span)?;
                let mut o = o;
                o.cover.get_or_insert(ParseError {
                    kind: K::Unexpected,
                    span: t.span,
                });
                self.bump();
                self.push_frame(Frame::CoverName { o, key, target })?;
                Ok(Some(Step::Start(Want::Assign { no_in: false })))
            }
            _ => Err(self.unexpected(&t)),
        }
    }

    /// Puts a finished property on the stack.
    fn property(
        &mut self,
        start: u32,
        kind: PropertyKind,
        key: NodeId,
        value: NodeId,
        computed: bool,
    ) -> R<()> {
        let property = self.node_from(
            Kind::Property {
                kind,
                key,
                value,
                computed,
            },
            start,
        )?;
        self.s.stack.try_push(property)?;
        Ok(())
    }

    /// Goes on with an object literal after a property a frame finished.
    fn object_after(&mut self, o: ObjectState, step: Option<Step>) -> R<Step> {
        if let Some(step) = step {
            return Ok(step);
        }
        self.object_separator()?;
        self.object_next(o)
    }

    /// A template literal from its first piece (§13.2.8); a tagged one
    /// keeps a piece whose escape has no value.
    fn start_template(&mut self, t: &Token, tagged: bool) -> R<Step> {
        let start = t.span.start;
        let base = self.stack_len()?;
        let TokenKind::Template { part, .. } = t.kind else {
            return Err(self.unexpected(t));
        };
        self.template_piece(t, tagged)?;
        match part {
            Part::NoSubstitution => self.template_finish(start, base),
            Part::Head => {
                self.push_frame(Frame::Template {
                    start,
                    base,
                    tagged,
                })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Part::Middle | Part::Tail => Err(self.unexpected(t)),
        }
    }

    fn template_piece(&mut self, t: &Token, tagged: bool) -> R<()> {
        let TokenKind::Template {
            cooked, raw_len, ..
        } = t.kind
        else {
            return Err(self.unexpected(t));
        };
        let cooked = match cooked {
            Cooked::Len(len) => Some(self.cook(t, len, false)?),
            Cooked::Invalid(span) if !tagged => return Self::fail(K::InvalidTemplateEscape, span),
            Cooked::Invalid(_) => None,
        };
        let raw = self.cook(t, raw_len, true)?;
        self.bump();
        let piece = self.node(Kind::TemplateElement { cooked, raw }, t.span)?;
        self.s.stack.try_push(piece)?;
        Ok(())
    }

    fn template_finish(&mut self, start: u32, base: u32) -> R<Step> {
        let first = u32::try_from(self.ast.lists.len()).map_err(|_| self.too_large())?;
        let items = self.s.stack.get(base as usize..).unwrap_or(&[]);
        let count = u32::try_from(items.len()).map_err(|_| self.too_large())?;
        for item in items.iter().step_by(2) {
            self.ast.lists.try_push(*item)?;
        }
        for item in items.iter().skip(1).step_by(2) {
            self.ast.lists.try_push(*item)?;
        }
        self.s.stack.truncate(base as usize);
        let quasis = count.div_ceil(2);
        let kind = Kind::Template {
            quasis: List {
                start: first,
                len: quasis,
            },
            expressions: List {
                start: first.saturating_add(quasis),
                len: count / 2,
            },
        };
        self.done(kind, start)
    }

    /// Extends a member or call chain (§13.3) until no suffix follows,
    /// then gives the pending `new`s no arguments and takes a postfix
    /// update (§13.4).
    fn suffix_loop(&mut self, mut s: Suffix) -> R<Step> {
        loop {
            let t = self.peek(DIV)?;
            let pending_new = self.s.news.len() > s.news_base as usize;
            match t.kind {
                TokenKind::Punct(Punct::Dot) => {
                    self.bump();
                    s.node = self.member(s.node, false)?;
                }
                TokenKind::Punct(Punct::QuestionDot) => {
                    if pending_new {
                        return Self::fail(K::OptionalChainInNew, t.span);
                    }
                    self.bump();
                    s.chain = true;
                    let next = self.peek(DIV)?;
                    match next.kind {
                        TokenKind::Punct(Punct::LParen) => {
                            if let Some(step) =
                                self.arguments(&mut s, CallKind::Call { optional: true })?
                            {
                                return Ok(step);
                            }
                        }
                        TokenKind::Punct(Punct::LBracket) => {
                            self.bump();
                            self.push_frame(Frame::Index { s, optional: true })?;
                            return Ok(Step::Start(Want::Expr {
                                no_in: false,
                                cover: false,
                            }));
                        }
                        TokenKind::Template { .. } => {
                            return Self::fail(K::TemplateInOptionalChain, next.span)
                        }
                        _ => s.node = self.member(s.node, true)?,
                    }
                }
                TokenKind::Punct(Punct::LBracket) => {
                    self.bump();
                    self.push_frame(Frame::Index { s, optional: false })?;
                    return Ok(Step::Start(Want::Expr {
                        no_in: false,
                        cover: false,
                    }));
                }
                TokenKind::Template { .. } => {
                    if s.chain {
                        return Self::fail(K::TemplateInOptionalChain, t.span);
                    }
                    self.push_frame(Frame::Tagged { s })?;
                    return self.start_template(&t, true);
                }
                TokenKind::Punct(Punct::LParen) => {
                    if pending_new && self.kind(s.node) == Some(Kind::Super) {
                        return Err(self.unexpected(&t));
                    }
                    let call = if pending_new {
                        CallKind::New
                    } else {
                        CallKind::Call { optional: false }
                    };
                    if let Some(step) = self.arguments(&mut s, call)? {
                        return Ok(step);
                    }
                }
                _ => break,
            }
        }
        let mut node = s.node;
        while self.s.news.len() > s.news_base as usize {
            let Some(start) = self.s.news.pop() else {
                break;
            };
            self.depth = self.depth.saturating_sub(1);
            node = self.node(
                Kind::New {
                    callee: node,
                    arguments: List::default(),
                },
                Span {
                    start,
                    end: self.span_of(node).end,
                },
            )?;
        }
        if s.chain {
            node = self.node(Kind::Chain(node), self.span_of(node))?;
        }
        let t = self.peek(DIV)?;
        let update = match t.kind {
            TokenKind::Punct(Punct::PlusPlus) => Some(UpdateOp::Increment),
            TokenKind::Punct(Punct::MinusMinus) => Some(UpdateOp::Decrement),
            _ => None,
        };
        if let (Some(op), false) = (update, t.newline_before) {
            self.check_target(node, false)?;
            self.bump();
            let start = self.start_of(node);
            node = self.node_from(
                Kind::Update {
                    op,
                    prefix: false,
                    argument: node,
                },
                start,
            )?;
        }
        Ok(Step::Return(Ret::Node(node)))
    }

    /// `.name` or `?.name`, the dot taken.
    fn member(&mut self, object: NodeId, optional: bool) -> R<NodeId> {
        let t = self.peek(DIV)?;
        if matches!(t.kind, TokenKind::PrivateName { .. }) {
            if self.kind(object) == Some(Kind::Super) {
                return Err(self.unexpected(&t));
            }
            let index = self.private_name(t, true)?;
            return self.node_from(
                Kind::Index {
                    object,
                    index,
                    optional,
                },
                self.start_of(object),
            );
        }
        match t.kind {
            TokenKind::Name { .. } => {}
            _ => return Err(self.unexpected(&t)),
        }
        let property = self.intern(&t)?;
        self.bump();
        let start = self.start_of(object);
        self.node_from(
            Kind::Member {
                object,
                property,
                optional,
            },
            start,
        )
    }

    /// Arguments (§13.3.8), at their `(`: the step that parses the first,
    /// or `None` when there are none and the call is made in `s`.
    fn arguments(&mut self, s: &mut Suffix, call: CallKind) -> R<Option<Step>> {
        self.expect(Punct::LParen, DIV)?;
        let base = self.stack_len()?;
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::RParen) {
            self.bump();
            self.call_finish(s, base, call)?;
            return Ok(None);
        }
        self.push_frame(Frame::Args { s: *s, base, call })?;
        self.spread_or_assignment(false).map(Some)
    }

    fn resume_args(&mut self, mut s: Suffix, base: u32, call: CallKind, value: NodeId) -> R<Step> {
        self.s.stack.try_push(value)?;
        let t = self.peek(DIV)?;
        let end = if is_punct(&t, Punct::Comma) {
            self.bump();
            let next = self.peek(REGEXP)?;
            is_punct(&next, Punct::RParen)
        } else if is_punct(&t, Punct::RParen) {
            true
        } else {
            return Err(self.unexpected(&t));
        };
        if !end {
            self.push_frame(Frame::Args { s, base, call })?;
            return self.spread_or_assignment(false);
        }
        self.bump();
        self.call_finish(&mut s, base, call)?;
        self.suffix_loop(s)
    }

    fn call_finish(&mut self, s: &mut Suffix, base: u32, call: CallKind) -> R<()> {
        let arguments = self.finish_list(base)?;
        s.node = match call {
            CallKind::New => {
                let Some(start) = self.s.news.pop() else {
                    return Err(self.internal());
                };
                self.depth = self.depth.saturating_sub(1);
                self.node_from(
                    Kind::New {
                        callee: s.node,
                        arguments,
                    },
                    start,
                )?
            }
            CallKind::Call { optional } => {
                let start = self.start_of(s.node);
                self.node_from(
                    Kind::Call {
                        callee: s.node,
                        arguments,
                        optional,
                    },
                    start,
                )?
            }
        };
        Ok(())
    }

    // ---- functions ----

    fn function_mode(&mut self, is_async: bool) -> R<Mode> {
        if is_punct(&self.peek(DIV)?, Punct::Star) {
            self.bump();
            Ok(if is_async {
                Mode::AsyncGenerator
            } else {
                Mode::Generator
            })
        } else {
            Ok(if is_async {
                Mode::Async
            } else {
                Mode::Ordinary
            })
        }
    }

    fn function_expression(&mut self, start: u32, is_async: bool) -> R<Step> {
        let mode = self.function_mode(is_async)?;
        let t = self.peek(DIV)?;
        let name = if let TokenKind::Name { word, .. } = t.kind {
            // The expression's own name follows the inner grammar,
            // unlike a declaration's name (§15.2, §15.5, §15.6, §15.8).
            let atom = match word {
                Some(Word::Await) if is_async || self.eval.module => {
                    return Self::fail(K::Unexpected, t.span)
                }
                Some(Word::Yield) if mode.is_generator() => {
                    return Self::fail(K::Unexpected, t.span)
                }
                Some(Word::Await) | Some(Word::Yield)
                    if word == Some(Word::Await) || !self.strict() =>
                {
                    let atom = self.intern(&t)?;
                    self.bump();
                    atom
                }
                _ => self.binding(&t)?,
            };
            Some(NameRec { atom, span: t.span })
        } else {
            None
        };
        self.function_rest(FunctionKind::Expression, start, name, mode)
    }

    /// A function's parameters and body, at its `(` (§15.1, §15.2,
    /// §15.4, §15.5, §15.6, §15.8).
    fn function_rest(
        &mut self,
        kind: FunctionKind,
        start: u32,
        name: Option<NameRec>,
        mode: Mode,
    ) -> R<Step> {
        self.expect(Punct::LParen, DIV)?;
        self.enter_function(Some(kind), name, mode)?;
        let base = self.stack_len()?;
        self.parameters(start, base, kind, name.map(|n| n.atom), false)
    }

    fn parameters(
        &mut self,
        start: u32,
        base: u32,
        kind: FunctionKind,
        name: Option<Atom>,
        comma: bool,
    ) -> R<Step> {
        let t = self.peek(REGEXP)?;
        let taken = self.s.stack.len() > base as usize;
        let end = is_punct(&t, Punct::RParen);
        if kind == FunctionKind::Getter && !end
            || kind == FunctionKind::Setter
                && (end && !taken || comma || is_punct(&t, Punct::Ellipsis))
        {
            return Self::fail(
                K::AccessorParameters,
                Span {
                    start,
                    end: t.span.end,
                },
            );
        }
        if !end {
            if taken && !comma {
                return Err(self.unexpected(&t));
            }
            self.push_frame(Frame::Param {
                start,
                base,
                kind,
                name,
            })?;
            let rest = if is_punct(&t, Punct::Ellipsis) {
                self.bump();
                Some(t.span.start)
            } else {
                None
            };
            self.push_frame(Frame::Formal { rest })?;
            let token = self.peek(REGEXP)?;
            if matches!(
                token.kind,
                TokenKind::Punct(Punct::LBracket | Punct::LBrace)
            ) {
                return Ok(Step::Start(Want::Primary));
            }
            let atom = self.binding(&token)?;
            return self.done(Kind::Identifier(atom), token.span.start);
        }
        self.bump();
        let params = self.finish_list(base)?;
        let ctx = self.fn_ctx().ok_or_else(|| self.internal())?;
        if let Some(span) = ctx
            .last_yield
            .or(ctx.last_await.filter(|_| ctx.mode.is_async()))
        {
            return Self::fail(K::Unexpected, span);
        }
        self.declare_parameters(params)?;
        self.expect(Punct::LBrace, DIV)?;
        self.push_frame(Frame::FnBody {
            start,
            kind,
            name,
            params,
        })?;
        Ok(Step::Start(Want::List(ListKind::Function)))
    }

    // ---- statements ----

    // Outer literals can still become patterns after a nested function.
    pub(crate) fn settle_covers(&mut self) -> R<()> {
        let base = self.fn_ctx().ok_or_else(|| self.internal())?.covers_base;
        for &(node, error) in self.s.covers.get(base..).ok_or_else(|| self.internal())? {
            if !matches!(self.kind(node), Some(Kind::Pattern { .. })) {
                return Err(error);
            }
        }
        self.s.covers.truncate(base);
        Ok(())
    }

    fn list_next(&mut self, kind: ListKind, base: u32, prologue: bool) -> R<Step> {
        self.settle_covers()?;
        let t = self.peek(REGEXP)?;
        let end = match kind {
            ListKind::Script => t.kind == TokenKind::Eof,
            ListKind::Function | ListKind::Block => is_punct(&t, Punct::RBrace),
            ListKind::Case => {
                is_punct(&t, Punct::RBrace) || is_word(&t, Word::Case) || is_word(&t, Word::Default)
            }
        };
        if end {
            let list = self.finish_list(base)?;
            return Ok(Step::Return(Ret::List(list)));
        }
        if t.kind == TokenKind::Eof {
            return Err(self.unexpected(&t));
        }
        self.push_frame(Frame::List {
            kind,
            base,
            prologue,
        })?;
        if self.eval.module && matches!(kind, ListKind::Script) {
            if is_word(&t, Word::Export) {
                return self.export_item(t);
            }
            if is_word(&t, Word::Import) {
                return self.import_item(t);
            }
        }
        Ok(Step::Start(Want::Stmt(Place::Item)))
    }

    fn resume_statement_list(
        &mut self,
        kind: ListKind,
        base: u32,
        mut prologue: bool,
        stmt: NodeId,
    ) -> R<Step> {
        self.s.stack.try_push(stmt)?;
        if prologue {
            // A directive is an ExpressionStatement that is a string
            // literal alone (§11.2.1).
            let directive = match self.kind(stmt) {
                Some(Kind::Expression(e)) => match self.ast.node(e) {
                    Some(Node {
                        kind: Kind::String(_),
                        span,
                    }) => Some(*span),
                    _ => None,
                },
                _ => None,
            };
            match directive {
                Some(span) => {
                    let text = self.lexer.text(span);
                    if text == "\"use strict\"" || text == "'use strict'" {
                        self.use_strict()?;
                    } else if let Some(legacy) = self.last_legacy {
                        if let Some(ctx) = self.s.fns.last_mut() {
                            if ctx.legacy.is_none() {
                                ctx.legacy = Some(legacy);
                            }
                        }
                    }
                }
                None => prologue = false,
            }
        }
        self.list_next(kind, base, prologue)
    }

    fn start_statement(&mut self, place: Place) -> R<Step> {
        let t = self.peek(REGEXP)?;
        let start = t.span.start;
        let keyword = match t.kind {
            TokenKind::Name {
                word: Some(w),
                escaped: false,
                ..
            } => Some(w),
            _ => None,
        };
        if matches!(
            t.kind,
            TokenKind::Name {
                word: Some(Word::Arguments),
                ..
            }
        ) && self.fn_ctx().is_some_and(|c| c.no_arguments)
        {
            // ContainsArguments excludes label identifiers.
            let label = self.intern(&t)?;
            self.bump();
            if !is_punct(&self.peek(DIV)?, Punct::Colon) {
                return Self::fail(K::Unexpected, t.span);
            }
            let n = self.node(Kind::Identifier(label), t.span)?;
            return self.resume_expression_statement(start, place, n);
        }
        match keyword {
            Some(Word::Do | Word::While | Word::For) => self.resolve_labels(LabelKind::Loop),
            _ if is_identifier_name(&t) => {}
            _ => self.resolve_labels(LabelKind::Other),
        }
        if is_punct(&t, Punct::LBrace) {
            self.bump();
            self.open_scope()?;
            self.push_frame(Frame::BlockEnd {
                start,
                scoped: true,
            })?;
            return Ok(Step::Start(Want::List(ListKind::Block)));
        }
        if is_punct(&t, Punct::Semicolon) {
            self.bump();
            return self.done(Kind::Empty, start);
        }
        let Some(word) = keyword else {
            return self.expression_statement(start, place);
        };
        match word {
            Word::Var => {
                self.bump();
                self.declaration(DeclKind::Var, start, false)
            }
            Word::Let => self.statement_let(&t, place),
            Word::Const => {
                if place != Place::Item {
                    return Self::fail(K::LexicalInStatement, t.span);
                }
                self.bump();
                self.declaration(DeclKind::Const, start, false)
            }
            Word::Function => self.function_declaration(&t, place, false),
            Word::Async => {
                let mark = self.mark().ok_or_else(|| self.internal())?;
                self.bump();
                let next = self.peek(DIV)?;
                if !next.newline_before && is_word(&next, Word::Function) {
                    self.function_declaration(&t, place, true)
                } else {
                    self.rewind(mark);
                    self.expression_statement(start, place)
                }
            }
            // A ClassDeclaration is a Declaration, never a Statement or
            // a LabelledItem (§14, §14.13).
            Word::Class if place != Place::Item => Self::fail(K::LexicalInStatement, t.span),
            Word::Class => self.class_start(t, true),
            Word::If => {
                self.bump();
                self.expect(Punct::LParen, DIV)?;
                self.push_frame(Frame::IfTest { start })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Word::While => {
                self.bump();
                self.expect(Punct::LParen, DIV)?;
                self.push_frame(Frame::WhileTest { start })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Word::Do => {
                self.bump();
                self.enter_loop(false)?;
                self.push_frame(Frame::DoBody { start })?;
                Ok(Step::Start(Want::Stmt(Place::LoopBody)))
            }
            Word::For => self.start_for(start),
            Word::Continue | Word::Break => self.jump(&t, word == Word::Break),
            Word::Return => {
                self.bump();
                if !self.fn_ctx().is_some_and(|f| f.function) {
                    return Self::fail(K::ReturnOutside, t.span);
                }
                let next = self.peek(REGEXP)?;
                let empty = next.newline_before
                    || matches!(
                        next.kind,
                        TokenKind::Punct(Punct::Semicolon | Punct::RBrace) | TokenKind::Eof
                    );
                if empty {
                    self.semicolon()?;
                    return self.done(Kind::Return(None), start);
                }
                self.push_frame(Frame::ReturnArg { start })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Word::Throw => {
                self.bump();
                let next = self.peek(REGEXP)?;
                if next.newline_before {
                    return Self::fail(K::LineBreakAfterThrow, next.span);
                }
                self.push_frame(Frame::ThrowArg { start })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Word::Try => {
                self.bump();
                self.block(Frame::TryBlock { start }, true)
            }
            Word::Switch => {
                self.bump();
                self.expect(Punct::LParen, DIV)?;
                self.push_frame(Frame::SwitchDisc { start })?;
                Ok(Step::Start(Want::Expr {
                    no_in: false,
                    cover: false,
                }))
            }
            Word::With => {
                if self.strict() {
                    Self::fail(K::StrictWith, t.span)
                } else {
                    self.bump();
                    self.expect(Punct::LParen, DIV)?;
                    self.push_frame(Frame::WithObject { start })?;
                    Ok(Step::Start(Want::Expr {
                        no_in: false,
                        cover: false,
                    }))
                }
            }
            Word::Debugger => {
                self.bump();
                self.semicolon()?;
                self.done(Kind::Debugger, start)
            }
            _ => self.expression_statement(start, place),
        }
    }

    /// A Block whose `{` is next, with `then` beneath its `BlockEnd`.
    fn block(&mut self, then: Frame, scoped: bool) -> R<Step> {
        let open = self.expect(Punct::LBrace, DIV)?;
        if scoped {
            self.open_scope()?;
        }
        self.push_frame(then)?;
        self.push_frame(Frame::BlockEnd {
            start: open.span.start,
            scoped,
        })?;
        Ok(Step::Start(Want::List(ListKind::Block)))
    }

    fn expression_statement(&mut self, start: u32, place: Place) -> R<Step> {
        self.push_frame(Frame::ExprStmt { start, place })?;
        Ok(Step::Start(Want::Expr {
            no_in: false,
            cover: false,
        }))
    }

    fn resume_expression_statement(&mut self, start: u32, place: Place, value: NodeId) -> R<Step> {
        if let Some(Kind::Identifier(label)) = self.kind(value) {
            let t = self.peek(DIV)?;
            if is_punct(&t, Punct::Colon) && self.start_of(value) == start {
                // LabelledStatement (§14.13).
                self.push_label(label, self.span_of(value))?;
                self.bump();
                self.push_frame(Frame::Labeled { start, label })?;
                let body = match place {
                    Place::Item | Place::LabelItem => Place::LabelItem,
                    _ => Place::LabelBody,
                };
                return Ok(Step::Start(Want::Stmt(body)));
            }
        }
        self.semicolon()?;
        self.done(Kind::Expression(value), start)
    }

    /// `let` at a statement's start: a LexicalDeclaration when a binding
    /// follows, else (sloppy code) an identifier (§14.3.1, §14.5).
    fn statement_let(&mut self, t: &Token, place: Place) -> R<Step> {
        let Some(mark) = self.mark() else {
            return Err(self.internal());
        };
        self.bump();
        let next = self.peek(DIV)?;
        let declaration = is_identifier_name(&next)
            || is_punct(&next, Punct::LBracket)
            || is_punct(&next, Punct::LBrace);
        if place == Place::Item && declaration {
            return self.declaration(DeclKind::Let, t.span.start, false);
        }
        if is_punct(&next, Punct::LBracket) {
            // ExpressionStatement's lookahead refuses `let [` (§14.5).
            return Self::fail(K::LexicalInStatement, t.span);
        }
        self.rewind(mark);
        self.expression_statement(t.span.start, place)
    }

    /// A VariableStatement or LexicalDeclaration, its keyword taken
    /// (§14.3); `in_for` in a `for` head, where `in` ends an initializer
    /// and no semicolon follows.
    fn declaration(&mut self, kind: DeclKind, start: u32, in_for: bool) -> R<Step> {
        let base = self.stack_len()?;
        self.declarator(DeclState {
            start,
            kind,
            base,
            in_for,
        })
    }

    /// The declarators from here to the declaration's end, iterated: one
    /// without an initializer is taken here.
    fn declarator(&mut self, d: DeclState) -> R<Step> {
        loop {
            let t = self.peek(DIV)?;
            if d.kind != DeclKind::Var
                && matches!(
                    t.kind,
                    TokenKind::Name {
                        word: Some(Word::Let),
                        ..
                    }
                )
            {
                return Self::fail(K::LetBinding, t.span);
            }
            if matches!(t.kind, TokenKind::Punct(Punct::LBracket | Punct::LBrace)) {
                self.push_frame(Frame::DeclPattern(d))?;
                return Ok(Step::Start(Want::Primary));
            }
            let name = self.binding(&t)?;
            match d.kind {
                DeclKind::Var => self.declare_var(name, t.span)?,
                DeclKind::Let => self.declare_lexical(name, LexKind::Let, t.span)?,
                DeclKind::Const => self.declare_lexical(name, LexKind::Const, t.span)?,
            }
            let name = self.node(Kind::Identifier(name), t.span)?;
            let next = self.peek(DIV)?;
            if is_punct(&next, Punct::Eq) {
                self.bump();
                self.push_frame(Frame::VarInit {
                    d,
                    name,
                    name_start: t.span.start,
                })?;
                return Ok(Step::Start(Want::Assign { no_in: d.in_for }));
            }
            if d.kind == DeclKind::Const && !d.in_for {
                return Self::fail(K::MissingInitializer, t.span);
            }
            let declarator = self.node(Kind::Declarator { name, init: None }, t.span)?;
            self.s.stack.try_push(declarator)?;
            if !is_punct(&self.peek(DIV)?, Punct::Comma) {
                return self.declaration_end(d);
            }
            self.bump();
        }
    }

    /// After a declarator a frame finished: the next, or the end.
    fn declaration_next(&mut self, d: DeclState) -> R<Step> {
        if is_punct(&self.peek(DIV)?, Punct::Comma) {
            self.bump();
            return self.declarator(d);
        }
        self.declaration_end(d)
    }

    fn declaration_end(&mut self, d: DeclState) -> R<Step> {
        let declarators = self.finish_list(d.base)?;
        if !d.in_for {
            self.semicolon()?;
        }
        self.done(
            Kind::Declaration {
                kind: d.kind,
                declarators,
            },
            d.start,
        )
    }

    fn function_declaration(&mut self, t: &Token, place: Place, is_async: bool) -> R<Step> {
        self.bump();
        if place != Place::Item {
            if self.strict()
                || is_async
                || !matches!(place, Place::IfBody | Place::LabelItem)
                || self.peek(DIV).is_ok_and(|n| is_punct(&n, Punct::Star))
            {
                return Self::fail(K::FunctionInStatement, t.span);
            }
            // B.3.3 treats each arm as its own implicit block.
            if place == Place::IfBody {
                self.open_scope()?;
                self.push_frame(Frame::LegacyBranch {
                    start: t.span.start,
                })?;
            }
        }
        let mode = self.function_mode(is_async)?;
        let n = self.peek(DIV)?;
        let atom = self.binding(&n)?;
        if self.at_function_top() && !(self.eval.module && self.s.fns.len() == 1) {
            self.declare_var(atom, n.span)?;
        } else {
            // Only a plain block function qualifies for Annex B.
            let kind = if mode == Mode::Ordinary {
                LexKind::Function
            } else {
                LexKind::Let
            };
            self.declare_lexical(atom, kind, n.span)?;
        }
        self.function_rest(
            FunctionKind::Declaration,
            t.span.start,
            Some(NameRec { atom, span: n.span }),
            mode,
        )
    }

    /// `break` or `continue` with its optional label (§14.8, §14.9).
    fn jump(&mut self, t: &Token, is_break: bool) -> R<Step> {
        self.bump();
        let next = self.peek(DIV)?;
        let mut label = None;
        if is_identifier_name(&next) && !next.newline_before {
            if !matches!(
                next.kind,
                TokenKind::Name {
                    word: Some(Word::Arguments),
                    ..
                }
            ) {
                self.check_identifier(&next, false)?;
            }
            let atom = self.intern(&next)?;
            self.bump();
            let kind = match self.find_label(atom) {
                Some(kind) => kind,
                None => return Self::fail(K::UndefinedLabel, next.span),
            };
            if !is_break && kind != LabelKind::Loop {
                return Self::fail(K::ContinueToNonLoop, next.span);
            }
            label = Some(atom);
        } else {
            let ctx = self.fn_ctx().copied();
            if is_break && !ctx.is_some_and(|c| c.breakables > 0) {
                return Self::fail(K::BreakOutside, t.span);
            }
            if !is_break && !ctx.is_some_and(|c| c.loops > 0) {
                return Self::fail(K::ContinueOutside, t.span);
            }
        }
        self.semicolon()?;
        let kind = if is_break {
            Kind::Break(label)
        } else {
            Kind::Continue(label)
        };
        self.done(kind, t.span.start)
    }

    /// A `for` statement, at its keyword (§14.7.4, §14.7.5).
    fn start_for(&mut self, start: u32) -> R<Step> {
        self.bump();
        let t = self.peek(DIV)?;
        let asynchronous = is_word(&t, Word::Await);
        if asynchronous {
            if !self.fn_ctx().is_some_and(|c| c.mode.is_async()) {
                return Err(self.unexpected(&t));
            }
            self.bump();
        }
        self.expect(Punct::LParen, DIV)?;
        let t = self.peek(REGEXP)?;
        let mut f = ForState {
            start,
            asynchronous,
            scoped: false,
            starts_let: is_word(&t, Word::Let),
        };
        if is_punct(&t, Punct::Semicolon) {
            return self.for_after_init(f, None);
        }
        if is_word(&t, Word::Var) {
            self.bump();
            self.push_frame(Frame::ForInit { f })?;
            return self.declaration(DeclKind::Var, t.span.start, true);
        }
        if is_word(&t, Word::Const) {
            self.bump();
            self.open_scope()?;
            f.scoped = true;
            self.push_frame(Frame::ForInit { f })?;
            return self.declaration(DeclKind::Const, t.span.start, true);
        }
        if is_word(&t, Word::Async) {
            let mark = self.mark().ok_or_else(|| self.internal())?;
            self.bump();
            let next = self.peek(DIV)?;
            if is_word(&next, Word::Of) {
                // Only for-await-of permits the bare target `async`.
                if asynchronous {
                    let name = self.intern(&t)?;
                    let init = self.node(Kind::Identifier(name), t.span)?;
                    return self.resume_for_init(f, init);
                }
                // An async arrow with parameter `of` can start a
                // three-clause for statement, but not a for-of.
                self.bump();
                let after = self.peek(DIV)?;
                if next.newline_before || !is_punct(&after, Punct::Arrow) || after.newline_before {
                    return Self::fail(K::InvalidAssignmentTarget, t.span);
                }
            }
            self.rewind(mark);
        }
        if is_word(&t, Word::Let) {
            let Some(mark) = self.mark() else {
                return Err(self.internal());
            };
            self.bump();
            let next = self.peek(DIV)?;
            if is_identifier_name(&next)
                || is_punct(&next, Punct::LBracket)
                || is_punct(&next, Punct::LBrace)
            {
                self.open_scope()?;
                f.scoped = true;
                self.push_frame(Frame::ForInit { f })?;
                return self.declaration(DeclKind::Let, t.span.start, true);
            }
            self.rewind(mark);
        }
        self.push_frame(Frame::ForInit { f })?;
        Ok(Step::Start(Want::Expr {
            no_in: true,
            cover: false,
        }))
    }

    fn resume_for_init(&mut self, f: ForState, init: NodeId) -> R<Step> {
        let t = self.peek(DIV)?;
        let declaration = match self.kind(init) {
            Some(Kind::Declaration { kind, declarators }) => Some((kind, declarators)),
            _ => None,
        };
        let of = is_word(&t, Word::Of);
        if f.asynchronous && !of {
            return Err(self.unexpected(&t));
        }
        if of || is_word(&t, Word::In) {
            match declaration {
                Some((kind, declarators)) => {
                    let first = self.ast.list(declarators).first().copied();
                    if declarators.len != 1 {
                        return Self::fail(K::ForInMultiple, self.span_of(init));
                    }
                    if let Some(Some(Kind::Declarator {
                        init: Some(initializer),
                        name,
                    })) = first.map(|d| self.kind(d))
                    {
                        if of
                            || kind != DeclKind::Var
                            || self.strict()
                            || !matches!(self.kind(name), Some(Kind::Identifier(_)))
                        {
                            return Self::fail(K::ForInInitializer, self.span_of(initializer));
                        }
                    }
                }
                None if of && f.starts_let => {
                    return Self::fail(K::InvalidAssignmentTarget, self.span_of(init));
                }
                None => self.check_target(init, true)?,
            }
            self.bump();
            self.push_frame(Frame::ForInRight { f, left: init, of })?;
            return Ok(Step::Start(if of {
                Want::Assign { no_in: false }
            } else {
                Want::Expr {
                    no_in: false,
                    cover: false,
                }
            }));
        }
        if let Some((DeclKind::Const, declarators)) = declaration {
            for i in 0..declarators.len {
                let d = self.list_item(declarators, i)?;
                if let Some(Kind::Declarator { init: None, .. }) = self.kind(d) {
                    return Self::fail(K::MissingInitializer, self.span_of(d));
                }
            }
        }
        self.for_after_init(f, Some(init))
    }

    fn for_after_init(&mut self, f: ForState, init: Option<NodeId>) -> R<Step> {
        if f.asynchronous {
            let t = self.peek(DIV)?;
            return Err(self.unexpected(&t));
        }
        self.expect(Punct::Semicolon, DIV)?;
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::Semicolon) {
            return self.for_after_test(f, init, None);
        }
        self.push_frame(Frame::ForTest { f, init })?;
        Ok(Step::Start(Want::Expr {
            no_in: false,
            cover: false,
        }))
    }

    fn for_after_test(
        &mut self,
        f: ForState,
        init: Option<NodeId>,
        test: Option<NodeId>,
    ) -> R<Step> {
        self.expect(Punct::Semicolon, DIV)?;
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::RParen) {
            return self.for_body(f, init, test, None);
        }
        self.push_frame(Frame::ForUpdate { f, init, test })?;
        Ok(Step::Start(Want::Expr {
            no_in: false,
            cover: false,
        }))
    }

    fn for_body(
        &mut self,
        f: ForState,
        init: Option<NodeId>,
        test: Option<NodeId>,
        update: Option<NodeId>,
    ) -> R<Step> {
        self.expect(Punct::RParen, DIV)?;
        self.enter_loop(false)?;
        self.push_frame(Frame::ForBody {
            f,
            init,
            test,
            update,
        })?;
        Ok(Step::Start(Want::Stmt(Place::LoopBody)))
    }

    fn resume_try(&mut self, start: u32, block: NodeId) -> R<Step> {
        let t = self.peek(REGEXP)?;
        if is_word(&t, Word::Catch) {
            self.bump();
            self.open_scope()?;
            let mut param = None;
            if is_punct(&self.peek(DIV)?, Punct::LParen) {
                self.bump();
                let p = self.peek(DIV)?;
                if matches!(p.kind, TokenKind::Punct(Punct::LBracket | Punct::LBrace)) {
                    self.push_frame(Frame::CatchPattern {
                        start,
                        block,
                        catch_start: t.span.start,
                    })?;
                    return Ok(Step::Start(Want::Primary));
                }
                let atom = self.binding(&p)?;
                self.declare_lexical(atom, LexKind::CatchParam, p.span)?;
                param = Some(self.node(Kind::Identifier(atom), p.span)?);
                self.expect(Punct::RParen, DIV)?;
            }
            return self.block(
                Frame::CatchBody {
                    start,
                    block,
                    catch_start: t.span.start,
                    param,
                },
                false,
            );
        }
        if is_word(&t, Word::Finally) {
            return self.finally(start, block, None);
        }
        Self::fail(K::TryWithoutHandler, t.span)
    }

    fn finally(&mut self, start: u32, block: NodeId, handler: Option<NodeId>) -> R<Step> {
        self.bump();
        self.block(
            Frame::Finally {
                start,
                block,
                handler,
            },
            true,
        )
    }

    fn cases_next(&mut self, mut sw: SwitchState) -> R<Step> {
        let t = self.peek(REGEXP)?;
        if is_punct(&t, Punct::RBrace) {
            self.bump();
            self.close_scope()?;
            self.leave_loop(true)?;
            let cases = self.finish_list(sw.base)?;
            return self.done(
                Kind::Switch {
                    discriminant: sw.discriminant,
                    cases,
                },
                sw.start,
            );
        }
        if is_word(&t, Word::Case) {
            self.bump();
            self.push_frame(Frame::CaseTest {
                sw,
                start: t.span.start,
            })?;
            return Ok(Step::Start(Want::Expr {
                no_in: false,
                cover: false,
            }));
        }
        if is_word(&t, Word::Default) {
            if sw.default_seen {
                return Self::fail(K::DuplicateDefault, t.span);
            }
            sw.default_seen = true;
            self.bump();
            self.expect(Punct::Colon, DIV)?;
            self.push_frame(Frame::CaseBody {
                sw,
                start: t.span.start,
                test: None,
            })?;
            return Ok(Step::Start(Want::List(ListKind::Case)));
        }
        Err(self.unexpected(&t))
    }
}
