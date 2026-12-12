//! Tokens, their spans and the lexer's errors.

/// The largest source the lexer takes, in UTF-8 bytes (td-js/DESIGN.md,
/// "Bounded work", `MAX_SOURCE`). Every span and every cooked length fits
/// a `u32` under it, and every cooked value is shorter than `MAX_STRING`.
pub const MAX_SOURCE: usize = 4 << 20;

/// A half-open range of byte offsets into the source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub(crate) fn new(start: usize, end: usize) -> Span {
        // Offsets are below MAX_SOURCE, checked when the lexer is made.
        Span {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            end: u32::try_from(end).unwrap_or(u32::MAX),
        }
    }

    /// The span's length in bytes.
    #[must_use]
    pub fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.end <= self.start
    }
}

/// One token: what it is, where it lies, and whether a line terminator
/// (bare, or inside a multi-line comment) came between it and the token
/// before, which automatic semicolon insertion and the `[no
/// LineTerminator here]` restrictions read (§12.10).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    pub newline_before: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TokenKind {
    /// An IdentifierName (§12.7). `word` classifies its StringValue when
    /// that is a reserved or contextual word; `escaped` says the source
    /// spelled it with a `\u` escape, which the parser holds against
    /// keywords (§13.1.1). `len` is the name's length in UTF-16 code
    /// units, what `Lexer::cook` writes.
    Name {
        word: Option<Word>,
        escaped: bool,
        len: u32,
    },
    /// A PrivateIdentifier, `#name` (§12.7); `len` counts the name
    /// without the `#`.
    PrivateName {
        escaped: bool,
        len: u32,
    },
    Punct(Punct),
    /// A NumericLiteral that is not a BigInt (§12.9.3), its value
    /// correctly rounded. `legacy` marks the forms strict code refuses.
    Number {
        value: f64,
        legacy: Option<Legacy>,
    },
    /// A BigInt literal; the span holds its digits (prefix, separators and
    /// the `n` suffix included), read in `radix` (2, 8, 10 or 16).
    BigInt {
        radix: u8,
    },
    /// A StringLiteral (§12.9.4); `len` is its value's length in UTF-16
    /// code units. `legacy` is the first legacy octal or `\8`/`\9` escape,
    /// which strict code refuses (§12.9.4.1), kept so a later "use strict"
    /// directive can refuse a string before it.
    Str {
        len: u32,
        legacy: Option<Span>,
    },
    /// A template's piece (§12.9.6). `cooked` is its template value's
    /// length, or the first escape that has none (§13.15.1: an error
    /// unless the template is tagged); `raw_len` its raw value's length.
    Template {
        part: Part,
        cooked: Cooked,
        raw_len: u32,
    },
    /// A RegularExpressionLiteral (§12.9.5): its body's span and its
    /// flags, which are already checked; the body's pattern is checked by
    /// td-ecma-regex.
    RegExp {
        body: Span,
        flags: Flags,
    },
    Eof,
}

/// The forms of numeric literal strict code refuses (§12.9.3.1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Legacy {
    /// LegacyOctalIntegerLiteral, `017`.
    Octal,
    /// NonOctalDecimalIntegerLiteral, `019`.
    NonOctalDecimal,
}

/// Which piece of a template a token is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    /// `` `…` ``
    NoSubstitution,
    /// `` `…${ ``
    Head,
    /// `}…${`
    Middle,
    /// `` }…` ``
    Tail,
}

/// A template piece's cooked value: its length, or the escape that has
/// no value (a NotEscapeSequence, §12.9.6).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cooked {
    Len(u32),
    Invalid(Span),
}

/// A regular expression's flags (§22.2.3.1), one bit each.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flags(pub u8);

impl Flags {
    pub const HAS_INDICES: u8 = 1 << 0; // d
    pub const GLOBAL: u8 = 1 << 1; // g
    pub const IGNORE_CASE: u8 = 1 << 2; // i
    pub const MULTILINE: u8 = 1 << 3; // m
    pub const DOT_ALL: u8 = 1 << 4; // s
    pub const UNICODE: u8 = 1 << 5; // u
    pub const UNICODE_SETS: u8 = 1 << 6; // v
    pub const STICKY: u8 = 1 << 7; // y

    pub(crate) fn bit(c: char) -> Option<u8> {
        Some(match c {
            'd' => Flags::HAS_INDICES,
            'g' => Flags::GLOBAL,
            'i' => Flags::IGNORE_CASE,
            'm' => Flags::MULTILINE,
            's' => Flags::DOT_ALL,
            'u' => Flags::UNICODE,
            'v' => Flags::UNICODE_SETS,
            'y' => Flags::STICKY,
            _ => return None,
        })
    }

    #[must_use]
    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// Punctuators (§12.8), DivPunctuator and RightBracePunctuator included.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Punct {
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Ellipsis,
    Semicolon,
    Comma,
    Lt,
    Gt,
    LtEq,
    GtEq,
    EqEq,
    NotEq,
    EqEqEq,
    NotEqEq,
    Plus,
    Minus,
    Star,
    Percent,
    StarStar,
    PlusPlus,
    MinusMinus,
    Shl,
    Shr,
    UShr,
    Amp,
    Pipe,
    Caret,
    Bang,
    Tilde,
    AmpAmp,
    PipePipe,
    QuestionQuestion,
    Question,
    QuestionDot,
    Colon,
    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    PercentEq,
    StarStarEq,
    ShlEq,
    ShrEq,
    UShrEq,
    AmpEq,
    PipeEq,
    CaretEq,
    AmpAmpEq,
    PipePipeEq,
    QuestionQuestionEq,
    Arrow,
    Slash,
    SlashEq,
}

/// Every punctuator but `?.`, which needs a lookahead, longest first so
/// the first match is the longest (§12: the longest possible token).
pub(crate) const PUNCTUATORS: &[(&[u8], Punct)] = &[
    (b">>>=", Punct::UShrEq),
    (b"...", Punct::Ellipsis),
    (b"===", Punct::EqEqEq),
    (b"!==", Punct::NotEqEq),
    (b"**=", Punct::StarStarEq),
    (b"<<=", Punct::ShlEq),
    (b">>=", Punct::ShrEq),
    (b">>>", Punct::UShr),
    (b"&&=", Punct::AmpAmpEq),
    (b"||=", Punct::PipePipeEq),
    (b"??=", Punct::QuestionQuestionEq),
    (b"<=", Punct::LtEq),
    (b">=", Punct::GtEq),
    (b"==", Punct::EqEq),
    (b"!=", Punct::NotEq),
    (b"**", Punct::StarStar),
    (b"++", Punct::PlusPlus),
    (b"--", Punct::MinusMinus),
    (b"<<", Punct::Shl),
    (b">>", Punct::Shr),
    (b"&&", Punct::AmpAmp),
    (b"||", Punct::PipePipe),
    (b"??", Punct::QuestionQuestion),
    (b"+=", Punct::PlusEq),
    (b"-=", Punct::MinusEq),
    (b"*=", Punct::StarEq),
    (b"%=", Punct::PercentEq),
    (b"&=", Punct::AmpEq),
    (b"|=", Punct::PipeEq),
    (b"^=", Punct::CaretEq),
    (b"=>", Punct::Arrow),
    (b"/=", Punct::SlashEq),
    (b"{", Punct::LBrace),
    (b"}", Punct::RBrace),
    (b"/", Punct::Slash),
    (b"(", Punct::LParen),
    (b")", Punct::RParen),
    (b"[", Punct::LBracket),
    (b"]", Punct::RBracket),
    (b".", Punct::Dot),
    (b";", Punct::Semicolon),
    (b",", Punct::Comma),
    (b"<", Punct::Lt),
    (b">", Punct::Gt),
    (b"+", Punct::Plus),
    (b"-", Punct::Minus),
    (b"*", Punct::Star),
    (b"%", Punct::Percent),
    (b"&", Punct::Amp),
    (b"|", Punct::Pipe),
    (b"^", Punct::Caret),
    (b"!", Punct::Bang),
    (b"~", Punct::Tilde),
    (b"?", Punct::Question),
    (b":", Punct::Colon),
    (b"=", Punct::Eq),
];

/// The words the grammar gives a meaning: ReservedWord (§12.7.2), the
/// words strict code reserves (§13.1.1) and the contextual ones the
/// syntactic grammar spells out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Word {
    Await,
    Break,
    Case,
    Catch,
    Class,
    Const,
    Continue,
    Debugger,
    Default,
    Delete,
    Do,
    Else,
    Enum,
    Export,
    Extends,
    False,
    Finally,
    For,
    Function,
    If,
    Import,
    In,
    Instanceof,
    New,
    Null,
    Return,
    Super,
    Switch,
    This,
    Throw,
    True,
    Try,
    Typeof,
    Var,
    Void,
    While,
    With,
    Yield,
    Implements,
    Interface,
    Let,
    Package,
    Private,
    Protected,
    Public,
    Static,
    Arguments,
    As,
    Async,
    Eval,
    From,
    Get,
    Meta,
    Of,
    Set,
    Target,
}

/// How a word is reserved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WordClass {
    /// A ReservedWord (§12.7.2). `await` and `yield` are among them; the
    /// parser lets them name bindings where §13.1.1 allows.
    Reserved,
    /// Reserved in strict code only (§13.1.1).
    StrictReserved,
    /// An identifier everywhere, given meaning by its place.
    Contextual,
}

pub(crate) const WORDS: &[(&[u8], Word)] = &[
    (b"await", Word::Await),
    (b"break", Word::Break),
    (b"case", Word::Case),
    (b"catch", Word::Catch),
    (b"class", Word::Class),
    (b"const", Word::Const),
    (b"continue", Word::Continue),
    (b"debugger", Word::Debugger),
    (b"default", Word::Default),
    (b"delete", Word::Delete),
    (b"do", Word::Do),
    (b"else", Word::Else),
    (b"enum", Word::Enum),
    (b"export", Word::Export),
    (b"extends", Word::Extends),
    (b"false", Word::False),
    (b"finally", Word::Finally),
    (b"for", Word::For),
    (b"function", Word::Function),
    (b"if", Word::If),
    (b"import", Word::Import),
    (b"in", Word::In),
    (b"instanceof", Word::Instanceof),
    (b"new", Word::New),
    (b"null", Word::Null),
    (b"return", Word::Return),
    (b"super", Word::Super),
    (b"switch", Word::Switch),
    (b"this", Word::This),
    (b"throw", Word::Throw),
    (b"true", Word::True),
    (b"try", Word::Try),
    (b"typeof", Word::Typeof),
    (b"var", Word::Var),
    (b"void", Word::Void),
    (b"while", Word::While),
    (b"with", Word::With),
    (b"yield", Word::Yield),
    (b"implements", Word::Implements),
    (b"interface", Word::Interface),
    (b"let", Word::Let),
    (b"package", Word::Package),
    (b"private", Word::Private),
    (b"protected", Word::Protected),
    (b"public", Word::Public),
    (b"static", Word::Static),
    (b"arguments", Word::Arguments),
    (b"as", Word::As),
    (b"async", Word::Async),
    (b"eval", Word::Eval),
    (b"from", Word::From),
    (b"get", Word::Get),
    (b"meta", Word::Meta),
    (b"of", Word::Of),
    (b"set", Word::Set),
    (b"target", Word::Target),
];

/// The longest word in `WORDS`.
pub(crate) const LONGEST_WORD: usize = 10;

impl Word {
    pub(crate) fn find(name: &[u8]) -> Option<Word> {
        WORDS
            .iter()
            .find(|(text, _)| *text == name)
            .map(|(_, word)| *word)
    }

    #[must_use]
    pub fn class(self) -> WordClass {
        match self {
            Word::Implements
            | Word::Interface
            | Word::Let
            | Word::Package
            | Word::Private
            | Word::Protected
            | Word::Public
            | Word::Static => WordClass::StrictReserved,
            Word::Arguments
            | Word::As
            | Word::Async
            | Word::Eval
            | Word::From
            | Word::Get
            | Word::Meta
            | Word::Of
            | Word::Set
            | Word::Target => WordClass::Contextual,
            _ => WordClass::Reserved,
        }
    }

    /// The word's spelling.
    #[must_use]
    pub fn text(self) -> &'static str {
        WORDS
            .iter()
            .find(|(_, word)| *word == self)
            .and_then(|(text, _)| core::str::from_utf8(text).ok())
            .unwrap_or("")
    }
}

/// A lexical error, with the span it was found at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error {
    pub kind: ErrorKind,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// The source is longer than `MAX_SOURCE`.
    SourceTooLong,
    /// The source is not UTF-8.
    InvalidUtf8,
    /// A code point no token begins with.
    InvalidCharacter,
    /// A code point outside ASCII where only an identifier could stand:
    /// refused until td-unicode carries ID_Start and ID_Continue.
    UnsupportedIdentifier,
    /// A `\` in an identifier not followed by a Unicode escape of an
    /// identifier character (§12.7.1).
    InvalidNameEscape,
    UnterminatedComment,
    UnterminatedString,
    UnterminatedTemplate,
    UnterminatedRegExp,
    /// A malformed `\x` or `\u` escape in a string (§12.9.4).
    InvalidEscape,
    /// A flag outside `dgimsuvy`, repeated, `u` with `v`, or spelled with
    /// an escape (§13.2.7.2).
    InvalidRegExpFlag,
    /// A prefix or exponent without its digits.
    MissingDigits,
    /// A `_` not between two digits, or in a literal that takes none
    /// (§12.9.3).
    InvalidSeparator,
    /// An IdentifierStart or digit right after a numeric literal
    /// (§12.9.3).
    IdentifierAfterNumber,
    /// A BigInt suffix after a fraction, an exponent or a legacy form.
    InvalidBigInt,
    /// A legacy octal literal or escape, or `\8`/`\9`, in strict code
    /// (§12.9.3.1, §12.9.4.1).
    LegacyInStrict,
    /// `cook` asked for a value the token does not have.
    NotCookable,
    /// `cook`'s buffer is shorter than the length the token reported.
    BufferTooSmall,
}

impl ErrorKind {
    /// A short English description.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            ErrorKind::SourceTooLong => "source is longer than the engine takes",
            ErrorKind::InvalidUtf8 => "source is not UTF-8",
            ErrorKind::InvalidCharacter => "invalid character",
            ErrorKind::UnsupportedIdentifier => "identifiers outside ASCII are not supported yet",
            ErrorKind::InvalidNameEscape => "invalid escape in identifier",
            ErrorKind::UnterminatedComment => "unterminated comment",
            ErrorKind::UnterminatedString => "unterminated string literal",
            ErrorKind::UnterminatedTemplate => "unterminated template literal",
            ErrorKind::UnterminatedRegExp => "unterminated regular expression literal",
            ErrorKind::InvalidEscape => "invalid escape sequence",
            ErrorKind::InvalidRegExpFlag => "invalid regular expression flags",
            ErrorKind::MissingDigits => "missing digits in numeric literal",
            ErrorKind::InvalidSeparator => "numeric separator not between digits",
            ErrorKind::IdentifierAfterNumber => "identifier starts immediately after number",
            ErrorKind::InvalidBigInt => "invalid BigInt literal",
            ErrorKind::LegacyInStrict => "legacy octal forms are not allowed in strict code",
            ErrorKind::NotCookable => "token has no such value",
            ErrorKind::BufferTooSmall => "buffer too small for the value",
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn punctuators_are_longest_first_and_unique() {
        for (i, (a, _)) in PUNCTUATORS.iter().enumerate() {
            for (b, _) in PUNCTUATORS.iter().skip(i + 1) {
                assert_ne!(a, b);
                // A later entry never has an earlier one as a strict
                // prefix-extension: the longest match comes first.
                assert!(
                    !(b.len() > a.len() && b.starts_with(a)),
                    "{a:?} before {b:?}"
                );
            }
        }
    }

    #[test]
    fn words_round_trip_and_fit_the_bound() {
        for (text, word) in WORDS {
            assert_eq!(Word::find(text), Some(*word));
            assert_eq!(word.text().as_bytes(), *text);
            assert!(text.len() <= LONGEST_WORD);
        }
        assert_eq!(WORDS.iter().map(|(t, _)| t.len()).max(), Some(LONGEST_WORD));
    }

    // §12.7.2 ReservedWord, exactly.
    #[test]
    fn reserved_words_are_the_spec_list() {
        let reserved = [
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "debugger",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "export",
            "extends",
            "false",
            "finally",
            "for",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "new",
            "null",
            "return",
            "super",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "typeof",
            "var",
            "void",
            "while",
            "with",
            "yield",
        ];
        let got: Vec<&str> = WORDS
            .iter()
            .filter(|(_, w)| w.class() == WordClass::Reserved)
            .map(|(_, w)| w.text())
            .collect();
        assert_eq!(got, reserved);
        let strict: Vec<&str> = WORDS
            .iter()
            .filter(|(_, w)| w.class() == WordClass::StrictReserved)
            .map(|(_, w)| w.text())
            .collect();
        assert_eq!(
            strict,
            [
                "implements",
                "interface",
                "let",
                "package",
                "private",
                "protected",
                "public",
                "static"
            ]
        );
    }

    #[test]
    fn flags_bits_are_distinct() {
        let mut all = 0u8;
        for c in "dgimsuvy".chars() {
            let bit = Flags::bit(c).unwrap_or(0);
            assert_eq!(bit.count_ones(), 1);
            assert_eq!(all & bit, 0);
            all |= bit;
        }
        assert_eq!(all, 0xFF);
        assert_eq!(Flags::bit('x'), None);
    }

    #[test]
    fn every_error_has_a_message() {
        use ErrorKind::*;
        let all = [
            SourceTooLong,
            InvalidUtf8,
            InvalidCharacter,
            UnsupportedIdentifier,
            InvalidNameEscape,
            UnterminatedComment,
            UnterminatedString,
            UnterminatedTemplate,
            UnterminatedRegExp,
            InvalidEscape,
            InvalidRegExpFlag,
            MissingDigits,
            InvalidSeparator,
            IdentifierAfterNumber,
            InvalidBigInt,
            LegacyInStrict,
            NotCookable,
            BufferTooSmall,
        ];
        for (i, kind) in all.iter().enumerate() {
            // No wildcard: a new kind fails to compile until listed.
            match kind {
                SourceTooLong
                | InvalidUtf8
                | InvalidCharacter
                | UnsupportedIdentifier
                | InvalidNameEscape
                | UnterminatedComment
                | UnterminatedString
                | UnterminatedTemplate
                | UnterminatedRegExp
                | InvalidEscape
                | InvalidRegExpFlag
                | MissingDigits
                | InvalidSeparator
                | IdentifierAfterNumber
                | InvalidBigInt
                | LegacyInStrict
                | NotCookable
                | BufferTooSmall => {}
            }
            assert!(!kind.message().is_empty());
            for other in all.iter().skip(i + 1) {
                assert_ne!(kind.message(), other.message());
            }
        }
        assert_eq!(
            UnsupportedIdentifier.message(),
            "identifiers outside ASCII are not supported yet"
        );
        assert_eq!(Span::new(3, 7).len(), 4);
        assert!(Span::new(5, 5).is_empty());
    }
}
