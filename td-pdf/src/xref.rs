//! The cross-reference (DESIGN.md §4): sections read from `startxref`
//! back through `/Prev` and `/XRefStm`, or rebuilt by a scan of the
//! whole file when they cannot be.

use crate::document::{rfind, scan, Document};
use crate::lex::{is_white, Lexer, Token};
use crate::store::{Node, Value};
use crate::{Bound, Effort, Error, Object, MAX_OBJECTS, MAX_XREF_SECTIONS};
use td_alloc::BudgetVec;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Place {
    Free,
    /// Header-relative byte offset of `N G obj`.
    Offset(u32),
    /// The object stream's number and the object's index in it.
    Compressed {
        stream: u32,
        index: u32,
    },
}

/// An object number's place, which section gave it, and what it
/// resolved to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub(crate) num: u32,
    pub(crate) place: Place,
    /// Lower wins: the newer section, or the later definition in a scan.
    seq: u64,
    pub(crate) state: u32,
}

pub(crate) const UNRESOLVED: u32 = u32::MAX;
pub(crate) const IN_PROGRESS: u32 = u32::MAX - 1;

/// Ranks of a repair's entries, above every section's: the objects
/// found in the file, then the members of object streams.
const FOUND: u64 = 1 << 32;
const MEMBER: u64 = 2 << 32;

impl Entry {
    fn new(num: u32, place: Place, seq: u64) -> Self {
        Self {
            num,
            place,
            seq,
            state: UNRESOLVED,
        }
    }

    /// Among entries of one rank, a fixed order: duplicates within a
    /// section, or within one object stream, settle the same way every
    /// time.
    fn tiebreak(&self) -> (u8, u32, u32) {
        match self.place {
            Place::Free => (0, 0, 0),
            Place::Offset(at) => (1, at, 0),
            Place::Compressed { stream, index } => (2, stream, index),
        }
    }
}

/// How far from the end `startxref` is sought.
const TAIL: usize = 4096;

impl<'a> Document<'a> {
    /// Read the sections `startxref` names into the index.
    pub(crate) fn read_xref(&mut self, effort: &mut Effort) -> Result<(), Error> {
        let tail_start = self.input.len().saturating_sub(TAIL);
        let tail = self.input.get(tail_start..).unwrap_or(&[]);
        effort.charge_len(tail.len())?;
        let at = rfind(tail, b"startxref").ok_or(Error::Structure)?;
        let mut lexer = Lexer::new(self.input, tail_start + at + b"startxref".len());
        let Token::Int(start) = lexer.next(effort)? else {
            return Err(Error::Structure);
        };
        let mut next = Some(usize::try_from(start).map_err(|_| Error::Structure)?);
        let mut seen: [usize; MAX_XREF_SECTIONS] = [usize::MAX; MAX_XREF_SECTIONS];
        let mut sections = 0usize;
        // Each section read once: a repeated offset is a cycle.
        let mut visit = |offset: usize, sections: &mut usize| -> Result<(), Error> {
            if seen.get(..*sections).is_some_and(|s| s.contains(&offset)) {
                return Err(Error::Structure);
            }
            let slot = seen
                .get_mut(*sections)
                .ok_or(Error::Bound(Bound::XrefSections))?;
            *slot = offset;
            *sections += 1;
            Ok(())
        };
        while let Some(offset) = next.take() {
            visit(offset, &mut sections)?;
            // A hybrid file's stream entries win over its table's, which
            // mark those objects free; both lose to a newer section's.
            let seq = (sections as u64) * 2;
            let trailer = self.read_section(offset, seq, effort)?;
            self.note_encrypt(trailer)?;
            if self.trailer == Value::NULL {
                self.trailer = trailer;
            }
            if self.root_hint == Value::NULL {
                if let Some(root) = self.trailer_root(trailer) {
                    self.root_hint = root;
                }
            }
            let Object::Dict(dict) = self.store.object(trailer) else {
                return Err(Error::Structure);
            };
            if let Some(stm) = self.direct_offset(dict, b"XRefStm") {
                if self.is_table(offset, effort)? {
                    visit(stm, &mut sections)?;
                    let stream_trailer = self.read_stream_section(stm, seq - 1, effort)?;
                    self.note_encrypt(stream_trailer)?;
                }
            }
            next = self.direct_offset(dict, b"Prev");
        }
        self.settle()
    }

    fn trailer_root(&self, trailer: Value) -> Option<Value> {
        let Object::Dict(dict) = self.store.object(trailer) else {
            return None;
        };
        self.store.dict_get(dict, b"Root")
    }

    fn direct_offset(&self, dict: crate::Dict, key: &[u8]) -> Option<usize> {
        match self.store.object(self.store.dict_get(dict, key)?) {
            Object::Int(i) => usize::try_from(i).ok(),
            _ => None,
        }
    }

    fn is_table(&self, offset: usize, effort: &mut Effort) -> Result<bool, Error> {
        Lexer::new(self.input, offset).eat_keyword(b"xref", effort)
    }

    /// One section, a table or a stream; its trailer dictionary.
    fn read_section(
        &mut self,
        offset: usize,
        seq: u64,
        effort: &mut Effort,
    ) -> Result<Value, Error> {
        if self.is_table(offset, effort)? {
            self.read_table(offset, seq, effort)
        } else {
            self.read_stream_section(offset, seq, effort)
        }
    }

    fn read_table(&mut self, offset: usize, seq: u64, effort: &mut Effort) -> Result<Value, Error> {
        let mut lexer = Lexer::new(self.input, offset);
        lexer.eat_keyword(b"xref", effort)?;
        let mut first_subsection = true;
        loop {
            if lexer.eat_keyword(b"trailer", effort)? {
                return self.store.parse(&mut lexer, effort);
            }
            let (Token::Int(first), Token::Int(count)) = (lexer.next(effort)?, lexer.next(effort)?)
            else {
                return Err(Error::Structure);
            };
            let mut num = u32::try_from(first).map_err(|_| Error::Structure)?;
            let count = u32::try_from(count).map_err(|_| Error::Structure)?;
            let first_here = core::mem::replace(&mut first_subsection, false);
            for i in 0..count {
                let mut probe = lexer;
                let (Token::Int(at), Token::Int(gen), Token::Keyword(kind @ (b"n" | b"f"))) = (
                    probe.next(effort)?,
                    probe.next(effort)?,
                    probe.next(effort)?,
                ) else {
                    // A count past the entries there are: the next
                    // subsection or the trailer follows.
                    break;
                };
                lexer = probe;
                // A first subsection numbered from 1 whose first entry is
                // object 0's free head is numbered from 0, as writers meant.
                if first_here && i == 0 && num == 1 && kind == b"f" && gen == 65535 {
                    num = 0;
                }
                let place = match (kind, u32::try_from(at)) {
                    (b"n", Ok(at)) if at > 0 => Place::Offset(at),
                    _ => Place::Free,
                };
                if num <= MAX_OBJECTS {
                    self.entries.try_push(Entry::new(num, place, seq))?;
                }
                num = num.saturating_add(1);
            }
        }
    }

    fn read_stream_section(
        &mut self,
        offset: usize,
        seq: u64,
        effort: &mut Effort,
    ) -> Result<Value, Error> {
        let value = self.parse_indirect(offset, None, effort)?;
        let Object::Stream(stream) = self.store.object(value) else {
            return Err(Error::Structure);
        };
        let dict = stream.dict();
        // Before its widths or its data: an encrypted file's stream may
        // not read, and its dictionary has already said enough.
        self.note_encrypt(dict_value(&self.store, value))?;
        let mut widths = [0usize; 3];
        let w = self.store.dict_get(dict, b"W").ok_or(Error::Structure)?;
        let Object::Array(w) = self.store.object(w) else {
            return Err(Error::Structure);
        };
        if w.len() != 3 {
            return Err(Error::Structure);
        }
        for (slot, item) in widths.iter_mut().zip(w.iter()) {
            *slot = match self.store.object(item) {
                Object::Int(n) => usize::try_from(n)
                    .ok()
                    .filter(|&n| n <= 8)
                    .ok_or(Error::Structure)?,
                _ => return Err(Error::Structure),
            };
        }
        let size = match self
            .store
            .dict_get(dict, b"Size")
            .map(|v| self.store.object(v))
        {
            Some(Object::Int(n)) => n,
            _ => 0,
        };
        let index = match self
            .store
            .dict_get(dict, b"Index")
            .map(|v| self.store.object(v))
        {
            Some(Object::Array(a)) => Some(a),
            _ => None,
        };
        let [w0, w1, _] = widths;
        let row = widths.iter().sum::<usize>();
        if row == 0 {
            return Err(Error::Structure);
        }
        let decoded = self.own_stream(stream, effort)?.ok_or(Error::Structure)?;
        let mut rows = decoded.bytes().chunks_exact(row);
        let subsections = index.map_or(1, |a| a.len() / 2);
        'sections: for s in 0..subsections {
            let (first, count) = match index {
                Some(a) => {
                    let (Some(f), Some(c)) = (a.get(2 * s), a.get(2 * s + 1)) else {
                        return Err(Error::Structure);
                    };
                    match (self.store.object(f), self.store.object(c)) {
                        (Object::Int(f), Object::Int(c)) => (f, c),
                        _ => return Err(Error::Structure),
                    }
                }
                None => (0, size),
            };
            let first = u32::try_from(first).map_err(|_| Error::Structure)?;
            let count = u32::try_from(count).map_err(|_| Error::Structure)?;
            for i in 0..count {
                let Some(fields) = rows.next() else {
                    break 'sections;
                };
                let (a, rest) = fields.split_at(w0.min(fields.len()));
                let (b, c) = rest.split_at(w1.min(rest.len()));
                let kind = if w0 == 0 { 1 } else { be(a) };
                let (f2, f3) = (be(b), be(c));
                let place = match kind {
                    0 => Place::Free,
                    1 => match u32::try_from(f2) {
                        Ok(at) if at > 0 => Place::Offset(at),
                        _ => Place::Free,
                    },
                    2 => match (u32::try_from(f2), u32::try_from(f3)) {
                        (Ok(stream), Ok(index)) => Place::Compressed { stream, index },
                        _ => Place::Free,
                    },
                    _ => continue,
                };
                let num = first.saturating_add(i);
                if num <= MAX_OBJECTS {
                    self.entries.try_push(Entry::new(num, place, seq))?;
                }
            }
        }
        Ok(dict_value(&self.store, value))
    }

    /// Sort the index by number and keep each number's winning entry.
    pub(crate) fn settle(&mut self) -> Result<(), Error> {
        self.entries
            .sort_unstable_by_key(|e| (e.num, e.seq, e.tiebreak()));
        let mut kept = 0usize;
        let mut last = None;
        for i in 0..self.entries.len() {
            let Some(entry) = self.entries.get(i).copied() else {
                continue;
            };
            if last == Some(entry.num) {
                continue;
            }
            last = Some(entry.num);
            if let Some(slot) = self.entries.get_mut(kept) {
                *slot = entry;
            }
            kept += 1;
        }
        self.entries.truncate(kept);
        Ok(())
    }

    /// Rebuild the index from a scan of the whole file for `N G obj`,
    /// the last definition of each number winning, with the objects of
    /// each object stream found behind the direct ones; take the trailer
    /// from the last `trailer` dictionary or cross-reference stream with
    /// a `/Root`, else the catalog from the last `/Type /Catalog`.
    pub(crate) fn repair(&mut self, effort: &mut Effort) -> Result<(), Error> {
        if self.security.is_some() || self.pending_encrypt.is_some_and(|v| v != Value::NULL) {
            return Err(Error::Encrypted);
        }
        // A repair stopped by its caller's bound (work, budget, cancel)
        // leaves the index it started from, so a later call with more
        // can repair it then.
        let fresh = BudgetVec::new(&self.budget)?;
        let entries = core::mem::replace(&mut self.entries, fresh);
        let saved = (self.trailer, self.root_hint, self.repaired);
        let mark = self.store.mark();
        let result = self.rebuild(effort);
        if result.is_err() {
            self.entries = entries;
            (self.trailer, self.root_hint, self.repaired) = saved;
            // Its objects were parsed for an index that is gone; no handle
            // to them left the repair.
            self.store.rewind(mark);
        }
        result
    }

    fn rebuild(&mut self, effort: &mut Effort) -> Result<(), Error> {
        self.repaired = true;
        self.trailer = Value::NULL;
        self.root_hint = Value::NULL;
        let input = self.input;
        // Two whole-file scans, for objects and for trailers.
        effort.charge_len(input.len())?;
        effort.charge_len(input.len())?;
        let mut found = 0u32;
        let mut at = 0;
        while let Some(p) = scan(input.get(at..).unwrap_or(&[]), b"obj", effort)? {
            let pos = at + p;
            at = pos + 3;
            if let Some((num, start)) = object_header(input, pos) {
                found = found.saturating_add(1);
                if let Ok(offset) = u32::try_from(start) {
                    self.entries.try_push(Entry::new(
                        num,
                        Place::Offset(offset),
                        FOUND + u64::from(u32::MAX - found),
                    ))?;
                }
            }
        }
        let mut at = 0;
        while let Some(p) = scan(input.get(at..).unwrap_or(&[]), b"trailer", effort)? {
            let start = at + p;
            let pos = start + b"trailer".len();
            at = pos;
            // A whole keyword: not a name's `/trailer`, not inside a word.
            let before = start.checked_sub(1).and_then(|i| input.get(i)).copied();
            let after = input.get(pos).copied();
            let regular = |b: u8| !is_white(b) && !crate::lex::is_delimiter(b);
            if before.is_some_and(|b| regular(b) || b == b'/' || b == b'%')
                || after.is_some_and(regular)
            {
                continue;
            }
            let mut lexer = Lexer::new(input, pos);
            match self.store.parse(&mut lexer, effort) {
                Ok(value) => {
                    self.note_encrypt(value)?;
                    if self.trailer_root(value).is_some() {
                        self.trailer = value;
                    }
                }
                Err(error) if error.stops() => return Err(error),
                Err(_) => {}
            }
        }
        self.settle()?;
        // Each direct object read once: an object stream's members join
        // behind the direct objects, and a cross-reference stream's
        // dictionary or a catalog may stand for a trailer that is gone.
        // The index is in number order: "last" is by place in the file.
        let mut members = BudgetVec::new(&self.budget)?;
        let mut streams: BudgetVec<(u32, u32, Value)> = BudgetVec::new(&self.budget)?;
        let mut catalog = (0u32, Value::NULL);
        let mut xref_trailer = (0u32, Value::NULL);
        // First every direct object, classified, so each cross-reference
        // stream's /Encrypt is seen before any object stream is decoded.
        for i in 0..self.entries.len() {
            let Some(entry) = self.entries.get(i).copied() else {
                continue;
            };
            let Place::Offset(offset) = entry.place else {
                continue;
            };
            let value = match self.resolve_ref(entry.num, effort) {
                Ok(value) => value,
                Err(error) if error.stops() => return Err(error),
                Err(_) => continue,
            };
            let (dict, is_dict) = match self.store.object(value) {
                Object::Dict(dict) => (dict, true),
                Object::Stream(stream) => (stream.dict(), false),
                _ => continue,
            };
            let ty = match self
                .store
                .dict_get(dict, b"Type")
                .map(|t| self.store.object(t))
            {
                Some(Object::Name(b"Catalog")) => Found::Catalog,
                Some(Object::Name(b"XRef")) => Found::XRef,
                Some(Object::Name(b"ObjStm")) => Found::ObjStm,
                _ => Found::Other,
            };
            match ty {
                // A catalog is a dictionary; a stream so typed is not one.
                Found::Catalog if is_dict && offset >= catalog.0 => {
                    catalog = (offset, value);
                }
                // Every cross-reference stream found is a trailer that may
                // name `/Encrypt`, whatever its place or `/Root`.
                Found::XRef => {
                    self.note_encrypt(dict_value(&self.store, value))?;
                    if offset >= xref_trailer.0 && self.store.dict_get(dict, b"Root").is_some() {
                        xref_trailer = (offset, dict_value(&self.store, value));
                    }
                }
                Found::ObjStm => streams.try_push((entry.num, offset, value))?,
                _ => {}
            }
        }
        // Then the object streams' members.
        for &(num, offset, value) in streams.iter() {
            match self.objstm_members(num, offset, value, &mut members, effort) {
                Ok(()) => {}
                Err(error) if error.stops() => return Err(error),
                Err(_) => {}
            }
        }
        for entry in members.iter() {
            self.entries.try_push(*entry)?;
        }
        self.settle()?;
        if self.trailer == Value::NULL {
            self.trailer = xref_trailer.1;
        }
        if let Some(root) = self.trailer_root(self.trailer) {
            self.root_hint = root;
        } else if catalog.1 != Value::NULL {
            self.root_hint = catalog.1;
        } else {
            self.root_hint = self.compressed_catalog(effort)?;
        }
        Ok(())
    }

    /// With no trailer's root and no direct catalog, the last catalog
    /// among the object streams' members, by stream and then by place in
    /// it; null if none is.
    fn compressed_catalog(&mut self, effort: &mut Effort) -> Result<Value, Error> {
        let mut found = ((0u32, 0u32), Value::NULL);
        for i in 0..self.entries.len() {
            let Some(entry) = self.entries.get(i).copied() else {
                continue;
            };
            let Place::Compressed { stream, index } = entry.place else {
                continue;
            };
            let value = match self.resolve_ref(entry.num, effort) {
                Ok(value) => value,
                Err(error) if error.stops() => return Err(error),
                Err(_) => continue,
            };
            let Object::Dict(dict) = self.store.object(value) else {
                continue;
            };
            let catalog = self
                .store
                .dict_get(dict, b"Type")
                .is_some_and(|t| self.store.object(t) == Object::Name(b"Catalog"));
            let at = (self.stream_offset(stream), index);
            if catalog && at >= found.0 {
                found = (at, value);
            }
        }
        Ok(found.1)
    }

    fn stream_offset(&self, stream: u32) -> u32 {
        let entry = self
            .entries
            .binary_search_by_key(&stream, |e| e.num)
            .ok()
            .and_then(|i| self.entries.get(i));
        match entry.map(|e| e.place) {
            Some(Place::Offset(at)) => at,
            _ => 0,
        }
    }

    /// The members an object stream's header names, the later stream in
    /// the file winning a number two of them name.
    fn objstm_members(
        &mut self,
        num: u32,
        offset: u32,
        value: Value,
        members: &mut BudgetVec<Entry>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let Object::Stream(stream) = self.store.object(value) else {
            return Ok(());
        };
        let count = match self.get_int(stream.dict(), b"N", effort)? {
            Some(n) => u32::try_from(n).map_err(|_| Error::Structure)?,
            None => return Ok(()),
        };
        let Some(first) = self
            .get_int(stream.dict(), b"First", effort)?
            .and_then(|f| usize::try_from(f).ok())
        else {
            return Ok(());
        };
        let Some(decoded) = self.own_stream(stream, effort)? else {
            return Ok(());
        };
        let size = decoded.bytes().len();

        let mut lexer = Lexer::new(decoded.bytes(), 0);
        for index in 0..count {
            let (Token::Int(member), Token::Int(at)) = (lexer.next(effort)?, lexer.next(effort)?)
            else {
                break;
            };
            // A member is admitted only where its header places it within
            // the data: one placed nowhere would make every lookup of it
            // decode the whole stream again.
            let inside = usize::try_from(at)
                .ok()
                .and_then(|at| first.checked_add(at))
                .is_some_and(|at| at < size);
            if !inside {
                continue;
            }
            let Ok(member) = u32::try_from(member) else {
                continue;
            };
            if member <= MAX_OBJECTS {
                members.try_push(Entry::new(
                    member,
                    Place::Compressed { stream: num, index },
                    MEMBER + u64::from(u32::MAX - offset),
                ))?;
            }
        }
        Ok(())
    }
}

/// What a repair looks for among the objects it finds.
#[derive(Clone, Copy)]
enum Found {
    Catalog,
    XRef,
    ObjStm,
    Other,
}

/// The value a trailer is: a cross-reference stream's dictionary.
fn dict_value(store: &crate::store::Store, value: Value) -> Value {
    match store.node(value) {
        Node::Stream { dict, .. } => Value(dict),
        _ => value,
    }
}

fn be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0u64, |acc, &b| acc << 8 | u64::from(b))
}

/// At `pos`, `obj` ends an object header `N G obj`: the object number
/// and where its header starts.
fn object_header(input: &[u8], pos: usize) -> Option<(u32, usize)> {
    let after = input.get(pos + 3).copied();
    if after.is_some_and(|b| !is_white(b) && !crate::lex::is_delimiter(b)) {
        return None;
    }
    let mut i = pos;
    let back_white = |i: &mut usize| -> bool {
        let start = *i;
        while *i > 0 && input.get(*i - 1).copied().is_some_and(is_white) {
            *i -= 1;
        }
        *i < start
    };
    let back_digits = |i: &mut usize| -> Option<(usize, usize)> {
        let end = *i;
        while *i > 0 && input.get(*i - 1).is_some_and(u8::is_ascii_digit) {
            *i -= 1;
        }
        (*i < end && end - *i <= 10).then_some((*i, end))
    };
    if !back_white(&mut i) {
        return None;
    }
    back_digits(&mut i)?;
    if !back_white(&mut i) {
        return None;
    }
    let (start, end) = back_digits(&mut i)?;
    if start > 0
        && input.get(start - 1).is_some_and(|&b| {
            (!is_white(b) && !crate::lex::is_delimiter(b)) || b == b'/' || b == b'%'
        })
    {
        return None;
    }
    let digits = input.get(start..end)?;
    let num = digits.iter().try_fold(0u32, |acc, &d| {
        acc.checked_mul(10)?.checked_add(u32::from(d - b'0'))
    })?;
    (num <= MAX_OBJECTS).then_some((num, start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_headers_are_whole_tokens() {
        assert_eq!(object_header(b"12 0 obj", 5), Some((12, 0)));
        assert_eq!(object_header(b"x\n7  3 obj<<", 7), Some((7, 2)));
        assert_eq!(object_header(b"a12 0 obj", 6), None);
        assert_eq!(object_header(b"12 0 objx", 5), None);
        assert_eq!(object_header(b"endobj", 3), None);
        assert_eq!(object_header(b"0 obj", 2), None);
        assert_eq!(object_header(b"99999999999 0 obj", 14), None);
    }
}
