//! A document: its bytes, its index and store, resolution, streams and
//! the page list (DESIGN.md §2 to §6).

use crate::filter::{self, Filter, Limit, Owned, Params};
use crate::lex::{Lexer, Token};
use crate::store::{Dict, Node, Object, Store, Stream, Value};
use crate::xref::{Entry, Place, IN_PROGRESS, UNRESOLVED};
use crate::{
    Bound, Effort, Error, FilterError, ImageFilter, MAX_FILTERS, MAX_INPUT, MAX_PAGES,
    MAX_RESOLVE_DEPTH, MAX_STREAM, MAX_TREE_DEPTH,
};
use td_alloc::{Budget, BudgetVec};

/// A rectangle in default user space, `x0 <= x1` and `y0 <= y1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    /// US Letter, which readers take for a page with no media box.
    pub const LETTER: Rect = Rect {
        x0: 0.0,
        y0: 0.0,
        x1: 612.0,
        y1: 792.0,
    };

    pub fn width(&self) -> f64 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f64 {
        self.y1 - self.y0
    }

    fn intersect(&self, other: &Rect) -> Option<Rect> {
        let r = Rect {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        };
        (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
    }
}

/// A page and what it inherits from its ancestors.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Page {
    pub dict: Dict,
    /// `/Resources`, its own or inherited; null if none.
    pub resources: Value,
    pub media_box: Rect,
    /// The crop box clipped to the media box: the page's visible size.
    pub crop_box: Rect,
    /// Clockwise degrees: 0, 90, 180 or 270.
    pub rotate: u16,
    /// The size of a default user-space unit in 1/72 inch: 1 unless
    /// `/UserUnit` says otherwise.
    pub user_unit: f64,
}

/// A stream's data after every filter this crate decodes; `image`
/// names the filter that ends the chain undecoded, and its parameters.
pub struct Decoded<'a> {
    bytes: Bytes<'a>,
    pub image: Option<(ImageFilter, Value)>,
}

enum Bytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Owned),
}

impl Decoded<'_> {
    pub(crate) fn budgeted(data: BudgetVec<u8>) -> Self {
        Self {
            bytes: Bytes::Owned(Owned::Budgeted(data)),
            image: None,
        }
    }
    pub fn bytes(&self) -> &[u8] {
        match &self.bytes {
            Bytes::Borrowed(bytes) => bytes,
            Bytes::Owned(owned) => owned.as_slice(),
        }
    }
}

pub struct Document<'a> {
    pub(crate) input: &'a [u8],
    pub(crate) budget: Budget,
    pub(crate) store: Store,
    pub(crate) entries: BudgetVec<Entry>,
    pub(crate) trailer: Value,
    /// The catalog's reference or value, from a trailer or a scan.
    pub(crate) root_hint: Value,
    catalog: Option<Dict>,
    pages: BudgetVec<Page>,
    pub(crate) repaired: bool,
    depth: usize,
    pub(crate) stream_limit: usize,
    /// While sections are read the index is incomplete and unsorted:
    /// nothing is resolved through it, and a section's dictionary, whose
    /// values ISO 32000-2 §7.5.8.2 requires direct, reads a reference as
    /// null.
    reading_xref: bool,
    /// Whether any trailer read, of any section or found by repair,
    /// names `/Encrypt`.
    pub(crate) encrypt_named: bool,
    pub(crate) security: Option<crate::security::Security>,
    pub(crate) pending_encrypt: Option<Value>,
}

/// How far into the bytes the header is sought.
const HEADER_WINDOW: usize = 1024;

impl<'a> Document<'a> {
    /// Open a document: its header, its cross-reference (repaired if it
    /// must be), its catalog and its page list. `stream_limit` bounds
    /// each stream the reader decodes for itself (cross-reference and
    /// object streams); the document's storage is charged to `budget`.
    pub fn open(
        input: &'a [u8],
        budget: &Budget,
        stream_limit: usize,
        effort: &mut Effort,
    ) -> Result<Self, Error> {
        Self::open_with(input, budget, stream_limit, effort, None)
    }

    /// Open with the caller's standard security handler. It is called only
    /// once, after the complete index and before any encrypted data.
    pub fn open_with(
        input: &'a [u8],
        budget: &Budget,
        stream_limit: usize,
        effort: &mut Effort,
        auth: Option<&dyn crate::Authenticate>,
    ) -> Result<Self, Error> {
        if input.len() > MAX_INPUT {
            return Err(Error::Bound(Bound::Input));
        }
        let head = input.get(..input.len().min(HEADER_WINDOW)).unwrap_or(&[]);
        effort.charge_len(head.len())?;
        let at = find(head, b"%PDF-").ok_or(Error::NotPdf)?;
        let input = input.get(at..).ok_or(Error::NotPdf)?;
        let mut doc = Document {
            input,
            budget: budget.try_clone()?,
            store: Store::new(budget)?,
            entries: BudgetVec::new(budget)?,
            trailer: Value::NULL,
            root_hint: Value::NULL,
            catalog: None,
            pages: BudgetVec::new(budget)?,
            repaired: false,
            depth: 0,
            stream_limit: stream_limit.min(MAX_STREAM),
            reading_xref: false,
            encrypt_named: false,
            security: None,
            pending_encrypt: auth.map(|_| Value::NULL),
        };
        doc.reading_xref = true;
        let read = doc.read_xref(effort);
        doc.reading_xref = false;
        match read {
            Ok(()) => {}
            Err(error) if error.stops() => return Err(error),
            Err(_) => doc.repair(effort)?,
        }
        // Before the catalog: an encrypted document's object streams,
        // where its catalog often is, cannot be read.
        if let Some(hint) = doc.pending_encrypt.filter(|v| *v != Value::NULL) {
            let Object::Dict(trailer) = doc.store.object(doc.trailer) else {
                return Err(Error::Encrypted);
            };
            let named = doc
                .store
                .dict_get(trailer, b"Encrypt")
                .ok_or(Error::Encrypted)?;
            if doc.store.node(hint) != doc.store.node(named) {
                return Err(Error::Encrypted);
            }
            if let Node::Ref { num, .. } = doc.store.node(hint) {
                let entry = doc
                    .entry_index(num)
                    .and_then(|i| doc.entries.get(i))
                    .ok_or(Error::Encrypted)?;
                if !matches!(entry.place, Place::Offset(_)) {
                    return Err(Error::Encrypted);
                }
            }
            let resolved = doc.resolve(hint, effort)?;
            let Object::Dict(dict) = doc.store.object(resolved) else {
                return Err(Error::Encrypted);
            };
            doc.security = Some(crate::security::Security::new(
                &doc.store,
                dict,
                auth.ok_or(Error::Encrypted)?,
                effort,
            )?);
        }
        doc.pending_encrypt = None;
        if doc.encrypted() {
            return Err(Error::Encrypted);
        }
        let mut catalog = doc.find_catalog(effort)?;
        if catalog.is_none() && !doc.repaired {
            doc.repair(effort)?;
            if doc.encrypted() {
                return Err(Error::Encrypted);
            }
            catalog = doc.find_catalog(effort)?;
        }
        doc.catalog = Some(catalog.ok_or(Error::Structure)?);
        doc.build_pages(effort)?;
        Ok(doc)
    }

    /// Whether the trailer names an `/Encrypt` dictionary, whether or not
    /// it can be read.
    fn encrypted(&self) -> bool {
        self.encrypt_named || (self.security.is_none() && self.names_encrypt(self.trailer))
    }

    pub fn copy_allowed(&self) -> bool {
        self.security.as_ref().is_none_or(|s| s.copy)
    }
    /// Refuse the document if `trailer` names `/Encrypt`, remembering
    /// that it did, so reading stops there and stays stopped.
    pub(crate) fn note_encrypt(&mut self, trailer: Value) -> Result<(), Error> {
        if self.names_encrypt(trailer) {
            if self.reading_xref {
                if let (Some(previous), Object::Dict(d)) =
                    (self.pending_encrypt, self.store.object(trailer))
                {
                    let value = self.store.dict_get(d, b"Encrypt").ok_or(Error::Encrypted)?;
                    if previous == Value::NULL
                        || self.store.node(previous) == self.store.node(value)
                    {
                        self.pending_encrypt = Some(value);
                        return Ok(());
                    }
                }
            }
            self.encrypt_named = true;
            return Err(Error::Encrypted);
        }
        Ok(())
    }

    /// Whether `trailer`, any trailer or cross-reference stream
    /// dictionary read, names `/Encrypt`.
    pub(crate) fn names_encrypt(&self, trailer: Value) -> bool {
        let Object::Dict(trailer) = self.store.object(trailer) else {
            return false;
        };
        self.store
            .dict_get(trailer, b"Encrypt")
            .is_some_and(|value| self.store.object(value) != Object::Null)
    }

    /// The catalog by the root hint. A repair met while resolving it sets
    /// a new hint, which is read in turn.
    fn find_catalog(&mut self, effort: &mut Effort) -> Result<Option<Dict>, Error> {
        let repaired = self.repaired;
        let mut root = self.resolve(self.root_hint, effort)?;
        if self.repaired != repaired {
            root = self.resolve(self.root_hint, effort)?;
        }
        Ok(match self.store.object(root) {
            Object::Dict(dict) => Some(dict),
            _ => None,
        })
    }

    /// Whether the cross-reference had to be rebuilt by a scan.
    pub fn repaired(&self) -> bool {
        self.repaired
    }

    /// The document catalog.
    pub fn catalog(&self) -> Option<Dict> {
        self.catalog
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn page(&self, index: usize) -> Option<Page> {
        self.pages.get(index).copied()
    }

    /// A value as it is, references unresolved.
    pub fn object(&self, value: Value) -> Object<'_> {
        self.store.object(value)
    }

    /// The value a reference names, through any chain of references;
    /// any other value is itself. A reference to nothing is null.
    pub fn resolve(&mut self, value: Value, effort: &mut Effort) -> Result<Value, Error> {
        if self.encrypt_named {
            return Err(Error::Encrypted);
        }
        let mut value = value;
        for _ in 0..MAX_RESOLVE_DEPTH {
            match self.store.node(value) {
                Node::Ref { num, .. } => value = self.resolve_ref(num, effort)?,
                // Every null resolves to the one null, so a resolved value
                // is null exactly when it is `Value::NULL`.
                Node::Null => return Ok(Value::NULL),
                _ => return Ok(value),
            }
        }
        Ok(match self.store.node(value) {
            Node::Ref { .. } | Node::Null => Value::NULL,
            _ => value,
        })
    }

    /// `dict`'s value at `key`, resolved; null when missing. The entries
    /// read are charged as work.
    pub fn get(&mut self, dict: Dict, key: &[u8], effort: &mut Effort) -> Result<Value, Error> {
        if self.encrypt_named {
            return Err(Error::Encrypted);
        }
        effort.charge_len(dict.len())?;
        match self.store.dict_get(dict, key) {
            Some(value) => self.resolve(value, effort),
            None => Ok(Value::NULL),
        }
    }

    /// A value resolved and read as a dictionary, a stream's included.
    pub fn dict(&mut self, value: Value, effort: &mut Effort) -> Result<Option<Dict>, Error> {
        let value = self.resolve(value, effort)?;
        Ok(match self.store.object(value) {
            Object::Dict(dict) => Some(dict),
            Object::Stream(stream) => Some(stream.dict()),
            _ => None,
        })
    }

    /// An integer at `key`, resolved; a real is not one.
    pub fn get_int(
        &mut self,
        dict: Dict,
        key: &[u8],
        effort: &mut Effort,
    ) -> Result<Option<i64>, Error> {
        let value = self.get(dict, key, effort)?;
        Ok(match self.store.object(value) {
            Object::Int(i) => Some(i),
            _ => None,
        })
    }

    /// A number at `key`, resolved: an integer or a real.
    pub fn get_number(
        &mut self,
        dict: Dict,
        key: &[u8],
        effort: &mut Effort,
    ) -> Result<Option<f64>, Error> {
        let value = self.get(dict, key, effort)?;
        Ok(self.number(value))
    }

    /// A value read as a number, unresolved.
    pub fn number(&self, value: Value) -> Option<f64> {
        match self.store.object(value) {
            Object::Int(i) => Some(i as f64),
            Object::Real(r) => Some(r),
            _ => None,
        }
    }

    fn entry_index(&self, num: u32) -> Option<usize> {
        self.entries.binary_search_by_key(&num, |e| e.num).ok()
    }

    /// Drop what the store holds past `mark` and the entries' hold on
    /// it: they read as unresolved, and are parsed again when asked.
    fn forget(&mut self, mark: (usize, usize)) {
        if self.store.mark() == mark {
            return;
        }
        self.store.rewind(mark);
        let first = u32::try_from(mark.0).unwrap_or(u32::MAX);
        for entry in self.entries.iter_mut() {
            if entry.state >= first && entry.state < IN_PROGRESS {
                entry.state = UNRESOLVED;
            }
        }
    }

    fn set_state(&mut self, num: u32, state: u32) {
        if let Some(i) = self.entry_index(num) {
            if let Some(entry) = self.entries.get_mut(i) {
                entry.state = state;
            }
        }
    }

    pub(crate) fn resolve_ref(&mut self, num: u32, effort: &mut Effort) -> Result<Value, Error> {
        if self.reading_xref {
            return Ok(Value::NULL);
        }
        // Once any trailer read names `/Encrypt`, nothing more is read.
        if self.encrypt_named {
            return Err(Error::Encrypted);
        }
        let Some(entry) = self
            .entry_index(num)
            .and_then(|i| self.entries.get(i).copied())
        else {
            return Ok(Value::NULL);
        };
        match entry.state {
            UNRESOLVED => {}
            // A reference to itself, met while reading itself.
            IN_PROGRESS => return Ok(Value::NULL),
            state => return Ok(Value(state)),
        }
        if self.depth >= MAX_RESOLVE_DEPTH {
            return Err(Error::Bound(Bound::ResolveDepth));
        }
        // A resolution that fails parses nothing that stays: no handle to
        // what it parsed left it, at whatever depth (`forget`).
        let mark = self.store.mark();
        self.set_state(num, IN_PROGRESS);
        self.depth += 1;
        let result = self.load(entry, effort);
        self.depth -= 1;
        match result {
            Ok(value) => {
                self.set_state(num, value.0);
                Ok(value)
            }
            Err(error) if error.stops() => {
                self.set_state(num, UNRESOLVED);
                self.forget(mark);
                Err(error)
            }
            // Only an entry that does not hold its object says the index
            // is broken; an object there that does not parse would parse
            // no better after a scan.
            Err(Error::Structure) if !self.repaired && self.depth == 0 => {
                // What the failed read parsed is dropped first, whether the
                // repair then finishes or not.
                self.set_state(num, UNRESOLVED);
                self.forget(mark);
                self.repair(effort)?;
                // A trailer the repair found may name what the sections
                // read did not.
                if self.encrypted() {
                    return Err(Error::Encrypted);
                }
                self.resolve_ref(num, effort)
            }
            // Deeper (an object stream's container, an indirect length), a
            // broken entry is left unresolved and said up the chain, so the
            // resolution at the top repairs it rather than a null staying.
            Err(Error::Structure) if !self.repaired => {
                self.set_state(num, UNRESOLVED);
                self.forget(mark);
                Err(Error::Structure)
            }
            // A chain too deep for this reading is so only from here: the
            // objects along it stay unresolved, to be read from nearer the
            // top, and only the resolution that began it reads as null.
            Err(error @ Error::Bound(Bound::ResolveDepth)) if self.depth > 0 => {
                self.set_state(num, UNRESOLVED);
                self.forget(mark);
                Err(error)
            }
            Err(_) => {
                // Null, and nothing the failed parse left behind it.
                self.forget(mark);
                self.set_state(num, Value::NULL.0);
                Ok(Value::NULL)
            }
        }
    }

    fn load(&mut self, entry: Entry, effort: &mut Effort) -> Result<Value, Error> {
        match entry.place {
            Place::Free => Ok(Value::NULL),
            Place::Offset(at) => self.parse_indirect(at as usize, Some(entry.num), effort),
            Place::Compressed { stream, index } => self.expand(stream, entry.num, index, effort),
        }
    }

    /// The indirect object at `offset`; one whose header names another
    /// number than `num` is a broken index.
    pub(crate) fn parse_indirect(
        &mut self,
        offset: usize,
        num: Option<u32>,
        effort: &mut Effort,
    ) -> Result<Value, Error> {
        let mut lexer = Lexer::new(self.input, offset);
        let (Token::Int(n), Token::Int(_), Token::Keyword(b"obj")) = (
            lexer.next(effort)?,
            lexer.next(effort)?,
            lexer.next(effort)?,
        ) else {
            return Err(Error::Structure);
        };
        if num.is_some_and(|num| i64::from(num) != n) {
            return Err(Error::Structure);
        }
        let start = self.store.mark().0;
        let value = self.store.parse(&mut lexer, effort)?;
        if let Some(security) = self.security.as_ref().filter(|s| s.strings) {
            let xref = matches!(self.store.object(value), Object::Dict(d) if self.store.dict_get(d,b"Type").is_some_and(|v|self.store.object(v)==Object::Name(b"XRef")));
            if !xref {
                self.store.decrypt_strings(start, &security.key, effort)?;
            }
        }
        if matches!(self.store.node(value), Node::Dict { .. })
            && lexer.eat_keyword(b"stream", effort)?
        {
            return self.stream_node(value, lexer.pos(), effort);
        }
        Ok(value)
    }

    /// A stream whose keyword ends at `after`: its data starts past one
    /// end of line, and runs `/Length` bytes if `endstream` follows
    /// there, else to the next `endstream`.
    fn stream_node(
        &mut self,
        dict: Value,
        after: usize,
        effort: &mut Effort,
    ) -> Result<Value, Error> {
        let input = self.input;
        let mut start = after;
        match input.get(start) {
            Some(b'\r') => {
                start += 1;
                if input.get(start) == Some(&b'\n') {
                    start += 1;
                }
            }
            Some(b'\n') => start += 1,
            _ => {}
        }
        let Object::Dict(d) = self.store.object(dict) else {
            return Err(Error::Syntax);
        };
        let declared = match self.store.dict_get(d, b"Length") {
            Some(length) => match self.resolve(length, effort) {
                Ok(value) => match self.store.object(value) {
                    Object::Int(n) => usize::try_from(n).ok(),
                    _ => None,
                },
                Err(error) if error.stops() => return Err(error),
                Err(_) => None,
            },
            None => None,
        };
        let fits = match declared.and_then(|len| start.checked_add(len)) {
            Some(end) if end <= input.len() => {
                Lexer::new(input, end).eat_keyword(b"endstream", effort)?
            }
            _ => false,
        };
        let len = match declared {
            Some(len) if fits => len,
            _ => {
                // The search goes no further than the work left pays for,
                // and is charged what it read.
                let rest = input.get(start..).unwrap_or(&[]);
                let left = usize::try_from(effort.left()).unwrap_or(usize::MAX);
                let window = rest.get(..rest.len().min(left)).unwrap_or(rest);
                effort.charge(0)?;
                let found = scan(window, b"endstream", effort)?;
                effort.charge_len(found.map_or(window.len(), |end| end + b"endstream".len()))?;
                match found {
                    Some(end) => {
                        let data = rest.get(..end).unwrap_or(&[]);
                        let data = data.strip_suffix(b"\n").unwrap_or(data);
                        let data = data.strip_suffix(b"\r").unwrap_or(data);
                        data.len()
                    }
                    None if window.len() < rest.len() => return Err(Error::Work),
                    None => rest.len(),
                }
            }
        };
        let start = u32::try_from(start).map_err(|_| Error::Bound(Bound::Input))?;
        let len = u32::try_from(len).map_err(|_| Error::Bound(Bound::Input))?;
        self.store.push_stream(dict, start, len)
    }

    /// Object `target`, the `index`th of object stream `stream`. Every
    /// member the index places there and has not resolved is parsed in
    /// the same pass, and the decoded stream let go.
    fn expand(
        &mut self,
        stream: u32,
        target: u32,
        index: u32,
        effort: &mut Effort,
    ) -> Result<Value, Error> {
        let container = self.resolve_ref(stream, effort)?;
        let Object::Stream(objstm) = self.store.object(container) else {
            return Err(Error::Structure);
        };
        let count = self.get_int(objstm.dict(), b"N", effort)?;
        let first = self.get_int(objstm.dict(), b"First", effort)?;
        let (Some(count), Some(first)) = (count, first) else {
            return Err(Error::Structure);
        };
        let count = u32::try_from(count).map_err(|_| Error::Structure)?;
        let first = usize::try_from(first).map_err(|_| Error::Structure)?;
        let decoded = self.own_stream(objstm, effort)?.ok_or(Error::Structure)?;
        let data = decoded.bytes();
        let mut header = Lexer::new(data, 0);
        let mut found = None;
        for i in 0..count {
            let (Token::Int(num), Token::Int(offset)) =
                (header.next(effort)?, header.next(effort)?)
            else {
                break;
            };
            let Ok(num) = u32::try_from(num) else {
                continue;
            };
            // Placed outside the data, a member reads as null at once,
            // rather than this stream being decoded again for each lookup.
            let at = usize::try_from(offset)
                .ok()
                .and_then(|offset| first.checked_add(offset))
                .filter(|&at| at < data.len());
            let here = |entry: &Entry| match entry.place {
                Place::Compressed {
                    stream: s,
                    index: n,
                } => s == stream && n == i,
                _ => false,
            };
            let is_target = num == target && i == index;
            let wanted = !is_target
                && self
                    .entry_index(num)
                    .and_then(|e| self.entries.get(e))
                    .is_some_and(|e| here(e) && e.state == UNRESOLVED);
            if !is_target && !wanted {
                continue;
            }
            let Some(at) = at else {
                if is_target {
                    found = Some(Value::NULL);
                } else {
                    self.set_state(num, Value::NULL.0);
                }
                continue;
            };
            let mut lexer = Lexer::new(data, at);
            match self.store.parse(&mut lexer, effort) {
                Ok(value) if is_target => found = Some(value),
                Ok(value) => self.set_state(num, value.0),
                Err(error) if error.stops() => return Err(error),
                // Where its entry says but unparseable: null, and no repair.
                Err(_) if is_target => found = Some(Value::NULL),
                Err(_) => self.set_state(num, Value::NULL.0),
            }
        }
        found.ok_or(Error::Structure)
    }

    /// A stream's data through its filters, held to `limit`; `None` if
    /// `value` is not a stream.
    ///
    /// The decoded bytes are charged to `budget`, the caller's (a page's,
    /// say), not the document's, so they return when the caller lets
    /// them go.
    pub fn stream(
        &mut self,
        value: Value,
        limit: usize,
        budget: &Budget,
        effort: &mut Effort,
    ) -> Result<Option<Decoded<'a>>, Error> {
        self.image_stream(value, Limit::at_most(limit), budget, effort)
    }

    /// `stream` for an image, whose size may say what to expect.
    pub(crate) fn image_stream(
        &mut self,
        value: Value,
        limit: Limit,
        budget: &Budget,
        effort: &mut Effort,
    ) -> Result<Option<Decoded<'a>>, Error> {
        let value = self.resolve(value, effort)?;
        match self.store.object(value) {
            Object::Stream(stream) => self.decode_stream(stream, limit, budget, effort),
            _ => Ok(None),
        }
    }

    /// A stream the reader decodes for itself, charged to the document.
    pub(crate) fn own_stream(
        &mut self,
        stream: Stream,
        effort: &mut Effort,
    ) -> Result<Option<Decoded<'a>>, Error> {
        let budget = self.budget.try_clone()?;
        // Its own streams are data it parses: one ending at an image
        // filter is not.
        Ok(self
            .decode_stream(stream, Limit::at_most(self.stream_limit), &budget, effort)?
            .filter(|decoded| decoded.image.is_none()))
    }

    fn decode_stream(
        &mut self,
        stream: Stream,
        limit: Limit,
        budget: &Budget,
        effort: &mut Effort,
    ) -> Result<Option<Decoded<'a>>, Error> {
        let limit = limit.within(MAX_STREAM);
        let start = stream.start as usize;
        let raw = self
            .input
            .get(start..start.saturating_add(stream.raw_len()))
            .ok_or(Error::Structure)?;
        let dict = stream.dict();
        if self.get(dict, b"F", effort)? != Value::NULL {
            return Err(Error::Filter(FilterError::External));
        }
        let mut filters = [Filter::Flate; MAX_FILTERS];
        let mut parms = [Value::NULL; MAX_FILTERS];
        let mut count = 0usize;
        let names = self.get(dict, b"Filter", effort)?;
        let params = self.get(dict, b"DecodeParms", effort)?;
        let list = match self.store.object(names) {
            Object::Array(array) => Some(array),
            _ => None,
        };
        let total = list.map_or(usize::from(names != Value::NULL), |a| a.len());
        if total > MAX_FILTERS {
            return Err(Error::Bound(Bound::Filters));
        }
        for i in 0..total {
            let name = match list {
                Some(array) => {
                    let item = array.get(i).unwrap_or(Value::NULL);
                    self.resolve(item, effort)?
                }
                None => names,
            };
            let filter = match self.store.object(name) {
                Object::Name(name) => Filter::by_name(name),
                _ => None,
            }
            .ok_or(Error::Filter(FilterError::Unknown))?;
            let parm = match self.store.object(params) {
                Object::Array(array) => {
                    let item = array.get(i).unwrap_or(Value::NULL);
                    self.resolve(item, effort)?
                }
                _ if i == 0 => params,
                _ => Value::NULL,
            };
            if let (Some(f), Some(p)) = (filters.get_mut(count), parms.get_mut(count)) {
                *f = filter;
                *p = parm;
            }
            count += 1;
            // Filters named after an image filter are its reader's, not
            // this crate's to know.
            if matches!(filter, Filter::Image(_)) {
                break;
            }
        }
        // The stages before an image filter are decoded here; the image
        // filter, if one ends the chain, is its reader's.
        let mut chain = [(Filter::Flate, Params::default()); MAX_FILTERS];
        let mut stages = 0usize;
        let mut image = None;
        let mut crypt = None;
        for (&filter, &parm) in filters.iter().zip(parms.iter()).take(count) {
            match filter {
                Filter::Image(found) => {
                    image = Some((found, parm));
                    break;
                }
                Filter::Crypt if stages == 0 && crypt.is_none() && self.security.is_some() => {
                    crypt = Some(parm);
                    continue;
                }
                Filter::Crypt => return Err(Error::Filter(FilterError::Crypt)),
                _ => {}
            }
            let params = self.params(parm, effort)?;
            if let Some(slot) = chain.get_mut(stages) {
                *slot = (filter, params);
                stages += 1;
            }
        }
        let mut input = Bytes::Borrowed(raw);
        if let Some(security) = &self.security {
            if security.stream(&self.store, dict, crypt, effort)? {
                let maximum = if stages == 0 { limit.most } else { MAX_STREAM };
                if raw.len() > maximum.saturating_add(32) {
                    return Err(Error::Filter(FilterError::Limit));
                }
                let mut decrypted = td_alloc::BudgetVec::with_capacity(budget, raw.len())?;
                decrypted.try_extend_from_slice(raw)?;
                let len = security.key.open(&mut decrypted, effort)?;
                decrypted.truncate(len);
                if stages == 0 && len > limit.most {
                    return Err(Error::Filter(FilterError::Limit));
                }
                input = Bytes::Owned(Owned::Budgeted(decrypted));
            }
        }
        let mut decoded = decode_bytes(
            input,
            chain.get(..stages).unwrap_or(&[]),
            limit,
            budget,
            effort,
        )?;
        decoded.image = image;
        Ok(Some(decoded))
    }

    fn params(&mut self, parm: Value, effort: &mut Effort) -> Result<Params, Error> {
        let mut params = Params::default();
        let Object::Dict(dict) = self.store.object(parm) else {
            return Ok(params);
        };
        for (key, slot) in [
            (&b"Predictor"[..], &mut params.predictor),
            (b"Colors", &mut params.colors),
            (b"BitsPerComponent", &mut params.bits),
            (b"Columns", &mut params.columns),
            (b"EarlyChange", &mut params.early_change),
        ] {
            if let Some(value) = self.get_int(dict, key, effort)? {
                *slot = value;
            }
        }
        Ok(params)
    }

    /// Walk `/Pages` into the page list (DESIGN.md §6). The walk's
    /// visited set is keyed by place in the index, so a repair met during
    /// it, which rebuilds the index, starts it again; repair runs at most
    /// once, so the walk does at most twice.
    fn build_pages(&mut self, effort: &mut Effort) -> Result<(), Error> {
        let mut walked = self.walk_pages(effort)?;
        // A catalog whose /Pages does not read as a dictionary, in an
        // index never repaired, says the index may be what is broken.
        if walked && self.pages.is_empty() && !self.repaired && !self.pages_root_reads(effort)? {
            self.repair(effort)?;
            if self.encrypted() {
                return Err(Error::Encrypted);
            }
            walked = false;
        }
        if !walked {
            self.pages.clear();
            // The repaired index names its own catalog; one with none is a
            // document that cannot be read, as at open.
            self.catalog = Some(self.find_catalog(effort)?.ok_or(Error::Structure)?);
            self.walk_pages(effort)?;
        }
        Ok(())
    }

    fn pages_root_reads(&mut self, effort: &mut Effort) -> Result<bool, Error> {
        let Some(catalog) = self.catalog else {
            return Ok(false);
        };
        let root = self.get(catalog, b"Pages", effort)?;
        Ok(matches!(self.store.object(root), Object::Dict(_)))
    }

    /// The walk; false if a repair ended it.
    fn walk_pages(&mut self, effort: &mut Effort) -> Result<bool, Error> {
        let Some(catalog) = self.catalog else {
            return Ok(true);
        };
        let Some(root) = self.store.dict_get(catalog, b"Pages") else {
            return Ok(true);
        };
        let repaired = self.repaired;
        let mut seen = BudgetVec::filled(&self.budget, self.entries.len().div_ceil(64), 0u64)?;
        let mut stack: BudgetVec<(Value, Inherited, usize)> = BudgetVec::new(&self.budget)?;
        stack.try_push((root, Inherited::default(), 0))?;
        while let Some((node, inherited, depth)) = stack.pop() {
            effort.charge(1)?;
            if self.repaired != repaired {
                return Ok(false);
            }
            // Follow the node's chain of references one at a time, marking
            // each number, so a node reached again by any alias is skipped.
            let mut value = node;
            let mut again = false;
            for _ in 0..MAX_RESOLVE_DEPTH {
                let Node::Ref { num, .. } = self.store.node(value) else {
                    break;
                };
                let Some(i) = self.entry_index(num) else {
                    value = Value::NULL;
                    break;
                };
                let Some(word) = seen.get_mut(i / 64) else {
                    value = Value::NULL;
                    break;
                };
                if *word & 1 << (i % 64) != 0 {
                    again = true;
                    break;
                }
                *word |= 1 << (i % 64);
                value = match self.resolve_ref(num, effort) {
                    Ok(next) => next,
                    Err(error) if error.stops() => return Err(error),
                    Err(_) => Value::NULL,
                };
                if self.repaired != repaired {
                    return Ok(false);
                }
            }
            if again || self.repaired != repaired {
                if self.repaired != repaired {
                    return Ok(false);
                }
                continue;
            }
            let dict = match self.store.object(value) {
                Object::Dict(dict) => dict,
                _ => continue,
            };
            let here = self.inherit(dict, inherited, effort)?;
            let kids = self.get(dict, b"Kids", effort)?;
            let ty = self.get(dict, b"Type", effort)?;
            if self.repaired != repaired {
                return Ok(false);
            }
            // A node with no type is a pages node if it has kids; one of
            // any other type than these two is not in the tree.
            let is_pages = match self.store.object(ty) {
                Object::Name(b"Pages") => true,
                Object::Name(b"Page") => false,
                Object::Null => matches!(self.store.object(kids), Object::Array(_)),
                _ => continue,
            };
            if is_pages {
                let Object::Array(kids) = self.store.object(kids) else {
                    continue;
                };
                if depth + 1 > MAX_TREE_DEPTH {
                    continue;
                }
                for kid in (0..kids.len()).rev().filter_map(|i| kids.get(i)) {
                    stack.try_push((kid, here, depth + 1))?;
                }
                continue;
            }
            if self.pages.len() >= MAX_PAGES {
                return Err(Error::Bound(Bound::Pages));
            }
            let media_box = here.media_box.unwrap_or(Rect::LETTER);
            let crop_box = here
                .crop_box
                .and_then(|crop| crop.intersect(&media_box))
                .unwrap_or(media_box);
            // ISO 32000-2 §7.7.3.3: a page's own, never inherited.
            let user_unit = self
                .get_number(dict, b"UserUnit", effort)?
                .filter(|unit| unit.is_finite() && *unit > 0.0)
                .unwrap_or(1.0);
            self.pages.try_push(Page {
                dict,
                resources: here.resources,
                media_box,
                crop_box,
                rotate: here.rotate,
                user_unit,
            })?;
        }
        Ok(self.repaired == repaired)
    }

    fn inherit(
        &mut self,
        dict: Dict,
        inherited: Inherited,
        effort: &mut Effort,
    ) -> Result<Inherited, Error> {
        let mut here = inherited;
        let resources = self.get(dict, b"Resources", effort)?;
        if matches!(self.store.object(resources), Object::Dict(_)) {
            here.resources = resources;
        }
        if let Some(rect) = self.rect(dict, b"MediaBox", effort)? {
            here.media_box = Some(rect);
        }
        if let Some(rect) = self.rect(dict, b"CropBox", effort)? {
            here.crop_box = Some(rect);
        }
        if let Some(rotate) = self.get_int(dict, b"Rotate", effort)? {
            here.rotate = match rotate.rem_euclid(360) {
                r @ (0 | 90 | 180 | 270) => r as u16,
                _ => 0,
            };
        }
        Ok(here)
    }

    fn rect(&mut self, dict: Dict, key: &[u8], effort: &mut Effort) -> Result<Option<Rect>, Error> {
        let value = self.get(dict, key, effort)?;
        let Object::Array(array) = self.store.object(value) else {
            return Ok(None);
        };
        if array.len() != 4 {
            return Ok(None);
        }
        let mut n = [0f64; 4];
        for (slot, item) in n.iter_mut().zip(array.iter()) {
            let item = self.resolve(item, effort)?;
            match self.number(item) {
                Some(v) if v.is_finite() => *slot = v,
                _ => return Ok(None),
            }
        }
        let [a, b, c, d] = n;
        let rect = Rect {
            x0: a.min(c),
            y0: b.min(d),
            x1: a.max(c),
            y1: b.max(d),
        };
        let (width, height) = (rect.width(), rect.height());
        let sized = |side: f64| side.is_finite() && side > 0.0;
        Ok((sized(width) && sized(height)).then_some(rect))
    }
}

#[derive(Clone, Copy, Default)]
struct Inherited {
    resources: Value,
    media_box: Option<Rect>,
    crop_box: Option<Rect>,
    rotate: u16,
}

pub(crate) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

/// How much of a scan runs between reads of the cancel flag.
const SCAN_CHUNK: usize = 1 << 20;

/// `find` over a whole file, reading cancel every `SCAN_CHUNK` bytes, for
/// scans whose work was charged before they began.
pub(crate) fn scan(
    haystack: &[u8],
    needle: &[u8],
    effort: &mut Effort,
) -> Result<Option<usize>, Error> {
    let mut start = 0;
    while start < haystack.len() {
        effort.charge(0)?;
        let end = start
            .saturating_add(SCAN_CHUNK)
            .saturating_add(needle.len())
            .min(haystack.len());
        if let Some(at) = find(haystack.get(start..end).unwrap_or(&[]), needle) {
            return Ok(Some(start + at));
        }
        start = start.saturating_add(SCAN_CHUNK);
    }
    Ok(None)
}

/// `raw` through each stage of `chain` in turn, each held to `limit` and
/// charged to `budget` and `effort`; with no stage, `raw` itself, held
/// and charged alike. An inline image's data takes this path as a
/// stream's does.
pub(crate) fn decode_chain<'r>(
    raw: &'r [u8],
    chain: &[(Filter, Params)],
    limit: Limit,
    budget: &Budget,
    effort: &mut Effort,
) -> Result<Decoded<'r>, Error> {
    decode_bytes(Bytes::Borrowed(raw), chain, limit, budget, effort)
}

fn decode_bytes<'r>(
    mut bytes: Bytes<'r>,
    chain: &[(Filter, Params)],
    limit: Limit,
    budget: &Budget,
    effort: &mut Effort,
) -> Result<Decoded<'r>, Error> {
    let limit = limit.within(MAX_STREAM);
    for &(filter, params) in chain {
        if matches!(filter, Filter::Image(_) | Filter::Crypt) {
            return Err(Error::Filter(FilterError::Crypt));
        }
        let input = match &bytes {
            Bytes::Borrowed(b) => b,
            Bytes::Owned(o) => o.as_slice(),
        };
        let out = filter::decode(filter, params, input, limit, budget, effort)?;
        bytes = Bytes::Owned(out);
    }
    // Bytes returned as they are in the document are held to the same
    // limit and charged as work, as decoded bytes are.
    if let Bytes::Borrowed(raw) = &bytes {
        if raw.len() > limit.most {
            return Err(Error::Filter(FilterError::Limit));
        }
        effort.charge_len(raw.len())?;
    }
    Ok(Decoded { bytes, image: None })
}
