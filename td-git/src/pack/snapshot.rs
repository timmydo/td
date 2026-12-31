//! Derived state for extending a previously verified immutable branch.
use super::*;

/// The first bytes of the format this writes, and of the one before it,
/// which is still read until a new index is there (td-forge/DESIGN.md,
/// "Verified snapshot indexes").
const MAGIC: &[u8; 8] = b"tdgit\0\0\x04";
const PREVIOUS: &[u8; 8] = b"tdgit\0\0\x03";
const _: () = assert!(PREVIOUS[7] + 1 == MAGIC[7]);
const HEADER: usize = MAGIC.len() + 32 + 4;
/// The previous format's work totals, which nothing reads: 8 bytes before
/// the count of links and 8 after it.
const TOTALS: usize = 16;
const CHECKSUM: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct Record {
    pub(super) id: Id,
    pub(super) kind: Kind,
    pub(super) offset: usize,
}

/// What a snapshot carries from one advance to the next: the count of
/// its whole graph's links, which a complete verification holds at once.
/// Work (inflation, reconstruction) is charged per operation instead.
#[derive(Clone, Copy, Default)]
pub(super) struct Limits {
    pub links: usize,
}

/// This cache must come from the trusted verifier, never from a sender.
/// Its checksum detects damage, not malicious replacement.
pub struct SnapshotIndex {
    pub(super) tip: Id,
    pub(super) limits: Limits,
    pub(super) records: Vec<Record>,
    pub(super) order: Vec<u32>,
}

/// Trusted verifier output and an independently supplied SHA-256
/// binding to the immutable snapshot (see td-forge/DESIGN.md).
pub struct CachedIndex {
    pub digest: [u8; 32],
    pub bytes: Vec<u8>,
}

impl CachedIndex {
    /// The bytes that tell the format and the snapshot.
    pub const BINDING: usize = MAGIC.len() + 32;

    /// Whether an index that starts with these bytes is `digest`'s in the
    /// previous format.
    pub fn outdated_for(start: &[u8], digest: &[u8; 32]) -> bool {
        start
            .strip_prefix(PREVIOUS)
            .is_some_and(|v| v.starts_with(digest))
    }

    /// Cheap filter before copying a cache. This does not verify the
    /// checksum, object format or contents. Readers still open a view.
    pub fn matches_binding(&self) -> bool {
        self.bytes
            .strip_prefix(MAGIC)
            .or_else(|| self.bytes.strip_prefix(PREVIOUS))
            .is_some_and(|v| v.starts_with(&self.digest))
    }

    /// Whether it is in the previous format: read, and due to be replaced.
    pub fn outdated(&self) -> bool {
        self.bytes.starts_with(PREVIOUS)
    }

    /// The bytes for another branch that takes over this snapshot at
    /// `tip`, in the current format, or None for another snapshot's. The
    /// previous format is changed in place, which takes no memory and two
    /// hashes. Its own checksum must hold, as the new one would hide
    /// damage; the current format goes on as it is for its reader to check.
    pub fn take_over(mut self, tip: Id, hash: impl Fn(Format, &[u8]) -> Id) -> Option<Vec<u8>> {
        if !self.matches_binding() {
            return None;
        }
        if !self.outdated() {
            return Some(self.bytes);
        }
        let (data, checksum) = self.bytes.split_last_chunk::<CHECKSUM>()?;
        let (tip, half) = (tip.as_bytes(), TOTALS / 2);
        let after = data.get(MAGIC.len() + self.digest.len()..)?;
        if !after.starts_with(tip)
            || after.len() < tip.len() + TOTALS + 4
            || hash(Format::Sha256, data).as_bytes() != checksum
        {
            return None;
        }
        // The totals' halves are before and after the count of links.
        let links = MAGIC.len() + self.digest.len() + tip.len();
        self.bytes.drain(links + half + 4..links + TOTALS + 4);
        self.bytes.drain(links..links + half);
        *self.bytes.first_chunk_mut()? = *MAGIC;
        let (data, checksum) = self.bytes.split_last_chunk_mut::<CHECKSUM>()?;
        *checksum = hash(Format::Sha256, data).as_bytes().try_into().ok()?;
        Some(self.bytes)
    }

    /// The index of an earlier state of this snapshot, for a caller who
    /// knows that the earlier pack's entries are the first ones of this
    /// pack, byte for byte. Each state is its tip, header and size.
    /// None if this index is not `now`'s, or `then` ends inside an entry
    /// or holds another number of them, or its tip is no commit among
    /// them.
    ///
    /// The count of links stays this snapshot's: which of them the later
    /// objects brought is not recorded, and the count only bounds the
    /// memory that a complete verification takes, from above.
    pub fn cut_back(
        &self,
        admission: &impl Reservations,
        now: (Id, &[u8; 12], usize),
        then: (Id, &[u8; 12], usize),
        digest: [u8; 32],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Option<Self>, Error> {
        let width = now.0.as_bytes().len();
        let state = |(tip, prefix, size): (Id, &[u8; 12], usize)| {
            let count = u32::from_be_bytes(*prefix.last_chunk()?) as usize;
            let end = size.checked_sub(width)?;
            (tip.as_bytes().len() == width).then_some((tip, count, end))
        };
        let (Some((tip, count, end)), Some((old, kept, cut))) = (state(now), state(then)) else {
            return Ok(None);
        };
        let Ok(view) = View::open(tip, count, end, &self.digest, &self.bytes, &hash) else {
            return Ok(None);
        };
        let Some((order, later)) = view.order.split_at_checked(kept) else {
            return Ok(None);
        };
        let place = |rank: &[u8; 4]| u32::from_be_bytes(*rank) as usize;
        let next = match later.first() {
            Some(rank) => view.record(place(rank))?.offset,
            None => end,
        };
        // No reader takes an index whose tip is not in it.
        let inside = |r: Record| r.kind == Kind::Commit && r.offset < cut;
        if next != cut || !view.find(old).is_ok_and(inside) {
            return Ok(None);
        }
        let size = HEADER + width + kept * (width + 9) + CHECKSUM;
        let mut bytes = with_capacity_in(admission, size)?;
        let mut add = |part: &[u8]| extend_from_slice_in(admission, &mut bytes, part);
        add(MAGIC)?;
        add(&digest)?;
        add(old.as_bytes())?;
        add(&(view.limits.links as u32).to_be_bytes())?;
        // Both orders stay as they are; the ranks close the gaps.
        let mut ranks = td_alloc::filled_vec(admission, count, u32::MAX)?;
        let mut left = 0;
        for (raw, rank) in view.records.chunks_exact(width + 5).zip(&mut ranks) {
            if view.parse(raw)?.offset < cut {
                add(raw)?;
                *rank = left;
                left += 1;
            }
        }
        if left as usize != kept {
            return Ok(None);
        }
        for rank in order {
            let rank = ranks.get(place(rank)).ok_or(Error::Index)?;
            add(&rank.to_be_bytes())?;
        }
        let checksum = hash(Format::Sha256, &bytes);
        extend_from_slice_in(admission, &mut bytes, checksum.as_bytes())?;
        Ok(Some(Self { digest, bytes }))
    }
}

// The trusted cache can be searched in place after checking its
// binding. Each actual lookup still verifies the canonical Git IDs.
pub(super) struct View<'a> {
    pub format: Format,
    pub limits: Limits,
    records: &'a [u8],
    order: &'a [[u8; 4]],
    end: usize,
}

impl<'a> View<'a> {
    pub fn open(
        tip: Id,
        count: usize,
        end: usize,
        digest: &[u8; 32],
        data: &'a [u8],
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Self, Error> {
        let format = match tip {
            Id::Sha1(_) => Format::Sha1,
            Id::Sha256(_) => Format::Sha256,
        };
        let totals = match data.first_chunk() {
            Some(MAGIC) => 0,
            Some(PREVIOUS) => TOTALS,
            _ => return Err(Error::Index),
        };
        let size = HEADER + totals + format.width() + count * (format.width() + 9);
        let (mut input, checksum) = data.split_at_checked(size).ok_or(Error::Index)?;
        if checksum.len() != CHECKSUM
            || hash(Format::Sha256, input).as_bytes() != checksum
            || take(&mut input, MAGIC.len()).is_err()
            || bytes::<32>(&mut input)? != *digest
            || Id::read(format, &mut input)? != tip
        {
            return Err(Error::Index);
        }
        take(&mut input, totals / 2)?;
        let links = u32::from_be_bytes(bytes(&mut input)?) as usize;
        take(&mut input, totals / 2)?;
        let records = take(&mut input, count * (format.width() + 5))?;
        let (order, rest) = input.as_chunks::<4>();
        if order.len() != count || !rest.is_empty() {
            return Err(Error::Index);
        }
        let view = Self {
            format,
            limits: Limits { links },
            records,
            order,
            end,
        };
        if view.find(tip).map_err(|_| Error::Index)?.kind != Kind::Commit {
            return Err(Error::Index);
        }
        Ok(view)
    }

    pub fn graph(&self) -> (usize, usize) {
        (self.order.len(), self.limits.links)
    }

    fn record(&self, i: usize) -> Result<Record, Error> {
        let size = self.format.width() + 5;
        let pos = i.checked_mul(size).ok_or(Error::Index)?;
        let end = pos.checked_add(size).ok_or(Error::Index)?;
        self.parse(self.records.get(pos..end).ok_or(Error::Index)?)
    }

    fn parse(&self, mut input: &[u8]) -> Result<Record, Error> {
        let id = Id::read(self.format, &mut input)?;
        let kind = match byte(&mut input)? {
            1 => Kind::Commit,
            2 => Kind::Tree,
            3 => Kind::Blob,
            4 => Kind::Tag,
            _ => return Err(Error::Index),
        };
        let offset = u32::from_be_bytes(bytes(&mut input)?) as usize;
        if !(12..self.end).contains(&offset) {
            return Err(Error::Index);
        }
        Ok(Record { id, kind, offset })
    }

    pub fn find(&self, id: Id) -> Result<Record, Error> {
        let mut left = 0;
        let mut right = self.order.len();
        while left < right {
            let mid = (left + right) / 2;
            let r = self.record(mid)?;
            match r.id.cmp(&id) {
                core::cmp::Ordering::Less => left = mid + 1,
                core::cmp::Ordering::Greater => right = mid,
                core::cmp::Ordering::Equal => return Ok(r),
            }
        }
        Err(Error::Missing)
    }

    pub fn extent(&self, offset: usize) -> Result<(Record, usize), Error> {
        let by_rank = |rank: &[u8; 4]| self.record(u32::from_be_bytes(*rank) as usize);
        let pos = self
            .order
            .binary_search_by_key(&Some(offset), |rank| by_rank(rank).ok().map(|r| r.offset))
            .map_err(|_| Error::Delta)?;
        let r = by_rank(self.order.get(pos).ok_or(Error::Index)?)?;
        let end = match self.order.get(pos + 1) {
            Some(rank) => by_rank(rank)?.offset,
            None => self.end,
        };
        Ok((r, end))
    }
}

impl SnapshotIndex {
    /// The largest encoding for a snapshot of `count` objects, in either
    /// format that is read.
    pub fn most(count: usize) -> usize {
        count
            .saturating_mul(41)
            .saturating_add(HEADER + TOTALS + 32 + CHECKSUM)
    }

    /// How much the snapshot's complete verification holds beside its
    /// pack, in objects and links.
    pub fn graph(&self) -> (usize, usize) {
        (self.records.len(), self.limits.links)
    }

    pub(super) fn find(&self, id: Id) -> Option<&Record> {
        let i = self.records.binary_search_by_key(&id, |r| r.id).ok()?;
        self.records.get(i)
    }

    pub(super) fn include(
        &mut self,
        admission: &impl Reservations,
        objects: Vec<Object>,
    ) -> Result<(), Error> {
        // Both lists are sorted by ID. Old offsets precede every new
        // offset, so only the new entries need a physical sort.
        let mut records = with_capacity_in(admission, self.records.len() + objects.len())?;
        let mut moved = td_alloc::filled_vec(admission, self.records.len(), 0u32)?;
        let mut added = with_capacity_in(admission, objects.len())?;
        let mut old = self.records.as_slice();
        let mut shifts = moved.as_mut_slice();
        // A binary search in the pack takes at most 19 comparisons.
        // Keep a linear scan when many objects arrive together.
        let sparse = objects.len().saturating_mul(20) < old.len();
        for object in objects {
            let n = if sparse {
                old.partition_point(|r| r.id < object.id)
            } else {
                old.iter().take_while(|r| r.id < object.id).count()
            };
            let (batch, rest) = old.split_at_checked(n).ok_or(Error::Index)?;
            let (shift, later) = shifts.split_at_mut_checked(n).ok_or(Error::Index)?;
            shift.fill(added.len() as u32);
            shifts = later;
            extend_from_slice_in(admission, &mut records, batch)?;
            old = rest;
            let Object {
                id, kind, offset, ..
            } = object;
            push_in(admission, &mut added, (offset as u32, records.len() as u32))?;
            push_in(admission, &mut records, Record { id, kind, offset })?;
        }
        shifts.fill(added.len() as u32);
        extend_from_slice_in(admission, &mut records, old)?;
        td_alloc::reserve_vec_exact(admission, &mut self.order, added.len())?;
        for i in &mut self.order {
            *i += *moved.get(*i as usize).ok_or(Error::Index)?;
        }
        added.sort_unstable();
        for (_, i) in added {
            push_in(admission, &mut self.order, i)?;
        }
        self.records = records;
        Ok(())
    }

    /// Bind the verified closure to its immutable snapshot.
    pub fn encode(
        &self,
        admission: &impl Reservations,
        digest: &[u8; 32],
        sha256: impl Fn(&[u8]) -> [u8; 32],
    ) -> Result<Vec<u8>, Error> {
        let width = self.tip.as_bytes().len();
        let size = HEADER + width + self.records.len() * (width + 9) + CHECKSUM;
        let mut out = with_capacity_in(admission, size)?;
        let mut add = |bytes: &[u8]| extend_from_slice_in(admission, &mut out, bytes);
        add(MAGIC)?;
        add(digest)?;
        add(self.tip.as_bytes())?;
        add(&(self.limits.links as u32).to_be_bytes())?;
        for r in &self.records {
            add(r.id.as_bytes())?;
            add(&[match r.kind {
                Kind::Commit => 1,
                Kind::Tree => 2,
                Kind::Blob => 3,
                Kind::Tag => 4,
            }])?;
            add(&(r.offset as u32).to_be_bytes())?;
        }
        for i in &self.order {
            add(&i.to_be_bytes())?;
        }
        let checksum = sha256(&out);
        extend_from_slice_in(admission, &mut out, &checksum)?;
        Ok(out)
    }

    pub(super) fn decode(
        admission: &impl Reservations,
        tip: Id,
        count: usize,
        end: usize,
        digest: &[u8; 32],
        data: &[u8],
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Self, Error> {
        let view = View::open(tip, count, end, digest, data, hash)?;
        let mut records = with_capacity_in::<Record>(admission, count)?;
        for input in view.records.chunks_exact(view.format.width() + 5) {
            let r = view.parse(input)?;
            if records.last().is_some_and(|prev| prev.id >= r.id) {
                return Err(Error::Index);
            }
            push_in(admission, &mut records, r)?;
        }
        let mut order = with_capacity_in(admission, count)?;
        let mut last = None;
        for pos in view.order {
            let i = u32::from_be_bytes(*pos);
            let offset = records.get(i as usize).ok_or(Error::Index)?.offset;
            if last.map_or(offset != 12, |prev| offset <= prev) {
                return Err(Error::Index);
            }
            last = Some(offset);
            push_in(admission, &mut order, i)?;
        }
        Ok(Self {
            tip,
            order,
            records,
            limits: view.limits,
        })
    }

    // Add just the transitive old bases to the ordinary delta resolver.
    // Mark by physical offset so shared ancestors are decoded once.
    pub(super) fn add_bases(
        &self,
        admission: &impl Reservations,
        format: Format,
        source: Prior<'_>,
        entries: &mut Vec<Entry>,
        remaining: &mut Inflation,
    ) -> Result<(), Error> {
        let mut seen = Vec::new();
        let mut scratch = Vec::new();
        let at = |i: &u32| self.records.get(*i as usize).map(|r| r.offset);
        for i in 0..entries.len() {
            let Base::Reference(id) = entries.get(i).ok_or(Error::Index)?.base else {
                continue;
            };
            let Some(record) = self.find(id) else {
                continue;
            };
            if seen.is_empty() {
                seen = td_alloc::filled_vec(admission, self.order.len(), false)?;
            }
            let mut offset = record.offset;
            loop {
                let j = self
                    .order
                    .binary_search_by_key(&Some(offset), at)
                    .map_err(|_| Error::Index)?;
                let used = seen.get_mut(j).ok_or(Error::Index)?;
                if *used {
                    break;
                }
                *used = true;
                let next = self.order.get(j + 1).and_then(at).unwrap_or(source.end);
                let len = next.checked_sub(offset).ok_or(Error::Index)?;
                td_alloc::resize_in(admission, &mut scratch, len, 0)?;
                (source.read)(offset, &mut scratch)?;
                let mut input = scratch.as_slice();
                let (base, data) = entry(admission, format, &mut input, offset, remaining)?;
                if !input.is_empty() {
                    return Err(Error::Checksum);
                }
                push_in(
                    admission,
                    entries,
                    // Old bases stay resident: they are outside this section.
                    Entry::new(offset, base, data, 0, true),
                )?;
                offset = match base {
                    Base::Whole(_) => break,
                    Base::Offset(at) => at,
                    Base::Reference(id) => self.find(id).ok_or(Error::Index)?.offset,
                };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    // Not SHA-256, but each byte and its place count.
    fn mix(_: Format, data: &[u8]) -> Id {
        let mut out = [0u8; 32];
        for (i, b) in data.iter().enumerate() {
            let at = out.get_mut(i % 32).unwrap();
            *at = at.wrapping_mul(31) ^ b;
        }
        Id::Sha256(out)
    }

    #[test]
    fn an_index_is_taken_over_in_the_current_format() {
        let a = Alloc::UNLIMITED;
        let sum = |data: &[u8]| mix(Format::Sha256, data).as_bytes().try_into().unwrap();
        let start = [PREVIOUS.as_slice(), &[9; 32]].concat();
        assert_eq!(start.len(), CachedIndex::BINDING);
        assert!(CachedIndex::outdated_for(&start, &[9; 32]));
        assert!(!CachedIndex::outdated_for(&start, &[8; 32]));
        let start = [MAGIC.as_slice(), &[9; 32]].concat();
        assert!(!CachedIndex::outdated_for(&start, &[9; 32]));
        for (tip, id) in [
            (Id::Sha1([5; 20]), Id::Sha1([1; 20])),
            (Id::Sha256([5; 32]), Id::Sha256([1; 32])),
        ] {
            let object = Object {
                id,
                kind: Kind::Commit,
                offset: 12,
                size: 0,
                depth: 0,
                crc: 0,
            };
            let index = Tip::collect_index(&a, tip, Limits { links: 0x010203 }, vec![object]);
            let new = index.unwrap().encode(&a, &[9; 32], sum).unwrap();
            let cached = |bytes: &[u8]| CachedIndex {
                digest: [9; 32],
                bytes: bytes.to_vec(),
            };
            let sealed = |data: &[u8]| cached(&[data, &sum(data)].concat());
            let links = 8 + 32 + tip.as_bytes().len();
            let (head, rest) = new.split_last_chunk::<32>().unwrap().0.split_at(links);
            let (count, rest) = rest.split_at(4);
            let mut old = [head, &[3; 8], count, &[4; 8], rest].concat();
            *old.get_mut(7).unwrap() -= 1;

            for sound in [cached(&new), sealed(&old)] {
                assert_eq!(sound.take_over(tip, mix), Some(new.clone()));
            }
            assert_eq!(sealed(&old).take_over(id, mix), None, "another tip");
            let mut other = sealed(&old);
            other.digest = [8; 32];
            assert_eq!(other.take_over(tip, mix), None, "another snapshot");
            let whole = sealed(&old).bytes;
            for at in 0..whole.len() {
                let mut damaged = cached(&whole);
                *damaged.bytes.get_mut(at).unwrap() ^= 0x40;
                assert_eq!(damaged.take_over(tip, mix), None, "byte {at}");
            }
            // Cut anywhere before the end of the totals, and sealed.
            for len in 0..links + 20 {
                let short = sealed(old.get(..len).unwrap());
                assert_eq!(short.take_over(tip, mix), None, "{len} bytes");
            }
        }
    }

    #[test]
    fn an_earlier_index_is_the_start_of_a_later_one() {
        let a = Alloc::UNLIMITED;
        let sum = |data: &[u8]| mix(Format::Sha256, data).as_bytes().try_into().unwrap();
        let object = |n: u8, offset| Object {
            id: Id::Sha1([n; 20]),
            kind: if n == 9 { Kind::Blob } else { Kind::Commit },
            offset,
            size: 0,
            depth: 0,
            crc: 0,
        };
        let header = |count: u8| {
            let mut prefix = *b"PACK\0\0\0\x02\0\0\0\0";
            *prefix.last_mut().unwrap() = count;
            prefix
        };
        let limits = Limits { links: 7 };
        let encoded = |tip, objects, digest| {
            let index = Tip::collect_index(&a, tip, limits, objects).unwrap();
            index.encode(&a, &digest, sum).unwrap()
        };
        // IDs and offsets interleave, so that both orders have gaps.
        let old = || vec![object(3, 30), object(5, 12), object(9, 21)];
        let all = [
            object(1, 60),
            object(3, 30),
            object(5, 12),
            object(6, 40),
            object(9, 21),
        ];
        let (new, tip) = (Id::Sha1([6; 20]), Id::Sha1([3; 20]));
        let later = CachedIndex {
            digest: [8; 32],
            bytes: encoded(new, all.into(), [8; 32]),
        };
        // 20 bytes of trailer follow the entries.
        let now = (new, header(5), 90);
        type State = (Id, [u8; 12], usize);
        let cut = |x: State, y: State| {
            let (now, then) = ((x.0, &x.1, x.2), (y.0, &y.1, y.2));
            later.cut_back(&a, now, then, [9; 32], mix).unwrap()
        };
        let earlier = cut(now, (tip, header(3), 60)).unwrap();
        assert_eq!(earlier.digest, [9; 32]);
        assert!(earlier.bytes == encoded(tip, old(), [9; 32]));
        let same = cut(now, (new, header(5), 90)).unwrap();
        assert!(
            same.bytes.get(40..later.bytes.len() - 32)
                == later.bytes.get(40..later.bytes.len() - 32)
        );
        for (why, now, then) in [
            ("inside an entry", now, (tip, header(3), 61)),
            ("a later entry", now, (tip, header(3), 80)),
            ("fewer entries", now, (tip, header(2), 60)),
            ("more entries", now, (tip, header(6), 90)),
            ("all, but shorter", now, (new, header(5), 89)),
            ("no pack", now, (tip, header(3), 19)),
            ("a later tip", now, (new, header(3), 60)),
            ("no such tip", now, (Id::Sha1([4; 20]), header(3), 60)),
            ("not a commit", now, (Id::Sha1([9; 20]), header(3), 60)),
            ("another format", now, (Id::Sha256([3; 32]), header(3), 60)),
            ("not this tip", (tip, now.1, now.2), (tip, header(3), 60)),
            ("not this count", (new, header(4), 90), (tip, header(3), 60)),
        ] {
            assert!(cut(now, then).is_none(), "{why}");
        }
        for at in 0..later.bytes.len() {
            let mut damaged = CachedIndex {
                digest: later.digest,
                bytes: later.bytes.clone(),
            };
            *damaged.bytes.get_mut(at).unwrap() ^= 1;
            let (now, then) = ((new, &header(5), 90), (tip, &header(3), 60));
            let cut = damaged.cut_back(&a, now, then, [9; 32], mix);
            assert!(cut.unwrap().is_none(), "byte {at}");
        }
    }

    #[test]
    fn dense_and_sparse_updates_preserve_both_index_orders() {
        let a = Alloc::UNLIMITED;
        let tip = Id::Sha1([0; 20]);
        let collect = |objects| Tip::collect_index(&a, tip, Limits::default(), objects).unwrap();
        let encode = |index: SnapshotIndex| index.encode(&a, &[0; 32], |_| [0; 32]).unwrap();
        let object = |n, offset| Object {
            id: Id::Sha1([n; 20]),
            kind: Kind::Blob,
            offset,
            size: 0,
            depth: 0,
            crc: 0,
        };
        let old = || (0..127u8).map(|n| object(n * 2 + 1, 140 - usize::from(n)));
        for step in [1, 43] {
            let extra = || {
                (0..127u8)
                    .step_by(step)
                    .map(|n| object(n * 2, 300 - usize::from(n)))
                    .chain([object(254, 173), object(255, 172)])
            };
            let mut merged = collect(old().collect());
            merged.include(&a, extra().collect()).unwrap();
            let mut all: Vec<_> = old().chain(extra()).collect();
            all.sort_unstable_by_key(|r| r.id);
            assert_eq!(encode(merged), encode(collect(all)));
        }
    }
}
