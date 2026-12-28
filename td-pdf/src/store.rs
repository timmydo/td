//! One store of parsed objects (DESIGN.md §3): nodes, decoded bytes and
//! the scratch a parse needs, under one budget, so an object is not an
//! allocation of its own and parsing never recurses.

use crate::lex::{Lexer, Token};
use crate::{Bound, Effort, Error, MAX_NESTING, MAX_OBJECTS};
use td_alloc::{Budget, BudgetVec};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Str {
        start: u32,
        len: u32,
    },
    Name {
        start: u32,
        len: u32,
    },
    Array {
        first: u32,
        len: u32,
    },
    /// `len` counts nodes, two an entry: key then value.
    Dict {
        first: u32,
        len: u32,
    },
    Ref {
        num: u32,
        gen: u16,
    },
    /// Data at `start` in the document, `len` bytes, undecoded.
    Stream {
        dict: u32,
        start: u32,
        len: u32,
    },
}

/// A handle to a parsed value, read through the document that made it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Value(pub(crate) u32);

impl Value {
    /// The null every missing value reads as.
    pub const NULL: Value = Value(0);
}

/// An indirect reference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ref {
    pub num: u32,
    pub gen: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Array {
    first: u32,
    len: u32,
}

impl Array {
    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<Value> {
        let index = u32::try_from(index).ok().filter(|&i| i < self.len)?;
        Some(Value(self.first + index))
    }

    pub fn iter(&self) -> impl Iterator<Item = Value> {
        (self.first..self.first + self.len).map(Value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Dict {
    first: u32,
    len: u32,
}

impl Dict {
    /// Entries, each its key and its value.
    pub fn entries(&self) -> impl Iterator<Item = (Value, Value)> {
        let first = self.first;
        (0..self.len / 2).map(move |i| {
            let key = first + 2 * i;
            (Value(key), Value(key + 1))
        })
    }

    pub fn len(&self) -> usize {
        (self.len / 2) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len < 2
    }
}

/// A stream: its dictionary and its undecoded data's place in the
/// document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stream {
    pub(crate) dict: Dict,
    pub(crate) start: u32,
    pub(crate) len: u32,
}

impl Stream {
    pub fn dict(&self) -> Dict {
        self.dict
    }

    /// The undecoded data's length.
    pub fn raw_len(&self) -> usize {
        self.len as usize
    }
}

/// A value as read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Object<'d> {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    String(&'d [u8]),
    Name(&'d [u8]),
    Array(Array),
    Dict(Dict),
    Ref(Ref),
    Stream(Stream),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Array,
    Dict,
}

#[derive(Clone, Copy)]
struct Frame {
    kind: Kind,
    start: usize,
}

pub(crate) struct Store {
    nodes: BudgetVec<Node>,
    bytes: BudgetVec<u8>,
    stack: BudgetVec<Node>,
    frames: BudgetVec<Frame>,
}

/// Keywords that end an object: met inside an unclosed container, they
/// close it rather than being read into it.
const ENDS: &[&[u8]] = &[
    b"endobj",
    b"stream",
    b"endstream",
    b"obj",
    b"xref",
    b"trailer",
];

impl Store {
    pub(crate) fn new(budget: &Budget) -> Result<Self, Error> {
        let mut nodes = BudgetVec::new(budget)?;
        nodes.try_push(Node::Null)?;
        Ok(Self {
            nodes,
            bytes: BudgetVec::new(budget)?,
            stack: BudgetVec::new(budget)?,
            frames: BudgetVec::new(budget)?,
        })
    }

    pub(crate) fn node(&self, value: Value) -> Node {
        self.nodes
            .get(value.0 as usize)
            .copied()
            .unwrap_or(Node::Null)
    }

    pub(crate) fn object(&self, value: Value) -> Object<'_> {
        match self.node(value) {
            Node::Null => Object::Null,
            Node::Bool(b) => Object::Bool(b),
            Node::Int(i) => Object::Int(i),
            Node::Real(r) => Object::Real(r),
            Node::Str { start, len } => Object::String(self.slice(start, len)),
            Node::Name { start, len } => Object::Name(self.slice(start, len)),
            Node::Array { first, len } => Object::Array(Array { first, len }),
            Node::Dict { first, len } => Object::Dict(Dict { first, len }),
            Node::Ref { num, gen } => Object::Ref(Ref { num, gen }),
            Node::Stream { dict, start, len } => match self.node(Value(dict)) {
                Node::Dict {
                    first,
                    len: dict_len,
                } => Object::Stream(Stream {
                    dict: Dict {
                        first,
                        len: dict_len,
                    },
                    start,
                    len,
                }),
                _ => Object::Null,
            },
        }
    }

    fn slice(&self, start: u32, len: u32) -> &[u8] {
        let start = start as usize;
        self.bytes
            .get(start..start.saturating_add(len as usize))
            .unwrap_or(&[])
    }

    /// The value at `key` in `dict`, unresolved; the first of repeated
    /// keys.
    pub(crate) fn dict_get(&self, dict: Dict, key: &[u8]) -> Option<Value> {
        // ISO 32000-2 §7.3.7: an entry whose value is null is absent.
        dict.entries()
            .find(|&(k, _)| self.object(k) == Object::Name(key))
            .map(|(_, v)| v)
            .filter(|&v| self.node(v) != Node::Null)
    }

    pub(crate) fn decrypt_strings(
        &mut self,
        first: usize,
        key: &crate::FileKey,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        for node in self.nodes.get_mut(first..).ok_or(Error::Structure)? {
            if let Node::Str { start, len } = node {
                let at = *start as usize;
                let bytes = self
                    .bytes
                    .get_mut(at..at.saturating_add(*len as usize))
                    .ok_or(Error::Structure)?;
                *len = key.open(bytes, effort)? as u32;
            }
        }
        Ok(())
    }

    /// Where the store ends, to rewind to.
    pub(crate) fn mark(&self) -> (usize, usize) {
        (self.nodes.len(), self.bytes.len())
    }

    /// Drop what was parsed since `mark`. Only for work nothing holds a
    /// handle into, such as a repair that did not finish.
    pub(crate) fn rewind(&mut self, mark: (usize, usize)) {
        self.nodes.truncate(mark.0);
        self.bytes.truncate(mark.1);
    }

    pub(crate) fn push_stream(
        &mut self,
        dict: Value,
        start: u32,
        len: u32,
    ) -> Result<Value, Error> {
        self.add_node(Node::Stream {
            dict: dict.0,
            start,
            len,
        })
    }

    fn add_node(&mut self, node: Node) -> Result<Value, Error> {
        let index = u32::try_from(self.nodes.len()).map_err(|_| Error::Bound(Bound::Objects))?;
        self.nodes.try_push(node)?;
        Ok(Value(index))
    }

    /// Parse one object at the lexer's next token.
    pub(crate) fn parse(&mut self, lexer: &mut Lexer, effort: &mut Effort) -> Result<Value, Error> {
        // A parse that fails leaves nothing: no handle to it left the call.
        let mark = self.mark();
        let parsed = self.parse_value(lexer, effort);
        if parsed.is_err() {
            self.rewind(mark);
        }
        parsed
    }

    fn parse_value(&mut self, lexer: &mut Lexer, effort: &mut Effort) -> Result<Value, Error> {
        self.stack.clear();
        self.frames.clear();
        loop {
            let before = *lexer;
            let node = match lexer.next(effort)? {
                Token::Int(i) if self.frames.is_empty() => match reference_ahead(i, lexer, effort)?
                {
                    Some(r) => r,
                    None => Node::Int(i),
                },
                Token::Int(i) => Node::Int(i),
                Token::Real(r) => Node::Real(r),
                Token::Literal(raw) => self.string(raw, decode_literal, true)?,
                Token::Hex(raw) => self.string(raw, decode_hex, true)?,
                Token::Name(raw) => self.string(raw, decode_name, false)?,
                Token::ArrayOpen => {
                    self.open(Kind::Array)?;
                    continue;
                }
                Token::DictOpen => {
                    self.open(Kind::Dict)?;
                    continue;
                }
                Token::ArrayClose | Token::DictClose if self.frames.is_empty() => {
                    return Err(Error::Syntax)
                }
                Token::ArrayClose | Token::DictClose => self.close()?,
                Token::Keyword(b"true") => Node::Bool(true),
                Token::Keyword(b"false") => Node::Bool(false),
                Token::Keyword(b"null") => Node::Null,
                Token::Keyword(b"R") if !self.frames.is_empty() => {
                    self.reference();
                    continue;
                }
                Token::Keyword(word) if !self.frames.is_empty() && ENDS.contains(&word) => {
                    *lexer = before;
                    let mut node = self.close()?;
                    while !self.frames.is_empty() {
                        self.stack.try_push(node)?;
                        node = self.close()?;
                    }
                    node
                }
                Token::Keyword(_) | Token::BraceOpen | Token::BraceClose
                    if !self.frames.is_empty() =>
                {
                    continue;
                }
                Token::Keyword(_) | Token::BraceOpen | Token::BraceClose | Token::Eof
                    if self.frames.is_empty() =>
                {
                    return Err(Error::Syntax)
                }
                Token::Keyword(_) | Token::BraceOpen | Token::BraceClose | Token::Eof => {
                    // Unclosed at the end of the data: closed there.
                    let mut node = self.close()?;
                    while !self.frames.is_empty() {
                        self.stack.try_push(node)?;
                        node = self.close()?;
                    }
                    node
                }
            };
            if self.frames.is_empty() {
                // Every null is the one null, so a handle compares as one.
                if node == Node::Null {
                    return Ok(Value::NULL);
                }
                return self.add_node(node);
            }
            self.stack.try_push(node)?;
        }
    }

    fn open(&mut self, kind: Kind) -> Result<(), Error> {
        if self.frames.len() >= MAX_NESTING {
            return Err(Error::Bound(Bound::Nesting));
        }
        self.frames.try_push(Frame {
            kind,
            start: self.stack.len(),
        })?;
        Ok(())
    }

    /// Close the innermost container, whatever closed it: a mismatched
    /// bracket closes it as readers do. A dictionary keeps only entries
    /// whose key is a name, so a stray value (the integers of a reference
    /// out of range, say) drops alone instead of shifting every entry
    /// after it.
    fn close(&mut self) -> Result<Node, Error> {
        let frame = self.frames.pop().ok_or(Error::Syntax)?;
        let first = u32::try_from(self.nodes.len()).map_err(|_| Error::Bound(Bound::Objects))?;
        let children = self.stack.get(frame.start..).ok_or(Error::Syntax)?;
        BudgetVec::try_reserve(&mut self.nodes, children.len())?;
        let mut i = 0;
        while let Some(&child) = children.get(i) {
            match frame.kind {
                Kind::Array => {
                    let _ = self.nodes.push_within_capacity(child);
                    i += 1;
                }
                Kind::Dict => match (child, children.get(i + 1)) {
                    (Node::Name { .. }, Some(&value)) => {
                        let _ = self.nodes.push_within_capacity(child);
                        let _ = self.nodes.push_within_capacity(value);
                        i += 2;
                    }
                    _ => i += 1,
                },
            }
        }
        let len =
            u32::try_from(self.nodes.len()).map_err(|_| Error::Bound(Bound::Objects))? - first;
        self.stack.truncate(frame.start);
        Ok(match frame.kind {
            Kind::Array => Node::Array { first, len },
            Kind::Dict => Node::Dict { first, len },
        })
    }

    /// `N G R` in a container: the two integers before it become a
    /// reference; an `R` after anything else is dropped.
    fn reference(&mut self) {
        let Some(frame) = self.frames.last().copied() else {
            return;
        };
        let len = self.stack.len();
        if len < frame.start + 2 {
            return;
        }
        let (Some(&Node::Int(num)), Some(&Node::Int(gen))) =
            (self.stack.get(len - 2), self.stack.get(len - 1))
        else {
            return;
        };
        if let Some(r) = as_ref(num, gen) {
            self.stack.truncate(len - 2);
            // The two popped nodes' room is free; this cannot grow.
            let _ = self.stack.push_within_capacity(r);
        }
    }

    fn string(
        &mut self,
        raw: &[u8],
        decode: fn(&[u8], &mut dyn FnMut(u8)),
        string: bool,
    ) -> Result<Node, Error> {
        let start = u32::try_from(self.bytes.len()).map_err(|_| Error::Bound(Bound::Objects))?;
        // Every decoding is at most as long as its raw bytes, plus the
        // zero a final odd hex digit adds.
        BudgetVec::try_reserve(&mut self.bytes, raw.len().saturating_add(1))?;
        let bytes = &mut self.bytes;
        decode(raw, &mut |b| {
            let _ = bytes.push_within_capacity(b);
        });
        let end = u32::try_from(self.bytes.len()).map_err(|_| Error::Bound(Bound::Objects))?;
        let len = end - start;
        Ok(if string {
            Node::Str { start, len }
        } else {
            Node::Name { start, len }
        })
    }
}

fn as_ref(num: i64, gen: i64) -> Option<Node> {
    let num = u32::try_from(num).ok().filter(|&n| n <= MAX_OBJECTS)?;
    let gen = u16::try_from(gen).ok()?;
    Some(Node::Ref { num, gen })
}

/// At the top of an object an integer is a reference if `G R` follows.
fn reference_ahead(
    num: i64,
    lexer: &mut Lexer,
    effort: &mut Effort,
) -> Result<Option<Node>, Error> {
    let mut probe = *lexer;
    let Token::Int(gen) = probe.next(effort)? else {
        return Ok(None);
    };
    if probe.next(effort)? != Token::Keyword(b"R") {
        return Ok(None);
    }
    let r = as_ref(num, gen);
    if r.is_some() {
        *lexer = probe;
    }
    Ok(r)
}

pub(crate) fn decode_literal(raw: &[u8], out: &mut dyn FnMut(u8)) {
    let mut i = 0;
    while let Some(&b) = raw.get(i) {
        i += 1;
        match b {
            b'\\' => {
                let Some(&e) = raw.get(i) else { break };
                i += 1;
                match e {
                    b'n' => out(b'\n'),
                    b'r' => out(b'\r'),
                    b't' => out(b'\t'),
                    b'b' => out(8),
                    b'f' => out(12),
                    b'0'..=b'7' => {
                        let mut value = u32::from(e - b'0');
                        for _ in 0..2 {
                            match raw.get(i) {
                                Some(&d @ b'0'..=b'7') => {
                                    value = value * 8 + u32::from(d - b'0');
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                        out((value & 0xff) as u8);
                    }
                    b'\r' => {
                        if raw.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'\n' => {}
                    other => out(other),
                }
            }
            b'\r' => {
                if raw.get(i) == Some(&b'\n') {
                    i += 1;
                }
                out(b'\n');
            }
            other => out(other),
        }
    }
}

pub(crate) fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Hex digits in pairs; anything else is skipped, and a final odd digit
/// is followed by 0.
pub(crate) fn decode_hex(raw: &[u8], out: &mut dyn FnMut(u8)) {
    let mut high: Option<u8> = None;
    for &b in raw {
        let Some(d) = hex_digit(b) else { continue };
        match high.take() {
            Some(h) => out(h << 4 | d),
            None => high = Some(d),
        }
    }
    if let Some(h) = high {
        out(h << 4);
    }
}

pub(crate) fn decode_name(raw: &[u8], out: &mut dyn FnMut(u8)) {
    let mut i = 0;
    while let Some(&b) = raw.get(i) {
        if b == b'#' {
            if let (Some(h), Some(l)) = (
                raw.get(i + 1).copied().and_then(hex_digit),
                raw.get(i + 2).copied().and_then(hex_digit),
            ) {
                out(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out(b);
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicBool;

    fn parse(data: &[u8]) -> (Store, Result<Value, Error>, usize) {
        let budget = Budget::new(1 << 20).unwrap();
        let mut store = Store::new(&budget).unwrap();
        let cancel = AtomicBool::new(false);
        let mut effort = Effort::new(u64::MAX, &cancel);
        let mut lexer = Lexer::new(data, 0);
        let value = store.parse(&mut lexer, &mut effort);
        (store, value, lexer.pos())
    }

    #[test]
    fn a_dictionary_with_nested_values_and_references() {
        let (store, value, _) = parse(b"<< /Type /Page /Kids [1 0 R 2 0 R] /N 3 /S (a\\101) >>");
        let Object::Dict(dict) = store.object(value.unwrap()) else {
            panic!("not a dict")
        };
        assert_eq!(dict.len(), 4);
        let ty = store.dict_get(dict, b"Type").unwrap();
        assert_eq!(store.object(ty), Object::Name(b"Page"));
        let kids = store.dict_get(dict, b"Kids").unwrap();
        let Object::Array(kids) = store.object(kids) else {
            panic!("not an array")
        };
        let refs: Vec<_> = kids.iter().map(|v| store.object(v)).collect();
        assert_eq!(
            refs,
            vec![
                Object::Ref(Ref { num: 1, gen: 0 }),
                Object::Ref(Ref { num: 2, gen: 0 })
            ]
        );
        let s = store.dict_get(dict, b"S").unwrap();
        assert_eq!(store.object(s), Object::String(b"aA"));
        assert_eq!(store.dict_get(dict, b"Missing"), None);
    }

    #[test]
    fn a_top_level_reference_and_plain_integers() {
        let (store, value, pos) = parse(b"12 0 R endobj");
        assert_eq!(
            store.object(value.unwrap()),
            Object::Ref(Ref { num: 12, gen: 0 })
        );
        assert_eq!(pos, 6);
        let (store, value, pos) = parse(b"12 0 obj");
        assert_eq!(store.object(value.unwrap()), Object::Int(12));
        assert_eq!(pos, 2);
        let (store, value, _) = parse(b"-1 0 R");
        assert_eq!(store.object(value.unwrap()), Object::Int(-1));
        // A stray `R` at the top is no value, as any other keyword is not.
        assert_eq!(parse(b"R 42").1, Err(Error::Syntax));
    }

    #[test]
    fn strings_decode_their_escapes() {
        let mut got = Vec::new();
        decode_literal(b"a\\n\\(\\)\\\\\\0533\\\r\nb\r\nc\\q\\7", &mut |b| {
            got.push(b)
        });
        assert_eq!(got, b"a\n()\\+3b\nc\x71\x07");
        got.clear();
        decode_hex(b"48 65 6C6c6F7", &mut |b| got.push(b));
        assert_eq!(got, b"Hellop");
        got.clear();
        decode_name(b"A#20B#2", &mut |b| got.push(b));
        assert_eq!(got, b"A B#2");
    }

    #[test]
    fn unclosed_containers_close_at_an_object_end() {
        let (store, value, pos) = parse(b"<< /Length 5 /F [1 2 endobj");
        let Object::Dict(dict) = store.object(value.unwrap()) else {
            panic!("not a dict")
        };
        assert_eq!(dict.len(), 2);
        assert_eq!(pos, 20);
        let (store, value, _) = parse(b"[1 2");
        let Object::Array(array) = store.object(value.unwrap()) else {
            panic!("not an array")
        };
        assert_eq!(array.len(), 2);
    }

    #[test]
    fn a_dictionary_with_an_odd_count_drops_its_last() {
        let (store, value, _) = parse(b"<< /A 1 /B >>");
        let Object::Dict(dict) = store.object(value.unwrap()) else {
            panic!("not a dict")
        };
        assert_eq!(dict.len(), 1);
    }

    #[test]
    fn nesting_is_bounded() {
        let deep = [b'['; MAX_NESTING + 1];
        assert_eq!(parse(&deep).1, Err(Error::Bound(Bound::Nesting)));
        let ok = [b'['; MAX_NESTING];
        assert!(parse(&ok).1.is_ok());
    }

    #[test]
    fn a_stray_close_or_nothing_is_a_syntax_error() {
        assert_eq!(parse(b"]").1, Err(Error::Syntax));
        assert_eq!(parse(b"").1, Err(Error::Syntax));
        assert_eq!(parse(b"endobj").1, Err(Error::Syntax));
    }

    #[test]
    fn every_refused_reservation_is_resources() {
        let data = b"<< /A [1 2 (three) /four <05>] /B << /C 1 0 R >> >>";
        let cancel = AtomicBool::new(false);
        let mut refused = 0;
        for attempts in 0.. {
            let budget = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            let Ok(mut store) = Store::new(&budget) else {
                refused += 1;
                continue;
            };
            let mut effort = Effort::new(u64::MAX, &cancel);
            match store.parse(&mut Lexer::new(data, 0), &mut effort) {
                Ok(_) => break,
                Err(error) => {
                    assert_eq!(error, Error::Resources);
                    refused += 1;
                }
            }
        }
        assert!(refused > 0);
    }
}
