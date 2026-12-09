//! The schema source's tokens (DESIGN.md §13, "Grammar").

use super::{Error, ErrorKind, IDENT_MAX, LITERAL_MAX};

/// Words that cannot name anything, because an expression or a clause
/// could read them either way. Every other keyword is recognized only
/// where it is expected, so `role`, `name`, `key` and `kind` stay usable
/// as column names.
pub(crate) const RESERVED: &[&str] = &[
    "and",
    "as",
    "by",
    "case",
    "check",
    "contains",
    "desc",
    "else",
    "end",
    "exists",
    "false",
    "foreign",
    "from",
    "in",
    "index",
    "is",
    "join",
    "limit",
    "not",
    "null",
    "on",
    "or",
    "order",
    "primary",
    "returning",
    "scan",
    "select",
    "set",
    "then",
    "trigram",
    "true",
    "unique",
    "values",
    "when",
    "where",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tok {
    Eof,
    Ident,
    Int,
    Str,
    Bytes,
    Param,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Dot,
    DotDot,
    Question,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
}

/// A token: its kind, its span, and for `Int` its value, for `Str` and
/// `Bytes` the decoded length.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Token {
    pub tok: Tok,
    pub at: u32,
    pub len: u32,
    pub value: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct Lexer<'s> {
    src: &'s [u8],
    pos: usize,
}

pub(crate) fn ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

pub(crate) fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The source's offsets fit `u32`: [`super::SOURCE_MAX`] is far below.
fn offset(pos: usize) -> u32 {
    u32::try_from(pos).unwrap_or(u32::MAX)
}

impl<'s> Lexer<'s> {
    /// Over a source already held to [`super::SOURCE_MAX`], valid UTF-8
    /// without control characters but tab and line feed.
    pub(crate) fn new(src: &'s [u8]) -> Self {
        Self { src, pos: 0 }
    }

    fn at(&self, i: usize) -> u8 {
        self.src.get(i).copied().unwrap_or(0)
    }

    fn error(&self, at: usize, kind: ErrorKind, message: &'static str) -> Error {
        Error::new(kind, offset(at), message)
    }

    fn skip_space(&mut self) {
        loop {
            match self.at(self.pos) {
                b' ' | b'\t' | b'\n' => self.pos += 1,
                b'-' if self.at(self.pos + 1) == b'-' => {
                    while self.pos < self.src.len() && self.at(self.pos) != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => return,
            }
        }
    }

    pub(crate) fn next(&mut self) -> Result<Token, Error> {
        self.skip_space();
        let start = self.pos;
        let token = |tok, end: usize, value| Token {
            tok,
            at: offset(start),
            len: offset(end - start),
            value,
        };
        if start >= self.src.len() {
            return Ok(token(Tok::Eof, start, 0));
        }
        let b = self.at(start);
        if b == b'x' && self.at(start + 1) == b'\'' {
            return self.bytes(start);
        }
        if ident_start(b) {
            let end = self.word_end(start)?;
            self.pos = end;
            return Ok(token(Tok::Ident, end, 0));
        }
        if b.is_ascii_digit() {
            return self.int(start);
        }
        if b == b'\'' {
            return self.string(start);
        }
        if b == b'$' {
            if !ident_start(self.at(start + 1)) {
                return Err(self.error(start, ErrorKind::Syntax, "`$` without a name"));
            }
            let end = self.word_end(start + 1)?;
            self.pos = end;
            return Ok(token(Tok::Param, end, 0));
        }
        let next = self.at(start + 1);
        let (tok, len) = match b {
            b'(' => (Tok::LParen, 1),
            b')' => (Tok::RParen, 1),
            b'{' => (Tok::LBrace, 1),
            b'}' => (Tok::RBrace, 1),
            b'[' => (Tok::LBracket, 1),
            b']' => (Tok::RBracket, 1),
            b',' => (Tok::Comma, 1),
            b';' => (Tok::Semi, 1),
            b'.' if next == b'.' => (Tok::DotDot, 2),
            b'.' => (Tok::Dot, 1),
            b'?' => (Tok::Question, 1),
            b'=' => (Tok::Eq, 1),
            b'!' if next == b'=' => (Tok::Ne, 2),
            b'<' if next == b'>' => (Tok::Ne, 2),
            b'<' if next == b'=' => (Tok::Le, 2),
            b'<' => (Tok::Lt, 1),
            b'>' if next == b'=' => (Tok::Ge, 2),
            b'>' => (Tok::Gt, 1),
            b'+' => (Tok::Plus, 1),
            b'-' => (Tok::Minus, 1),
            b'*' => (Tok::Star, 1),
            _ => return Err(self.error(start, ErrorKind::Syntax, "unexpected character")),
        };
        self.pos = start + len;
        Ok(token(tok, self.pos, 0))
    }

    fn word_end(&self, start: usize) -> Result<usize, Error> {
        let mut end = start;
        while ident_byte(self.at(end)) && end < self.src.len() {
            end += 1;
        }
        if end - start > IDENT_MAX {
            return Err(self.error(start, ErrorKind::Limit, "a name is at most 64 bytes"));
        }
        Ok(end)
    }

    fn int(&mut self, start: usize) -> Result<Token, Error> {
        let mut end = start;
        let mut value = 0u64;
        while end < self.src.len() && self.at(end).is_ascii_digit() {
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_add(u64::from(self.at(end) - b'0')))
                .ok_or_else(|| self.error(start, ErrorKind::Limit, "number too large"))?;
            end += 1;
        }
        if ident_byte(self.at(end)) && end < self.src.len() {
            return Err(self.error(end, ErrorKind::Syntax, "malformed number"));
        }
        self.pos = end;
        Ok(Token {
            tok: Tok::Int,
            at: offset(start),
            len: offset(end - start),
            value,
        })
    }

    fn string(&mut self, start: usize) -> Result<Token, Error> {
        let mut at = start + 1;
        let mut decoded = 0usize;
        loop {
            match self.src.get(at) {
                None | Some(b'\n') => {
                    return Err(self.error(start, ErrorKind::Syntax, "unterminated string"))
                }
                Some(b'\'') if self.at(at + 1) == b'\'' => at += 2,
                Some(b'\'') => break,
                Some(_) => at += 1,
            }
            decoded += 1;
            if decoded > LITERAL_MAX {
                return Err(self.error(
                    start,
                    ErrorKind::Limit,
                    "a literal is at most 65,535 bytes",
                ));
            }
        }
        self.pos = at + 1;
        Ok(Token {
            tok: Tok::Str,
            at: offset(start),
            len: offset(self.pos - start),
            value: decoded as u64,
        })
    }

    fn bytes(&mut self, start: usize) -> Result<Token, Error> {
        let mut at = start + 2;
        while self.at(at).is_ascii_hexdigit() && at < self.src.len() {
            at += 1;
        }
        if self.at(at) != b'\'' || at >= self.src.len() {
            return Err(self.error(at, ErrorKind::Syntax, "malformed bytes literal"));
        }
        let digits = at - start - 2;
        if !digits.is_multiple_of(2) {
            return Err(self.error(start, ErrorKind::Syntax, "odd number of hex digits"));
        }
        if digits / 2 > LITERAL_MAX {
            return Err(self.error(start, ErrorKind::Limit, "a literal is at most 65,535 bytes"));
        }
        self.pos = at + 1;
        Ok(Token {
            tok: Tok::Bytes,
            at: offset(start),
            len: offset(self.pos - start),
            value: (digits / 2) as u64,
        })
    }
}

/// A string literal's decoded bytes, `''` as one quote, into `out`;
/// returns the length, or `None` when `out` is too short.
pub(crate) fn decode_string(literal: &[u8], out: &mut [u8]) -> Option<usize> {
    let inner = literal.get(1..literal.len().checked_sub(1)?)?;
    let mut n = 0;
    let mut i = 0;
    while let Some(&b) = inner.get(i) {
        *out.get_mut(n)? = b;
        n += 1;
        i += if b == b'\'' { 2 } else { 1 };
    }
    Some(n)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;

    fn tokens(src: &str) -> Vec<(Tok, u64)> {
        let mut lex = Lexer::new(src.as_bytes());
        let mut out = Vec::new();
        loop {
            let t = lex.next().unwrap();
            if t.tok == Tok::Eof {
                return out;
            }
            out.push((t.tok, t.value));
        }
    }

    fn fails(src: &str) -> Error {
        let mut lex = Lexer::new(src.as_bytes());
        loop {
            match lex.next() {
                Ok(t) if t.tok == Tok::Eof => panic!("{src:?} lexed"),
                Ok(_) => {}
                Err(e) => return e,
            }
        }
    }

    #[test]
    fn lexes_every_token() {
        let got = tokens(
            "a_1 42 'it''s' x'00ff' $p ( ) { } [ ] , ; . .. ? = != <> < <= > >= + - * -- c\n",
        );
        let kinds: Vec<Tok> = got.iter().map(|t| t.0).collect();
        use Tok::*;
        assert_eq!(
            kinds,
            [
                Ident, Int, Str, Bytes, Param, LParen, RParen, LBrace, RBrace, LBracket, RBracket,
                Comma, Semi, Dot, DotDot, Question, Eq, Ne, Ne, Lt, Le, Gt, Ge, Plus, Minus, Star
            ]
        );
        assert_eq!(got[1].1, 42);
        assert_eq!(got[2].1, 4);
        assert_eq!(got[3].1, 2);
        assert_eq!(tokens("x 'a'"), [(Ident, 0), (Str, 1)]);
        assert_eq!(tokens("18446744073709551615")[0].1, u64::MAX);
    }

    #[test]
    fn refuses_malformed_tokens() {
        assert_eq!(fails("18446744073709551616").kind, ErrorKind::Limit);
        assert_eq!(fails("12ab").message, "malformed number");
        assert_eq!(fails("'open").message, "unterminated string");
        assert_eq!(fails("'a\nb'").message, "unterminated string");
        assert_eq!(fails("x'0'").message, "odd number of hex digits");
        assert_eq!(fails("x'0g'").message, "malformed bytes literal");
        assert_eq!(fails("$ a").message, "`$` without a name");
        assert_eq!(fails("a ! b").message, "unexpected character");
        assert_eq!(fails("a @").offset, 2);
        let long = "a".repeat(IDENT_MAX + 1);
        assert_eq!(fails(&long).kind, ErrorKind::Limit);
        assert_eq!(tokens(&long[1..]).len(), 1);
        let big = format!("'{}'", "a".repeat(LITERAL_MAX + 1));
        assert_eq!(
            (fails(&big).kind, fails(&big).message),
            (ErrorKind::Limit, "a literal is at most 65,535 bytes")
        );
        let ok = format!("'{}'", "a".repeat(LITERAL_MAX));
        assert_eq!(tokens(&ok)[0].1, LITERAL_MAX as u64);
    }

    #[test]
    fn decodes_quotes() {
        let mut out = [0u8; 8];
        assert_eq!(decode_string(b"'it''s'", &mut out), Some(4));
        assert_eq!(&out[..4], b"it's");
        assert_eq!(decode_string(b"''", &mut out), Some(0));
        assert_eq!(decode_string(b"'abcdefghi'", &mut out), None);
    }
}
