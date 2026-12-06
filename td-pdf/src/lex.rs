//! ISO 32000-2 §7.2 and §7.3's tokens over a byte slice.

use crate::{Effort, Error};

/// One token. Strings and names are raw, escapes and all; the store
/// decodes them once (`store::decode_*`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Token<'a> {
    Int(i64),
    Real(f64),
    /// A literal string's bytes between its outer parentheses.
    Literal(&'a [u8]),
    /// A hexadecimal string's bytes between `<` and `>`.
    Hex(&'a [u8]),
    /// A name's bytes after `/`.
    Name(&'a [u8]),
    ArrayOpen,
    ArrayClose,
    DictOpen,
    DictClose,
    BraceOpen,
    BraceClose,
    /// A run of regular characters that is not a number: `obj`, `R`,
    /// `true`, an operator.
    Keyword(&'a [u8]),
    Eof,
}

pub(crate) fn is_white(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

pub(crate) fn is_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn is_regular(b: u8) -> bool {
    !is_white(b) && !is_delimiter(b)
}

#[derive(Clone, Copy)]
pub(crate) struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    pub(crate) fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    /// The bytes this lexer reads.
    pub(crate) fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Continue at `pos`, as past an inline image's data.
    pub(crate) fn seek(&mut self, pos: usize) {
        self.pos = pos.min(self.data.len());
    }

    fn peek_byte(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    /// Skip white space and comments.
    pub(crate) fn skip_white(&mut self) {
        while let Some(b) = self.peek_byte() {
            if is_white(b) {
                self.pos += 1;
            } else if b == b'%' {
                while let Some(b) = self.peek_byte() {
                    if b == b'\r' || b == b'\n' {
                        break;
                    }
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    /// This lexer seen through no more bytes than `effort` has left to
    /// pay for, so no scan runs past what it can be charged; and whether
    /// the bound cut the data short.
    fn bounded(&self, effort: &mut Effort) -> Result<(Lexer<'a>, bool), Error> {
        // Cancel is read before any scan.
        effort.charge(0)?;
        let left = usize::try_from(effort.left()).unwrap_or(usize::MAX);
        let end = self.pos.saturating_add(left).min(self.data.len());
        let view = Lexer {
            data: self.data.get(..end).unwrap_or(self.data),
            pos: self.pos,
        };
        Ok((view, end < self.data.len()))
    }

    /// The next token, its length and the white space before it charged
    /// to `effort`.
    pub(crate) fn next(&mut self, effort: &mut Effort) -> Result<Token<'a>, Error> {
        let (mut view, cut) = self.bounded(effort)?;
        let start = self.pos;
        view.skip_white();
        let token = view.token();
        if cut && view.pos >= view.data.len() {
            return Err(Error::Work);
        }
        self.pos = view.pos;
        effort.charge_len(self.pos.saturating_sub(start).saturating_add(1))?;
        Ok(token)
    }

    fn rest(&self) -> &'a [u8] {
        self.data.get(self.pos..).unwrap_or(&[])
    }

    fn token(&mut self) -> Token<'a> {
        let Some(b) = self.peek_byte() else {
            return Token::Eof;
        };
        match b {
            b'[' => self.single(Token::ArrayOpen),
            b']' => self.single(Token::ArrayClose),
            b'{' => self.single(Token::BraceOpen),
            b'}' => self.single(Token::BraceClose),
            b'(' => self.literal(),
            b'/' => {
                self.pos += 1;
                let rest = self.rest();
                let len = rest
                    .iter()
                    .position(|&b| !is_regular(b))
                    .unwrap_or(rest.len());
                self.pos += len;
                Token::Name(rest.get(..len).unwrap_or(&[]))
            }
            b'<' => {
                if self.data.get(self.pos + 1) == Some(&b'<') {
                    self.pos += 2;
                    return Token::DictOpen;
                }
                self.pos += 1;
                let rest = self.rest();
                let len = rest.iter().position(|&b| b == b'>').unwrap_or(rest.len());
                self.pos += len;
                if self.peek_byte() == Some(b'>') {
                    self.pos += 1;
                }
                Token::Hex(rest.get(..len).unwrap_or(&[]))
            }
            b'>' => {
                if self.data.get(self.pos + 1) == Some(&b'>') {
                    self.pos += 2;
                    Token::DictClose
                } else {
                    // A stray `>` is a keyword nobody knows, skipped as
                    // any unknown keyword is.
                    self.pos += 1;
                    Token::Keyword(b">")
                }
            }
            b')' => {
                self.pos += 1;
                Token::Keyword(b")")
            }
            _ => {
                let rest = self.rest();
                let len = rest
                    .iter()
                    .position(|&b| !is_regular(b))
                    .unwrap_or(rest.len());
                self.pos += len;
                let word = rest.get(..len).unwrap_or(&[]);
                number(word).unwrap_or(Token::Keyword(word))
            }
        }
    }

    fn single(&mut self, token: Token<'a>) -> Token<'a> {
        self.pos += 1;
        token
    }

    /// A literal string, balanced parentheses and backslash escapes
    /// included; one that runs off the end ends there.
    fn literal(&mut self) -> Token<'a> {
        self.pos += 1;
        let rest = self.rest();
        let mut depth = 1usize;
        let mut i = 0;
        while let Some(&b) = rest.get(i) {
            match b {
                b'\\' => i += 1,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        self.pos += i + 1;
                        return Token::Literal(rest.get(..i).unwrap_or(&[]));
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.pos += rest.len();
        Token::Literal(rest)
    }

    /// Whether `word` follows at the current position, after white space,
    /// as a whole token. The position moves past it only if it does; the
    /// white space read is charged to `effort` either way.
    pub(crate) fn eat_keyword(&mut self, word: &[u8], effort: &mut Effort) -> Result<bool, Error> {
        let (mut probe, cut) = self.bounded(effort)?;
        probe.skip_white();
        if cut && probe.pos >= probe.data.len() {
            return Err(Error::Work);
        }
        effort.charge_len(
            probe
                .pos
                .saturating_sub(self.pos)
                .saturating_add(word.len()),
        )?;
        // The match reads the whole data: a word the bound cuts is not
        // taken for a whole one.
        let rest = self.data.get(probe.pos..).unwrap_or(&[]);
        Ok(
            if rest.starts_with(word) && rest.get(word.len()).is_none_or(|&b| !is_regular(b)) {
                self.pos = probe.pos + word.len();
                true
            } else {
                false
            },
        )
    }
}

/// A run of regular characters read as a number, if it is one. Integers
/// saturate at `i64`; a real is `f64`'s nearest. Readers take `--1` and
/// `1.2.3` too; any minus among its leading signs makes it negative,
/// and a real stops at its second
/// point, as pdf.js does.
pub(crate) fn number(word: &[u8]) -> Option<Token<'static>> {
    let mut rest = word;
    let mut negative = false;
    while let Some((&b, tail)) = rest.split_first() {
        match b {
            b'+' => {}
            b'-' => negative = true,
            _ => break,
        }
        rest = tail;
    }
    let first = *rest.first()?;
    if !first.is_ascii_digit() && first != b'.' {
        return None;
    }
    let int_len = rest
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    let (int_part, after) = rest.split_at(int_len);
    if after.is_empty() {
        let mut value: i64 = 0;
        for &d in int_part {
            let digit = i64::from(d - b'0');
            value = value.saturating_mul(10);
            value = if negative {
                value.saturating_sub(digit)
            } else {
                value.saturating_add(digit)
            };
        }
        return Some(Token::Int(value));
    }
    if after.first() != Some(&b'.') {
        return None;
    }
    let frac = after.get(1..).unwrap_or(&[]);
    let frac_len = frac
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(frac.len());
    if frac_len != frac.len()
        && !frac
            .get(frac_len..)
            .is_some_and(|t| t.first() == Some(&b'.'))
    {
        return None;
    }
    if int_part.is_empty() && frac_len == 0 {
        return Some(Token::Real(0.0));
    }
    let mut value = 0f64;
    for &d in int_part {
        value = value * 10.0 + f64::from(d - b'0');
    }
    let mut scale = 1f64;
    for &d in frac.get(..frac_len).unwrap_or(&[]) {
        scale /= 10.0;
        value += f64::from(d - b'0') * scale;
    }
    if !value.is_finite() {
        value = f64::MAX;
    }
    Some(Token::Real(if negative { -value } else { value }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicBool;

    fn tokens(data: &[u8]) -> Vec<Token<'_>> {
        let cancel = AtomicBool::new(false);
        let mut effort = Effort::new(u64::MAX, &cancel);
        let mut lexer = Lexer::new(data, 0);
        let mut out = Vec::new();
        loop {
            let token = lexer.next(&mut effort).unwrap();
            if token == Token::Eof {
                return out;
            }
            out.push(token);
        }
    }

    #[test]
    fn numbers_read_as_readers_read_them() {
        assert_eq!(number(b"123"), Some(Token::Int(123)));
        assert_eq!(number(b"-17"), Some(Token::Int(-17)));
        assert_eq!(number(b"+0"), Some(Token::Int(0)));
        assert_eq!(number(b"34.5"), Some(Token::Real(34.5)));
        assert_eq!(number(b"-.002"), Some(Token::Real(-0.002)));
        assert_eq!(number(b"4."), Some(Token::Real(4.0)));
        assert_eq!(number(b"--5"), Some(Token::Int(-5)));
        assert_eq!(number(b"1.2.3"), Some(Token::Real(1.2)));
        assert_eq!(
            number(b"99999999999999999999999"),
            Some(Token::Int(i64::MAX))
        );
        assert_eq!(number(b"-"), None);
        assert_eq!(number(b"R"), None);
        assert_eq!(number(b"1e5"), None);
        assert_eq!(number(b"."), Some(Token::Real(0.0)));
    }

    #[test]
    fn tokens_of_every_kind() {
        let got = tokens(b"<</A [1 2.5 (a(b)\\)c) <4F 4b>] /N#20x>> % note\n{ } obj R");
        assert_eq!(
            got,
            vec![
                Token::DictOpen,
                Token::Name(b"A"),
                Token::ArrayOpen,
                Token::Int(1),
                Token::Real(2.5),
                Token::Literal(b"a(b)\\)c"),
                Token::Hex(b"4F 4b"),
                Token::ArrayClose,
                Token::Name(b"N#20x"),
                Token::DictClose,
                Token::BraceOpen,
                Token::BraceClose,
                Token::Keyword(b"obj"),
                Token::Keyword(b"R"),
            ]
        );
    }

    #[test]
    fn unterminated_tokens_end_at_the_end() {
        assert_eq!(tokens(b"(abc"), vec![Token::Literal(b"abc")]);
        assert_eq!(tokens(b"<abc"), vec![Token::Hex(b"abc")]);
        assert_eq!(tokens(b"/"), vec![Token::Name(b"")]);
    }

    #[test]
    fn keywords_are_whole_tokens() {
        let cancel = AtomicBool::new(false);
        let mut effort = Effort::new(u64::MAX, &cancel);
        let mut lexer = Lexer::new(b"  endobj", 0);
        assert!(!lexer.eat_keyword(b"endobjx", &mut effort).unwrap());
        assert!(lexer.eat_keyword(b"endobj", &mut effort).unwrap());
        assert_eq!(lexer.pos(), 8);
        let mut lexer = Lexer::new(b"streamx", 0);
        assert!(!lexer.eat_keyword(b"stream", &mut effort).unwrap());
    }

    #[test]
    fn lexing_charges_its_work_and_reads_cancel() {
        let cancel = AtomicBool::new(false);
        let mut effort = Effort::new(3, &cancel);
        let mut lexer = Lexer::new(b"12 345", 0);
        assert_eq!(lexer.next(&mut effort), Ok(Token::Int(12)));
        assert_eq!(lexer.next(&mut effort), Err(Error::Work));
        // White space and comments cost what they span.
        let spaces = [b' '; 1000];
        let mut effort = Effort::new(500, &cancel);
        assert_eq!(Lexer::new(&spaces, 0).next(&mut effort), Err(Error::Work));
        let mut effort = Effort::new(500, &cancel);
        assert_eq!(
            Lexer::new(&spaces, 0).eat_keyword(b"x", &mut effort),
            Err(Error::Work)
        );
        assert_eq!(number(b"-9223372036854775809"), Some(Token::Int(i64::MIN)));
        // A keyword the bound cuts is not taken whole: `streamx` with
        // just enough work for `stream` is refused, not matched.
        let mut effort = Effort::new(6, &cancel);
        assert_eq!(
            Lexer::new(b"streamx", 0).eat_keyword(b"stream", &mut effort),
            Ok(false)
        );
        cancel.store(true, core::sync::atomic::Ordering::Relaxed);
        let mut effort = Effort::new(100, &cancel);
        assert_eq!(Lexer::new(b"1", 0).next(&mut effort), Err(Error::Cancelled));
    }
}
