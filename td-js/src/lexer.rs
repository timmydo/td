//! The lexer (ECMA-262 §12 and Annex B.1): one token per call, the goal
//! symbol chosen by the caller, as §12 has the syntactic grammar choose
//! it. It allocates nothing and never recurses; each token costs time
//! linear in its length.

use crate::chars::{
    hex_value, is_ascii_id_part, is_ascii_id_start, is_line_terminator, is_whitespace, ZWJ, ZWNJ,
};
use crate::number;
use crate::token::{
    Cooked, Error, ErrorKind, Flags, Legacy, Part, Punct, Span, Token, TokenKind, Word,
    LONGEST_WORD, MAX_SOURCE, PUNCTUATORS,
};

/// What kind of source is lexed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Options {
    /// Module code (§16.2): strict, and without HTML-like comments
    /// (B.1.1).
    pub module: bool,
    /// Strict code from the start (§11.2.2); `Lexer::set_strict` changes
    /// it as directives open and close strict code.
    pub strict: bool,
    /// A Script or Module, whose first line may be a Hashbang comment
    /// (§12.5); not a `Function` constructor's body.
    pub hashbang: bool,
}

/// The lexical goal symbol (§12): whether a `/` may begin a regular
/// expression literal here, and whether a `}` here closes a template
/// substitution. The syntactic grammar decides both.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Goal {
    pub regexp: bool,
    pub template_tail: bool,
}

impl Goal {
    /// InputElementDiv.
    pub const DIV: Goal = Goal {
        regexp: false,
        template_tail: false,
    };
    /// InputElementRegExp (and InputElementHashbangOrRegExp: the hashbang
    /// is taken when the lexer is made).
    pub const REGEXP: Goal = Goal {
        regexp: true,
        template_tail: false,
    };
    /// InputElementTemplateTail.
    pub const TEMPLATE_TAIL: Goal = Goal {
        regexp: false,
        template_tail: true,
    };
    /// InputElementRegExpOrTemplateTail.
    pub const REGEXP_OR_TEMPLATE_TAIL: Goal = Goal {
        regexp: true,
        template_tail: true,
    };
}

/// A place between tokens the lexer can return to, to lex the same text
/// again under another goal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pos: usize,
    strict: bool,
}

pub struct Lexer<'s> {
    text: &'s str,
    pub(crate) lone: &'s [(usize, u16)],
    pos: usize,
    strict: bool,
    module: bool,
}

impl<'s> Lexer<'s> {
    /// A lexer over `source`, which must be UTF-8 and at most
    /// `MAX_SOURCE` bytes.
    pub fn new(source: &'s [u8], options: Options) -> Result<Lexer<'s>, Error> {
        if source.len() > MAX_SOURCE {
            return Err(error(ErrorKind::SourceTooLong, MAX_SOURCE, source.len()));
        }
        let text = core::str::from_utf8(source).map_err(|e| {
            let at = e.valid_up_to();
            // A sequence the source ends inside runs to the end.
            let len = e.error_len().unwrap_or(source.len().saturating_sub(at));
            error(ErrorKind::InvalidUtf8, at, at + len)
        })?;
        let mut lexer = Lexer {
            lone: &[],
            text,
            pos: 0,
            strict: options.strict || options.module,
            module: options.module,
        };
        if options.hashbang && text.starts_with("#!") {
            let mut cur = lexer.cursor();
            skip_line(&mut cur);
            lexer.pos = cur.pos;
        }
        Ok(lexer)
    }

    /// Whether the code being lexed is strict, which refuses legacy octal
    /// literals and escapes.
    pub fn set_strict(&mut self, strict: bool) {
        self.strict = strict || self.module;
    }

    #[must_use]
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            pos: self.pos,
            strict: self.strict,
        }
    }

    /// Returns to `checkpoint`, strictness included: a parser that learned
    /// the code is strict after taking it calls `set_strict` again after
    /// restoring.
    pub fn restore(&mut self, checkpoint: Checkpoint) {
        let mut pos = checkpoint.pos.min(self.text.len());
        // A checkpoint of another source may fall inside a character.
        while !self.text.is_char_boundary(pos) {
            pos -= 1;
        }
        self.pos = pos;
        self.strict = checkpoint.strict || self.module;
    }

    /// The source text a span covers.
    #[must_use]
    pub fn text(&self, span: Span) -> &'s str {
        self.text
            .get(span.start as usize..span.end as usize)
            .unwrap_or("")
    }

    /// Whether a line terminator stands in the white space and comments
    /// from byte `at` to the next token, as a token there would report.
    #[must_use]
    pub fn newline_at(&self, at: u32) -> bool {
        let mut cur = Cursor {
            text: self.text,
            lone: self.lone,
            pos: at as usize,
        };
        skip_trivia(&mut cur, self.module).unwrap_or(false)
    }

    /// The next token under `goal`. After an error the lexer has moved
    /// past the offending text (a whole string or name whose escape it
    /// refused), so a caller that goes on still advances.
    pub fn next_token(&mut self, goal: Goal) -> Result<Token, Error> {
        let before = self.pos;
        let mut cur = self.cursor();
        let result = self.scan(&mut cur, goal);
        match &result {
            Ok(_) => self.pos = cur.pos,
            Err(e) => {
                let step = self
                    .text
                    .get(before..)
                    .and_then(|rest| rest.chars().next())
                    .map_or(1, char::len_utf8);
                self.pos = (e.span.end as usize)
                    .max(cur.pos)
                    .max(before + step)
                    .min(self.text.len());
                while !self.text.is_char_boundary(self.pos) {
                    self.pos += 1;
                }
            }
        }
        result
    }

    /// Writes a Name's or PrivateName's StringValue, a string's SV or a
    /// template piece's TV (§12.9.6.1) into `out` as UTF-16 code units,
    /// returning how many. The token reported the length beforehand; one
    /// whose span is not a whole token of its kind is not cookable.
    pub fn cook(&self, token: &Token, out: &mut [u16]) -> Result<usize, Error> {
        let mut cur = Cursor {
            text: self.text,
            lone: self.lone,
            pos: token.span.start as usize,
        };
        let mut fill = Fill {
            out,
            len: 0,
            full: false,
        };
        let whole = match token.kind {
            TokenKind::Name { .. } => starts_name(&cur) && scan_name(&mut cur, &mut fill).is_ok(),
            TokenKind::PrivateName { .. } => {
                cur.eat(b'#') && starts_name(&cur) && scan_name(&mut cur, &mut fill).is_ok()
            }
            TokenKind::Str { .. } => {
                matches!(cur.byte(0), Some(b'"' | b'\''))
                    && scan_string(&mut cur, &mut fill).is_ok()
            }
            TokenKind::Template {
                part,
                cooked: Cooked::Len(_),
                ..
            } => template_piece(&mut cur, part, &mut fill, &mut Count(0)) == Some(true),
            _ => false,
        };
        if !whole || cur.pos != token.span.end as usize {
            return Err(error_at(ErrorKind::NotCookable, token.span));
        }
        fill.finish(token.span)
    }

    /// Writes a template piece's TRV (§12.9.6.1), its raw value, into
    /// `out` as UTF-16 code units, returning how many.
    pub fn cook_raw(&self, token: &Token, out: &mut [u16]) -> Result<usize, Error> {
        let mut cur = Cursor {
            text: self.text,
            lone: self.lone,
            pos: token.span.start as usize,
        };
        let mut fill = Fill {
            out,
            len: 0,
            full: false,
        };
        let whole = match token.kind {
            TokenKind::Template { part, .. } => {
                template_piece(&mut cur, part, &mut Count(0), &mut fill).is_some()
            }
            _ => false,
        };
        if !whole || cur.pos != token.span.end as usize {
            return Err(error_at(ErrorKind::NotCookable, token.span));
        }
        fill.finish(token.span)
    }

    fn cursor(&self) -> Cursor<'s> {
        Cursor {
            text: self.text,
            lone: self.lone,
            pos: self.pos,
        }
    }

    fn scan(&self, cur: &mut Cursor, goal: Goal) -> Result<Token, Error> {
        let newline_before = skip_trivia(cur, self.module)?;
        let start = cur.pos;
        let Some(c) = cur.peek() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                span: Span::new(start, start),
                newline_before,
            });
        };
        let kind = match c {
            '"' | '\'' => {
                let mut count = Count(0);
                let legacy = scan_string(cur, &mut count)?;
                if let (true, Some(span)) = (self.strict, legacy) {
                    return Err(error_at(ErrorKind::LegacyInStrict, span));
                }
                TokenKind::Str {
                    len: count.0,
                    legacy,
                }
            }
            '`' | '}' if c == '`' || goal.template_tail => {
                let mut cooked = Count(0);
                let mut raw = Count(0);
                let (closed, invalid) = scan_template(cur, &mut cooked, &mut raw)?;
                let part = match (c == '`', closed) {
                    (true, true) => Part::NoSubstitution,
                    (true, false) => Part::Head,
                    (false, false) => Part::Middle,
                    (false, true) => Part::Tail,
                };
                TokenKind::Template {
                    part,
                    cooked: invalid.map_or(Cooked::Len(cooked.0), Cooked::Invalid),
                    raw_len: raw.0,
                }
            }
            '0'..='9' => self.number(cur)?,
            '.' if cur.byte(1).is_some_and(|b| b.is_ascii_digit()) => self.number(cur)?,
            '/' if goal.regexp => {
                let (body, flags) = scan_regexp(cur)?;
                TokenKind::RegExp { body, flags }
            }
            '#' => {
                cur.bump();
                // Only an IdentifierName can follow `#`; one starting
                // outside ASCII is refused by `scan_name`, past its end.
                if !starts_name(cur) {
                    return Err(error(ErrorKind::InvalidCharacter, start, start + 1));
                }
                let name = scan_name(cur, &mut Count(0))?;
                TokenKind::PrivateName {
                    escaped: name.escaped,
                    len: name.len,
                }
            }
            // A start outside ASCII is refused by `scan_name`, past the
            // name's end.
            _ if starts_name(cur) => {
                let name = scan_name(cur, &mut Count(0))?;
                TokenKind::Name {
                    word: name.word(),
                    escaped: name.escaped,
                    len: name.len,
                }
            }
            _ if c.is_ascii() => TokenKind::Punct(punctuator(cur)?),
            // ZWNJ and ZWJ, which cannot start a name.
            _ => {
                return Err(error(
                    ErrorKind::InvalidCharacter,
                    start,
                    start + c.len_utf8(),
                ))
            }
        };
        Ok(Token {
            kind,
            span: Span::new(start, cur.pos),
            newline_before,
        })
    }

    fn number(&self, cur: &mut Cursor) -> Result<TokenKind, Error> {
        let start = cur.pos;
        let kind = scan_number(cur)?;
        if let (
            true,
            TokenKind::Number {
                legacy: Some(_), ..
            },
        ) = (self.strict, kind)
        {
            return Err(error(ErrorKind::LegacyInStrict, start, cur.pos));
        }
        Ok(kind)
    }
}

fn error(kind: ErrorKind, start: usize, end: usize) -> Error {
    Error {
        kind,
        span: Span::new(start, end),
    }
}

fn error_at(kind: ErrorKind, span: Span) -> Error {
    Error { kind, span }
}

/// A position in the source with the reads every scanner shares.
#[derive(Clone, Copy)]
struct Cursor<'s> {
    text: &'s str,
    pub(crate) lone: &'s [(usize, u16)],
    pos: usize,
}

impl Cursor<'_> {
    // Dynamic sources use a three-byte replacement at a lone surrogate.
    // Only literal text can observe its original code unit.
    fn literal(&self, at: usize, c: char) -> u32 {
        if c == '\u{fffd}' {
            if let Ok(i) = self.lone.binary_search_by_key(&at, |p| p.0) {
                if let Some(&(_, unit)) = self.lone.get(i) {
                    return u32::from(unit);
                }
            }
        }
        single_escape(c)
    }
    fn peek(&self) -> Option<char> {
        self.text.get(self.pos..)?.chars().next()
    }

    fn byte(&self, ahead: usize) -> Option<u8> {
        self.text.as_bytes().get(self.pos + ahead).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, b: u8) -> bool {
        let found = self.byte(0) == Some(b);
        if found {
            self.pos += 1;
        }
        found
    }

    fn starts_with(&self, s: &[u8]) -> bool {
        self.text
            .as_bytes()
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(s))
    }

    fn digit(&self, radix: u32) -> bool {
        self.peek().is_some_and(|c| c.is_digit(radix))
    }
}

/// Where a scanner puts the UTF-16 code units of a value.
trait Sink {
    fn put(&mut self, unit: u16);

    fn put_code_point(&mut self, cp: u32) {
        if let Some(v) = cp.checked_sub(0x10000) {
            self.put(0xD800 | ((v >> 10) & 0x3FF) as u16);
            self.put(0xDC00 | (v & 0x3FF) as u16);
        } else {
            self.put(cp as u16);
        }
    }
}

/// Counts code units: the token's reported lengths.
struct Count(u32);

impl Sink for Count {
    fn put(&mut self, _: u16) {
        self.0 = self.0.saturating_add(1);
    }
}

/// Writes code units into the caller's buffer, noting when it is full.
struct Fill<'a> {
    out: &'a mut [u16],
    len: usize,
    full: bool,
}

impl Sink for Fill<'_> {
    fn put(&mut self, unit: u16) {
        match self.out.get_mut(self.len) {
            Some(slot) => {
                *slot = unit;
                self.len += 1;
            }
            None => self.full = true,
        }
    }
}

impl Fill<'_> {
    fn finish(&self, span: Span) -> Result<usize, Error> {
        if self.full {
            return Err(error_at(ErrorKind::BufferTooSmall, span));
        }
        Ok(self.len)
    }
}

/// Skips WhiteSpace, LineTerminators and Comments (§12.2 to §12.4,
/// B.1.1), returning whether a line terminator was among them.
fn skip_trivia(cur: &mut Cursor, module: bool) -> Result<bool, Error> {
    let mut newline = false;
    while let Some(c) = cur.peek() {
        if is_whitespace(c) {
            cur.bump();
        } else if is_line_terminator(c) {
            cur.bump();
            newline = true;
        } else if cur.starts_with(b"//") {
            skip_line(cur);
        } else if cur.starts_with(b"/*") {
            let start = cur.pos;
            cur.pos += 2;
            loop {
                if cur.starts_with(b"*/") {
                    cur.pos += 2;
                    break;
                }
                match cur.bump() {
                    None => return Err(error(ErrorKind::UnterminatedComment, start, cur.pos)),
                    Some(c) if is_line_terminator(c) => newline = true,
                    Some(_) => {}
                }
            }
        } else if !module && cur.starts_with(b"<!--") {
            // SingleLineHTMLOpenComment (B.1.1).
            skip_line(cur);
        } else if !module && newline && cur.starts_with(b"-->") {
            // SingleLineHTMLCloseComment, or a MultiLineComment's
            // HTMLCloseComment: a line terminator came since the last
            // token, and only whitespace and comments after it (B.1.1).
            skip_line(cur);
        } else {
            break;
        }
    }
    Ok(newline)
}

/// Skips SingleLineCommentChars, up to the line terminator.
fn skip_line(cur: &mut Cursor) {
    while let Some(c) = cur.peek() {
        if is_line_terminator(c) {
            break;
        }
        cur.bump();
    }
}

/// What a name's scan learned.
struct Name {
    escaped: bool,
    len: u32,
    ascii: [u8; LONGEST_WORD],
    /// The ASCII spelling's length, or `None` when the name is longer
    /// than any word or not ASCII.
    ascii_len: Option<usize>,
}

impl Name {
    fn word(&self) -> Option<Word> {
        Word::find(self.ascii.get(..self.ascii_len?)?)
    }
}

/// Scans an IdentifierName (§12.7) from its first character, which the
/// caller saw is an ASCII IdentifierStartChar, `\`, or a character
/// outside ASCII that could start one (`could_be_name`). A refused
/// escape or character is reported once the rest of the name is scanned
/// past.
fn scan_name(cur: &mut Cursor, sink: &mut impl Sink) -> Result<Name, Error> {
    let mut name = Name {
        escaped: false,
        len: 0,
        ascii: [0; LONGEST_WORD],
        ascii_len: Some(0),
    };
    let mut first = true;
    let mut failure: Option<Error> = None;
    while let Some(c) = cur.peek() {
        let at = cur.pos;
        let c = if c == '\\' {
            cur.bump();
            let c = if cur.eat(b'u') {
                unicode_escape(cur).and_then(char::from_u32)
            } else {
                None
            };
            let refused = match c {
                Some(c) if could_be_name(c) => Some(ErrorKind::UnsupportedIdentifier),
                Some(c) if first && is_ascii_id_start(c) => None,
                Some(c) if !first && (is_ascii_id_part(c) || c == ZWNJ || c == ZWJ) => None,
                _ => Some(ErrorKind::InvalidNameEscape),
            };
            match (c, refused) {
                (Some(c), None) => {
                    name.escaped = true;
                    c
                }
                (_, kind) => {
                    let kind = kind.unwrap_or(ErrorKind::InvalidNameEscape);
                    failure = failure.or(Some(error(kind, at, cur.pos)));
                    first = false;
                    continue;
                }
            }
        } else if is_ascii_id_part(c) || (!first && (c == ZWNJ || c == ZWJ)) {
            cur.bump();
            c
        } else if continues_name(c) {
            cur.bump();
            failure = failure.or(Some(error(ErrorKind::UnsupportedIdentifier, at, cur.pos)));
            first = false;
            continue;
        } else {
            break;
        };
        name.ascii_len = match name.ascii_len {
            Some(n) if c.is_ascii() && n < LONGEST_WORD => {
                if let Some(slot) = name.ascii.get_mut(n) {
                    *slot = c as u8;
                }
                Some(n + 1)
            }
            _ => None,
        };
        // Every character a name may hold today is in the BMP.
        name.len = name.len.saturating_add(1);
        sink.put(c as u16);
        first = false;
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(name),
    }
}

/// The code point of a UnicodeEscapeSequence after its `\u` (§12.9.4):
/// four hex digits, or `{` hex digits `}` naming at most U+10FFFF.
fn unicode_escape(cur: &mut Cursor) -> Option<u32> {
    if cur.eat(b'{') {
        let mut value: u32 = 0;
        let mut any = false;
        while let Some(d) = cur.peek().and_then(hex_value) {
            cur.bump();
            any = true;
            // Saturates far above U+10FFFF, so a long run stays refused.
            value = value.saturating_mul(16).saturating_add(d);
        }
        // The `}` is taken even after no digit, so recovery passes `\u{}`
        // whole.
        let closed = cur.eat(b'}');
        if !any || !closed || value > 0x10FFFF {
            return None;
        }
        Some(value)
    } else {
        let mut value = 0;
        for _ in 0..4 {
            let d = cur.peek().and_then(hex_value)?;
            cur.bump();
            value = value * 16 + d;
        }
        Some(value)
    }
}

/// The value of a HexEscapeSequence after its `\x`.
fn hex_escape(cur: &mut Cursor) -> Option<u32> {
    let high = cur.peek().and_then(hex_value)?;
    cur.bump();
    let low = cur.peek().and_then(hex_value)?;
    cur.bump();
    Some(high * 16 + low)
}

/// Scans a StringLiteral (§12.9.4) from its quote, putting its SV,
/// returning the first legacy escape (LegacyOctalEscapeSequence or
/// NonOctalDecimalEscapeSequence). A malformed escape is reported once
/// the closing quote is scanned past.
fn scan_string(cur: &mut Cursor, sink: &mut impl Sink) -> Result<Option<Span>, Error> {
    let start = cur.pos;
    let quote = cur.bump();
    let mut legacy = None;
    let mut bad: Option<Error> = None;
    loop {
        let at = cur.pos;
        let Some(c) = cur.bump() else {
            return Err(bad.unwrap_or(error(ErrorKind::UnterminatedString, start, cur.pos)));
        };
        if Some(c) == quote {
            return match bad {
                Some(e) => Err(e),
                None => Ok(legacy),
            };
        }
        match c {
            // LS and PS may stand in a string (§12.9.4); LF and CR not.
            '\n' | '\r' => {
                // Resume at the line terminator, which the next token's
                // newline_before then counts.
                cur.pos = at;
                return Err(bad.unwrap_or(error(ErrorKind::UnterminatedString, start, at)));
            }
            '\\' => {
                let Some(e) = cur.bump() else {
                    return Err(bad.unwrap_or(error(
                        ErrorKind::UnterminatedString,
                        start,
                        cur.pos,
                    )));
                };
                match e {
                    // LineContinuation: nothing.
                    '\r' => {
                        cur.eat(b'\n');
                    }
                    '\n' | '\u{2028}' | '\u{2029}' => {}
                    '0'..='7' => {
                        let first = u32::from(e) - u32::from('0');
                        if first == 0 && !cur.byte(0).is_some_and(|b| b.is_ascii_digit()) {
                            sink.put(0);
                        } else {
                            // LegacyOctalEscapeSequence: ZeroToThree takes
                            // two more octal digits, FourToSeven one.
                            let mut value = first;
                            let more = if first <= 3 { 2 } else { 1 };
                            for _ in 0..more {
                                match cur.byte(0) {
                                    Some(b @ b'0'..=b'7') => {
                                        cur.pos += 1;
                                        value = value * 8 + u32::from(b - b'0');
                                    }
                                    _ => break,
                                }
                            }
                            sink.put_code_point(value);
                            legacy = legacy.or(Some(Span::new(at, cur.pos)));
                        }
                    }
                    '8' | '9' => {
                        sink.put(e as u16);
                        legacy = legacy.or(Some(Span::new(at, cur.pos)));
                    }
                    'x' | 'u' => {
                        let v = if e == 'x' {
                            hex_escape(cur)
                        } else {
                            unicode_escape(cur)
                        };
                        match v {
                            Some(v) => sink.put_code_point(v),
                            // What the failed escape took is hex digits, `{`
                            // and `}`, none of them a quote.
                            None => {
                                bad = bad.or(Some(error(ErrorKind::InvalidEscape, at, cur.pos)))
                            }
                        }
                    }
                    _ => sink.put_code_point(cur.literal(at + 1, e)),
                }
            }
            _ => sink.put_code_point(if c == '\u{fffd}' {
                cur.literal(at, c)
            } else {
                u32::from(c)
            }),
        }
    }
}

/// A SingleEscapeCharacter's value, or a NonEscapeCharacter itself
/// (§12.9.4.1, Table 39).
fn single_escape(e: char) -> u32 {
    match e {
        'b' => 0x08,
        't' => 0x09,
        'n' => 0x0A,
        'v' => 0x0B,
        'f' => 0x0C,
        'r' => 0x0D,
        _ => u32::from(e),
    }
}

/// Scans a template piece from its `` ` `` or `}` (§12.9.6), putting its
/// TV into `cooked` until an escape without one and its TRV into `raw`.
/// Returns whether it closed with `` ` `` (else `${`) and the first
/// NotEscapeSequence.
fn scan_template(
    cur: &mut Cursor,
    cooked: &mut impl Sink,
    raw: &mut impl Sink,
) -> Result<(bool, Option<Span>), Error> {
    let start = cur.pos;
    cur.bump();
    let mut invalid: Option<Span> = None;
    loop {
        let at = cur.pos;
        let Some(c) = cur.bump() else {
            return Err(error(ErrorKind::UnterminatedTemplate, start, cur.pos));
        };
        match c {
            '`' => return Ok((true, invalid)),
            '$' if cur.eat(b'{') => return Ok((false, invalid)),
            // CR and CRLF are LF in both values (§12.9.6.1).
            '\r' => {
                cur.eat(b'\n');
                if invalid.is_none() {
                    cooked.put(0x0A);
                }
                raw.put(0x0A);
            }
            '\\' => {
                raw.put(u16::from(b'\\'));
                let Some(e) = cur.bump() else {
                    return Err(error(ErrorKind::UnterminatedTemplate, start, cur.pos));
                };
                if e == '\r' {
                    cur.eat(b'\n');
                    raw.put(0x0A);
                    continue;
                }
                let value = match e {
                    '\n' | '\u{2028}' | '\u{2029}' => None,
                    '0' if !cur.byte(0).is_some_and(|b| b.is_ascii_digit()) => Some(0),
                    '0'..='9' => {
                        // NotEscapeSequence `0 DecimalDigit` spans both.
                        if e == '0' {
                            cur.bump();
                        }
                        invalid = invalid.or(Some(Span::new(at, cur.pos)));
                        None
                    }
                    'x' | 'u' => {
                        let v = if e == 'x' {
                            hex_escape(cur)
                        } else {
                            unicode_escape(cur)
                        };
                        if v.is_none() {
                            // A NotEscapeSequence. What the failed escape
                            // took is hex digits, `{` and `}`, which a
                            // template holds as text either way, so the
                            // scan goes on from here.
                            invalid = invalid.or(Some(Span::new(at, cur.pos)));
                        }
                        v
                    }
                    _ => Some(cur.literal(at + 1, e)),
                };
                if let (None, Some(v)) = (invalid, value) {
                    cooked.put_code_point(v);
                }
                for (i, r) in cur.text.get(at + 1..cur.pos).unwrap_or("").char_indices() {
                    raw.put_code_point(if r == '\u{fffd}' {
                        cur.literal(at + 1 + i, r)
                    } else {
                        u32::from(r)
                    });
                }
            }
            _ => {
                if invalid.is_none() {
                    cooked.put_code_point(if c == '\u{fffd}' {
                        cur.literal(at, c)
                    } else {
                        u32::from(c)
                    });
                }
                raw.put_code_point(if c == '\u{fffd}' {
                    cur.literal(at, c)
                } else {
                    u32::from(c)
                });
            }
        }
    }
}

/// Scans the template piece `part` names (§12.9.6), whose opening and
/// closing delimiters must be the part's; `Some` when it is one,
/// holding whether it has a TV.
fn template_piece(
    cur: &mut Cursor,
    part: Part,
    cooked: &mut impl Sink,
    raw: &mut impl Sink,
) -> Option<bool> {
    let (open, closes) = match part {
        Part::NoSubstitution => (b'`', true),
        Part::Head => (b'`', false),
        Part::Middle => (b'}', false),
        Part::Tail => (b'}', true),
    };
    if cur.byte(0) != Some(open) {
        return None;
    }
    let (closed, invalid) = scan_template(cur, cooked, raw).ok()?;
    (closed == closes).then_some(invalid.is_none())
}

/// Scans a RegularExpressionLiteral (§12.9.5) from its `/`, checking its
/// flags (§13.2.7.2): its body's span and its flags.
fn scan_regexp(cur: &mut Cursor) -> Result<(Span, Flags), Error> {
    let start = cur.pos;
    cur.bump();
    let body_start = cur.pos;
    let mut in_class = false;
    loop {
        let unterminated = |cur: &Cursor| error(ErrorKind::UnterminatedRegExp, start, cur.pos);
        let Some(c) = cur.peek().filter(|c| !is_line_terminator(*c)) else {
            return Err(unterminated(cur));
        };
        cur.bump();
        match c {
            '\\' => {
                if cur.peek().filter(|c| !is_line_terminator(*c)).is_none() {
                    return Err(unterminated(cur));
                }
                cur.bump();
            }
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => break,
            _ => {}
        }
    }
    let body = Span::new(body_start, cur.pos - 1);
    let flags_start = cur.pos;
    let mut flags = 0u8;
    let mut failure: Option<Error> = None;
    while let Some(c) = cur.peek() {
        let at = cur.pos;
        let bit = if c == '\\' {
            // An escape cannot spell a flag (a flag is an
            // IdentifierPartChar), and is passed whole.
            skip_escape(cur);
            None
        } else if is_ascii_id_part(c) {
            cur.bump();
            Flags::bit(c).filter(|bit| flags & bit == 0)
        } else if continues_name(c) {
            // A character outside ASCII is no flag, whether or not it
            // continues the name.
            cur.bump();
            None
        } else {
            break;
        };
        match bit {
            Some(bit) => flags |= bit,
            // Reported once the whole run of flags is passed.
            None => failure = failure.or(Some(error(ErrorKind::InvalidRegExpFlag, at, cur.pos))),
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    let flags = Flags(flags);
    if flags.has(Flags::UNICODE) && flags.has(Flags::UNICODE_SETS) {
        return Err(error(ErrorKind::InvalidRegExpFlag, flags_start, cur.pos));
    }
    Ok((body, flags))
}

/// Scans a NumericLiteral (§12.9.3) from its first digit or `.`.
fn scan_number(cur: &mut Cursor) -> Result<TokenKind, Error> {
    let start = cur.pos;
    if cur.byte(0) == Some(b'0') {
        match cur.byte(1).map(|b| b | 0x20) {
            Some(b'x') => return prefixed(cur, 16),
            Some(b'o') => return prefixed(cur, 8),
            Some(b'b') => return prefixed(cur, 2),
            _ => {}
        }
        if cur.byte(1).is_some_and(|b| b.is_ascii_digit()) {
            // LegacyOctalIntegerLiteral or NonOctalDecimalIntegerLiteral
            // (§12.9.3, B.1.1 before ES2021): no separators, no BigInt.
            cur.pos += 1;
            let digits = cur.pos;
            let mut octal = true;
            while let Some(b) = cur.byte(0).filter(u8::is_ascii_digit) {
                octal &= b < b'8';
                cur.pos += 1;
            }
            if cur.byte(0) == Some(b'_') {
                return Err(error(ErrorKind::InvalidSeparator, cur.pos, cur.pos + 1));
            }
            if !octal {
                return decimal_rest(cur, start, Some(Legacy::NonOctalDecimal));
            }
            if let Some(e) = misplaced_bigint(cur, start) {
                return Err(e);
            }
            check_after_number(cur)?;
            let text = cur.text.get(digits..cur.pos).unwrap_or("");
            let value = number::power_of_two(text.bytes().map(|b| u32::from(b - b'0')), 3);
            return Ok(TokenKind::Number {
                value,
                legacy: Some(Legacy::Octal),
            });
        }
    }
    match cur.byte(0) {
        // DecimalIntegerLiteral `0` takes no separator or digit after it.
        Some(b'0') => {
            cur.pos += 1;
            if cur.byte(0) == Some(b'_') {
                return Err(error(ErrorKind::InvalidSeparator, cur.pos, cur.pos + 1));
            }
        }
        Some(b'.') => {}
        _ => digits(cur, 10)?,
    }
    decimal_rest(cur, start, None)
}

/// The rest of a DecimalLiteral after its integer part: fraction,
/// exponent and the BigInt suffix.
fn decimal_rest(
    cur: &mut Cursor,
    start: usize,
    legacy: Option<Legacy>,
) -> Result<TokenKind, Error> {
    let mut integer = true;
    if cur.eat(b'.') {
        integer = false;
        if cur.digit(10) {
            digits(cur, 10)?;
        }
    }
    if matches!(cur.byte(0), Some(b'e' | b'E')) {
        integer = false;
        cur.pos += 1;
        if matches!(cur.byte(0), Some(b'+' | b'-')) {
            cur.pos += 1;
        }
        if !cur.digit(10) {
            return Err(error(ErrorKind::MissingDigits, start, cur.pos));
        }
        digits(cur, 10)?;
    }
    if !integer || legacy.is_some() {
        if let Some(e) = misplaced_bigint(cur, start) {
            return Err(e);
        }
    } else if cur.byte(0) == Some(b'n') {
        cur.pos += 1;
        check_after_number(cur)?;
        return Ok(TokenKind::BigInt { radix: 10 });
    }
    check_after_number(cur)?;
    let text = cur.text.get(start..cur.pos).unwrap_or("");
    let value = number::decimal(text.as_bytes())
        .ok_or_else(|| error(ErrorKind::MissingDigits, start, cur.pos))?;
    Ok(TokenKind::Number { value, legacy })
}

/// A BigInt suffix on a literal that takes none (a fraction, an exponent,
/// a legacy number): an `n` alone is refused and passed; an `n` that
/// begins a longer name is left for check_after_number, which refuses
/// and passes the whole name.
fn misplaced_bigint(cur: &mut Cursor, start: usize) -> Option<Error> {
    if cur.byte(0) != Some(b'n') {
        return None;
    }
    let mut after = *cur;
    after.pos += 1;
    if after
        .peek()
        .is_some_and(|c| is_ascii_id_part(c) || c == '\\' || continues_name(c))
    {
        return None;
    }
    cur.pos += 1;
    Some(error(ErrorKind::InvalidBigInt, start, cur.pos))
}

/// A `0x`, `0o` or `0b` literal (§12.9.3).
fn prefixed(cur: &mut Cursor, radix: u32) -> Result<TokenKind, Error> {
    let start = cur.pos;
    cur.pos += 2;
    if !cur.digit(radix) {
        return Err(error(ErrorKind::MissingDigits, start, cur.pos));
    }
    let first = cur.pos;
    digits(cur, radix)?;
    let last = cur.pos;
    if cur.eat(b'n') {
        check_after_number(cur)?;
        return Ok(TokenKind::BigInt { radix: radix as u8 });
    }
    check_after_number(cur)?;
    let text = cur.text.get(first..last).unwrap_or("");
    let value = number::power_of_two(
        text.chars().filter_map(|c| c.to_digit(radix)),
        radix.trailing_zeros(),
    );
    Ok(TokenKind::Number {
        value,
        legacy: None,
    })
}

/// Digits in `radix` with NumericLiteralSeparators, each `_` between two
/// digits; the caller saw the first digit.
fn digits(cur: &mut Cursor, radix: u32) -> Result<(), Error> {
    loop {
        match cur.peek() {
            Some(c) if c.is_digit(radix) => cur.pos += 1,
            Some('_') => {
                let at = cur.pos;
                cur.pos += 1;
                if !cur.digit(radix) {
                    return Err(error(ErrorKind::InvalidSeparator, at, at + 1));
                }
            }
            _ => return Ok(()),
        }
    }
}

/// "The SourceCharacter immediately following a NumericLiteral must not
/// be an IdentifierStart or DecimalDigit" (§12.9.3).
/// The refused name or digits are passed before the error returns.
fn check_after_number(cur: &mut Cursor) -> Result<(), Error> {
    let at = cur.pos;
    // ZWNJ and ZWJ are IdentifierPartChars, not IdentifierStartChars.
    match cur.peek() {
        Some(c) if is_ascii_id_part(c) || c == '\\' || could_be_name(c) => {
            let e = error(ErrorKind::IdentifierAfterNumber, at, at + c.len_utf8());
            while let Some(c) = cur.peek() {
                if c == '\\' {
                    skip_escape(cur);
                } else if is_ascii_id_part(c) || continues_name(c) {
                    cur.bump();
                } else {
                    break;
                }
            }
            Err(e)
        }
        _ => Ok(()),
    }
}

/// Passes a `\` in text skipped after an error, and the `u` escape it
/// begins, four digits or braced (§12.9.4), so recovery takes `\u{…}`
/// whole.
fn skip_escape(cur: &mut Cursor) {
    cur.bump();
    if cur.eat(b'u') {
        let _ = unicode_escape(cur);
    }
}

/// A character outside ASCII that is neither white space nor a line
/// terminator: only a name could hold it.
fn continues_name(c: char) -> bool {
    !c.is_ascii() && !is_whitespace(c) && !is_line_terminator(c)
}

/// A character outside ASCII that may start a name for all the lexer
/// knows before td-unicode: `continues_name` but ZWNJ and ZWJ.
fn could_be_name(c: char) -> bool {
    continues_name(c) && c != ZWNJ && c != ZWJ
}

/// What `scan_name` may start from.
fn starts_name(cur: &Cursor) -> bool {
    cur.peek()
        .is_some_and(|c| is_ascii_id_start(c) || c == '\\' || could_be_name(c))
}

/// A Punctuator, DivPunctuator or RightBracePunctuator (§12.8).
/// The caller has taken `/` under a RegExp goal and `}` under a
/// TemplateTail goal.
fn punctuator(cur: &mut Cursor) -> Result<Punct, Error> {
    let start = cur.pos;
    let (len, punct) = if cur.starts_with(b"?.") && !cur.byte(2).is_some_and(|b| b.is_ascii_digit())
    {
        // OptionalChainingPunctuator: `?.` [lookahead ∉ DecimalDigit].
        (2, Punct::QuestionDot)
    } else {
        let found = PUNCTUATORS
            .iter()
            .find(|(text, _)| cur.starts_with(text))
            .ok_or_else(|| error(ErrorKind::InvalidCharacter, start, start + 1))?;
        (found.0.len(), found.1)
    };
    cur.pos += len;
    Ok(punct)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::token::{Punct as P, PUNCTUATORS};

    const SCRIPT: Options = Options {
        module: false,
        strict: false,
        hashbang: true,
    };
    const STRICT: Options = Options {
        module: false,
        strict: true,
        hashbang: true,
    };
    const MODULE: Options = Options {
        module: true,
        strict: true,
        hashbang: true,
    };

    fn lexer(src: &str, options: Options) -> Lexer<'_> {
        Lexer::new(src.as_bytes(), options).unwrap()
    }

    /// Every token under one goal, through Eof, or the first error.
    fn all(src: &str, options: Options, goal: Goal) -> Result<Vec<Token>, Error> {
        let mut lx = lexer(src, options);
        let mut out = Vec::new();
        loop {
            let t = lx.next_token(goal)?;
            out.push(t);
            if t.kind == TokenKind::Eof {
                return Ok(out);
            }
        }
    }

    fn kinds(src: &str) -> Vec<TokenKind> {
        all(src, SCRIPT, Goal::DIV)
            .unwrap()
            .iter()
            .map(|t| t.kind)
            .collect()
    }

    fn texts(src: &str, options: Options) -> Vec<String> {
        let lx = lexer(src, options);
        all(src, options, Goal::DIV)
            .unwrap()
            .iter()
            .filter(|t| t.kind != TokenKind::Eof)
            .map(|t| lx.text(t.span).to_owned())
            .collect()
    }

    fn first(src: &str, options: Options, goal: Goal) -> Result<Token, Error> {
        lexer(src, options).next_token(goal)
    }

    fn err(src: &str, options: Options) -> ErrorKind {
        match all(src, options, Goal::DIV) {
            Err(e) => e.kind,
            Ok(t) => panic!("{src:?} lexed: {t:?}"),
        }
    }

    fn cooked(src: &str, options: Options, goal: Goal) -> Vec<u16> {
        let lx = lexer(src, options);
        let t = lexer(src, options).next_token(goal).unwrap();
        let mut buf = vec![0u16; src.len() + 4];
        let n = lx.cook(&t, &mut buf).unwrap();
        buf.truncate(n);
        let reported = match t.kind {
            TokenKind::Name { len, .. } | TokenKind::PrivateName { len, .. } => len,
            TokenKind::Str { len, .. } => len,
            TokenKind::Template {
                cooked: Cooked::Len(len),
                ..
            } => len,
            _ => u32::MAX,
        };
        assert_eq!(reported as usize, n, "{src:?}");
        buf
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn string_value(src: &str) -> Vec<u16> {
        cooked(src, SCRIPT, Goal::DIV)
    }

    fn number(src: &str) -> f64 {
        match first(src, SCRIPT, Goal::DIV).unwrap().kind {
            TokenKind::Number { value, .. } => value,
            k => panic!("{src:?}: {k:?}"),
        }
    }

    fn name(word: Option<Word>, escaped: bool, len: u32) -> TokenKind {
        TokenKind::Name { word, escaped, len }
    }

    // §12.2 WhiteSpace and §12.3 LineTerminator; §12.10 reads
    // newline_before.
    #[test]
    fn whitespace_and_line_terminators() {
        let src = "a\t\u{0B}\u{0C}\u{FEFF} \u{A0}\u{1680}\u{2000}\u{200A}\u{202F}\u{205F}\u{3000}b";
        let t = all(src, SCRIPT, Goal::DIV).unwrap();
        assert_eq!(t.len(), 3);
        assert!(!t[1].newline_before);
        for lt in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
            let src = format!("a{lt}b");
            let t = all(&src, SCRIPT, Goal::DIV).unwrap();
            assert_eq!(t.len(), 3, "{src:?}");
            assert!(t[1].newline_before, "{src:?}");
            assert!(!t[0].newline_before);
        }
        // NEL (U+0085) and ZWSP (U+200B) are neither.
        assert_eq!(err("a\u{85}b", SCRIPT), ErrorKind::UnsupportedIdentifier);
        assert_eq!(err("\u{200B}", SCRIPT), ErrorKind::UnsupportedIdentifier);
        assert_eq!(err("a\u{0}", SCRIPT), ErrorKind::InvalidCharacter);
    }

    // §12.4 Comments; a MultiLineComment with a line terminator is one
    // for §12.10.
    #[test]
    fn comments() {
        let t = all("a // x\u{2028}b /* \n */ c /* */ d", SCRIPT, Goal::DIV).unwrap();
        let lines: Vec<bool> = t.iter().map(|t| t.newline_before).collect();
        assert_eq!(lines, [false, true, true, false, false]);
        assert_eq!(texts("a/**/b/***/c//\nd", SCRIPT), ["a", "b", "c", "d"]);
        assert_eq!(err("a /* x", SCRIPT), ErrorKind::UnterminatedComment);
        assert_eq!(err("/*/", SCRIPT), ErrorKind::UnterminatedComment);
        // A comment, not a regular expression, under the RegExp goal.
        let t = first("/* x */ 1", SCRIPT, Goal::REGEXP).unwrap();
        assert!(matches!(t.kind, TokenKind::Number { .. }));
        let t = first("// x\n1", SCRIPT, Goal::REGEXP).unwrap();
        assert!(t.newline_before);
    }

    // B.1.1 HTML-like Comments, in scripts only.
    #[test]
    fn html_like_comments() {
        assert_eq!(texts("a <!-- b\nc", SCRIPT), ["a", "c"]);
        assert_eq!(texts("a<!--b", SCRIPT), ["a"]);
        assert_eq!(
            texts("a <!-- b\nc", MODULE),
            ["a", "<", "!", "--", "b", "c"]
        );
        // SingleLineHTMLCloseComment: after a line terminator, with only
        // whitespace and single-line delimited comments between.
        assert_eq!(texts("a\n--> b\nc", SCRIPT), ["a", "c"]);
        assert_eq!(texts("a\n  /* x */ /**/ --> b\nc", SCRIPT), ["a", "c"]);
        assert_eq!(texts("a\u{2029}-->", SCRIPT), ["a"]);
        // A MultiLineComment holding a line terminator, then the close.
        assert_eq!(texts("a /*\n*/ --> b\nc", SCRIPT), ["a", "c"]);
        assert_eq!(texts("/*\n*/-->b", SCRIPT), Vec::<String>::new());
        // Not at the start of a line: a decrement and a greater-than.
        assert_eq!(texts("x-->y", SCRIPT), ["x", "--", ">", "y"]);
        assert_eq!(texts("a /* */ --> b", SCRIPT), ["a", "--", ">", "b"]);
        // The start of the source is not after a line terminator.
        assert_eq!(texts("-->x", SCRIPT), ["--", ">", "x"]);
        // A hashbang ends at a line terminator, which then counts.
        assert_eq!(texts("#!x\n-->y\nz", SCRIPT), ["z"]);
        // Modules have neither form.
        assert_eq!(texts("a\n-->b", MODULE), ["a", "--", ">", "b"]);
        // The close comment is trivia: the next token is after a newline.
        let t = all("a\n-->b\nc", SCRIPT, Goal::DIV).unwrap();
        assert!(t[1].newline_before);
        // The open comment ends at its line terminator, which counts; on
        // one line with the next token it does not.
        let t = all("a <!-- x\nb", SCRIPT, Goal::DIV).unwrap();
        assert!(t[1].newline_before);
        let t = all("a /**/ <!-- x", SCRIPT, Goal::DIV).unwrap();
        assert!(!t[1].newline_before);
    }

    // §12.5 Hashbang Comments.
    #[test]
    fn hashbang() {
        assert_eq!(texts("#!/usr/bin/env td\nx", SCRIPT), ["x"]);
        assert_eq!(texts("#! x", MODULE), Vec::<String>::new());
        let no = Options {
            hashbang: false,
            ..SCRIPT
        };
        assert_eq!(err("#!x\n", no), ErrorKind::InvalidCharacter);
        // Only at the very start.
        assert_eq!(err(" #!x\n", SCRIPT), ErrorKind::InvalidCharacter);
        assert_eq!(err("\n#!x\n", SCRIPT), ErrorKind::InvalidCharacter);
        assert_eq!(err("x\n#!x\n", SCRIPT), ErrorKind::InvalidCharacter);
        // The line terminator after it comes before the first token.
        let t = all("#!x\ny", SCRIPT, Goal::DIV).unwrap();
        assert!(t[0].newline_before);
        let t = all("#!x", SCRIPT, Goal::DIV).unwrap();
        assert!(!t[0].newline_before);
    }

    // §12.7 Names and Keywords; §12.7.2 ReservedWord.
    #[test]
    fn names_and_words() {
        assert_eq!(
            kinds("var x $ _ $_9 let yield of"),
            [
                name(Some(Word::Var), false, 3),
                name(None, false, 1),
                name(None, false, 1),
                name(None, false, 1),
                name(None, false, 3),
                name(Some(Word::Let), false, 3),
                name(Some(Word::Yield), false, 5),
                name(Some(Word::Of), false, 2),
                TokenKind::Eof,
            ]
        );
        for (text, word) in crate::token::WORDS {
            let src = core::str::from_utf8(text).unwrap();
            assert_eq!(
                first(src, SCRIPT, Goal::DIV).unwrap().kind,
                name(Some(*word), false, text.len() as u32)
            );
            // A longer or shorter name is no word.
            let longer = format!("{src}s");
            assert!(matches!(
                first(&longer, SCRIPT, Goal::DIV).unwrap().kind,
                TokenKind::Name { word: None, .. }
            ));
        }
        assert!(matches!(
            first("instanceofx", SCRIPT, Goal::DIV).unwrap().kind,
            TokenKind::Name { word: None, .. }
        ));
        assert!(matches!(
            first("Var", SCRIPT, Goal::DIV).unwrap().kind,
            TokenKind::Name { word: None, .. }
        ));
    }

    // §12.7.1 Unicode escapes in names: the StringValue decides the word,
    // and the token says it was escaped (§13.1.1 refuses it as keyword).
    #[test]
    fn escaped_names() {
        assert_eq!(kinds("v\\u0061r")[0], name(Some(Word::Var), true, 3));
        assert_eq!(kinds("\\u{76}ar")[0], name(Some(Word::Var), true, 3));
        assert_eq!(
            kinds("\\u{0000000076}ar")[0],
            name(Some(Word::Var), true, 3)
        );
        assert_eq!(kinds("a\\u0030")[0], name(None, true, 2));
        assert_eq!(cooked("\\u0061b\\u{63}", SCRIPT, Goal::DIV), utf16("abc"));
        assert_eq!(
            cooked("a\u{200C}b\u{200D}", SCRIPT, Goal::DIV),
            utf16("a\u{200C}b\u{200D}")
        );
        assert_eq!(cooked("a\\u200Cb", SCRIPT, Goal::DIV), utf16("a\u{200C}b"));
        // A digit cannot start a name, escaped or not; ZWNJ cannot either.
        assert_eq!(err("\\u0030a", SCRIPT), ErrorKind::InvalidNameEscape);
        assert_eq!(err("\\u200Ca", SCRIPT), ErrorKind::InvalidNameEscape);
        assert_eq!(err("\u{200C}a", SCRIPT), ErrorKind::InvalidCharacter);
        // An escape must be a whole \u escape of an identifier character.
        for bad in [
            "a\\",
            "a\\x41",
            "a\\u",
            "a\\u00",
            "a\\u{}",
            "a\\u{110000}",
            "a\\u{41",
            "a\\u002D",
            "a\\uD800",
            "\\u{DC00}",
        ] {
            assert_eq!(err(bad, SCRIPT), ErrorKind::InvalidNameEscape, "{bad:?}");
        }
        // An escape naming white space or a line terminator (§12.2,
        // §12.3) names no identifier character under any Unicode
        // version: a bad escape, not an unsupported identifier.
        for bad in [
            "a\\u00A0",
            "a\\u2028",
            "a\\u{2029}",
            "a\\uFEFF",
            "\\u3000a",
            "a\\u1680",
        ] {
            assert_eq!(err(bad, SCRIPT), ErrorKind::InvalidNameEscape, "{bad:?}");
        }
    }

    // td-js/DESIGN.md, "Lexer": a code point outside ASCII where only an
    // identifier could stand is refused until td-unicode carries
    // ID_Start and ID_Continue; in strings, templates, comments and
    // regular expressions it is plain text.
    #[test]
    fn non_ascii_identifiers_are_refused_until_td_unicode() {
        for bad in ["é", "aé", "π = 1", "a\\u00e9", "\\u{1F600}", "x = 日本"] {
            assert_eq!(
                err(bad, SCRIPT),
                ErrorKind::UnsupportedIdentifier,
                "{bad:?}"
            );
        }
        assert_eq!(texts("'é' /* π */ `日本` // ✓", SCRIPT), ["'é'", "`日本`"]);
        let t = first("/π/u", SCRIPT, Goal::REGEXP).unwrap();
        assert!(matches!(t.kind, TokenKind::RegExp { .. }));
    }

    // §12.7 PrivateIdentifier.
    #[test]
    fn private_names() {
        assert_eq!(
            kinds("#x #\\u0061 #constructor")[..3],
            [
                TokenKind::PrivateName {
                    escaped: false,
                    len: 1
                },
                TokenKind::PrivateName {
                    escaped: true,
                    len: 1
                },
                TokenKind::PrivateName {
                    escaped: false,
                    len: 11
                },
            ]
        );
        assert_eq!(cooked("#a\\u0062", SCRIPT, Goal::DIV), utf16("ab"));
        assert_eq!(err("# x", SCRIPT), ErrorKind::InvalidCharacter);
        assert_eq!(err("#1", SCRIPT), ErrorKind::InvalidCharacter);
        assert_eq!(err("#", SCRIPT), ErrorKind::InvalidCharacter);
        assert_eq!(err("#\u{200C}", SCRIPT), ErrorKind::InvalidCharacter);
        // Only a name follows `#`, so one outside ASCII is the refusal
        // td-unicode lifts (td-js/DESIGN.md, "Lexer").
        assert_eq!(err("#é", SCRIPT), ErrorKind::UnsupportedIdentifier);
        assert_eq!(err("#\\u00e9", SCRIPT), ErrorKind::UnsupportedIdentifier);
    }

    // §12.8 Punctuators, each alone and the longest match first.
    #[test]
    fn punctuators() {
        for (text, punct) in PUNCTUATORS {
            let src = core::str::from_utf8(text).unwrap();
            assert_eq!(
                kinds(src),
                [TokenKind::Punct(*punct), TokenKind::Eof],
                "{src}"
            );
        }
        assert_eq!(kinds("?.")[0], TokenKind::Punct(P::QuestionDot));
        // `?.` [lookahead ∉ DecimalDigit]: a conditional and a number.
        assert_eq!(texts("a?.5:1", SCRIPT), ["a", "?", ".5", ":", "1"]);
        assert_eq!(texts("a?.b", SCRIPT), ["a", "?.", "b"]);
        assert_eq!(texts("a>>>=b>>=c", SCRIPT), ["a", ">>>=", "b", ">>=", "c"]);
        assert_eq!(texts("a---b", SCRIPT), ["a", "--", "-", "b"]);
        assert_eq!(texts("a...b", SCRIPT), ["a", "...", "b"]);
        assert_eq!(texts("a..b", SCRIPT), ["a", ".", ".", "b"]);
        assert_eq!(texts("a??=b?.c", SCRIPT), ["a", "??=", "b", "?.", "c"]);
        assert_eq!(
            texts("a=>b==c===d", SCRIPT),
            ["a", "=>", "b", "==", "c", "===", "d"]
        );
        assert_eq!(texts("a**=b**c", SCRIPT), ["a", "**=", "b", "**", "c"]);
        assert_eq!(texts("a&&=b||=c", SCRIPT), ["a", "&&=", "b", "||=", "c"]);
        assert_eq!(texts("a/=b/c", SCRIPT), ["a", "/=", "b", "/", "c"]);
        assert_eq!(texts("{}", SCRIPT), ["{", "}"]);
        for bad in ["@", "\u{7F}", "\u{1}"] {
            assert_eq!(err(bad, SCRIPT), ErrorKind::InvalidCharacter, "{bad:?}");
        }
    }

    // §12.9.3 NumericLiteral: forms and values (§12.9.3.2).
    #[test]
    fn decimal_literals() {
        assert_eq!(number("0"), 0.0);
        assert_eq!(number("42"), 42.0);
        assert_eq!(number("1_000_000"), 1e6);
        assert_eq!(number("3.25"), 3.25);
        assert_eq!(number(".5"), 0.5);
        assert_eq!(number("5."), 5.0);
        assert_eq!(number("5.e1"), 50.0);
        assert_eq!(number("0.0_1"), 0.01);
        assert_eq!(number("1e3"), 1000.0);
        assert_eq!(number("1E+3"), 1000.0);
        assert_eq!(number("25e-1"), 2.5);
        assert_eq!(number("1_0e1_0"), 1e11);
        assert_eq!(number("0e0"), 0.0);
        assert_eq!(number("0.1"), 0.1);
        assert_eq!(number("1e400"), f64::INFINITY);
        assert_eq!(texts("1..toString", SCRIPT), ["1.", ".", "toString"]);
        assert_eq!(texts("1 .x", SCRIPT), ["1", ".", "x"]);
        assert_eq!(texts("a.5", SCRIPT), ["a", ".5"]);
        assert_eq!(texts("1-1", SCRIPT), ["1", "-", "1"]);
    }

    // §12.9.3 HexIntegerLiteral, OctalIntegerLiteral and
    // BinaryIntegerLiteral, with separators; values per §12.9.3.2.
    #[test]
    fn prefixed_literals() {
        assert_eq!(number("0x1F"), 31.0);
        assert_eq!(number("0XfF"), 255.0);
        assert_eq!(number("0x0"), 0.0);
        assert_eq!(number("0xF_F"), 255.0);
        assert_eq!(number("0o17"), 15.0);
        assert_eq!(number("0O7_7"), 63.0);
        assert_eq!(number("0b101"), 5.0);
        assert_eq!(number("0B1_0"), 2.0);
        assert_eq!(number("0x20000000000001"), 9007199254740992.0);
        for (bad, kind) in [
            ("0x", ErrorKind::MissingDigits),
            ("0xg", ErrorKind::MissingDigits),
            ("0o8", ErrorKind::MissingDigits),
            ("0b2", ErrorKind::MissingDigits),
            ("0b12", ErrorKind::IdentifierAfterNumber),
            ("0o78", ErrorKind::IdentifierAfterNumber),
            ("0x1g", ErrorKind::IdentifierAfterNumber),
            ("0x_1", ErrorKind::MissingDigits),
            ("0x1_", ErrorKind::InvalidSeparator),
            ("0x1__2", ErrorKind::InvalidSeparator),
            ("0b1_2", ErrorKind::InvalidSeparator),
        ] {
            assert_eq!(err(bad, SCRIPT), kind, "{bad:?}");
        }
        // `0x1` then `.5`, a number; the parser refuses the pair.
        assert_eq!(texts("0x1.5", SCRIPT), ["0x1", ".5"]);
    }

    // §12.9.3: separators only between digits.
    #[test]
    fn separators() {
        use ErrorKind::{IdentifierAfterNumber, InvalidSeparator, MissingDigits};
        for (bad, kind) in [
            ("1_", InvalidSeparator),
            ("1__0", InvalidSeparator),
            ("1_.5", InvalidSeparator),
            ("1.5_", InvalidSeparator),
            ("1e5_", InvalidSeparator),
            ("1_e5", InvalidSeparator),
            ("1_n", InvalidSeparator),
            // DecimalIntegerLiteral `0` and the legacy forms take none.
            ("0_1", InvalidSeparator),
            ("00_1", InvalidSeparator),
            ("01_1", InvalidSeparator),
            ("08_1", InvalidSeparator),
            // A fraction or exponent cannot begin with one.
            ("1._5", IdentifierAfterNumber),
            ("1e_5", MissingDigits),
        ] {
            assert_eq!(err(bad, SCRIPT), kind, "{bad:?}");
        }
        assert_eq!(number("0.0_1"), 0.01);
        assert_eq!(number("08.1_1"), 8.11);
    }

    // §12.9.3: LegacyOctalIntegerLiteral and NonOctalDecimalIntegerLiteral,
    // refused in strict code (§12.9.3.1).
    #[test]
    fn legacy_numbers() {
        let t = first("017", SCRIPT, Goal::DIV).unwrap();
        assert_eq!(
            t.kind,
            TokenKind::Number {
                value: 15.0,
                legacy: Some(Legacy::Octal)
            }
        );
        assert_eq!(number("00"), 0.0);
        assert_eq!(number("0777"), 511.0);
        // Rounded as radix 8 (§12.9.3.2): 2^53 + 1 and 2^53 + 3, ties to
        // even.
        assert_eq!(
            number(&format!("04{}1", "0".repeat(16))),
            9007199254740992.0
        );
        assert_eq!(
            number(&format!("04{}3", "0".repeat(16))),
            9007199254740996.0
        );
        let t = first("019", SCRIPT, Goal::DIV).unwrap();
        assert_eq!(
            t.kind,
            TokenKind::Number {
                value: 19.0,
                legacy: Some(Legacy::NonOctalDecimal)
            }
        );
        assert_eq!(number("08.5"), 8.5);
        assert_eq!(number("0778"), 778.0);
        assert_eq!(number("09e1"), 90.0);
        // A legacy octal takes no fraction: `07` then `.5`.
        assert_eq!(texts("07.5", SCRIPT), ["07", ".5"]);
        assert_eq!(texts("07.toString", SCRIPT), ["07", ".", "toString"]);
        for src in ["017", "019", "08.5", "00"] {
            assert_eq!(err(src, STRICT), ErrorKind::LegacyInStrict, "{src}");
            assert_eq!(err(src, MODULE), ErrorKind::LegacyInStrict, "{src}");
        }
        for src in ["0", "0.5", "0e1", "0n", "0x1"] {
            assert!(all(src, STRICT, Goal::DIV).is_ok(), "{src}");
        }
        // set_strict switches it between tokens.
        let mut lx = lexer("017 017", SCRIPT);
        assert!(lx.next_token(Goal::DIV).is_ok());
        lx.set_strict(true);
        assert_eq!(
            lx.next_token(Goal::DIV).unwrap_err().kind,
            ErrorKind::LegacyInStrict
        );
        // Module code is strict (§11.2.2), asked or not, and stays so.
        let module_only = Options {
            module: true,
            strict: false,
            hashbang: false,
        };
        assert_eq!(err("017", module_only), ErrorKind::LegacyInStrict);
        assert_eq!(err(r"'\1'", module_only), ErrorKind::LegacyInStrict);
        let mut lx = lexer("017", MODULE);
        lx.set_strict(false);
        assert!(lx.next_token(Goal::DIV).is_err());
    }

    // §12.9.3: BigInt literals.
    #[test]
    fn bigint_literals() {
        for (src, radix) in [
            ("0n", 10),
            ("123n", 10),
            ("1_0n", 10),
            ("0x1Fn", 16),
            ("0o7n", 8),
            ("0b1n", 2),
        ] {
            assert_eq!(
                kinds(src),
                [TokenKind::BigInt { radix }, TokenKind::Eof],
                "{src}"
            );
        }
        for bad in ["1.5n", "1e3n", "1.n", ".5n", "01n", "08n", "00n"] {
            assert_eq!(err(bad, SCRIPT), ErrorKind::InvalidBigInt, "{bad}");
        }
        assert_eq!(err("1nn", SCRIPT), ErrorKind::IdentifierAfterNumber);
        // A name beginning with `n` after a literal that takes no suffix
        // is a name after a number (§12.9.3), passed whole; a lone
        // misplaced `n` is passed too.
        for (src, kind) in [
            ("1.5name x", ErrorKind::IdentifierAfterNumber),
            ("1e3nx x", ErrorKind::IdentifierAfterNumber),
            ("017new x", ErrorKind::IdentifierAfterNumber),
            ("08n\\u0061 x", ErrorKind::IdentifierAfterNumber),
            ("1.5n x", ErrorKind::InvalidBigInt),
            ("017n x", ErrorKind::InvalidBigInt),
        ] {
            let mut lx = lexer(src, SCRIPT);
            assert_eq!(lx.next_token(Goal::DIV).unwrap_err().kind, kind, "{src}");
            let next = lx.next_token(Goal::DIV).unwrap();
            assert_eq!(lx.text(next.span), "x", "{src}");
        }
    }

    // §12.9.3: no IdentifierStart or DecimalDigit right after a literal.
    #[test]
    fn identifier_after_number() {
        for bad in [
            "3in",
            "3.in",
            "1e3x",
            "0x1z",
            "1$",
            "1\\u0061",
            "5.toString",
            "0nx",
            "1é",
            "07a",
            "08a",
        ] {
            assert_eq!(err(bad, SCRIPT), ErrorKind::IdentifierAfterNumber, "{bad}");
        }
        assert_eq!(err("1_a", SCRIPT), ErrorKind::InvalidSeparator);
        assert_eq!(texts("3 in x", SCRIPT), ["3", "in", "x"]);
        assert_eq!(texts("1\u{A0}", SCRIPT), ["1"]);
        // ZWNJ and ZWJ are IdentifierPartChars, not IdentifierStartChars
        // (§12.7), so the number stands and the character is refused
        // on its own.
        for joiner in ["1\u{200C}", "1\u{200D}"] {
            let mut lx = lexer(joiner, SCRIPT);
            assert!(matches!(
                lx.next_token(Goal::DIV).unwrap().kind,
                TokenKind::Number { .. }
            ));
            let e = lx.next_token(Goal::DIV).unwrap_err();
            assert_eq!(
                (e.kind, e.span),
                (ErrorKind::InvalidCharacter, Span { start: 1, end: 4 }),
                "{joiner:?}"
            );
        }
        assert_eq!(err("1e", SCRIPT), ErrorKind::MissingDigits);
        assert_eq!(err("1e+", SCRIPT), ErrorKind::MissingDigits);
    }

    // §12.9.4 StringLiteral and §12.9.4.1 SV.
    #[test]
    fn strings() {
        assert_eq!(string_value("'abc'"), utf16("abc"));
        assert_eq!(string_value("\"a'b\""), utf16("a'b"));
        assert_eq!(string_value("'a\"b'"), utf16("a\"b"));
        assert_eq!(string_value("''"), utf16(""));
        assert_eq!(
            string_value(r#"'\b\t\n\v\f\r\"\'\\'"#),
            [8, 9, 10, 11, 12, 13, 34, 39, 92]
        );
        // NonEscapeCharacter is itself.
        assert_eq!(string_value(r"'\a\q\é\$'"), utf16("aqé$"));
        assert_eq!(string_value(r"'\0'"), [0]);
        assert_eq!(string_value(r"'\x41\x7e'"), utf16("A~"));
        assert_eq!(string_value(r"'A\u{42}\u{000043}'"), utf16("ABC"));
        assert_eq!(string_value(r"'\u{1F600}'"), utf16("\u{1F600}"));
        assert_eq!(string_value(r"'\u{10FFFF}'"), utf16("\u{10FFFF}"));
        // A lone surrogate escape is a lone code unit.
        assert_eq!(string_value(r"'\uD800'"), [0xD800]);
        assert_eq!(string_value(r"'😀'"), utf16("\u{1F600}"));
        assert_eq!(string_value("'π😀'"), utf16("π😀"));
        // LineContinuation: nothing, for each line terminator.
        assert_eq!(
            string_value("'a\\\nb\\\rc\\\r\nd\\\u{2028}e\\\u{2029}f'"),
            utf16("abcdef")
        );
        // LS and PS stand in a string themselves.
        assert_eq!(string_value("'\u{2028}\u{2029}'"), [0x2028, 0x2029]);
        for (bad, kind) in [
            ("'abc", ErrorKind::UnterminatedString),
            ("'a\nb'", ErrorKind::UnterminatedString),
            ("'a\rb'", ErrorKind::UnterminatedString),
            ("'\\", ErrorKind::UnterminatedString),
            ("\"a'", ErrorKind::UnterminatedString),
            (r"'\x4'", ErrorKind::InvalidEscape),
            (r"'\xg0'", ErrorKind::InvalidEscape),
            (r"'\u004'", ErrorKind::InvalidEscape),
            (r"'\u{}'", ErrorKind::InvalidEscape),
            (r"'\u{110000}'", ErrorKind::InvalidEscape),
            (r"'\u{FFFFFFFFFFFF}'", ErrorKind::InvalidEscape),
            (r"'\u{41'", ErrorKind::InvalidEscape),
            (r"'\u'", ErrorKind::InvalidEscape),
        ] {
            assert_eq!(err(bad, SCRIPT), kind, "{bad:?}");
        }
        let t = first("'a\\u{62}'", SCRIPT, Goal::DIV).unwrap();
        assert_eq!(
            t.kind,
            TokenKind::Str {
                len: 2,
                legacy: None
            }
        );
    }

    // §12.9.4 LegacyOctalEscapeSequence and NonOctalDecimalEscapeSequence,
    // refused in strict code (§12.9.4.1).
    #[test]
    fn legacy_escapes() {
        assert_eq!(string_value(r"'\1'"), [1]);
        assert_eq!(string_value(r"'\7'"), [7]);
        assert_eq!(string_value(r"'\101'"), utf16("A"));
        assert_eq!(string_value(r"'\377'"), [0xFF]);
        // FourToSeven takes one more digit: \40 then '0'.
        assert_eq!(string_value(r"'\400'"), [0x20, u16::from(b'0')]);
        // ZeroToThree takes two more: \012 then '3'.
        assert_eq!(string_value(r"'\0123'"), [0x0A, u16::from(b'3')]);
        assert_eq!(string_value(r"'\08'"), [0, u16::from(b'8')]);
        assert_eq!(string_value(r"'\18'"), [1, u16::from(b'8')]);
        assert_eq!(string_value(r"'\8\9'"), utf16("89"));
        let t = first(r"'a\101b'", SCRIPT, Goal::DIV).unwrap();
        assert_eq!(
            t.kind,
            TokenKind::Str {
                len: 3,
                legacy: Some(Span { start: 2, end: 6 })
            }
        );
        for src in [r"'\1'", r"'\00'", r"'\08'", r"'\8'", r"'\9'", r"'\377'"] {
            assert_eq!(err(src, STRICT), ErrorKind::LegacyInStrict, "{src}");
        }
        // `\0` alone is no legacy escape.
        assert!(all(r"'\0'", STRICT, Goal::DIV).is_ok());
        assert!(all(r"'\0a'", STRICT, Goal::DIV).is_ok());
    }

    fn template(src: &str, goal: Goal) -> (Part, Cooked, Vec<u16>, Vec<u16>) {
        let lx = lexer(src, SCRIPT);
        let t = lexer(src, SCRIPT).next_token(goal).unwrap();
        let TokenKind::Template {
            part,
            cooked: c,
            raw_len,
        } = t.kind
        else {
            panic!("{src:?}: {t:?}");
        };
        let mut raw = vec![0u16; src.len()];
        let n = lx.cook_raw(&t, &mut raw).unwrap();
        raw.truncate(n);
        assert_eq!(n, raw_len as usize);
        let value = match c {
            Cooked::Len(_) => cooked(src, SCRIPT, goal),
            Cooked::Invalid(_) => {
                assert_eq!(
                    lx.cook(&t, &mut raw.clone()).unwrap_err().kind,
                    ErrorKind::NotCookable
                );
                Vec::new()
            }
        };
        (part, c, value, raw)
    }

    // §12.9.6 Template Literal Lexical Components; §12.9.6.1 TV and TRV.
    #[test]
    fn templates() {
        let (part, _, tv, trv) = template("`abc`", Goal::DIV);
        assert_eq!(
            (part, tv, trv),
            (Part::NoSubstitution, utf16("abc"), utf16("abc"))
        );
        let (part, _, tv, _) = template("`a${", Goal::DIV);
        assert_eq!((part, tv), (Part::Head, utf16("a")));
        let (part, _, tv, _) = template("}b${", Goal::TEMPLATE_TAIL);
        assert_eq!((part, tv), (Part::Middle, utf16("b")));
        let (part, _, tv, _) = template("}c`", Goal::REGEXP_OR_TEMPLATE_TAIL);
        assert_eq!((part, tv), (Part::Tail, utf16("c")));
        // `$` not before `{` is text; `{` alone too.
        let (_, _, tv, _) = template("`$ $$ {}`", Goal::DIV);
        assert_eq!(tv, utf16("$ $$ {}"));
        // Escapes cook; raw keeps the source.
        let (_, _, tv, trv) = template(r"`\n\x41\u{42}C\0\'`", Goal::DIV);
        assert_eq!(tv, [10, 65, 66, 67, 0, 39]);
        assert_eq!(trv, utf16(r"\n\x41\u{42}C\0\'"));
        // CR and CRLF are LF in TV and TRV; LS and PS stay.
        let (_, _, tv, trv) = template("`a\r\nb\rc\u{2028}d`", Goal::DIV);
        assert_eq!(tv, utf16("a\nb\nc\u{2028}d"));
        assert_eq!(trv, utf16("a\nb\nc\u{2028}d"));
        // A line continuation: nothing in TV, `\` and LF in TRV.
        let (_, _, tv, trv) = template("`a\\\r\nb\\\nc`", Goal::DIV);
        assert_eq!(tv, utf16("abc"));
        assert_eq!(trv, utf16("a\\\nb\\\nc"));
        let (_, _, tv, _) = template("`π😀`", Goal::DIV);
        assert_eq!(tv, utf16("π😀"));
        assert_eq!(err("`abc", SCRIPT), ErrorKind::UnterminatedTemplate);
        assert_eq!(err("`a$", SCRIPT), ErrorKind::UnterminatedTemplate);
        assert_eq!(err("`\\", SCRIPT), ErrorKind::UnterminatedTemplate);
        // `}` is a punctuator unless the goal is a template tail.
        assert_eq!(kinds("}")[0], TokenKind::Punct(P::RBrace));
        assert_eq!(
            first("}", SCRIPT, Goal::TEMPLATE_TAIL).unwrap_err().kind,
            ErrorKind::UnterminatedTemplate
        );
    }

    // §12.9.6 NotEscapeSequence: no TV (an error unless tagged, §13.15.1),
    // and the template goes on.
    #[test]
    fn template_invalid_escapes() {
        for (src, raw) in [
            (r"`\01`", r"\01"),
            (r"`\1`", r"\1"),
            (r"`\9`", r"\9"),
            (r"`\08`", r"\08"),
            (r"`\x`", r"\x"),
            (r"`\x4`", r"\x4"),
            (r"`\xg`", r"\xg"),
            (r"`\u`", r"\u"),
            (r"`\u12`", r"\u12"),
            (r"`\u{`", r"\u{"),
            (r"`\u{}`", r"\u{}"),
            (r"`\u{110000}`", r"\u{110000}"),
            (r"`\u{12`", r"\u{12"),
            (r"`\u{12 x}`", r"\u{12 x}"),
            (r"`a\u{g}b\x4`", r"a\u{g}b\x4"),
        ] {
            let (part, c, _, trv) = template(src, Goal::DIV);
            assert_eq!(part, Part::NoSubstitution, "{src}");
            assert!(matches!(c, Cooked::Invalid(_)), "{src}");
            assert_eq!(trv, utf16(raw), "{src}");
        }
        // The invalid escape's span, and a substitution after it.
        let t = first(r"`ab\xg${", SCRIPT, Goal::DIV).unwrap();
        assert_eq!(
            t.kind,
            TokenKind::Template {
                part: Part::Head,
                cooked: Cooked::Invalid(Span { start: 3, end: 5 }),
                raw_len: 5,
            }
        );
        // NotEscapeSequence `0 DecimalDigit` is both digits.
        for (src, end) in [(r"`\01`", 4), (r"`\08`", 4), (r"`\1`", 3)] {
            let t = first(src, SCRIPT, Goal::DIV).unwrap();
            let TokenKind::Template { cooked, .. } = t.kind else {
                panic!("{src}");
            };
            assert_eq!(cooked, Cooked::Invalid(Span { start: 1, end }), "{src}");
        }
        let t = first(r"`\u$`", SCRIPT, Goal::DIV).unwrap();
        assert!(matches!(
            t.kind,
            TokenKind::Template {
                part: Part::NoSubstitution,
                ..
            }
        ));
        let t = first(r"`\u${", SCRIPT, Goal::DIV).unwrap();
        assert!(matches!(
            t.kind,
            TokenKind::Template {
                part: Part::Head,
                ..
            }
        ));
        // Legacy octal is no escape in a template, sloppy or strict.
        let t = first(r"`\0`", STRICT, Goal::DIV).unwrap();
        assert!(matches!(
            t.kind,
            TokenKind::Template {
                cooked: Cooked::Len(1),
                ..
            }
        ));
    }

    // A whole template with substitutions, the goals chosen as the
    // syntactic grammar would.
    #[test]
    fn template_with_substitutions() {
        let src = "`a${b}c${`d${e}`}f`";
        let mut lx = lexer(src, SCRIPT);
        let goals = [
            Goal::REGEXP,        // `a${
            Goal::REGEXP,        // b
            Goal::TEMPLATE_TAIL, // }c${
            Goal::REGEXP,        // `d${
            Goal::REGEXP,        // e
            Goal::TEMPLATE_TAIL, // }`
            Goal::TEMPLATE_TAIL, // }f`
            Goal::DIV,
        ];
        let mut got = Vec::new();
        for goal in goals {
            let t = lx.next_token(goal).unwrap();
            got.push(lx.text(t.span).to_owned());
        }
        assert_eq!(got, ["`a${", "b", "}c${", "`d${", "e", "}`", "}f`", ""]);
    }

    // §12.9.5 Regular Expression Literals; the goal decides `/` (§12).
    #[test]
    fn regular_expressions() {
        let regexp = |src: &str| -> (String, Flags) {
            let lx = lexer(src, SCRIPT);
            let t = lexer(src, SCRIPT).next_token(Goal::REGEXP).unwrap();
            let TokenKind::RegExp { body, flags } = t.kind else {
                panic!("{src:?}: {t:?}");
            };
            (lx.text(body).to_owned(), flags)
        };
        assert_eq!(regexp("/ab+c/"), ("ab+c".into(), Flags(0)));
        assert_eq!(regexp("/[/]/").0, "[/]");
        assert_eq!(regexp(r"/a\/b/").0, r"a\/b");
        assert_eq!(regexp(r"/[\]/]/").0, r"[\]/]");
        assert_eq!(regexp(r"/=/").0, "=");
        let (_, f) = regexp("/x/dgimsuy");
        assert_eq!(f, Flags(!Flags::UNICODE_SETS));
        let (_, f) = regexp("/x/v");
        assert!(f.has(Flags::UNICODE_SETS) && !f.has(Flags::UNICODE));
        assert_eq!(texts("a / b / c", SCRIPT), ["a", "/", "b", "/", "c"]);
        // Followed by whitespace outside ASCII, the flags end.
        let t = all("/x/g\u{A0}y", SCRIPT, Goal::REGEXP).unwrap();
        assert_eq!(t.len(), 3);
        for (bad, kind) in [
            ("/abc", ErrorKind::UnterminatedRegExp),
            ("/a\nb/", ErrorKind::UnterminatedRegExp),
            ("/a\u{2028}/", ErrorKind::UnterminatedRegExp),
            ("/a\\\n/", ErrorKind::UnterminatedRegExp),
            ("/a\\", ErrorKind::UnterminatedRegExp),
            ("/[/", ErrorKind::UnterminatedRegExp),
            ("/a/gg", ErrorKind::InvalidRegExpFlag),
            ("/a/x", ErrorKind::InvalidRegExpFlag),
            ("/a/G", ErrorKind::InvalidRegExpFlag),
            ("/a/1", ErrorKind::InvalidRegExpFlag),
            ("/a/_", ErrorKind::InvalidRegExpFlag),
            ("/a/g$", ErrorKind::InvalidRegExpFlag),
            ("/a/uv", ErrorKind::InvalidRegExpFlag),
            ("/a/\\u0067", ErrorKind::InvalidRegExpFlag),
            ("/a/gé", ErrorKind::InvalidRegExpFlag),
            ("/a/g\u{200C}", ErrorKind::InvalidRegExpFlag),
        ] {
            assert_eq!(
                first(bad, SCRIPT, Goal::REGEXP).unwrap_err().kind,
                kind,
                "{bad:?}"
            );
        }
    }

    // §12: the syntactic grammar picks the goal, so the caller re-lexes
    // the same text under another one.
    #[test]
    fn checkpoint_and_restore() {
        let mut lx = lexer("x /a/g", SCRIPT);
        lx.next_token(Goal::DIV).unwrap();
        let mark = lx.checkpoint();
        assert_eq!(
            lx.next_token(Goal::DIV).unwrap().kind,
            TokenKind::Punct(P::Slash)
        );
        lx.restore(mark);
        assert!(matches!(
            lx.next_token(Goal::REGEXP).unwrap().kind,
            TokenKind::RegExp { .. }
        ));
        assert_eq!(lx.next_token(Goal::DIV).unwrap().kind, TokenKind::Eof);
        assert_eq!(lx.next_token(Goal::DIV).unwrap().kind, TokenKind::Eof);
        // Strictness is part of the checkpoint.
        let mut lx = lexer("017", SCRIPT);
        let mark = lx.checkpoint();
        lx.set_strict(true);
        assert!(lx.next_token(Goal::DIV).is_err());
        lx.restore(mark);
        assert!(lx.next_token(Goal::DIV).is_ok());
        // Module code is strict throughout (§11.2.2), whatever checkpoint
        // it is returned to.
        let sloppy = lexer("017", SCRIPT).checkpoint();
        let mut lx = lexer("017", MODULE);
        lx.restore(sloppy);
        assert_eq!(
            lx.next_token(Goal::DIV).unwrap_err().kind,
            ErrorKind::LegacyInStrict
        );
        // A checkpoint of another source inside a character lands on its
        // start, never mid-character.
        let mut other = lexer("aaa", SCRIPT);
        other.next_token(Goal::DIV).unwrap();
        let mut lx = lexer("éx", SCRIPT);
        lx.restore(other.checkpoint().min_with(1));
        assert_eq!(lx.checkpoint().pos, 0);
    }

    impl Checkpoint {
        fn min_with(self, pos: usize) -> Checkpoint {
            Checkpoint {
                pos: self.pos.min(pos),
                ..self
            }
        }
    }

    // td-js/DESIGN.md, "Lexer": the source bound and encoding, spans, and
    // errors as values after which the lexer has moved past what it
    // refused.
    #[test]
    fn spans_and_errors() {
        let t = all("  ab  'c' ", SCRIPT, Goal::DIV).unwrap();
        assert_eq!(t[0].span, Span { start: 2, end: 4 });
        assert_eq!(t[1].span, Span { start: 6, end: 9 });
        assert_eq!(t[2].span, Span { start: 10, end: 10 });
        let e = first("x", SCRIPT, Goal::DIV).map(|_| ());
        assert!(e.is_ok());
        let e = Lexer::new(b"a\xFFb", SCRIPT).err().unwrap();
        assert_eq!(e.kind, ErrorKind::InvalidUtf8);
        assert_eq!(e.span, Span { start: 1, end: 2 });
        // A sequence the source ends inside spans to the end.
        for (src, end) in [(&b"a\xE2\x80"[..], 3), (b"a\xF0\x9F\x98", 4), (b"a\xC3", 2)] {
            let e = Lexer::new(src, SCRIPT).err().unwrap();
            assert_eq!(
                (e.kind, e.span),
                (ErrorKind::InvalidUtf8, Span { start: 1, end })
            );
        }
        let big = vec![b' '; MAX_SOURCE + 1];
        assert_eq!(
            Lexer::new(&big, SCRIPT).err().unwrap().kind,
            ErrorKind::SourceTooLong
        );
        assert!(Lexer::new(&big[..MAX_SOURCE], SCRIPT).is_ok());
        let e = first("a 'b\nc'", SCRIPT, Goal::DIV);
        assert!(e.is_ok());
        let mut lx = lexer("a 'b\nc'", SCRIPT);
        lx.next_token(Goal::DIV).unwrap();
        let e = lx.next_token(Goal::DIV).unwrap_err();
        assert_eq!(
            e,
            Error {
                kind: ErrorKind::UnterminatedString,
                span: Span { start: 2, end: 4 }
            }
        );
        // After an error the lexer has moved on, to the line terminator.
        let next = lx.next_token(Goal::DIV).unwrap();
        assert_eq!(lx.text(next.span), "c");
        assert!(next.newline_before);
        let mut lx = lexer("@@é", SCRIPT);
        assert!(lx.next_token(Goal::DIV).is_err());
        assert!(lx.next_token(Goal::DIV).is_err());
        assert!(lx.next_token(Goal::DIV).is_err());
        assert_eq!(lx.next_token(Goal::DIV).unwrap().kind, TokenKind::Eof);
        // A refused escape inside a string or name: the whole literal is
        // passed, not just the escape.
        for (src, options, kind) in [
            (r"'\1abc' x", STRICT, ErrorKind::LegacyInStrict),
            (r"'\x4g\u{' x", SCRIPT, ErrorKind::InvalidEscape),
            ("ébc x", SCRIPT, ErrorKind::UnsupportedIdentifier),
            (r"a\x41bc x", SCRIPT, ErrorKind::InvalidNameEscape),
            ("aébc x", SCRIPT, ErrorKind::UnsupportedIdentifier),
            ("#ébc x", SCRIPT, ErrorKind::UnsupportedIdentifier),
            ("a\\u00e9bc x", SCRIPT, ErrorKind::UnsupportedIdentifier),
            ("3in x", SCRIPT, ErrorKind::IdentifierAfterNumber),
            ("0x1g\\u0067é x", SCRIPT, ErrorKind::IdentifierAfterNumber),
            ("/a/gxi x", SCRIPT, ErrorKind::InvalidRegExpFlag),
            ("/a/g\\u0067 x", SCRIPT, ErrorKind::InvalidRegExpFlag),
            // Braced escapes (§12.9.4) are passed whole too.
            ("/a/g\\u{67} x", SCRIPT, ErrorKind::InvalidRegExpFlag),
            ("/a/\\u{67}i\\u{2F} x", SCRIPT, ErrorKind::InvalidRegExpFlag),
            ("1\\u{61} x", SCRIPT, ErrorKind::IdentifierAfterNumber),
            // An empty braced escape is passed with its `}`.
            ("a\\u{} x", SCRIPT, ErrorKind::InvalidNameEscape),
            ("/a/g\\u{} x", SCRIPT, ErrorKind::InvalidRegExpFlag),
            ("1\\u{} x", SCRIPT, ErrorKind::IdentifierAfterNumber),
            (
                "0x1g\\u{67}\\u{1F600}b x",
                SCRIPT,
                ErrorKind::IdentifierAfterNumber,
            ),
        ] {
            let mut lx = lexer(src, options);
            let goal = if src.starts_with('/') {
                Goal::REGEXP
            } else {
                Goal::DIV
            };
            assert_eq!(lx.next_token(goal).unwrap_err().kind, kind, "{src}");
            let next = lx.next_token(Goal::DIV).unwrap();
            assert_eq!(lx.text(next.span), "x", "{src}");
        }
        // The first refusal in a literal is the one reported.
        let e = first(r"'\x4 \u12' ", SCRIPT, Goal::DIV).unwrap_err();
        assert_eq!(e.span, Span { start: 1, end: 4 });
    }

    // td-js/DESIGN.md, "Lexer": values are written into caller storage
    // sized from the reported length (§12.9.4.1 SV here).
    #[test]
    fn cooking_needs_room_and_a_value() {
        let src = "'abc' 1";
        let lx = lexer(src, SCRIPT);
        let mut l2 = lexer(src, SCRIPT);
        let s = l2.next_token(Goal::DIV).unwrap();
        let n = l2.next_token(Goal::DIV).unwrap();
        let mut small = [0u16; 2];
        assert_eq!(
            lx.cook(&s, &mut small).unwrap_err().kind,
            ErrorKind::BufferTooSmall
        );
        let mut exact = [0u16; 3];
        assert_eq!(lx.cook(&s, &mut exact), Ok(3));
        assert_eq!(
            lx.cook(&n, &mut exact).unwrap_err().kind,
            ErrorKind::NotCookable
        );
        assert_eq!(
            lx.cook_raw(&s, &mut exact).unwrap_err().kind,
            ErrorKind::NotCookable
        );
        // A token from elsewhere is lexed again and may fail, never panic.
        let other = Token {
            kind: TokenKind::Str {
                len: 0,
                legacy: None,
            },
            span: Span { start: 6, end: 7 },
            newline_before: false,
        };
        assert!(lx.cook(&other, &mut exact).is_err());
        let past = Token {
            span: Span {
                start: 99,
                end: 100,
            },
            ..other
        };
        assert!(lx.cook(&past, &mut exact).is_err());
    }

    // A token whose span is not a whole token of its kind in this source
    // is not cookable: nothing is written from the wrong text.
    #[test]
    fn cooking_refuses_a_token_from_elsewhere() {
        let lx = lexer("123 'abc' \"x' #p 1abc1 `a${b}c` `\\xg`", SCRIPT);
        let token = |kind: TokenKind, start: u32, end: u32| Token {
            kind,
            span: Span { start, end },
            newline_before: false,
        };
        let name = TokenKind::Name {
            word: None,
            escaped: false,
            len: 3,
        };
        let private = TokenKind::PrivateName {
            escaped: false,
            len: 1,
        };
        let string = TokenKind::Str {
            len: 3,
            legacy: None,
        };
        let template = |part| TokenKind::Template {
            part,
            cooked: Cooked::Len(1),
            raw_len: 1,
        };
        let mut buf = [0u16; 16];
        for (t, why) in [
            (token(name, 0, 3), "a name at digits"),
            (token(name, 3, 3), "an empty name"),
            (token(name, 5, 7), "a name inside a string"),
            (token(name, 18, 20), "a name short of its end"),
            (token(private, 15, 16), "a private name without its #"),
            (token(string, 17, 22), "a string quoted by digits"),
            (token(string, 4, 8), "a string short of its end"),
            (token(string, 10, 14), "a string with mismatched quotes"),
            (token(template(Part::Head), 28, 31), "a head at a tail"),
            (token(template(Part::Middle), 23, 27), "a middle at a head"),
            (
                token(template(Part::NoSubstitution), 23, 27),
                "an open piece",
            ),
            (
                token(template(Part::Head), 23, 26),
                "a head short of its end",
            ),
            (token(template(Part::NoSubstitution), 32, 37), "no TV"),
        ] {
            assert_eq!(
                lx.cook(&t, &mut buf).unwrap_err().kind,
                ErrorKind::NotCookable,
                "{why}"
            );
        }
        // The same kinds at their own tokens cook; a piece without a TV
        // still has its TRV.
        assert_eq!(lx.cook(&token(name, 15, 16), &mut buf), Ok(1));
        assert_eq!(lx.cook(&token(private, 14, 16), &mut buf), Ok(1));
        assert_eq!(lx.cook(&token(string, 4, 9), &mut buf), Ok(3));
        assert_eq!(
            lx.cook(&token(template(Part::Head), 23, 27), &mut buf),
            Ok(1)
        );
        assert_eq!(
            lx.cook(&token(template(Part::Tail), 28, 31), &mut buf),
            Ok(1)
        );
        assert_eq!(
            lx.cook_raw(&token(template(Part::NoSubstitution), 32, 37), &mut buf),
            Ok(3)
        );
        assert_eq!(
            lx.cook_raw(&token(template(Part::Middle), 28, 31), &mut buf)
                .unwrap_err()
                .kind,
            ErrorKind::NotCookable
        );
    }

    // Seeded generation, td-written: a stream of valid tokens with the
    // goal each needs lexes back to exactly those tokens, spans and all;
    // random text never panics and every token or error advances.

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }
    }

    const NAMES: &[&str] = &[
        "a",
        "_x",
        "$",
        "await",
        "v\\u0061r",
        "\\u{62}c",
        "of",
        "a\u{200C}b",
        "x1",
    ];
    const NUMBERS: &[&str] = &[
        "0", "1_0", ".5", "3.", "1e-3", "0x1F", "0o7", "0b1_0", "12n", "0xFn", "07", "09.5",
    ];
    const STRINGS: &[&str] = &[
        "''",
        "\"a\"",
        r"'\x41\u{1F600}'",
        r"'\101\8'",
        "'a\\\r\nb'",
        "'\u{2028}π'",
    ];
    const TEMPLATES: &[&str] = &["``", "`a`", r"`\u{`", "`a\r\nb`", r"`\xg`"];
    const REGEXPS: &[&str] = &["/a/", "/[/]/g", r"/\//dgimsy", "/=/v"];
    const TRIVIA: &[&str] = &[
        " ", "\t", "\n", "\r\n", "\u{2028}", "\u{3000}", "/* */", "/*\n*/", "// c\n", "<!-- h\n",
        "\u{FEFF}",
    ];

    #[test]
    fn generated_valid_streams_lex_back() {
        let mut rng = Rng(0x7d_15_1e_c5_ee_d0_00_01);
        for _ in 0..400 {
            let mut src = String::new();
            // (start, end, goal, expected kind class)
            let mut want: Vec<(usize, usize, Goal, u8)> = Vec::new();
            for _ in 0..rng.below(24) {
                src.push_str(rng.pick(TRIVIA));
                let (piece, goal, class) = match rng.below(7) {
                    0 => (rng.pick(NAMES), Goal::DIV, 0),
                    1 => (rng.pick(NUMBERS), Goal::DIV, 1),
                    2 => (rng.pick(STRINGS), Goal::DIV, 2),
                    3 => (rng.pick(TEMPLATES), Goal::DIV, 3),
                    4 => (rng.pick(REGEXPS), Goal::REGEXP, 4),
                    5 => {
                        let (text, _) = PUNCTUATORS[rng.below(PUNCTUATORS.len())];
                        (core::str::from_utf8(text).unwrap(), Goal::DIV, 5)
                    }
                    _ => ("#p", Goal::DIV, 6),
                };
                let start = src.len();
                src.push_str(piece);
                want.push((start, src.len(), goal, class));
                // Keep neighbours apart: a separator no token absorbs.
                src.push(' ');
            }
            let mut lx = lexer(&src, SCRIPT);
            for (start, end, goal, class) in &want {
                let t = lx
                    .next_token(*goal)
                    .unwrap_or_else(|e| panic!("{src:?}: {e:?} at {start}"));
                assert_eq!(
                    (t.span.start as usize, t.span.end as usize),
                    (*start, *end),
                    "{src:?}"
                );
                let got = match t.kind {
                    TokenKind::Name { .. } => 0,
                    TokenKind::Number { .. } | TokenKind::BigInt { .. } => 1,
                    TokenKind::Str { .. } => 2,
                    TokenKind::Template { .. } => 3,
                    TokenKind::RegExp { .. } => 4,
                    TokenKind::Punct(_) => 5,
                    TokenKind::PrivateName { .. } => 6,
                    TokenKind::Eof => 9,
                };
                assert_eq!(got, *class, "{src:?} at {start}");
                let mut buf = vec![0u16; src.len()];
                match t.kind {
                    TokenKind::Name { len, .. }
                    | TokenKind::PrivateName { len, .. }
                    | TokenKind::Str { len, .. }
                    | TokenKind::Template {
                        cooked: Cooked::Len(len),
                        ..
                    } => assert_eq!(lx.cook(&t, &mut buf), Ok(len as usize)),
                    _ => {}
                }
            }
            assert_eq!(lx.next_token(Goal::DIV).unwrap().kind, TokenKind::Eof);
        }
    }

    #[test]
    fn generated_noise_never_panics_and_spans_cover() {
        const ALPHABET: &[&str] = &[
            "a", "0", "9", "_", "$", "x", "n", "e", ".", "/", "*", "\\", "u", "{", "}", "`", "'",
            "\"", "<", "!", "-", ">", "=", "?", "#", "\n", "\r", " ", "é", "\u{2028}", "\u{A0}",
            "😀", "[", "]", "8", "7", "+", "@", "\u{200D}",
        ];
        let mut rng = Rng(0x0dd_ba11_5eed);
        for round in 0..3000 {
            let mut src = String::new();
            for _ in 0..rng.below(40) {
                src.push_str(rng.pick(ALPHABET));
            }
            let options = if round % 3 == 0 { MODULE } else { SCRIPT };
            let mut lx = lexer(&src, options);
            let mut last_end = 0u32;
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps <= src.len() + 2, "no progress on {src:?}");
                let goal = match rng.below(4) {
                    0 => Goal::DIV,
                    1 => Goal::REGEXP,
                    2 => Goal::TEMPLATE_TAIL,
                    _ => Goal::REGEXP_OR_TEMPLATE_TAIL,
                };
                let before = lx.checkpoint();
                match lx.next_token(goal) {
                    Ok(t) => {
                        assert!(t.span.start >= last_end && t.span.end >= t.span.start);
                        assert!(t.span.end as usize <= src.len());
                        // What lies between two tokens is trivia alone.
                        let gap = &src[last_end as usize..t.span.start as usize];
                        let mut trivia = lexer(
                            gap,
                            Options {
                                hashbang: last_end == 0,
                                ..options
                            },
                        );
                        let tail = trivia.next_token(Goal::DIV).unwrap();
                        assert_eq!(tail.kind, TokenKind::Eof, "gap {gap:?} in {src:?}");
                        last_end = t.span.end;
                        let mut buf = vec![0u16; src.len() + 1];
                        let _ = lx.cook(&t, &mut buf);
                        let _ = lx.cook_raw(&t, &mut buf);
                        if t.kind == TokenKind::Eof {
                            break;
                        }
                        assert!(t.span.end > t.span.start);
                    }
                    Err(e) => {
                        assert!(e.span.start <= e.span.end, "{src:?}: {e:?}");
                        assert!(lx.checkpoint().pos > before.pos, "{src:?}");
                        last_end = lx.checkpoint().pos as u32;
                    }
                }
            }
        }
    }
}
