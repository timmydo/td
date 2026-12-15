//! The parser's errors: a lexical error, an early error (ECMA-262's
//! SyntaxError before any code runs), a refusal of what td-js does not
//! parse yet, a bound reached, or an internal fault the host takes as an
//! engine fault, each with the span it was found at.

use crate::token::{ErrorKind, Span};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParseError {
    pub kind: ParseErrorKind,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseErrorKind {
    /// The lexer refused the text.
    Lex(ErrorKind),
    /// A token no production allows here, after automatic semicolon
    /// insertion had its say (§12.10).
    Unexpected,
    /// The source ended inside a construct.
    UnexpectedEnd,
    /// Syntax td-js does not parse yet ("To come" in the design).
    NotSupported(Feature),
    /// Nesting past `MAX_NESTING` (td-js/DESIGN.md, "Bounded work").
    TooDeep,
    /// The tree's storage was refused by its budget.
    OutOfMemory,
    /// A tree with more nodes, list entries or code units than a `u32`
    /// counts.
    TooLarge,
    /// An invariant of the parser found broken: an engine fault to the
    /// host (td-js/DESIGN.md, "Bounded work"), never a SyntaxError.
    Internal,

    /// A reserved word where an identifier must stand (§13.1.1).
    ReservedWord,
    /// A keyword spelled with a `\u` escape (§12.7.2, §13.1.1).
    EscapedKeyword,
    /// A word reserved in strict code used as an identifier there
    /// (§13.1.1).
    StrictReservedWord,
    /// `eval` or `arguments` bound or assigned in strict code (§13.1.1,
    /// §13.15.1).
    StrictEvalOrArguments,
    /// `delete` of a plain name in strict code (§13.5.1.1).
    StrictDelete,
    /// A `with` statement in strict code (§14.11.1).
    StrictWith,
    /// A function declaration where only a statement may stand
    /// (§14.6.1, §14.7.1.1, §14.13.1).
    FunctionInStatement,
    /// A lexical declaration where only a statement may stand.
    LexicalInStatement,
    /// A parameter named twice where the function takes unique ones
    /// (§15.1.1, §15.2.1, §15.3.1, §15.4.1).
    DuplicateParameter,
    /// A name declared twice in a scope that forbids it (§14.2.1,
    /// §14.12.1, §14.15.1, §15.2.1, §16.1.1).
    Redeclaration,
    /// `let` as a lexically declared name (§14.3.1.1).
    LetBinding,
    /// A `const` declaration without an initializer (§14.3.1.1).
    MissingInitializer,
    /// An initializer in a `for`-`in` or `for`-`of` head (§14.7.5.1).
    ForInInitializer,
    /// A `for`-`in` or `for`-`of` head declaring more than one binding (§14.7.5).
    ForInMultiple,
    /// An expression that cannot be assigned to (§13.15.1, §13.4.1,
    /// §14.7.5.1).
    InvalidAssignmentTarget,
    /// Parameters an arrow function cannot have (§15.3.1).
    InvalidArrowParameters,
    /// A line terminator between an arrow's parameters and `=>`
    /// (§15.3).
    LineBreakBeforeArrow,
    /// A line terminator between `throw` and its expression (§14.14).
    LineBreakAfterThrow,
    /// A unary operator's result as the left of `**` (§13.6).
    UnaryBeforeExponent,
    /// `??` mixed with `||` or `&&` without parentheses (§13.13).
    MixedCoalesce,
    /// An escape with no template value in an untagged template
    /// (§13.2.8.1).
    InvalidTemplateEscape,
    /// A template after an optional chain (§13.3.1.1).
    TemplateInOptionalChain,
    /// An optional chain as a `new` expression's callee (§13.3).
    OptionalChainInNew,
    /// `__proto__` given twice as `__proto__: value` (§13.2.5.1).
    DuplicateProto,
    /// A getter with parameters or a setter without exactly one
    /// (§15.4.1).
    AccessorParameters,
    /// Two `default` clauses in one `switch` (§14.12.1).
    DuplicateDefault,
    /// A label inside a statement it already labels (§14.13.1).
    DuplicateLabel,
    /// `break` or `continue` to a label not in reach (§14.8.1, §14.9.1).
    UndefinedLabel,
    /// `continue` to a label of a statement that is not a loop
    /// (§14.8.1).
    ContinueToNonLoop,
    /// `break` outside a loop or `switch` (§14.9.1).
    BreakOutside,
    /// `continue` outside a loop (§14.8.1).
    ContinueOutside,
    /// `return` outside a function (§16.1.1).
    ReturnOutside,
    /// `new.target` outside a function (§16.1.1).
    NewTargetOutside,
    /// `try` with neither `catch` nor `finally` (§14.15).
    TryWithoutHandler,
}

/// What td-js does not parse yet, each a later stage's (td-js/DESIGN.md,
/// "Stages", "Parser").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Feature {
    Classes,
    Generators,
    Async,
    Destructuring,
    /// Spread elements and arguments, rest parameters.
    Spread,
    DefaultParameters,
    Modules,
    Super,
    /// The `with` statement.
    With,
    /// Annex B's syntax: labelled and `if`-bodied function declarations,
    /// sloppy duplicate block functions, a `var` redeclaring a catch
    /// parameter, an initializer in a `for`-`in` head.
    AnnexB,
}

impl Feature {
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Feature::Classes => "classes are not supported yet",
            Feature::Generators => "generators are not supported yet",
            Feature::Async => "async functions are not supported yet",
            Feature::Destructuring => "destructuring is not supported yet",
            Feature::Spread => "spread and rest syntax are not supported yet",
            Feature::DefaultParameters => "default parameters are not supported yet",
            Feature::Modules => "modules are not supported yet",
            Feature::Super => "super is not supported yet",
            Feature::With => "with statements are not supported yet",
            Feature::AnnexB => "this legacy (Annex B) syntax is not supported yet",
        }
    }
}

impl ParseErrorKind {
    /// A short English description.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            ParseErrorKind::Lex(kind) => kind.message(),
            ParseErrorKind::Unexpected => "unexpected token",
            ParseErrorKind::UnexpectedEnd => "unexpected end of input",
            ParseErrorKind::NotSupported(feature) => feature.message(),
            ParseErrorKind::TooDeep => "nesting is deeper than the engine takes",
            ParseErrorKind::OutOfMemory => "out of memory while parsing",
            ParseErrorKind::TooLarge => "source makes a tree larger than the engine takes",
            ParseErrorKind::Internal => "internal parser fault",
            ParseErrorKind::ReservedWord => "reserved word used as an identifier",
            ParseErrorKind::EscapedKeyword => "keyword must not contain escapes",
            ParseErrorKind::StrictReservedWord => "reserved word in strict mode",
            ParseErrorKind::StrictEvalOrArguments => {
                "eval or arguments bound or assigned in strict mode"
            }
            ParseErrorKind::StrictDelete => "delete of an unqualified name in strict mode",
            ParseErrorKind::StrictWith => "with statement in strict mode",
            ParseErrorKind::FunctionInStatement => "function declaration not allowed here",
            ParseErrorKind::LexicalInStatement => "lexical declaration not allowed here",
            ParseErrorKind::DuplicateParameter => "duplicate parameter name",
            ParseErrorKind::Redeclaration => "name already declared in this scope",
            ParseErrorKind::LetBinding => "let cannot be a lexically bound name",
            ParseErrorKind::MissingInitializer => "missing initializer in const declaration",
            ParseErrorKind::ForInInitializer => "for-in or for-of loop head with an initializer",
            ParseErrorKind::ForInMultiple => {
                "for-in or for-of loop head declaring more than one name"
            }
            ParseErrorKind::InvalidAssignmentTarget => "invalid assignment target",
            ParseErrorKind::InvalidArrowParameters => "invalid arrow function parameters",
            ParseErrorKind::LineBreakBeforeArrow => "line break before =>",
            ParseErrorKind::LineBreakAfterThrow => "line break after throw",
            ParseErrorKind::UnaryBeforeExponent => "unary expression before ** needs parentheses",
            ParseErrorKind::MixedCoalesce => "?? mixed with || or && needs parentheses",
            ParseErrorKind::InvalidTemplateEscape => "invalid escape in untagged template",
            ParseErrorKind::TemplateInOptionalChain => "template after an optional chain",
            ParseErrorKind::OptionalChainInNew => "optional chain in a new expression",
            ParseErrorKind::DuplicateProto => "duplicate __proto__ property",
            ParseErrorKind::AccessorParameters => "wrong number of accessor parameters",
            ParseErrorKind::DuplicateDefault => "more than one default clause in switch",
            ParseErrorKind::DuplicateLabel => "label already declared",
            ParseErrorKind::UndefinedLabel => "undefined label",
            ParseErrorKind::ContinueToNonLoop => "continue to a label that is not a loop",
            ParseErrorKind::BreakOutside => "break outside a loop or switch",
            ParseErrorKind::ContinueOutside => "continue outside a loop",
            ParseErrorKind::ReturnOutside => "return outside a function",
            ParseErrorKind::NewTargetOutside => "new.target outside a function",
            ParseErrorKind::TryWithoutHandler => "try without catch or finally",
        }
    }
}
