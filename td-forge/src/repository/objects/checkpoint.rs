//! The checkpoint retains all entries in order. Preserve verified prefix
//! lengths and counts so a thin fetch can start inside the new root.
use super::*;

const CUTS: usize = MAX_INCREMENTS + 1;
const LIMIT: usize = CUTS * (32 + 8) + 32;

#[derive(Default, Clone, Copy)]
pub(super) struct Cut {
    pub offset: u32,
    pub count: u32,
}

pub(super) struct Table {
    bases: [Id; MAX_INCREMENTS + CUTS],
    used: usize,
    cuts: [Cut; CUTS],
    segment_count: u32,
    preceding: usize,
}

fn binding(digest: &[u8; 32], tip: Id, records: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"td-forge checkpoint 2\0");
    hash.update(digest);
    hash.update(tip.as_bytes());
    hash.update(records);
    hash.finalize()
}

pub(super) fn count(header: &[u8]) -> io::Result<u32> {
    Ok(u32::from_be_bytes(
        header
            .get(8..12)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?,
    ))
}

pub(super) fn entries(file: &File) -> io::Result<u32> {
    let mut bytes = [0; 4];
    file.read_exact_at(&mut bytes, 8)?;
    Ok(u32::from_be_bytes(bytes))
}

impl Cut {
    fn include(&mut self, file: &io::Take<File>) -> io::Result<()> {
        self.count = self
            .count
            .checked_add(entries(file.get_ref())?)
            .ok_or_else(invalid)?;
        self.offset = self
            .offset
            .checked_add(u32::try_from(file.limit()).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        Ok(())
    }
}

impl Objects {
    pub(super) fn save_cuts(
        &self,
        base: &Head,
        snapshot: &Snapshot,
        (tip, pack): &(Id, Pack),
    ) -> io::Result<()> {
        let mut buf = [0; LIMIT];
        let mut out = &mut buf[..];
        let roots = snapshot.root.packs().len();
        if base.bases.len() != MAX_INCREMENTS || snapshot.bodies.0.len() != MAX_INCREMENTS + roots {
            return Err(invalid());
        }
        let keep = snapshot.root.keep();
        let mut files = snapshot.bodies.0.iter().rev().skip(keep);
        let mut cut = Cut {
            offset: 12,
            count: 0,
        };
        for file in files.by_ref().take(roots - keep) {
            cut.include(file)?;
        }
        for &id in base.bases.iter().chain([&base.id]) {
            out.write_all(id.as_bytes())?;
            out.write_all(&cut.offset.to_be_bytes())?;
            out.write_all(&cut.count.to_be_bytes())?;
            if let Some(file) = files.next() {
                cut.include(file)?;
            }
        }
        let n = LIMIT - out.len();
        let checksum = binding(&pack.digest, *tip, buf.get(..n).ok_or_else(invalid)?);
        buf.get_mut(n..n + 32)
            .ok_or_else(invalid)?
            .copy_from_slice(&checksum);
        self.save_index(
            Slot::Cuts(&pack.digest),
            buf.get(..n + 32).ok_or_else(invalid)?,
        )
    }

    pub(super) fn read_cuts(&self, head: &Head, snapshot: &Snapshot) -> io::Result<Table> {
        let (mut file, _) = self.open_cache(Slot::Cuts(&head.digest))?;
        let mut buf = [0; LIMIT];
        let width = snapshot.width;
        let bytes = buf.get_mut(..CUTS * (width + 8)).ok_or_else(invalid)?;
        file.read_exact(bytes)?;
        let mut checksum = [0; 32];
        file.read_exact(&mut checksum)?;
        crate::require_eof(file)?;
        let tip = head.bases.first().copied().unwrap_or(head.id);
        if checksum != binding(&head.digest, tip, bytes) {
            return Err(invalid());
        }
        let roots = snapshot.root.packs().len();
        if roots < 2 {
            return Err(invalid());
        }
        let segment = snapshot
            .bodies
            .0
            .get(head.parts.len())
            .ok_or_else(invalid)?;
        let segment_count = entries(segment.get_ref())?;
        let preceding = snapshot
            .bodies
            .0
            .iter()
            .rev()
            .take(roots - 1)
            .map(|file| file.limit() as usize)
            .sum();
        let mut table = Table {
            bases: [tip; MAX_INCREMENTS + CUTS],
            used: head.bases.len() + CUTS,
            cuts: [Cut::default(); CUTS],
            segment_count,
            preceding,
        };
        let (current, history) = table
            .bases
            .split_at_mut_checked(head.bases.len())
            .ok_or_else(invalid)?;
        current.copy_from_slice(&head.bases);
        let mut input = &bytes[..];
        let mut last: Option<Cut> = None;
        for (id, cut) in history.iter_mut().zip(&mut table.cuts) {
            let raw = input.get(..width).ok_or_else(invalid)?;
            *id = match tip {
                Id::Sha1(_) => Id::Sha1(raw.try_into().map_err(|_| invalid())?),
                Id::Sha256(_) => Id::Sha256(raw.try_into().map_err(|_| invalid())?),
            };
            input = input.get(width..).ok_or_else(invalid)?;
            let mut word = [0; 4];
            input.read_exact(&mut word)?;
            cut.offset = u32::from_be_bytes(word);
            input.read_exact(&mut word)?;
            cut.count = u32::from_be_bytes(word);
            if cut.offset < 12
                || u64::from(cut.offset) >= segment.limit() + 12
                || (cut.offset == 12) != (cut.count == 0)
                || cut.count >= segment_count
                || last.is_some_and(|old| cut.offset <= old.offset || cut.count <= old.count)
            {
                return Err(invalid());
            }
            last = Some(*cut);
        }
        Ok(table)
    }
}

impl Table {
    pub(super) fn bases(&self) -> &[Id] {
        self.bases.get(..self.used).unwrap_or_default()
    }

    pub(super) fn cut(&self, i: usize) -> Option<Cut> {
        self.cuts.get(i).copied()
    }

    pub(super) fn publish(
        &self,
        admission: &impl Reservations,
        size: usize,
        parts: &mut Vec<(Id, usize, u32)>,
    ) -> Result<(), Failure> {
        let mut count = self.segment_count;
        for (&id, cut) in self.bases().iter().rev().zip(self.cuts.iter().rev()) {
            let start = self
                .preceding
                .checked_add(cut.offset as usize)
                .ok_or_else(invalid)?;
            if parts.len() == MAX_INCREMENTS
                || size.checked_sub(start).ok_or_else(invalid)?
                    > crate::snapshot::public::MAX_SUFFIX
            {
                break;
            }
            td_alloc::push_in(
                admission,
                parts,
                (id, start, count.checked_sub(cut.count).ok_or_else(invalid)?),
            )
            .map_err(pack::Error::from)?;
            count = cut.count;
        }
        Ok(())
    }
}
