//! Git pack index v2, with 31-bit offsets (all admitted packs fit).
use super::*;

const MAGIC: &[u8; 8] = b"\xfftOc\0\0\0\x02";
const HEADER: usize = MAGIC.len() + 256 * 4;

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
    pub fn index_length(self, prefix: &[u8; 12], pack_len: usize) -> Result<usize, Error> {
        Ok(length(self.format, self.entry_count(prefix, pack_len)?))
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
        let mut out = with_capacity_in(admission, length(self.format, objects.len()))?;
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
        for object in objects {
            extend_from_slice_in(admission, &mut out, &(object.offset as u32).to_be_bytes())?;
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
    crc: u32,
}

/// An index bound to one immutable pack. Resolve IDs in name order and
/// OFS bases and compressed extents in physical order.
pub struct Index {
    format: Format,
    end: usize,
    records: Vec<Record>,
    offsets: Vec<(usize, usize)>,
}

impl Index {
    /// Check the index against a pack's header, length and trailer.
    /// Each lookup separately verifies the entries it actually reads.
    pub fn open(
        admission: &impl Reservations,
        tip: Tip<'_>,
        mut index: &[u8],
        prefix: &[u8; 12],
        pack_len: usize,
        trailer: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Self, Error> {
        let format = tip.format;
        let width = format.width();
        let count = tip.entry_count(prefix, pack_len)?;
        if trailer.len() != width {
            return Err(Error::Framing);
        }
        if index.len() != length(format, count) {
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
        let mut ids = take(&mut index, count * width)?;
        let mut crcs = take(&mut index, count * 4)?;
        let mut records = with_capacity_in::<Record>(admission, count)?;
        let mut offsets = with_capacity_in(admission, count)?;
        let end = pack_len - width;
        for i in 0..count {
            let id = Id::read(format, &mut ids)?;
            let crc = u32::from_be_bytes(bytes(&mut crcs)?);
            let offset = u32::from_be_bytes(bytes(&mut index)?) as usize;
            if !(12..end).contains(&offset) || records.last().is_some_and(|prev| prev.id >= id) {
                return Err(Error::Index);
            }
            push_in(admission, &mut records, Record { id, offset, crc })?;
            push_in(admission, &mut offsets, (offset, i))?;
        }
        offsets.sort_unstable();
        if offsets.first().map(|r| r.0) != Some(12)
            || offsets
                .windows(2)
                .any(|pair| matches!(pair, [a,b] if a.0 == b.0))
            || table != fanout(records.iter().map(|r| r.id))?
        {
            return Err(Error::Index);
        }
        let index = Self {
            format,
            end,
            records,
            offsets,
        };
        index
            .named(Id::from_hex(format, tip.id).ok_or(Error::Tip)?)
            .map_err(|_| Error::Tip)?;
        Ok(index)
    }

    fn named(&self, id: Id) -> Result<usize, Error> {
        let i = self
            .records
            .binary_search_by_key(&id, |r| r.id)
            .map_err(|_| Error::Missing)?;
        Ok(self.records.get(i).ok_or(Error::Index)?.offset)
    }

    /// Read only the named entry and its chain. The callback fills the
    /// supplied buffer from an absolute byte offset in the pinned pack.
    pub fn lookup(
        &self,
        admission: &impl Reservations,
        id: Id,
        mut read: impl FnMut(usize, &mut [u8]) -> Result<(), Error>,
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(Kind, Vec<u8>), Error> {
        let mut offset = self.named(id)?;
        let mut deltas = Vec::new();
        let mut scratch = Vec::new();
        let mut remaining = Inflation::new();
        let mut packed = MAX_PACK;
        let (kind, mut body, mut expected) = loop {
            let pos = self
                .offsets
                .binary_search_by_key(&offset, |r| r.0)
                .map_err(|_| Error::Delta)?;
            let (_, i) = *self.offsets.get(pos).ok_or(Error::Index)?;
            let record = self.records.get(i).ok_or(Error::Index)?;
            let end = self.offsets.get(pos + 1).map_or(self.end, |next| next.0);
            let len = end.checked_sub(offset).ok_or(Error::Index)?;
            packed = packed.checked_sub(len).ok_or(Error::Limit)?;
            td_alloc::resize_in(admission, &mut scratch, len, 0)?;
            read(offset, &mut scratch)?;
            if crc32::crc32(&scratch) != record.crc {
                return Err(Error::Checksum);
            }
            let mut input = scratch.as_slice();
            let (base, data) = entry(admission, self.format, &mut input, offset, &mut remaining)?;
            if !input.is_empty() {
                return Err(Error::Checksum);
            }
            offset = match base {
                Base::Whole(kind) => break (kind, data, record.id),
                Base::Offset(at) => at,
                Base::Reference(base) => self.named(base).map_err(|_| Error::Delta)?,
            };
            if deltas.len() == usize::from(MAX_DEPTH) {
                return Err(Error::Limit);
            }
            push_in(admission, &mut deltas, (record.id, data))?;
        };
        let mut available = MAX_CHAIN_BYTES;
        loop {
            if identify(admission, &mut scratch, self.format, &hash, kind, &body)? != expected {
                return Err(Error::Checksum);
            }
            let Some((target, program)) = deltas.pop() else {
                return Ok((kind, body));
            };
            expected = target;
            body = apply(admission, &program, &body, available)?;
            available -= body.len();
        }
    }
}
