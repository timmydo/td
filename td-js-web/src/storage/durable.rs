//! The browser selects the store. Only Storage can select an origin.
use super::*;

pub trait Databases {
    /// Copy the origin's image into empty scratch. Absence leaves it empty.
    fn read(&self, origin: &str, out: &mut BudgetVec<u8>) -> Result<(), Termination>;
    /// Atomically replace one origin, removing it for the empty image.
    fn write(&self, origin: &str, image: &[u8]) -> bool;
    /// The origin was refused for more than one origin may keep.
    fn full(&self, _origin: &str) {}
}

const MAGIC: &[u8] = b"IDB1";
/// The databases of one origin: each is sought by name among them all.
const ENTRIES: usize = 4096;
const BAD: Termination = Termination::Fault(Fault::Corrupt);
/// The most bytes of one origin's image. A commit writes it whole, and a
/// page's script holds a database whole besides, so it is bounded by what
/// one step may take (DESIGN.md, "IndexedDB").
pub const DATABASE_BYTES: usize = 8 << 20;
const GENERATIONS: u64 = 1 << 53;

fn take<'a>(raw: &mut &'a [u8], n: usize) -> Result<&'a [u8], Termination> {
    let (data, rest) = raw.split_at_checked(n).ok_or(BAD)?;
    *raw = rest;
    Ok(data)
}

fn text(raw: &mut &[u8], b: &Budget, host: &mut dyn Host) -> Result<BudgetVec<u16>, Termination> {
    let len = u32::from_le_bytes(take(raw, 4)?.try_into().map_err(|_| BAD)?) as usize;
    let bytes = take(raw, len.checked_mul(2).ok_or(BAD)?)?;
    let mut out = td_alloc::BudgetVec::with_capacity(b, len)?;
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        out.try_push(u16::from_le_bytes(*pair))?;
    }
    Ok(out)
}

pub(super) fn restore(
    b: &Budget,
    origin: &str,
    host: &mut dyn PageHost,
) -> Result<(Area, u64), Termination> {
    let mut area = Area::new(b)?;
    let Some(store) = host.databases() else {
        return Ok((area, 0));
    };
    let mut bytes = BudgetVec::new(b)?;
    store.read(origin, &mut bytes)?;
    if bytes.is_empty() {
        return Ok((area, 0));
    }
    let mut raw = bytes.as_slice();
    if raw.len() > DATABASE_BYTES || take(&mut raw, MAGIC.len())? != MAGIC {
        return Err(BAD);
    }
    let generation = u64::from_le_bytes(take(&mut raw, 8)?.try_into().map_err(|_| BAD)?);
    if generation >= GENERATIONS || raw.is_empty() {
        return Err(BAD);
    }
    while !raw.is_empty() {
        check(host)?;
        if area.entries.len() >= ENTRIES {
            return Err(BAD);
        }
        let key = text(&mut raw, b, host)?;
        if area
            .entries
            .iter()
            .any(|e| e.key.as_slice() == key.as_slice())
        {
            return Err(BAD);
        }
        let value = text(&mut raw, b, host)?;
        area.units += key.len() + value.len();
        area.entries.try_push(Entry { key, value })?;
    }
    Ok((area, generation))
}

#[derive(Clone, Copy)]
pub(super) struct Commit<'a> {
    pub origin: &'a str,
    pub generation: u64,
}
impl Commit<'_> {
    pub(super) fn save(
        self,
        host: &mut dyn PageHost,
        area: &Area,
        skip: Option<usize>,
        append: Option<(&[u16], &[u16])>,
    ) -> Result<bool, Termination> {
        let rows = || {
            area.entries
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != skip)
                .map(|(_, e)| (e.key.as_slice(), e.value.as_slice()))
                .chain(append)
        };
        let mut len = MAGIC.len() + 8;
        for (i, (key, value)) in rows().enumerate() {
            len += 8 + 2 * (key.len() + value.len());
            if i >= ENTRIES || len > DATABASE_BYTES {
                if let Some(databases) = host.databases() {
                    databases.full(self.origin);
                }
                return Ok(false);
            }
        }
        if host.databases().is_none() {
            return Ok(true);
        }
        if len == MAGIC.len() + 8 {
            check(host)?;
            return Ok(host.databases().ok_or(BAD)?.write(self.origin, &[]));
        }
        let mut out = td_alloc::BudgetVec::with_capacity(area.entries.budget(), len)?;
        out.try_extend_from_slice(MAGIC)?;
        out.try_extend_from_slice(&self.generation.to_le_bytes())?;
        for (key, value) in rows() {
            for text in [key, value] {
                out.try_extend_from_slice(&(text.len() as u32).to_le_bytes())?;
                for (i, unit) in text.iter().enumerate() {
                    if i % 1024 == 0 {
                        check(host)?;
                    }
                    out.try_extend_from_slice(&unit.to_le_bytes())?;
                }
            }
        }
        check(host)?;
        Ok(host.databases().ok_or(BAD)?.write(self.origin, &out))
    }
}
