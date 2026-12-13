//! Derived state for extending a previously verified immutable branch.
use super::*;

const MAGIC: &[u8; 8] = b"tdgit\0\0\x01";
const HEADER: usize = MAGIC.len() + 32 + 3 * 4 + 8;
const CHECKSUM: usize = 32;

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
}

/// Optional trusted verifier output and the independently checked
/// SHA-256 of the complete pack supplied by the loader.
pub struct CachedIndex {
    pub digest: [u8; 32],
    pub bytes: Vec<u8>,
}

impl SnapshotIndex {
    pub const MAX_SIZE: usize = HEADER + 32 + MAX_ENTRIES * 37 + CHECKSUM;

    pub(super) fn find(&self, id: Id) -> Option<&Record> {
        let i = self.records.binary_search_by_key(&id, |r| r.id).ok()?;
        self.records.get(i)
    }

    pub(super) fn include(
        &mut self,
        admission: &impl Reservations,
        objects: Vec<Object>,
    ) -> Result<(), Error> {
        td_alloc::reserve_vec_exact(admission, &mut self.records, objects.len())?;
        for Object {
            id, kind, offset, ..
        } in objects
        {
            push_in(admission, &mut self.records, Record { id, kind, offset })?;
        }
        self.records.sort_unstable_by_key(|r| r.id);
        Ok(())
    }

    /// Bind the verified closure to the SHA-256 of the complete pack.
    pub fn encode(
        &self,
        admission: &impl Reservations,
        digest: &[u8; 32],
        sha256: impl Fn(&[u8]) -> [u8; 32],
    ) -> Result<Vec<u8>, Error> {
        let width = self.tip.as_bytes().len();
        let size = HEADER + width + self.records.len() * (width + 5) + CHECKSUM;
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
        let checksum = sha256(&out);
        extend_from_slice_in(admission, &mut out, &checksum)?;
        Ok(out)
    }

    pub(super) fn decode(
        admission: &impl Reservations,
        tip: Id,
        section: Section<'_>,
        digest: &[u8; 32],
        data: &[u8],
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Self, Error> {
        let format = match tip {
            Id::Sha1(_) => Format::Sha1,
            Id::Sha256(_) => Format::Sha256,
        };
        let size = HEADER + format.width() + section.count * (format.width() + 5);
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
        let mut records = with_capacity_in::<Record>(admission, section.count)?;
        for _ in 0..section.count {
            let id = Id::read(format, &mut input)?;
            let kind = match byte(&mut input)? {
                1 => Kind::Commit,
                2 => Kind::Tree,
                3 => Kind::Blob,
                4 => Kind::Tag,
                _ => return Err(Error::Index),
            };
            let offset = u32::from_be_bytes(bytes(&mut input)?) as usize;
            if !(12..12 + section.data.len()).contains(&offset)
                || records.last().is_some_and(|r| r.id >= id)
            {
                return Err(Error::Index);
            }
            push_in(admission, &mut records, Record { id, kind, offset })?;
        }
        let index = Self {
            tip,
            records,
            limits: Limits {
                inflation,
                links,
                remaining,
            },
        };
        if index.find(tip).map(|r| r.kind) != Some(Kind::Commit) {
            return Err(Error::Index);
        }
        Ok(index)
    }

    // Add just the transitive old bases to the ordinary delta resolver.
    // Mark by physical offset so shared ancestors are decoded once.
    pub(super) fn add_bases(
        &self,
        admission: &impl Reservations,
        format: Format,
        section: Section<'_>,
        entries: &mut Vec<Entry>,
    ) -> Result<(), Error> {
        let mut offsets = Vec::new();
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
            if offsets.is_empty() {
                td_alloc::reserve_vec_exact(admission, &mut offsets, self.records.len())?;
                for r in &self.records {
                    push_in(admission, &mut offsets, (r.offset, false))?;
                }
                offsets.sort_unstable();
            }
            let mut offset = record.offset;
            loop {
                let j = offsets
                    .binary_search_by_key(&offset, |r| r.0)
                    .map_err(|_| Error::Index)?;
                let (_, seen) = offsets.get_mut(j).ok_or(Error::Index)?;
                if *seen {
                    break;
                }
                *seen = true;
                let mut input = section.data.get(offset - 12..).ok_or(Error::Index)?;
                let (base, data) = entry(admission, format, &mut input, offset, &mut remaining)?;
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
