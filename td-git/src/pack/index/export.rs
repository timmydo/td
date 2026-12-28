//! Write the objects a series of commits adds to a snapshot, each tree
//! and blob as a delta of the same path in its commit's first parent
//! where that is small and the chain stays short, so stored history
//! grows by about what a client would push rather than by whole objects.
//!
//! The base of a delta is always in the snapshot the pack extends or
//! earlier in the pack itself, so its depth and chain size are known
//! when the delta is written: a base outside the pack reports them as
//! its read walks the chain, one inside carries what was written for
//! it. A delta that would pass DEPTH or MAX_CHAIN_BYTES, or that is not
//! at most half its object, is not written; the object travels whole,
//! as the stored entry it came from when that entry is whole and its
//! stream shorter than the object, which keeps a client's compression,
//! and otherwise compressed afresh. The pack is an ordinary one the
//! caller verifies again.
use super::*;
use crate::object::TreeEntry;
use td_alloc::push_back;
use td_std::collections::VecDeque;

mod upload;

/// The deepest chain a written delta may end. Half the verifier's cap
/// leaves a client's thin push room for its own chains on top.
pub(crate) const DEPTH: u8 = MAX_DEPTH / 2;
// Recently written bodies, kept as the next commit's bases.
const MAX_CACHE: usize = 64 << 20;
const MAX_CACHED: usize = 4096;
// Tree entries walked for a landing, or for each commit of a repack.
const MAX_LINKS: usize = 1 << 23;

/// The objects a pack is written from.
pub(super) trait Objects {
    fn format(&self) -> Format;
    /// Whether the snapshot the pack extends holds `id`. Whatever `base`
    /// has given it holds: a delta in the pack may name that, so the pack
    /// must not write it, perhaps as a delta of the very same object.
    fn in_base(&mut self, id: Id) -> Result<bool, Error>;
    /// An object of the snapshot the pack extends, with its shape there.
    fn base(&mut self, id: Id) -> Result<(Kind, Vec<u8>, Shape), Error>;
    /// An object the pack writes, read whole.
    fn read(&mut self, id: Id, kind: Kind) -> Result<Vec<u8>, Error>;
    /// Append the zlib stream of the entry that stores new object `id`,
    /// charged as read, if the source stores one; return the base it
    /// names, if a delta, and its inflated length.
    fn entry(&mut self, id: Id, out: &mut Vec<u8>) -> Result<Option<(Option<Id>, usize)>, Error>;
    /// Inflate an entry's stream, charged as read.
    fn inflate(&mut self, stream: &[u8], len: usize) -> Result<Vec<u8>, Error>;
    /// Charge reconstructed bytes and hash a canonical object.
    fn identify(&mut self, object: &[u8], body: usize) -> Result<Id, Error>;
}

// A delta's program plus about this much, a base ID and zlib framing,
// must undercut the stream that stores its object whole. The program is
// compared before it is compressed, which errs toward the whole entry.
const DELTA_OVERHEAD: usize = 43;

// An object written to the pack: its shape there, and its body while
// kept as a base for the next commit's objects.
struct Written {
    shape: Shape,
    body: Option<Vec<u8>>,
}

// A new object read for writing, with the whole zlib stream that
// stored it, verified to inflate to the body, if the source has one.
struct New {
    body: Vec<u8>,
    whole: Option<Vec<u8>>,
}

pub(super) struct Export<'a, A> {
    admission: &'a A,
    writer: Writer<'a, A>,
    // Indexes `entries`.
    written: IdSet,
    entries: Vec<Written>,
    // Entries holding a body, oldest first, and their total size.
    kept: VecDeque<u32>,
    cached: usize,
    program: Vec<u8>,
    tables: delta::Tables,
    links: usize,
}

impl<'a, A: Reservations> Export<'a, A> {
    pub(super) fn new(admission: &'a A, writer: Writer<'a, A>) -> Self {
        Self {
            admission,
            writer,
            written: IdSet::default(),
            entries: Vec::new(),
            kept: VecDeque::new(),
            cached: 0,
            program: Vec::new(),
            tables: delta::Tables::default(),
            links: MAX_LINKS,
        }
    }

    pub(super) fn finish(
        self,
        format: Format,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        self.writer.finish(format, hash)
    }

    /// Write a commit, whole: as the source stored it when that entry
    /// is whole, inflates to `body` and is shorter than it.
    pub(super) fn commit(
        &mut self,
        objects: &mut impl Objects,
        id: Id,
        body: Vec<u8>,
    ) -> Result<(), Error> {
        let mut stream = Vec::new();
        let whole = match objects.entry(id, &mut stream)? {
            Some((None, len)) if len == body.len() => {
                if objects.inflate(&stream, len)? != body {
                    return Err(Error::Checksum);
                }
                Some(stream)
            }
            _ => None,
        };
        self.emit(id, Kind::Commit, New { body, whole }, None)
    }

    /// Write everything `tree` holds that neither `parent` (the first
    /// parent's tree, if any) nor the base snapshot nor the pack does.
    pub(super) fn root(
        &mut self,
        objects: &mut impl Objects,
        tree: Id,
        parent: Option<Id>,
    ) -> Result<(), Error> {
        if Some(tree) == parent || self.written.find(tree).is_some() || objects.in_base(tree)? {
            return Ok(());
        }
        self.tree(objects, tree, parent, 0)
    }

    fn tree(
        &mut self,
        objects: &mut impl Objects,
        id: Id,
        base: Option<Id>,
        level: usize,
    ) -> Result<(), Error> {
        if level >= MAX_COMPONENTS {
            return Err(Error::Limit);
        }
        let format = objects.format();
        let new = self.take_new(objects, id, Kind::Tree)?;
        let old = match base {
            Some(base) => Some((base, self.take_base(objects, base, Kind::Tree)?)),
            None => None,
        };
        let mut prior: Vec<TreeEntry<'_>> = Vec::new();
        if let Some((_, (old_body, _))) = &old {
            let mut input = old_body.as_slice();
            while !input.is_empty() {
                self.links = self
                    .links
                    .checked_sub(1)
                    .ok_or(Error::Exceeds(Bound::Links))?;
                let entry =
                    TreeEntry::read(format, &mut input).ok_or(Error::Malformed(Kind::Tree))?;
                push_in(self.admission, &mut prior, entry)?;
            }
            prior.sort_unstable_by(|a, b| a.name.cmp(b.name));
        }
        let mut input = new.body.as_slice();
        while !input.is_empty() {
            self.links = self
                .links
                .checked_sub(1)
                .ok_or(Error::Exceeds(Bound::Links))?;
            let entry = TreeEntry::read(format, &mut input).ok_or(Error::Malformed(Kind::Tree))?;
            let Some(link) = entry.link() else {
                continue;
            };
            // A gitlink at the same path names no object, so only an
            // object link there may stand for this one or be its base.
            let before = prior
                .binary_search_by(|p| p.name.cmp(entry.name))
                .ok()
                .and_then(|i| prior.get(i))
                .and_then(|p| p.link());
            if before == Some(link)
                || self.written.find(entry.id).is_some()
                || objects.in_base(entry.id)?
            {
                continue;
            }
            let base = before.filter(|l| l.kind == link.kind).map(|l| l.id);
            if link.kind == Kind::Tree {
                self.tree(objects, entry.id, base, level + 1)?;
                continue;
            }
            let blob = self.take_new(objects, entry.id, Kind::Blob)?;
            let base = match base {
                Some(base) => Some((base, self.take_base(objects, base, Kind::Blob)?)),
                None => None,
            };
            self.emit(entry.id, Kind::Blob, blob, base.as_ref())?;
        }
        drop(prior);
        // An object below may have taken this very tree as its base, if it
        // moved up a level: then the base snapshot does hold it.
        if objects.in_base(id)? {
            return Ok(());
        }
        self.emit(id, Kind::Tree, new, old.as_ref())
    }

    // The kept body of a written object.
    fn cached(&self, id: Id) -> Option<&[u8]> {
        let i = self.written.find(id)?;
        self.entries.get(i)?.body.as_deref()
    }

    // A new object's body. A whole entry is inflated from the stream it
    // was stored in, which comes along for `emit` to copy; a delta is
    // applied to its base, kept or read; any other object is read
    // through its snapshot. Each entry is read once.
    fn take_new(&mut self, objects: &mut impl Objects, id: Id, kind: Kind) -> Result<New, Error> {
        let mut stream = Vec::new();
        let (data, header, whole) = match objects.entry(id, &mut stream)? {
            Some((None, len)) => {
                let body = objects.inflate(&stream, len)?;
                let mut object = Vec::new();
                begin_object(self.admission, &mut object, kind, len)?;
                let header = object.len();
                extend_from_slice_in(self.admission, &mut object, &body)?;
                drop(body);
                (object, header, Some(stream))
            }
            Some((Some(base), len)) => {
                let program = objects.inflate(&stream, len)?;
                drop(stream);
                let read;
                let base = match self.cached(base) {
                    Some(body) => body,
                    None => {
                        read = objects.read(base, kind)?;
                        &read
                    }
                };
                let mut object = Vec::new();
                let header = reconstruct(
                    self.admission,
                    &program,
                    base,
                    MAX_OBJECT,
                    Bound::Object,
                    kind,
                    &mut object,
                )?;
                (object, header, None)
            }
            None => {
                let body = objects.read(id, kind)?;
                return Ok(New { body, whole: None });
            }
        };
        let len = data.len() - header;
        if objects.identify(&data, len)? != id {
            return Err(Error::Checksum);
        }
        let mut body = data;
        body.drain(..header);
        Ok(New { body, whole })
    }

    // A delta base: in the pack, or in the base snapshot when not. A
    // kept body moves out of the cache to its one use.
    fn take_base(
        &mut self,
        objects: &mut impl Objects,
        id: Id,
        kind: Kind,
    ) -> Result<(Vec<u8>, Shape), Error> {
        if let Some(i) = self.written.find(id) {
            let entry = self.entries.get_mut(i).ok_or(Error::Index)?;
            let shape = entry.shape;
            if let Some(body) = entry.body.take() {
                self.cached -= body.len();
                return Ok((body, shape));
            }
            return Ok((objects.read(id, kind)?, shape));
        }
        let (found, body, shape) = objects.base(id)?;
        if found != kind {
            return Err(Error::WrongKind);
        }
        Ok((body, shape))
    }

    fn emit(
        &mut self,
        id: Id,
        kind: Kind,
        new: New,
        base: Option<&(Id, (Vec<u8>, Shape))>,
    ) -> Result<(), Error> {
        let New { body, whole } = new;
        // A stream no shorter than its object, as stored blocks are, is
        // compressed afresh rather than copied.
        let whole = whole.filter(|stream| stream.len() < body.len());
        let mut shape = Shape::default();
        let delta = base.filter(|(_, (_, s))| {
            s.depth < DEPTH && s.chain.saturating_add(body.len()) <= MAX_CHAIN_BYTES
        });
        // Smaller than half the object, and than the stream that
        // already stores it whole.
        let limit = match &whole {
            Some(stream) => (body.len() / 2).min(stream.len().saturating_sub(DELTA_OVERHEAD)),
            None => body.len() / 2,
        };
        let mut written = false;
        if let Some((base, (base_body, s))) = delta {
            if delta::encode(
                self.admission,
                base_body,
                &body,
                limit,
                &mut self.tables,
                &mut self.program,
            )? {
                self.writer.delta(*base, &self.program)?;
                shape = Shape {
                    depth: s.depth + 1,
                    chain: s.chain + body.len(),
                };
                written = true;
            }
        }
        if !written {
            match whole {
                Some(stream) => self.writer.copy_whole(kind, body.len(), &stream)?,
                None => self.writer.object(kind, &body)?,
            }
        }
        let (i, fresh) = self.written.add(self.admission, id)?;
        if !fresh || i != self.entries.len() {
            return Err(Error::Duplicate);
        }
        push_in(
            self.admission,
            &mut self.entries,
            Written { shape, body: None },
        )?;
        if kind != Kind::Commit {
            self.keep(i, body)?;
        }
        Ok(())
    }

    fn keep(&mut self, i: usize, body: Vec<u8>) -> Result<(), Error> {
        if body.len() > MAX_CACHE {
            return Ok(());
        }
        // Evict first, so neither bound is passed even briefly. An entry
        // whose body was taken as a base only holds its place.
        while self.kept.len() >= MAX_CACHED || self.cached + body.len() > MAX_CACHE {
            let Some(old) = self.kept.pop_front() else {
                break;
            };
            let entry = self.entries.get_mut(old as usize).ok_or(Error::Index)?;
            if let Some(gone) = entry.body.take() {
                self.cached -= gone.len();
            }
        }
        let at = u32::try_from(i).map_err(|_| Error::Limit)?;
        push_back(self.admission, &mut self.kept, at)?;
        self.cached += body.len();
        self.entries.get_mut(i).ok_or(Error::Index)?.body = Some(body);
        Ok(())
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    fn entry_stream(&mut self, id: Id, out: &mut Vec<u8>) -> Result<(Option<Id>, usize), Error> {
        let start = out.len();
        // An entry past what this request may still read is refused
        // before it is read.
        let found = match self.stored(self.admission, id, self.work.packed, out) {
            Err(Error::Exceeds(Bound::Memory)) => return Err(Error::Exceeds(Bound::Pack)),
            other => other?,
        };
        let len = out.len() - start;
        match self.work.packed.checked_sub(len) {
            Some(left) => {
                self.work.packed = left;
                Ok(found)
            }
            None => {
                out.truncate(start);
                Err(Error::Exceeds(Bound::Pack))
            }
        }
    }

    fn inflate_stream(&mut self, stream: &[u8], len: usize) -> Result<Vec<u8>, Error> {
        let mut input = stream;
        let data = inflate(self.admission, &mut input, len, &mut self.work.inflation)?;
        if !input.is_empty() {
            return Err(Error::Checksum);
        }
        Ok(data)
    }

    fn identify_object(&mut self, object: &[u8], body: usize) -> Result<Id, Error> {
        self.work.charge(body)?;
        Ok((self.hash)(self.format, object))
    }
}

/// A landing: new objects come from the replayed trees and the
/// submission, bases from the target.
pub(super) struct Landing<'r, 's, 't, A, H> {
    pub topic: &'r mut Reader<'s, A, H>,
    pub target: &'r mut Reader<'t, A, H>,
    pub trees: &'r [(Id, Vec<u8>)],
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Objects for Landing<'_, '_, '_, A, H> {
    fn format(&self) -> Format {
        self.topic.format
    }

    fn in_base(&mut self, id: Id) -> Result<bool, Error> {
        self.target.contains(id)
    }

    fn base(&mut self, id: Id) -> Result<(Kind, Vec<u8>, Shape), Error> {
        self.target.shaped(id)
    }

    fn read(&mut self, id: Id, kind: Kind) -> Result<Vec<u8>, Error> {
        if let Ok(i) = self.trees.binary_search_by_key(&id, |v| v.0) {
            let (_, body) = self.trees.get(i).ok_or(Error::Index)?;
            if kind != Kind::Tree {
                return Err(Error::WrongKind);
            }
            return Ok(td_alloc::copy_vec(self.topic.admission, body)?);
        }
        if kind == Kind::Blob {
            return self.topic.read_blob(id);
        }
        self.topic.lookup(id, kind)
    }

    fn entry(&mut self, id: Id, out: &mut Vec<u8>) -> Result<Option<(Option<Id>, usize)>, Error> {
        if !self.topic.contains(id)? {
            return Ok(None);
        }
        self.topic.entry_stream(id, out).map(Some)
    }

    fn inflate(&mut self, stream: &[u8], len: usize) -> Result<Vec<u8>, Error> {
        self.topic.inflate_stream(stream, len)
    }

    fn identify(&mut self, object: &[u8], body: usize) -> Result<Id, Error> {
        self.topic.identify_object(object, body)
    }
}

/// A repack: one snapshot supplies every object, and its seed, the
/// entries before `end`, is the base the rest is written against.
pub(super) struct Repack<'r, 's, A, H> {
    pub reader: &'r mut Reader<'s, A, H>,
    pub end: usize,
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Objects for Repack<'_, '_, A, H> {
    fn format(&self) -> Format {
        self.reader.format
    }

    fn in_base(&mut self, id: Id) -> Result<bool, Error> {
        Ok(self.reader.offset_of(id)? < self.end)
    }

    fn base(&mut self, id: Id) -> Result<(Kind, Vec<u8>, Shape), Error> {
        self.reader.shaped(id)
    }

    fn read(&mut self, id: Id, kind: Kind) -> Result<Vec<u8>, Error> {
        self.reader.lookup(id, kind)
    }

    fn entry(&mut self, id: Id, out: &mut Vec<u8>) -> Result<Option<(Option<Id>, usize)>, Error> {
        self.reader.entry_stream(id, out).map(Some)
    }

    fn inflate(&mut self, stream: &[u8], len: usize) -> Result<Vec<u8>, Error> {
        self.reader.inflate_stream(stream, len)
    }

    fn identify(&mut self, object: &[u8], body: usize) -> Result<Id, Error> {
        self.reader.identify_object(object, body)
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id + Copy> Reader<'_, A, H> {
    /// Write every entry following the seed to the caller's sink, returning
    /// the number written. The caller supplies a header with the adjusted
    /// count and hashes the pack for its trailer. Discard the entire output
    /// on a failed write or if the entries would exceed `room` bytes.
    pub fn repack_entries(
        &mut self,
        end: usize,
        room: usize,
        mut sink: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<u32, Error> {
        if end < 12 {
            return Err(Error::Framing);
        }
        let commits = self.repack_order(end)?;
        let admission = self.admission;
        let format = self.format;
        let mut buffer = Vec::new();
        let writer = Writer::stream(admission, &mut buffer, room, &mut sink);
        let mut export = Export::new(admission, writer);
        let mut objects = Repack { reader: self, end };
        for (id, parent) in commits {
            objects.reader.work = Work::new();
            export.links = MAX_LINKS;
            let body = objects.reader.lookup(id, Kind::Commit)?;
            let tree = crate::object::Commit::parse(format, &body)
                .ok_or(Error::Malformed(Kind::Commit))?
                .tree;
            let parent = match parent {
                Some(p) => Some(objects.reader.commit_tree(p)?),
                None => None,
            };
            export.commit(&mut objects, id, body)?;
            export.root(&mut objects, tree, parent)?;
        }
        export.writer.flush_entries()?;
        Ok(export.writer.count())
    }

    // The commits after the seed with their first parents, parents
    // first.
    fn repack_order(&mut self, end: usize) -> Result<Vec<(Id, Option<Id>)>, Error> {
        let mut order = Vec::new();
        // Commits whose parents were pushed. Marking a commit only when
        // it is expanded keeps every parent ahead of its children.
        let mut seen = IdSet::default();
        let mut stack = Vec::new();
        if self.offset_of(self.tip)? >= end {
            push_in(self.admission, &mut stack, (self.tip, None))?;
        }
        while let Some((id, expanded)) = stack.pop() {
            if let Some(parent) = expanded {
                push_in(self.admission, &mut order, (id, parent))?;
                continue;
            }
            if !seen.add(self.admission, id)?.1 {
                continue;
            }
            self.work = Work::new();
            let body = self.lookup(id, Kind::Commit)?;
            let commit = crate::object::Commit::parse(self.format, &body)
                .ok_or(Error::Malformed(Kind::Commit))?;
            push_in(
                self.admission,
                &mut stack,
                (id, Some(commit.parents().next())),
            )?;
            for parent in commit.parents() {
                if self.offset_of(parent)? >= end && seen.find(parent).is_none() {
                    push_in(self.admission, &mut stack, (parent, None))?;
                }
            }
        }
        Ok(order)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn hash(_: Format, data: &[u8]) -> Id {
        let mut out = [0u8; 20];
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for (i, b) in data.iter().enumerate() {
            h = (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
            out[i % 20] ^= (h >> 32) as u8;
        }
        out[0] ^= h as u8;
        Id::Sha1(out)
    }

    fn id_of(kind: Kind, body: &[u8]) -> Id {
        let mut object = format!("{} {}\0", kind.name(), body.len()).into_bytes();
        object.extend_from_slice(body);
        hash(Format::Sha1, &object)
    }

    fn tree(name: &str, blob: Id) -> Vec<u8> {
        let mut body = format!("100644 {name}\0").into_bytes();
        body.extend_from_slice(blob.as_bytes());
        body
    }

    fn text(edit: Option<u32>) -> Vec<u8> {
        (0..200)
            .map(|n| match Some(n) == edit {
                true => "an edited line\n".to_string(),
                false => format!("line {n} of a file\n"),
            })
            .collect::<String>()
            .into_bytes()
    }

    #[derive(Default)]
    struct Fake {
        base: Vec<(Id, Kind, Vec<u8>, Shape)>,
        new: Vec<(Id, Kind, Vec<u8>)>,
        // Whole zlib streams the source stores for new objects.
        streams: Vec<(Id, Vec<u8>, usize)>,
    }

    impl Objects for Fake {
        fn format(&self) -> Format {
            Format::Sha1
        }
        fn in_base(&mut self, id: Id) -> Result<bool, Error> {
            Ok(self.base.iter().any(|b| b.0 == id))
        }
        fn base(&mut self, id: Id) -> Result<(Kind, Vec<u8>, Shape), Error> {
            let b = self.base.iter().find(|b| b.0 == id).ok_or(Error::Missing)?;
            Ok((b.1, b.2.clone(), b.3))
        }
        fn read(&mut self, id: Id, kind: Kind) -> Result<Vec<u8>, Error> {
            let n = self.new.iter().find(|n| n.0 == id).ok_or(Error::Missing)?;
            assert_eq!(n.1, kind);
            Ok(n.2.clone())
        }
        fn entry(
            &mut self,
            id: Id,
            out: &mut Vec<u8>,
        ) -> Result<Option<(Option<Id>, usize)>, Error> {
            Ok(self.streams.iter().find(|s| s.0 == id).map(|s| {
                out.extend_from_slice(&s.1);
                (None, s.2)
            }))
        }
        fn inflate(&mut self, stream: &[u8], len: usize) -> Result<Vec<u8>, Error> {
            let mut input = stream;
            let a = Alloc::UNLIMITED;
            inflate(&a, &mut input, len, &mut Budget::bounded().inflation)
        }
        fn identify(&mut self, object: &[u8], _: usize) -> Result<Id, Error> {
            Ok(hash(Format::Sha1, object))
        }
    }

    // An edit of a base blob, in a tree replacing the base's tree.
    fn edit(shape: Shape) -> (Fake, Id, Id, Id, Id) {
        let (old, new) = (text(None), text(Some(100)));
        let (old_id, new_id) = (id_of(Kind::Blob, &old), id_of(Kind::Blob, &new));
        let (old_tree, new_tree) = (tree("f", old_id), tree("f", new_id));
        let (old_root, new_root) = (id_of(Kind::Tree, &old_tree), id_of(Kind::Tree, &new_tree));
        let fake = Fake {
            base: vec![
                (old_id, Kind::Blob, old, shape),
                (old_root, Kind::Tree, old_tree, Shape::default()),
            ],
            new: vec![(new_id, Kind::Blob, new), (new_root, Kind::Tree, new_tree)],
            streams: Vec::new(),
        };
        (fake, old_id, new_id, old_root, new_root)
    }

    // Each entry's kind tag, its base if a REF delta, and its size.
    fn parse(out: &[u8]) -> Vec<(u8, Option<Id>, usize)> {
        let a = Alloc::UNLIMITED;
        let mut input = &out[12..out.len() - 20];
        let mut found = Vec::new();
        while !input.is_empty() {
            let tag = (input[0] >> 4) & 7;
            let start = input.len();
            let (base, _) = entry(
                &a,
                Format::Sha1,
                &mut input,
                12,
                &mut Budget::bounded().inflation,
            )
            .unwrap();
            let base = match base {
                Base::Reference(id) => Some(id),
                _ => None,
            };
            found.push((tag, base, start - input.len()));
        }
        found
    }

    fn written(fake: &mut Fake, root: Id, parent: Option<Id>) -> Vec<(u8, Option<Id>, usize)> {
        let a = Alloc::UNLIMITED;
        let mut out = Vec::new();
        let writer = Writer::new(&a, &mut out, MAX_PACK).unwrap();
        let mut export = Export::new(&a, writer);
        export.root(fake, root, parent).unwrap();
        export.finish(Format::Sha1, &hash).unwrap();
        parse(&out)
    }

    // One final stored DEFLATE block.
    fn stored_stream(body: &[u8]) -> Vec<u8> {
        let n = body.len() as u16;
        let mut stream = vec![0x78, 0x01, 1];
        stream.extend_from_slice(&n.to_le_bytes());
        stream.extend_from_slice(&(!n).to_le_bytes());
        stream.extend_from_slice(body);
        stream.extend_from_slice(&crate::crc32::adler32(body).to_be_bytes());
        stream
    }

    #[test]
    fn an_edit_is_a_delta_of_the_same_path_until_the_chain_cap() {
        let (mut fake, old, _, old_root, new_root) = edit(Shape::default());
        let entries = written(&mut fake, new_root, Some(old_root));
        assert_eq!(entries.len(), 2);
        assert_eq!((entries[0].0, entries[0].1), (7, Some(old)));
        assert!(entries[0].2 < 64, "{entries:?}");
        // Too short to gain, the tree travels whole.
        assert_eq!((entries[1].0, entries[1].1), (2, None));
        let deep = Shape {
            depth: DEPTH,
            chain: 0,
        };
        let full = Shape {
            depth: 1,
            chain: MAX_CHAIN_BYTES - text(Some(100)).len() + 1,
        };
        for shape in [deep, full] {
            let (mut fake, _, _, old_root, new_root) = edit(shape);
            let entries = written(&mut fake, new_root, Some(old_root));
            assert_eq!((entries[0].0, entries[0].1), (3, None), "{shape:?}");
        }
        // Below the cap the chain grows by one.
        let (mut fake, old, _, old_root, new_root) = edit(Shape {
            depth: DEPTH - 1,
            chain: 1000,
        });
        assert_eq!(written(&mut fake, new_root, Some(old_root))[0].1, Some(old));
    }

    // A zlib stream at `level` under a header no Writer emits.
    fn compressed_stream(body: &[u8], level: u8) -> Vec<u8> {
        let mut scratch = vec![0; td_inflate::deflate::SCRATCH_WORDS];
        let mut stream = vec![0x78, 0x01];
        td_inflate::deflate::compress_into(&mut scratch, level, body, &mut |part: &[u8]| {
            stream.extend_from_slice(part);
            Ok::<(), ()>(())
        })
        .unwrap();
        stream.extend_from_slice(&crate::crc32::adler32(body).to_be_bytes());
        stream
    }

    #[test]
    fn a_whole_entry_keeps_its_stream_and_a_new_path_travels_whole() {
        let (mut fake, _, new, _, new_root) = edit(Shape::default());
        // Without a parent the edit has no base; the source's whole
        // compressed stream is copied.
        let body = text(Some(100));
        let mut stream = compressed_stream(&body, 1);
        fake.streams.push((new, stream.clone(), body.len()));
        let a = Alloc::UNLIMITED;
        let mut out = Vec::new();
        let mut export = Export::new(&a, Writer::new(&a, &mut out, MAX_PACK).unwrap());
        export.root(&mut fake, new_root, None).unwrap();
        export.finish(Format::Sha1, &hash).unwrap();
        let entries = parse(&out);
        assert_eq!((entries[0].0, entries[0].1), (3, None));
        // A three-byte type and size header, then the copied stream.
        assert_eq!(entries[0].2, 3 + stream.len());
        assert_eq!(&out[12 + 3..12 + 3 + stream.len()], stream.as_slice());
        // A stored stream, no shorter than its object, is compressed
        // afresh: an earlier landing's stored blocks do not survive a
        // repack.
        fake.streams[0].1 = stored_stream(&body);
        let entries = written(&mut fake, new_root, None);
        assert_eq!((entries[0].0, entries[0].1), (3, None));
        assert!(entries[0].2 * 4 < body.len(), "{entries:?}");
        // A stream that does not inflate to its object is refused.
        let last = stream.len() - 1;
        stream[last] ^= 1;
        fake.streams[0].1 = stream;
        let a = Alloc::UNLIMITED;
        let mut out = Vec::new();
        let mut export = Export::new(&a, Writer::new(&a, &mut out, MAX_PACK).unwrap());
        assert_eq!(export.root(&mut fake, new_root, None), Err(Error::Zlib));
    }

    #[test]
    fn a_gitlink_at_the_path_neither_stands_for_nor_bases_an_object() {
        let blob = text(None);
        let blob_id = id_of(Kind::Blob, &blob);
        let mut old_tree = b"160000 f\0".to_vec();
        old_tree.extend_from_slice(blob_id.as_bytes());
        let new_tree = tree("f", blob_id);
        let old_root = id_of(Kind::Tree, &old_tree);
        let new_root = id_of(Kind::Tree, &new_tree);
        let mut fake = Fake {
            base: vec![(old_root, Kind::Tree, old_tree, Shape::default())],
            new: vec![
                (blob_id, Kind::Blob, blob),
                (new_root, Kind::Tree, new_tree),
            ],
            streams: Vec::new(),
        };
        let entries = written(&mut fake, new_root, Some(old_root));
        let kinds: Vec<_> = entries.iter().map(|e| (e.0, e.1)).collect();
        assert_eq!(kinds, [(3, None), (2, None)]);
    }

    #[test]
    fn a_later_commit_deltas_against_an_earlier_one_and_commits_verify() {
        let (mut fake, old, new, old_root, new_root) = edit(Shape::default());
        let newer = text(Some(150));
        let newer_id = id_of(Kind::Blob, &newer);
        let newer_tree = tree("f", newer_id);
        let newer_root = id_of(Kind::Tree, &newer_tree);
        fake.new.push((newer_id, Kind::Blob, newer));
        fake.new.push((newer_root, Kind::Tree, newer_tree));
        let commit = b"tree x\n".to_vec();
        let commit_id = id_of(Kind::Commit, &commit);
        let stream = stored_stream(&commit);
        fake.streams.push((commit_id, stream.clone(), commit.len()));
        let a = Alloc::UNLIMITED;
        let mut out = Vec::new();
        let mut export = Export::new(&a, Writer::new(&a, &mut out, MAX_PACK).unwrap());
        // A stream that inflates to another body of the same length.
        assert_eq!(
            export.commit(&mut fake, commit_id, b"tree y\n".to_vec()),
            Err(Error::Checksum)
        );
        export.commit(&mut fake, commit_id, commit).unwrap();
        export.root(&mut fake, new_root, Some(old_root)).unwrap();
        export.root(&mut fake, newer_root, Some(new_root)).unwrap();
        export.finish(Format::Sha1, &hash).unwrap();
        let entries = parse(&out);
        let kinds: Vec<_> = entries.iter().map(|e| (e.0, e.1)).collect();
        assert_eq!(
            kinds,
            [
                (1, None),
                (7, Some(old)),
                (2, None),
                (7, Some(new)),
                (2, None)
            ]
        );
        // The commit's stored stream was compressed afresh.
        assert!(entries[0].2 < 1 + stream.len(), "{entries:?}");
    }

    // Source-like text: indented lines of a small vocabulary.
    fn source(seed: u32, lines: usize) -> Vec<u8> {
        const WORDS: &[&str] = &[
            "let", "mut", "self", "fn", "return", "Result", "Ok", "Err", "match", "if", "else",
            "for", "in", "usize", "u32", "data", "len", "out", "get", "?", "=", "(", ")", "{", "}",
            ";", "&", "::", ".",
        ];
        let mut x = seed.wrapping_mul(0x9e37_79b9) | 1;
        let mut out = String::new();
        for _ in 0..lines {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            out.push_str(&" ".repeat(4 * (x % 4) as usize));
            for k in 0..3 + x % 7 {
                out.push_str(WORDS[((x >> (k % 16)) as usize + k as usize * 7) % WORDS.len()]);
                out.push(' ');
            }
            out.push('\n');
        }
        out.into_bytes()
    }

    /// Landings of a history that each edit one file and add another,
    /// every object new to the source (no stream to copy): each stores
    /// about what its change compresses to, a delta for the edit and the
    /// new file compressed, not the new file's inflated size.
    #[test]
    fn each_landing_stores_its_new_objects_compressed() {
        let a = Alloc::UNLIMITED;
        let mut fake = Fake::default();
        let mut files: Vec<(String, Id)> = Vec::new();
        let tree_of = |files: &[(String, Id)]| {
            let mut body = Vec::new();
            for (name, id) in files {
                body.extend_from_slice(format!("100644 {name}\0").as_bytes());
                body.extend_from_slice(id.as_bytes());
            }
            body
        };
        let mut edited = source(1, 400);
        let first = id_of(Kind::Blob, &edited);
        fake.base
            .push((first, Kind::Blob, edited.clone(), Shape::default()));
        files.push(("a".to_string(), first));
        let mut root = id_of(Kind::Tree, &tree_of(&files));
        fake.base
            .push((root, Kind::Tree, tree_of(&files), Shape::default()));
        let mut stored = Vec::new();
        for n in 0..6u32 {
            let line = edited.iter().position(|&b| b == b'\n').unwrap() + 1;
            edited.splice(line..line, format!("edit {n}\n").bytes());
            let added = source(100 + n, 300);
            let (edit_id, added_id) = (id_of(Kind::Blob, &edited), id_of(Kind::Blob, &added));
            files[0].1 = edit_id;
            files.push((format!("n{n}"), added_id));
            let body = tree_of(&files);
            let next = id_of(Kind::Tree, &body);
            let commit = format!("tree {next}\nparent {n}\n\nlanding {n}\n").into_bytes();
            let commit_id = id_of(Kind::Commit, &commit);
            fake.new = vec![
                (edit_id, Kind::Blob, edited.clone()),
                (added_id, Kind::Blob, added.clone()),
                (next, Kind::Tree, body),
            ];
            let mut out = Vec::new();
            let mut export = Export::new(&a, Writer::new(&a, &mut out, MAX_PACK).unwrap());
            export.commit(&mut fake, commit_id, commit).unwrap();
            export.root(&mut fake, next, Some(root)).unwrap();
            export.finish(Format::Sha1, &hash).unwrap();
            let kinds: Vec<_> = parse(&out).iter().map(|e| e.0).collect();
            assert_eq!(kinds.len(), 4);
            assert!(kinds.contains(&7), "the edit is a delta: {kinds:?}");
            stored.push((out.len(), added.len()));
            for (id, kind, body) in core::mem::take(&mut fake.new) {
                fake.base.push((id, kind, body, Shape::default()));
            }
            root = next;
        }
        // Stored blocks would cost each landing more than the file it
        // adds; compressed, it is under a third of it.
        for &(bytes, added) in &stored {
            assert!(
                bytes * 3 < added,
                "landing bytes against new file: {stored:?}"
            );
        }
    }
}
