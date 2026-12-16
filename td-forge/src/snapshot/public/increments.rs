//! Bind recent pack boundaries to the selected public snapshot. Entries
//! are newest first. No request needs the private database or pack files.
use super::*;

pub(crate) const MAX_SUFFIX: usize = 8 << 20;
use crate::repository::MAX_INCREMENTS as MAX;
const ENTRY: usize = 32 + 4 + 4 + 32;
pub(super) const LIMIT: usize = 67 + MAX * ENTRY + 32;

fn checksum(raw: &[u8], trailer: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(raw);
    h.update(trailer);
    h.finalize()
}

pub(super) fn encode<'a>(
    buf: &'a mut [u8; LIMIT],
    name: char,
    id: Id,
    pack: &[u8],
    objects: &[pack::Object],
    parts: &[(Id, usize, u32)],
) -> io::Result<&'a [u8]> {
    if parts.len() > MAX {
        return Err(invalid());
    }
    let mut end = pack
        .len()
        .checked_sub(id.as_bytes().len())
        .ok_or_else(invalid)?;
    let trailer = pack.get(end..).ok_or_else(invalid)?;
    let mut w = &mut buf[..];
    writeln!(w, "{name} {id}")?;
    for &(base, start, count) in parts {
        let part = pack.get(start..end).ok_or_else(invalid)?;
        if start <= 12
            || part.is_empty()
            || count == 0
            || pack.len() - start > MAX_SUFFIX
            || base.as_bytes().len() != id.as_bytes().len()
        {
            return Err(invalid());
        }
        check_boundary(objects, base, start, end, count)?;
        w.write_all(base.as_bytes())?;
        w.write_all(&u32::try_from(start).map_err(|_| invalid())?.to_be_bytes())?;
        w.write_all(&count.to_be_bytes())?;
        w.write_all(&Sha256::digest(part))?;
        end = start;
    }
    let used = LIMIT - w.len();
    let digest = checksum(buf.get(..used).ok_or_else(invalid)?, trailer);
    buf.get_mut(used..used + 32)
        .ok_or_else(invalid)?
        .copy_from_slice(&digest);
    buf.get(..used + 32).ok_or_else(invalid)
}

fn check_boundary(
    objects: &[pack::Object],
    base: Id,
    start: usize,
    end: usize,
    count: u32,
) -> io::Result<()> {
    let mut found = false;
    let mut first = false;
    let mut n = 0usize;
    for o in objects {
        found |= o.id == base && o.kind == pack::Kind::Commit && o.offset < start;
        first |= o.offset == start;
        n += usize::from((start..end).contains(&o.offset));
    }
    if !found || !first || n != count as usize {
        return Err(invalid());
    }
    Ok(())
}

#[derive(Copy, Clone, Default)]
struct Part {
    start: usize,
    count: u32,
    digest: [u8; 32],
}

pub(super) struct Boundaries {
    ids: [Id; MAX],
    parts: [Part; MAX],
    n: usize,
}

fn take<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    let (v, rest) = input.split_first_chunk().ok_or_else(invalid)?;
    *input = rest;
    Ok(*v)
}

impl Boundaries {
    pub(super) fn decode(data: &Snapshot<'_>, raw: &[u8]) -> io::Result<Self> {
        let width = data.tip.format().width();
        let (prefix, digest) = raw.split_last_chunk::<32>().ok_or_else(invalid)?;
        if checksum(prefix, data.trailer.get(..width).ok_or_else(invalid)?) != *digest {
            return Err(invalid());
        }
        let mut rest = prefix.get(3 + data.tip.id().len()..).ok_or_else(invalid)?;
        let mut table = Self {
            ids: [Id::Sha256([0; 32]); MAX],
            parts: [Part::default(); MAX],
            n: 0,
        };
        let mut end = data.size.checked_sub(width).ok_or_else(invalid)?;
        while !rest.is_empty() {
            let id = match data.tip.format() {
                td_git::Format::Sha1 => Id::Sha1(take(&mut rest)?),
                td_git::Format::Sha256 => Id::Sha256(take(&mut rest)?),
            };
            let start = u32::from_be_bytes(take(&mut rest)?) as usize;
            let count = u32::from_be_bytes(take(&mut rest)?);
            let digest = take(&mut rest)?;
            if start <= 12 || start >= end || data.size - start > MAX_SUFFIX || count == 0 {
                return Err(invalid());
            }
            *table.ids.get_mut(table.n).ok_or_else(invalid)? = id;
            *table.parts.get_mut(table.n).ok_or_else(invalid)? = Part {
                start,
                count,
                digest,
            };
            table.n += 1;
            end = start;
        }
        Ok(table)
    }

    pub(super) fn verify(
        &self,
        bytes: &[u8],
        width: usize,
        objects: &[pack::Object],
    ) -> Result<(), Failure> {
        let mut end = bytes.len().checked_sub(width).ok_or_else(invalid)?;
        for (&base, part) in self.bases().iter().zip(&self.parts) {
            check_boundary(objects, base, part.start, end, part.count)?;
            if Sha256::digest(bytes.get(part.start..end).ok_or_else(invalid)?) != part.digest {
                return Err(pack::Error::Checksum.into());
            }
            end = part.start;
        }
        Ok(())
    }

    pub(super) fn bases(&self) -> &[Id] {
        self.ids.get(..self.n).unwrap_or_default()
    }

    pub(super) fn pack(
        &self,
        admission: &impl Reservations,
        data: &Snapshot<'_>,
        index: usize,
    ) -> Result<Vec<u8>, Failure> {
        let parts = self
            .parts
            .get(..self.n)
            .and_then(|p| p.get(..=index))
            .ok_or_else(invalid)?;
        let start = parts.last().ok_or_else(invalid)?.start;
        let end = data
            .size
            .checked_sub(data.tip.format().width())
            .ok_or_else(invalid)?;
        let n = end.checked_sub(start).ok_or_else(invalid)?;
        let mut bytes = filled_vec(admission, 12 + n + data.tip.format().width(), 0)
            .map_err(pack::Error::from)?;
        let (header, rest) = bytes.split_at_mut_checked(12).ok_or_else(invalid)?;
        let (body, trailer) = rest.split_at_mut_checked(n).ok_or_else(invalid)?;
        data.pack.read_exact_at(body, start as u64)?;
        let mut count = 0u32;
        let mut limit = n;
        for part in parts {
            let at = part.start.checked_sub(start).ok_or_else(invalid)?;
            let payload = body.get(at..limit).ok_or_else(invalid)?;
            if Sha256::digest(payload) != part.digest {
                return Err(pack::Error::Checksum.into());
            }
            count = count.checked_add(part.count).ok_or_else(invalid)?;
            limit = at;
        }
        let mut w = header;
        w.write_all(b"PACK\0\0\0\x02")?;
        w.write_all(&count.to_be_bytes())?;
        let len = trailer.len();
        let (covered, trailer) = bytes.split_at_mut_checked(12 + n).ok_or_else(invalid)?;
        let id = hash(data.tip.format(), covered);
        if id.as_bytes().len() != len {
            return Err(invalid().into());
        }
        trailer.copy_from_slice(id.as_bytes());
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn selector_limits_and_revalidation() {
        let tmp = td_fs::TempDir::new("selector").unwrap();
        for format in [td_git::Format::Sha1, td_git::Format::Sha256] {
            let width = format.width();
            let id = |b| {
                if width == 20 {
                    Id::Sha1([b; 20])
                } else {
                    Id::Sha256([b; 32])
                }
            };
            let objects: Vec<_> = (0..=MAX + 1)
                .map(|i| pack::Object {
                    id: id(i as u8 + 1),
                    offset: 12 + i,
                    size: 1,
                    depth: 0,
                    crc: 0,
                    kind: pack::Kind::Commit,
                })
                .collect();
            let mut parts: Vec<_> = (0..=MAX)
                .rev()
                .map(|i| (id(i as u8 + 1), 13 + i, 1))
                .collect();
            let tip = id(MAX as u8 + 2);
            let text = tip.to_string();
            let mut buf = [0; LIMIT];
            let bytes = vec![0; 14 + MAX + width];
            assert!(encode(&mut buf, 'a', tip, &bytes, &objects, &parts).is_err());
            parts.pop();
            let raw = encode(&mut buf, 'a', tip, &bytes, &objects, &parts).unwrap();
            let data = Snapshot {
                pack: File::open(tmp.path()).unwrap(),
                size: bytes.len(),
                header: &[],
                tip: Tip::from_ref(format, &text, "refs/heads/main").unwrap(),
                trailer: [0; 32],
            };
            let table = Boundaries::decode(&data, raw).unwrap();
            assert_eq!(table.bases().len(), MAX);
            assert!(table.verify(&bytes, width, &objects).is_ok());
            assert!(matches!(
                table.pack(&td_alloc::Alloc::new(0), &data, 0),
                Err(Failure::Pack(pack::Error::Allocation))
            ));
            for field in [0, width + 3, width + 7, width + 8] {
                let mut changed = raw.to_vec();
                let (prefix, digest) = changed.split_last_chunk_mut::<32>().unwrap();
                *prefix.get_mut(3 + text.len() + field).unwrap() ^= 1;
                *digest = checksum(prefix, data.trailer.get(..width).unwrap());
                if let Ok(table) = Boundaries::decode(&data, &changed) {
                    assert!(table.verify(&bytes, width, &objects).is_err());
                }
            }
            let large = vec![0; MAX_SUFFIX + 14];
            assert!(encode(
                &mut buf,
                'a',
                tip,
                &large,
                &objects,
                &[(id(2), 14, MAX as u32)]
            )
            .is_ok());
            assert!(encode(&mut buf, 'a', tip, &large, &objects, &[]).is_ok());
            assert!(encode(
                &mut buf,
                'a',
                tip,
                &large,
                &objects,
                &[(id(1), 13, MAX as u32 + 1)]
            )
            .is_err());
        }
    }
}
