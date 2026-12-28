//! Git v2 indexes and bounded object reads from verified snapshots.
use super::*;

mod bundle;
mod diff;
mod export;
mod merge;
mod replay;
mod series;
mod thin;
pub use bundle::{candidate_header, Writer};
pub use replay::ReplayError;
pub use series::Revision;
pub use thin::{IdSet, Thin};

const MAX_PATH: usize = 4096;
const MAX_COMPONENTS: usize = 64;
const CACHED_LEVELS: usize = 8;
const MAX_CACHED_TREE: usize = 256 << 10;

const MAGIC: &[u8; 8] = b"\xfftOc\0\0\0\x02";
const HEADER: usize = MAGIC.len() + 256 * 4;
const LARGE: u32 = 1 << 31;

fn offset(word: u32, large: &[[u8; 8]]) -> Result<usize, Error> {
    if word < LARGE {
        return Ok(word as usize);
    }
    let bytes = large.get((word - LARGE) as usize).ok_or(Error::Index)?;
    usize::try_from(u64::from_be_bytes(*bytes)).map_err(|_| Error::Index)
}

/// Literal repository-relative bytes, never interpreted by the host.
pub struct RepoPath<'a>(&'a [u8]);

impl<'a> RepoPath<'a> {
    pub fn new(path: &'a [u8]) -> Result<Self, Error> {
        if path.len() > MAX_PATH {
            return Err(Error::Limit);
        }
        for (i, name) in path.split(|&b| b == b'/').enumerate() {
            if i == MAX_COMPONENTS {
                return Err(Error::Limit);
            }
            if !crate::object::valid_component(name) {
                return Err(Error::NotFile);
            }
        }
        Ok(Self(path))
    }
}

enum Source<'a> {
    Memory(&'a [u8], Index),
    Indexed(&'a ReadAt<'a>, Index),
    Pinned(&'a ReadAt<'a>, snapshot::View<'a>),
}

/// One pinned pack, its verified index and the work remaining for this request.
pub struct Reader<'a, A, H> {
    admission: &'a A,
    source: Source<'a>,
    hash: H,
    format: Format,
    work: Work,
    tip: Id,
    root: Id,
    replay_floor: Option<Id>,
    // Texts the last replay merged, by ID: no snapshot holds them yet.
    merged: Vec<(Id, Vec<u8>)>,
    trees: [Option<(Id, Vec<u8>)>; CACHED_LEVELS],
    prefixes: Vec<usize>,
}

impl Tip<'_> {
    /// Read directly from pinned immutable files using trusted verifier
    /// output and its binding from the same metadata snapshot.
    /// Return None on a cache miss, never retry an object read failure.
    /// The hash callback must support SHA-256 even for SHA-1 repositories.
    pub fn indexed_reader<'a, A: Reservations, H: Fn(Format, &[u8]) -> Id>(
        self,
        admission: &'a A,
        prefix: &[u8; 12],
        size: usize,
        cache: &'a CachedIndex,
        read: &'a ReadAt<'a>,
        hash: H,
    ) -> Result<Option<Reader<'a, A, H>>, Error> {
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        let count = self.entry_count(prefix, size, Most::stored())?;
        let Ok(view) = snapshot::View::open(
            tip,
            count,
            size - self.format.width(),
            &cache.digest,
            &cache.bytes,
            &hash,
        ) else {
            return Ok(None);
        };
        self.open_reader(admission, tip, Source::Pinned(read, view), hash)
            .map(Some)
    }

    /// Bind all lookups to this tip. A cache has the same trust and
    /// SHA-256 requirements as extend_snapshot.
    pub fn reader<'a, A: Reservations, H: Fn(Format, &[u8]) -> Id>(
        self,
        admission: &'a A,
        pack: &'a [u8],
        cache: Option<CachedIndex>,
        hash: H,
    ) -> Result<Reader<'a, A, H>, Error> {
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        let section = self.frame(pack, Most::of(self.allowance))?;
        let verified = self.verified_index(admission, tip, section, pack, cache, &hash)?;
        let mut records = with_capacity_in(admission, section.count)?;
        for r in verified.records {
            // The complete pack was verified. There is no separate v2
            // index CRC here. Lookup still verifies every object ID.
            push_in(
                admission,
                &mut records,
                Record {
                    id: r.id,
                    offset: r.offset,
                    crc: None,
                },
            )?;
        }
        let offsets = positions(admission, records.iter().map(|r| r.offset))?;
        let index = Index {
            tip,
            format: self.format,
            end: 12 + section.data.len(),
            rows: Rows::Verified(records),
            offsets,
        };
        self.open_reader(admission, tip, Source::Memory(pack, index), hash)
    }

    /// The caller must pair a trusted v2 index with its pinned, verified
    /// exact closure. Index::open alone does not establish reachability.
    pub fn v2_reader<'a, A: Reservations, H: Fn(Format, &[u8]) -> Id>(
        self,
        admission: &'a A,
        index: Index,
        read: &'a ReadAt<'a>,
        hash: H,
    ) -> Result<Reader<'a, A, H>, Error> {
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        if index.tip != tip {
            return Err(Error::Index);
        }
        self.open_reader(admission, tip, Source::Indexed(read, index), hash)
    }

    fn open_reader<'a, A: Reservations, H: Fn(Format, &[u8]) -> Id>(
        self,
        admission: &'a A,
        tip: Id,
        source: Source<'a>,
        hash: H,
    ) -> Result<Reader<'a, A, H>, Error> {
        let mut reader = Reader {
            admission,
            source,
            hash,
            format: self.format,
            work: Work::new(),
            tip,
            root: tip,
            replay_floor: None,
            merged: Vec::new(),
            trees: [const { None }; CACHED_LEVELS],
            prefixes: Vec::new(),
        };
        reader.root = reader.commit_tree(tip)?;
        Ok(reader)
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    /// The objects and links of the snapshot, if its verifier counted them.
    pub fn graph(&self) -> Option<(usize, usize)> {
        match &self.source {
            Source::Pinned(_, view) => Some(view.graph()),
            _ => None,
        }
    }

    fn lookup(&mut self, id: Id, expected: Kind) -> Result<Vec<u8>, Error> {
        let (kind, body) = self.object(id)?;
        if kind != expected {
            return Err(Error::WrongKind);
        }
        Ok(body)
    }

    /// Read and verify any object in this tip's closure.
    pub fn object(&mut self, id: Id) -> Result<(Kind, Vec<u8>), Error> {
        let (kind, body, _) = self.shaped(id)?;
        Ok((kind, body))
    }

    /// Read an object with its place in this snapshot's delta chains.
    pub(crate) fn shaped(&mut self, id: Id) -> Result<(Kind, Vec<u8>, Shape), Error> {
        Ok(match &self.source {
            Source::Memory(pack, index) => index.lookup_in(
                self.admission,
                id,
                |offset, dst| {
                    dst.copy_from_slice(
                        pack.get(offset..)
                            .and_then(|s| s.get(..dst.len()))
                            .ok_or(Error::Read)?,
                    );
                    Ok(())
                },
                &self.hash,
                &mut self.work,
            )?,
            Source::Indexed(read, index) => {
                index.lookup_in(self.admission, id, *read, &self.hash, &mut self.work)?
            }
            Source::Pinned(read, view) => {
                view.lookup_in(self.admission, id, *read, &self.hash, &mut self.work)?
            }
        })
    }

    // Append the zlib stream of the entry that stores `id` to `out`,
    // reserved from `admission`, returning the base it names, if a
    // delta, and its inflated length. The bytes are as verified with
    // this snapshot; a pack built from them is verified again. The
    // caller has just read the object, so the entry is not charged to
    // this request's work again; `limit` bounds it instead.
    fn stored(
        &self,
        admission: &impl Reservations,
        id: Id,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> Result<(Option<Id>, usize), Error> {
        match &self.source {
            Source::Memory(pack, index) => index.stored_in(
                admission,
                id,
                |offset, dst| {
                    dst.copy_from_slice(
                        pack.get(offset..)
                            .and_then(|s| s.get(..dst.len()))
                            .ok_or(Error::Read)?,
                    );
                    Ok(())
                },
                limit,
                out,
            ),
            Source::Indexed(read, index) => index.stored_in(admission, id, *read, limit, out),
            Source::Pinned(read, view) => view.stored_in(admission, id, *read, limit, out),
        }
    }

    /// The offset of the entry that stores `id`, or Error::Missing.
    pub(crate) fn offset_of(&self, id: Id) -> Result<usize, Error> {
        match &self.source {
            Source::Memory(_, index) | Source::Indexed(_, index) => index.named(id),
            Source::Pinned(_, view) => view.named(id),
        }
    }

    fn commit_tree(&mut self, id: Id) -> Result<Id, Error> {
        let commit = self.lookup(id, Kind::Commit)?;
        Ok(crate::object::Commit::parse(self.format, &commit)
            .ok_or(Error::Malformed(Kind::Commit))?
            .tree)
    }

    fn take_tree(&mut self, level: usize, id: Id) -> Result<Vec<u8>, Error> {
        let cached = self
            .trees
            .get_mut(level)
            .and_then(Option::take)
            .filter(|(cached, _)| *cached == id);
        Ok(match cached {
            Some((_, body)) => {
                // Rewalking a tree still costs work even without inflation.
                self.work.charge(body.len())?;
                body
            }
            None => self.lookup(id, Kind::Tree)?,
        })
    }

    fn retain_tree(&mut self, level: usize, id: Id, body: Vec<u8>) {
        if let Some(slot) = self.trees.get_mut(level) {
            *slot = (body.capacity() <= MAX_CACHED_TREE).then_some((id, body));
        }
    }

    /// Return the blob ID and contents. Never follow a symlink or gitlink.
    pub fn read_path(&mut self, path: RepoPath<'_>) -> Result<(Id, Vec<u8>), Error> {
        let link = self.resolve(path)?;
        if link.kind != Kind::Blob {
            return Err(Error::NotFile);
        }
        Ok((link.id, self.read_blob(link.id)?))
    }

    fn resolve(&mut self, path: RepoPath<'_>) -> Result<crate::object::Link, Error> {
        use crate::object::{tree, Link};
        let mut link = Link {
            id: self.root,
            kind: Kind::Tree,
        };
        for (level, part) in path.0.split(|&b| b == b'/').enumerate() {
            if link.kind != Kind::Tree {
                return Err(Error::NotFile);
            }
            let body = self.take_tree(level, link.id)?;
            let mut found = None;
            tree(
                self.admission,
                &mut self.prefixes,
                self.format,
                &body,
                |entry| {
                    if entry.name == part {
                        found = entry.link();
                    }
                    Ok(())
                },
            )?;
            self.retain_tree(level, link.id, body);
            link = found.ok_or(Error::NotFile)?;
        }
        Ok(link)
    }

    /// Visit one directory in Git order. None selects the root.
    /// A callback must discard partial results on error.
    pub fn visit_tree(
        &mut self,
        path: Option<RepoPath<'_>>,
        visit: impl FnMut(crate::object::TreeEntry<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (id, level) = if let Some(path) = path {
            let depth = path.0.split(|&b| b == b'/').count();
            let link = self.resolve(path).map_err(|e| match e {
                Error::NotFile => Error::NotDirectory,
                other => other,
            })?;
            if link.kind != Kind::Tree {
                return Err(Error::NotDirectory);
            }
            (link.id, depth)
        } else {
            (self.root, 0)
        };
        let body = self.take_tree(level, id)?;
        crate::object::tree(
            self.admission,
            &mut self.prefixes,
            self.format,
            &body,
            visit,
        )?;
        self.retain_tree(level, id, body);
        Ok(())
    }

    /// Read a blob anywhere in this tip's verified history, or one the last
    /// replay of this tip merged.
    pub fn read_blob(&mut self, id: Id) -> Result<Vec<u8>, Error> {
        match self.merged_body(id) {
            Some(body) => Ok(td_alloc::copy_vec(self.admission, body)?),
            None => self.lookup(id, Kind::Blob),
        }
    }

    /// Whether the last replay of this tip merged a file by lines.
    pub fn merged_text(&self) -> bool {
        !self.merged.is_empty()
    }

    /// Whether that replay merged this blob.
    pub fn merged_blob(&self, id: Id) -> bool {
        self.merged_body(id).is_some()
    }

    fn merged_body(&self, id: Id) -> Option<&[u8]> {
        let i = self.merged.binary_search_by_key(&id, |v| v.0).ok()?;
        self.merged.get(i).map(|v| v.1.as_slice())
    }
}

fn fanout(ids: impl Iterator<Item = Id>) -> Result<[u32; 256], Error> {
    let mut table = [0u32; 256];
    for id in ids {
        let b = id.as_bytes().first().ok_or(Error::Index)?;
        *table.get_mut(usize::from(*b)).ok_or(Error::Index)? += 1;
    }
    let mut total = 0;
    for n in &mut table {
        total += *n;
        *n = total;
    }
    Ok(table)
}

fn length(format: Format, count: usize) -> usize {
    HEADER + count * (format.width() + 8) + 2 * format.width()
}

impl Tip<'_> {
    /// Git may put even small offsets in the large table. Each entry
    /// contributes at most one eight-byte slot.
    pub fn index_lengths(
        self,
        prefix: &[u8; 12],
        pack_len: usize,
    ) -> Result<core::ops::RangeInclusive<usize>, Error> {
        let count = self.entry_count(prefix, pack_len, Most::stored())?;
        let min = length(self.format, count);
        Ok(min..=min + 8 * count)
    }

    /// Verify the complete branch snapshot before emitting its v2 index.
    pub fn index_pack(
        self,
        admission: &impl Reservations,
        pack: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Vec<u8>, Error> {
        let objects = self.verify_snapshot(admission, pack, &hash)?;
        self.encode_index(admission, pack, hash, &objects)
    }

    pub(super) fn encode_index(
        self,
        admission: &impl Reservations,
        pack: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
        objects: &[Object],
    ) -> Result<Vec<u8>, Error> {
        let large = objects
            .iter()
            .filter(|o| o.offset >= LARGE as usize)
            .count();
        let mut out = with_capacity_in(admission, length(self.format, objects.len()) + 8 * large)?;
        extend_from_slice_in(admission, &mut out, MAGIC)?;
        for n in fanout(objects.iter().map(|o| o.id))? {
            extend_from_slice_in(admission, &mut out, &n.to_be_bytes())?;
        }
        for object in objects {
            if object.id.as_bytes().len() != self.format.width() {
                return Err(Error::Index);
            }
            extend_from_slice_in(admission, &mut out, object.id.as_bytes())?;
        }
        for object in objects {
            extend_from_slice_in(admission, &mut out, &object.crc.to_be_bytes())?;
        }
        let mut next = LARGE;
        for object in objects {
            let word = if object.offset < LARGE as usize {
                object.offset as u32
            } else {
                let word = next;
                next = next.checked_add(1).ok_or(Error::Index)?;
                word
            };
            extend_from_slice_in(admission, &mut out, &word.to_be_bytes())?;
        }
        for object in objects.iter().filter(|o| o.offset >= LARGE as usize) {
            extend_from_slice_in(admission, &mut out, &(object.offset as u64).to_be_bytes())?;
        }
        let trailer = pack
            .get(pack.len() - self.format.width()..)
            .ok_or(Error::Index)?;
        extend_from_slice_in(admission, &mut out, trailer)?;
        let digest = hash(self.format, &out);
        if digest.as_bytes().len() != self.format.width() {
            return Err(Error::Index);
        }
        extend_from_slice_in(admission, &mut out, digest.as_bytes())?;
        Ok(out)
    }
}

#[derive(Clone, Copy)]
struct Record {
    id: Id,
    offset: usize,
    crc: Option<u32>,
}

struct Work {
    packed: usize,
    inflation: Inflation,
    remaining: u64,
}

impl Work {
    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(bytes as u64)
            .ok_or(Error::Exceeds(Bound::Reconstructed))?;
        Ok(())
    }

    // Each read request has its own budget.
    fn new() -> Self {
        let budget = Budget::bounded();
        Self {
            packed: MAX_PACK,
            inflation: budget.inflation,
            remaining: budget.reconstructed,
        }
    }
}

/// An index bound to one immutable pack. Resolve IDs in name order and
/// OFS bases and compressed extents in physical order.
pub struct Index {
    tip: Id,
    format: Format,
    end: usize,
    rows: Rows,
    offsets: Vec<Position>,
}

enum Rows {
    Verified(Vec<Record>),
    V2(Vec<u8>),
}

// Both fields fit in 32 bits under MAX_SNAPSHOT. Sort the high word
// first to order extents without touching the ID table.
#[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
struct Position(u64);

impl Position {
    fn offset(self) -> usize {
        (self.0 >> 32) as usize
    }
    fn row(self) -> usize {
        self.0 as u32 as usize
    }
}

fn positions(
    admission: &impl Reservations,
    entries: impl ExactSizeIterator<Item = usize>,
) -> Result<Vec<Position>, Error> {
    const {
        assert!(MAX_SNAPSHOT <= u32::MAX as usize);
    }
    if entries.len() > MAX_SNAPSHOT {
        return Err(Error::Index);
    }
    let mut offsets = with_capacity_in(admission, entries.len())?;
    for (i, offset) in entries.enumerate() {
        if offset >= MAX_SNAPSHOT {
            return Err(Error::Index);
        }
        push_in(
            admission,
            &mut offsets,
            Position(((offset as u64) << 32) | i as u64),
        )?;
    }
    offsets.sort_unstable();
    if offsets.first().map(|r| r.offset()) != Some(12)
        || offsets
            .windows(2)
            .any(|pair| matches!(pair, [a,b] if a.offset()==b.offset()))
    {
        return Err(Error::Index);
    }
    Ok(offsets)
}

fn check_names<const N: usize>(ids: &[[u8; N]], table: [u32; 256]) -> Result<(), Error> {
    let mut start = 0;
    for (prefix, end) in table.into_iter().enumerate() {
        let end = end as usize;
        let bucket = ids.get(start..end).ok_or(Error::Index)?;
        if let (Some(first), Some(last)) = (bucket.first(), bucket.last()) {
            if first.first() != Some(&(prefix as u8))
                || last.first() != Some(&(prefix as u8))
                || !bucket.is_sorted_by(|a, b| a < b)
            {
                return Err(Error::Index);
            }
        }
        start = end;
    }
    if start != ids.len() {
        return Err(Error::Index);
    }
    Ok(())
}

impl Index {
    /// Check the index against a pack's header, length and trailer.
    /// Each lookup separately verifies the entries it actually reads.
    pub fn open(
        admission: &impl Reservations,
        tip: Tip<'_>,
        encoded: Vec<u8>,
        prefix: &[u8; 12],
        pack_len: usize,
        trailer: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Self, Error> {
        let mut index = encoded.as_slice();
        let format = tip.format;
        let width = format.width();
        let count = tip.entry_count(prefix, pack_len, Most::stored())?;
        if trailer.len() != width {
            return Err(Error::Framing);
        }
        let extra = index
            .len()
            .checked_sub(length(format, count))
            .ok_or(Error::Index)?;
        if !extra.is_multiple_of(8) || extra / 8 > count {
            return Err(Error::Index);
        }
        let (signed, digest) = index
            .split_at_checked(index.len() - width)
            .ok_or(Error::Index)?;
        if hash(format, signed).as_bytes() != digest || !signed.ends_with(trailer) {
            return Err(Error::Checksum);
        }
        if take(&mut index, MAGIC.len())? != MAGIC {
            return Err(Error::Index);
        }
        let mut table = [0; 256];
        for n in &mut table {
            *n = u32::from_be_bytes(bytes(&mut index)?);
        }
        let ids = take(&mut index, count * width)?;
        match format {
            Format::Sha1 => check_names(ids.as_chunks::<20>().0, table)?,
            Format::Sha256 => check_names(ids.as_chunks::<32>().0, table)?,
        }
        take(&mut index, count * 4)?;
        let entries = take(&mut index, count * 4)?.as_chunks::<4>().0;
        let end = pack_len - width;
        let large = take(&mut index, extra)?.as_chunks::<8>().0;
        let words = || entries.iter().map(|v| u32::from_be_bytes(*v));
        if words().filter(|&word| word >= LARGE).count() != large.len() {
            return Err(Error::Index);
        }
        // Duplicate pointers also give duplicate offsets. The sort rejects
        // them, so every large slot is referenced exactly once.
        let offsets = positions(
            admission,
            words().map(|word| offset(word, large).unwrap_or(usize::MAX)),
        )?;
        if offsets.last().is_some_and(|r| r.offset() >= end) {
            return Err(Error::Index);
        }
        let tip = Id::from_hex(format, tip.id).ok_or(Error::Tip)?;
        let index = Self {
            tip,
            format,
            end,
            rows: Rows::V2(encoded),
            offsets,
        };
        index.named(tip).map_err(|_| Error::Tip)?;
        Ok(index)
    }

    fn record(&self, i: usize) -> Result<Record, Error> {
        match &self.rows {
            Rows::Verified(rows) => rows.get(i).copied().ok_or(Error::Index),
            Rows::V2(bytes) => {
                let count = self.offsets.len();
                if i >= count {
                    return Err(Error::Index);
                }
                let width = self.format.width();
                let mut input = bytes.get(HEADER + i * width..).ok_or(Error::Index)?;
                let id = Id::read(self.format, &mut input)?;
                let crc = HEADER + count * width + i * 4;
                let word = |at: usize| {
                    bytes
                        .get(at..)?
                        .first_chunk()
                        .copied()
                        .map(u32::from_be_bytes)
                };
                Ok(Record {
                    id,
                    crc: Some(word(crc).ok_or(Error::Index)?),
                    offset: offset(
                        word(crc + count * 4).ok_or(Error::Index)?,
                        bytes
                            .get(length(self.format, count) - 2 * width..bytes.len() - 2 * width)
                            .ok_or(Error::Index)?
                            .as_chunks::<8>()
                            .0,
                    )?,
                })
            }
        }
    }

    /// Read only the named entry and its chain. The callback fills the
    /// supplied buffer from an absolute byte offset in the pinned pack.
    pub fn lookup(
        &self,
        admission: &impl Reservations,
        id: Id,
        read: impl FnMut(usize, &mut [u8]) -> Result<(), Error>,
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(Kind, Vec<u8>), Error> {
        let (kind, body, _) = self.lookup_in(admission, id, read, &hash, &mut Work::new())?;
        Ok((kind, body))
    }
}

impl Directory for Index {
    fn format(&self) -> Format {
        self.format
    }
    fn named(&self, id: Id) -> Result<usize, Error> {
        let pos = match &self.rows {
            Rows::Verified(rows) => rows.binary_search_by_key(&id, |r| r.id),
            Rows::V2(bytes) => {
                if id.as_bytes().len() != self.format.width() {
                    return Err(Error::Missing);
                }
                let end = HEADER + self.offsets.len() * self.format.width();
                let ids = bytes.get(HEADER..end).ok_or(Error::Index)?;
                match id {
                    Id::Sha1(raw) => ids.as_chunks::<20>().0.binary_search(&raw),
                    Id::Sha256(raw) => ids.as_chunks::<32>().0.binary_search(&raw),
                }
            }
        }
        .map_err(|_| Error::Missing)?;
        Ok(self.record(pos)?.offset)
    }

    fn extent(&self, offset: usize) -> Result<(Record, usize), Error> {
        let pos = self
            .offsets
            .binary_search_by_key(&offset, |r| r.offset())
            .map_err(|_| Error::Delta)?;
        let i = self.offsets.get(pos).ok_or(Error::Index)?.row();
        let record = self.record(i)?;
        let end = self
            .offsets
            .get(pos + 1)
            .map_or(self.end, |next| next.offset());
        Ok((record, end))
    }
}

impl Directory for snapshot::View<'_> {
    fn format(&self) -> Format {
        self.format
    }
    fn named(&self, id: Id) -> Result<usize, Error> {
        Ok(self.find(id)?.offset)
    }
    fn extent(&self, offset: usize) -> Result<(Record, usize), Error> {
        let (r, end) = self.extent(offset)?;
        Ok((
            Record {
                id: r.id,
                offset,
                crc: None,
            },
            end,
        ))
    }
}

trait Directory {
    fn format(&self) -> Format;
    fn named(&self, id: Id) -> Result<usize, Error>;
    fn extent(&self, offset: usize) -> Result<(Record, usize), Error>;

    // Append the zlib stream of the entry that stores `id` to `out`,
    // returning the base it names, if a delta, and its inflated length.
    // An entry longer than `limit` is refused before it is read, and a
    // failure leaves `out` as it was.
    fn stored_in(
        &self,
        admission: &impl Reservations,
        id: Id,
        mut read: impl FnMut(usize, &mut [u8]) -> Result<(), Error>,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> Result<(Option<Id>, usize), Error> {
        let offset = self.named(id)?;
        let (record, end) = self.extent(offset)?;
        if record.id != id {
            return Err(Error::Index);
        }
        let len = end.checked_sub(offset).ok_or(Error::Index)?;
        if len > limit {
            return Err(Error::Exceeds(Bound::Memory));
        }
        let start = out.len();
        let total = start.checked_add(len).ok_or(Error::Index)?;
        // Grow geometrically, within the limit, as entries accumulate.
        if total > out.capacity() {
            let cap = out
                .capacity()
                .saturating_mul(2)
                .min(start.saturating_add(limit))
                .max(total);
            td_alloc::reserve_vec_exact(admission, out, cap.saturating_sub(out.len()))?;
        }
        td_alloc::resize_in(admission, out, total, 0)?;
        let mut copy = || {
            let entry = out.get_mut(start..).ok_or(Error::Index)?;
            read(offset, entry)?;
            if record.crc.is_some_and(|crc| crc32::crc32(entry) != crc) {
                return Err(Error::Checksum);
            }
            let mut input = &*entry;
            let (base, inflated) = entry_head(self.format(), &mut input, offset)?;
            let head = len.checked_sub(input.len()).ok_or(Error::Index)?;
            let base = match base {
                Base::Whole(_) => None,
                Base::Reference(id) => Some(id),
                Base::Offset(at) => Some(self.extent(at)?.0.id),
            };
            entry.copy_within(head.., 0);
            Ok((base, inflated, head))
        };
        match copy() {
            Ok((base, inflated, head)) => {
                out.truncate(total.saturating_sub(head));
                Ok((base, inflated))
            }
            Err(e) => {
                out.truncate(start);
                Err(e)
            }
        }
    }

    fn lookup_in(
        &self,
        admission: &impl Reservations,
        id: Id,
        mut read: impl FnMut(usize, &mut [u8]) -> Result<(), Error>,
        hash: &impl Fn(Format, &[u8]) -> Id,
        work: &mut Work,
    ) -> Result<(Kind, Vec<u8>, Shape), Error> {
        let mut offset = self.named(id)?;
        let mut wanted = Some(id);
        let mut deltas = Vec::new();
        let mut scratch = Vec::new();
        let (kind, mut body, expected) = loop {
            let (record, end) = self.extent(offset)?;
            if wanted.is_some_and(|id| id != record.id) {
                return Err(Error::Index);
            }
            let len = end.checked_sub(offset).ok_or(Error::Index)?;
            work.packed = work
                .packed
                .checked_sub(len)
                .ok_or(Error::Exceeds(Bound::Pack))?;
            td_alloc::resize_in(admission, &mut scratch, len, 0)?;
            read(offset, &mut scratch)?;
            if record.crc.is_some_and(|crc| crc32::crc32(&scratch) != crc) {
                return Err(Error::Checksum);
            }
            let mut input = scratch.as_slice();
            let (base, data) = entry(
                admission,
                self.format(),
                &mut input,
                offset,
                &mut work.inflation,
            )?;
            if !input.is_empty() {
                return Err(Error::Checksum);
            }
            (offset, wanted) = match base {
                Base::Whole(kind) => break (kind, data, record.id),
                Base::Offset(at) => (at, None),
                Base::Reference(base) => (self.named(base).map_err(|_| Error::Delta)?, Some(base)),
            };
            if deltas.len() == usize::from(MAX_DEPTH) {
                return Err(Error::Exceeds(Bound::Depth));
            }
            push_in(admission, &mut deltas, (record.id, data))?;
        };
        work.charge(body.len())?;
        if identify(admission, &mut scratch, self.format(), hash, kind, &body)? != expected {
            return Err(Error::Checksum);
        }
        if deltas.is_empty() {
            return Ok((kind, body, Shape::default()));
        }
        let depth = deltas.len() as u8;
        let mut available = MAX_CHAIN_BYTES;
        // The whole base has no header. Subsequent bases occupy
        // alternating hash inputs, with their headers skipped.
        let mut start = 0;
        while let Some((target, program)) = deltas.pop() {
            let left = usize::try_from(work.remaining).unwrap_or(usize::MAX);
            let base = body.get(start..).ok_or(Error::Delta)?;
            let (cap, over) = tighter(available, left);
            start = reconstruct(admission, &program, base, cap, over, kind, &mut scratch)?;
            let len = scratch.len().checked_sub(start).ok_or(Error::Delta)?;
            work.charge(len)?;
            available -= len;
            if hash(self.format(), &scratch) != target {
                return Err(Error::Checksum);
            }
            core::mem::swap(&mut body, &mut scratch);
        }
        // A small result must not retain a large ancestor's capacity.
        drop(scratch);
        let data = body.get(start..).ok_or(Error::Delta)?;
        let shape = Shape {
            depth,
            chain: MAX_CHAIN_BYTES - available,
        };
        Ok((kind, td_alloc::copy_vec(admission, data)?, shape))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::super::tests::{hash, mixed, pack, whole, TIP};
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn wide_offsets_have_one_slot_per_pointer_and_fit_the_pack() {
        let a = Alloc::UNLIMITED;
        let pack = mixed();
        let mut objects = TIP.verify_pack(&a, &pack, hash).unwrap();
        for (object, offset) in objects
            .iter_mut()
            .zip([12, LARGE as usize, LARGE as usize + 11])
        {
            object.offset = offset;
        }
        let encoded = TIP.encode_index(&a, &pack, hash, &objects).unwrap();
        let min = length(Format::Sha1, objects.len());
        assert_eq!(encoded.len(), min + 16);
        let open = |bytes, size| {
            Index::open(
                &a,
                TIP,
                bytes,
                pack.first_chunk().unwrap(),
                size,
                pack.last_chunk::<20>().unwrap(),
                hash,
            )
        };
        let size = LARGE as usize + 100;
        let index = open(encoded.clone(), size).unwrap();
        for object in &objects {
            assert_eq!(index.named(object.id).unwrap(), object.offset);
        }
        let start = min - 40;
        for (at, word) in [(start - 4, LARGE), (start - 4, LARGE + 2), (start - 8, 13)] {
            let mut bad = encoded.clone();
            bad.get_mut(at..at + 4)
                .unwrap()
                .copy_from_slice(&word.to_be_bytes());
            assert!(matches!(open(bad, size), Err(Error::Index)));
        }
        for value in [12, size as u64, u64::MAX] {
            let mut bad = encoded.clone();
            bad.get_mut(start..start + 8)
                .unwrap()
                .copy_from_slice(&value.to_be_bytes());
            assert!(matches!(open(bad, size), Err(Error::Index)));
        }
        assert!(matches!(open(encoded, 1024), Err(Error::Index)));
    }

    #[test]
    fn validate_names_within_and_across_fanout_buckets() {
        let mut table = [3; 256];
        *table.first_mut().unwrap() = 2;
        let valid = [[0, 1], [0, 2], [1, 0]];
        assert_eq!(check_names(&valid, table), Ok(()));
        for bad in [
            [[0, 2], [0, 2], [1, 0]],
            [[0, 2], [0, 1], [1, 0]],
            [[0, 1], [1, 0], [1, 1]],
        ] {
            assert_eq!(check_names(&bad, table), Err(Error::Index));
        }
        assert_eq!(check_names(&valid, [2; 256]), Err(Error::Index));
        *table.first_mut().unwrap() = 0;
        assert_eq!(
            check_names(&[[0, 1], [1, 0], [1, 1]], table),
            Err(Error::Index)
        );
        *table.first_mut().unwrap() = 2;
        assert!(matches!(
            positions(&Alloc::new(0), 0..MAX_SNAPSHOT + 1),
            Err(Error::Index)
        ));
        assert!(matches!(
            positions(&Alloc::new(1), [12, usize::MAX].into_iter()),
            Err(Error::Index)
        ));
        for n in [0, 1, 2, 4, u32::MAX] {
            *table.last_mut().unwrap() = n;
            assert_eq!(check_names(&valid, table), Err(Error::Index));
        }
        let a = Alloc::new(1);
        assert!(matches!(
            positions(&a, [12, 13, 12].into_iter()),
            Err(Error::Index)
        ));
    }

    #[test]
    fn path_bounds_and_component_rules() {
        assert!(RepoPath::new(&[b'a'; 4096]).is_ok());
        let path = [b"a/".repeat(63).as_slice(), b"b"].concat();
        assert!(RepoPath::new(&path).is_ok());
        assert!(matches!(
            RepoPath::new(&[path.as_slice(), b"/c"].concat()),
            Err(Error::Limit)
        ));
        for bad in [b"dir/zero\0byte".as_slice(), b"dir/.GiT/index"] {
            assert!(matches!(RepoPath::new(bad), Err(Error::NotFile)));
        }
    }

    #[test]
    fn batch_reuses_only_verified_trees_at_the_same_path_depth() {
        use core::cell::Cell;

        let a = Alloc::UNLIMITED;
        let mut data = Vec::new();
        let commit = format!(
            "tree {}\nauthor T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
            Id::Sha1([2; 20])
        );
        whole(&mut data, 1, commit.as_bytes());
        let mut root = b"40000 a\0".to_vec();
        root.extend([3; 20]);
        root.extend(b"40000 b\0");
        root.extend([4; 20]);
        whole(&mut data, 2, &root);
        for n in [5, 6] {
            whole(&mut data, 2, &[b"100644 f\0".as_slice(), &[n; 20]].concat());
            whole(&mut data, 3, &[n]);
        }
        let full = pack(6, &data);
        let trees = Cell::new(0);
        let blobs = Cell::new(0);
        let digest = |_: Format, bytes: &[u8]| {
            let id = if bytes.starts_with(b"commit ") {
                1
            } else if bytes.starts_with(b"tree ") {
                trees.set(trees.get() + 1);
                *bytes.last().unwrap() - 2
            } else if bytes.starts_with(b"blob ") {
                blobs.set(blobs.get() + 1);
                *bytes.last().unwrap()
            } else {
                9
            };
            Id::Sha1([id; 20])
        };
        let index_bytes = TIP.index_pack(&a, &full, digest).unwrap();
        let open = || {
            Index::open(
                &a,
                TIP,
                index_bytes.clone(),
                full.first_chunk().unwrap(),
                full.len(),
                full.last_chunk::<20>().unwrap(),
                digest,
            )
            .unwrap()
        };
        let read = |offset: usize, dst: &mut [u8]| {
            dst.copy_from_slice(full.get(offset..offset + dst.len()).unwrap());
            Ok(())
        };
        for id in ["02".repeat(20), "01".repeat(32)] {
            let f = if id.len() == 40 {
                Format::Sha1
            } else {
                Format::Sha256
            };
            let other = Tip::from_ref(f, &id, TIP.reference()).unwrap();
            assert!(matches!(
                other.v2_reader(&a, open(), &read, digest),
                Err(Error::Index)
            ));
        }
        let mut bad = open();
        for i in [bad.offsets.len(), usize::MAX] {
            assert!(matches!(bad.record(i), Err(Error::Index)));
        }
        let Rows::V2(bytes) = &mut bad.rows else {
            panic!()
        };
        *bytes.get_mut(HEADER + bad.offsets.len() * 20).unwrap() ^= 1;
        assert!(matches!(
            TIP.v2_reader(&a, bad, &read, digest),
            Err(Error::Checksum)
        ));
        let mut pinned = TIP.v2_reader(&a, open(), &read, digest).unwrap();
        let mut out = Vec::new();
        pinned.list_tree(None, &mut out).unwrap();
        assert_eq!(
            out,
            format!(
                "040000 tree {}\ta\x00040000 tree {}\tb\0",
                Id::Sha1([3; 20]),
                Id::Sha1([4; 20])
            )
            .as_bytes()
        );
        let len = out.len();
        let saved = out.clone();
        assert_eq!(
            pinned.list_with_limit(None, &mut out, len - 1),
            Err(Error::Limit)
        );
        assert_eq!(out, saved);
        out.clear();
        pinned.list_with_limit(None, &mut out, len).unwrap();
        assert_eq!(out, saved);
        out.clear();
        pinned
            .list_tree(Some(RepoPath::new(b"a").unwrap()), &mut out)
            .unwrap();
        assert_eq!(
            out,
            format!("100644 blob {}\tf\0", Id::Sha1([5; 20])).as_bytes()
        );
        let saved = out.clone();
        assert!(pinned.contains(Id::Sha1([5; 20])).unwrap());
        assert!(!pinned.contains(Id::Sha1([9; 20])).unwrap());
        assert_eq!(
            pinned.list_tree(Some(RepoPath::new(b"a/f").unwrap()), &mut out),
            Err(Error::NotDirectory)
        );
        assert_eq!(out, saved);
        assert_eq!(
            pinned.read_path(RepoPath::new(b"a/f").unwrap()).unwrap().1,
            [5]
        );
        assert!(matches!(
            TIP.v2_reader(&a, open(), &|_, _| Err(Error::Read), digest),
            Err(Error::Read)
        ));
        let count = trees.get();
        pinned.visit_tree(None, |_| Ok(())).unwrap();
        assert_eq!(trees.get(), count);
        assert_eq!(
            pinned.visit_tree(None, |_| Err(Error::Limit)),
            Err(Error::Limit)
        );
        assert!(pinned.trees.first().unwrap().is_none());
        let mut bad_tree = root.clone();
        bad_tree.push(0);
        pinned.retain_tree(0, pinned.root, bad_tree);
        assert_eq!(
            pinned.list_tree(None, &mut out),
            Err(Error::Malformed(Kind::Tree))
        );
        assert_eq!(out, saved);
        pinned.retain_tree(0, pinned.root, Vec::new());
        pinned.list_tree(None, &mut out).unwrap();
        assert_eq!(out, saved);
        let deny = Alloc::new(0);
        pinned.retain_tree(0, pinned.root, root.clone());
        pinned.admission = &deny;
        let mut short = Vec::with_capacity(60);
        assert_eq!(pinned.list_tree(None, &mut short), Err(Error::Allocation));
        assert!(short.is_empty());
        let mut reader = TIP.reader(&a, &full, None, digest).unwrap();
        trees.set(0);
        blobs.set(0);
        for (path, n) in [("a/f", 5), ("a/f", 5), ("b/f", 6), ("b/f", 6)] {
            let path = RepoPath::new(path.as_bytes()).unwrap();
            assert_eq!(reader.read_path(path).unwrap().1, [n]);
        }
        assert_eq!(trees.get(), 3);
        assert_eq!(blobs.get(), 4);
        let path = RepoPath::new(b"a/f").unwrap();
        assert_eq!(reader.read_path(path).unwrap().1, [5]);
        assert_eq!(trees.get(), 4);

        let no_alloc = Alloc::new(0);
        reader.admission = &no_alloc;
        let missing = RepoPath::new(b"a/missing").unwrap();
        assert_eq!(reader.read_path(missing), Err(Error::NotFile));

        // Both trees are warm. Stop before the second scan.
        reader.work.remaining = root.len() as u64;
        let path = RepoPath::new(b"a/f").unwrap();
        assert_eq!(
            reader.read_path(path),
            Err(Error::Exceeds(Bound::Reconstructed))
        );
        assert_eq!(reader.work.remaining, 0);
        assert_eq!(blobs.get(), 5);

        let id = reader.root;
        assert_eq!(reader.trees.len(), 8);
        reader.retain_tree(7, id, Vec::with_capacity(256 << 10));
        reader.retain_tree(8, id, Vec::new());
        assert!(reader.trees.last().unwrap().is_some());
        reader.retain_tree(7, id, Vec::with_capacity((256 << 10) + 1));
        assert!(reader.trees.last().unwrap().is_none());
    }

    #[test]
    fn repeated_delta_lookups_share_all_work_limits() {
        let a = Alloc::UNLIMITED;
        let data = mixed();
        let rows = TIP.verify_pack(&a, &data, hash).unwrap();
        let bytes = TIP.encode_index(&a, &data, hash, &rows).unwrap();
        let mut index = Index::open(
            &a,
            TIP,
            bytes,
            data.first_chunk().unwrap(),
            data.len(),
            data.last_chunk::<20>().unwrap(),
            hash,
        )
        .unwrap();
        let lookup = |work: &mut Work| {
            index.lookup_in(
                &a,
                Id::Sha1([2; 20]),
                |offset, dst| {
                    dst.copy_from_slice(data.get(offset..offset + dst.len()).unwrap());
                    Ok(())
                },
                &hash,
                work,
            )
        };
        let mut sample = Work::new();
        assert_eq!(lookup(&mut sample).unwrap().1, b"ab");
        for i in 0..4 {
            let mut work = Work::new();
            let bound = match i {
                0 => {
                    work.packed = MAX_PACK - sample.packed;
                    Bound::Pack
                }
                1 => {
                    work.inflation.bytes = 7;
                    Bound::Inflated
                }
                2 => {
                    work.inflation.blocks = 2;
                    Bound::Blocks
                }
                _ => {
                    work.remaining = 5;
                    Bound::Reconstructed
                }
            };
            assert_eq!(lookup(&mut work).unwrap().1, b"ab");
            assert_eq!(lookup(&mut work), Err(Error::Exceeds(bound)));
        }
        // An inconsistent name table must not redirect a lookup or a
        // REF_DELTA dependency to a different, correctly hashed object.
        let other = index.named(Id::Sha1([3; 20])).unwrap();
        let Rows::V2(bytes) = &mut index.rows else {
            panic!()
        };
        let first = HEADER + index.offsets.len() * 24;
        bytes
            .get_mut(first..first + 4)
            .unwrap()
            .copy_from_slice(&(other as u32).to_be_bytes());
        for n in [1, 2] {
            assert_eq!(
                index.lookup(
                    &a,
                    Id::Sha1([n; 20]),
                    |at, dst| {
                        dst.copy_from_slice(data.get(at..at + dst.len()).unwrap());
                        Ok(())
                    },
                    hash
                ),
                Err(Error::Index)
            );
        }
    }
}
