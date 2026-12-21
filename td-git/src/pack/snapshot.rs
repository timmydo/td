//! Derived state for extending a previously verified immutable branch.
use super::*;

const MAGIC: &[u8; 8] = b"tdgit\0\0\x03";
const HEADER: usize = MAGIC.len() + 32 + 3 * 4 + 8;
const CHECKSUM: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct Record {
    pub(super) id: Id,
    pub(super) kind: Kind,
    pub(super) offset: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub inflation: Inflation,
    pub remaining: u64,
    pub links: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            inflation: Inflation::new(),
            remaining: MAX_RECONSTRUCTED,
            links: 0,
        }
    }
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
    /// Cheap filter before copying a cache. This does not verify the
    /// checksum, object format or contents. Readers still open a view.
    pub fn matches_binding(&self) -> bool {
        self.bytes
            .strip_prefix(MAGIC)
            .is_some_and(|v| v.starts_with(&self.digest))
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
        let size = HEADER + format.width() + count * (format.width() + 9);
        let (mut input, checksum) = data.split_at_checked(size).ok_or(Error::Index)?;
        if checksum.len() != CHECKSUM
            || hash(Format::Sha256, input).as_bytes() != checksum
            || take(&mut input, MAGIC.len())? != MAGIC
            || bytes::<32>(&mut input)? != *digest
            || Id::read(format, &mut input)? != tip
        {
            return Err(Error::Index);
        }
        let inflation = Inflation {
            bytes: u32::from_be_bytes(bytes(&mut input)?) as usize,
            blocks: u32::from_be_bytes(bytes(&mut input)?) as usize,
        };
        let links = u32::from_be_bytes(bytes(&mut input)?) as usize;
        let remaining = u64::from_be_bytes(bytes(&mut input)?);
        if inflation.bytes > MAX_INFLATED
            || inflation.blocks > Inflation::new().blocks
            || links > graph::MAX_LINKS
            || remaining > MAX_RECONSTRUCTED
        {
            return Err(Error::Index);
        }

        let records = take(&mut input, count * (format.width() + 5))?;
        let (order, rest) = input.as_chunks::<4>();
        if order.len() != count || !rest.is_empty() {
            return Err(Error::Index);
        }
        let view = Self {
            format,
            limits: Limits {
                inflation,
                remaining,
                links,
            },
            records,
            order,
            end,
        };
        if view.find(tip).map_err(|_| Error::Index)?.kind != Kind::Commit {
            return Err(Error::Index);
        }
        Ok(view)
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
    pub const MAX_SIZE: usize = HEADER + 32 + MAX_ENTRIES * 41 + CHECKSUM;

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
        for n in [
            self.limits.inflation.bytes,
            self.limits.inflation.blocks,
            self.limits.links,
        ] {
            add(&(n as u32).to_be_bytes())?;
        }
        add(&self.limits.remaining.to_be_bytes())?;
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
    ) -> Result<(), Error> {
        let mut seen = Vec::new();
        let mut scratch = Vec::new();
        let at = |i: &u32| self.records.get(*i as usize).map(|r| r.offset);
        // Any subset must fit the work charged to the original closure.
        let mut remaining = Inflation {
            bytes: MAX_INFLATED - self.limits.inflation.bytes,
            blocks: Inflation::new().blocks - self.limits.inflation.blocks,
        };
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
                let (base, data) = entry(admission, format, &mut input, offset, &mut remaining)?;
                if !input.is_empty() {
                    return Err(Error::Checksum);
                }
                push_in(
                    admission,
                    entries,
                    Entry {
                        offset,
                        base,
                        data,
                        crc: 0,
                    },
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
