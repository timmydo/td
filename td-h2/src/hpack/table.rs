//! HPACK's indexing tables (RFC 7541, "Indexing Tables"): the static
//! table and a dynamic table held in `CAP` octets the owner provides.

use crate::TooSmall;

/// RFC 7541's static table; index 1 is its first entry.
pub const STATIC: &[(&[u8], &[u8])] = &[
    (b":authority", b""),
    (b":method", b"GET"),
    (b":method", b"POST"),
    (b":path", b"/"),
    (b":path", b"/index.html"),
    (b":scheme", b"http"),
    (b":scheme", b"https"),
    (b":status", b"200"),
    (b":status", b"204"),
    (b":status", b"206"),
    (b":status", b"304"),
    (b":status", b"400"),
    (b":status", b"404"),
    (b":status", b"500"),
    (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"),
    (b"accept-language", b""),
    (b"accept-ranges", b""),
    (b"accept", b""),
    (b"access-control-allow-origin", b""),
    (b"age", b""),
    (b"allow", b""),
    (b"authorization", b""),
    (b"cache-control", b""),
    (b"content-disposition", b""),
    (b"content-encoding", b""),
    (b"content-language", b""),
    (b"content-length", b""),
    (b"content-location", b""),
    (b"content-range", b""),
    (b"content-type", b""),
    (b"cookie", b""),
    (b"date", b""),
    (b"etag", b""),
    (b"expect", b""),
    (b"expires", b""),
    (b"from", b""),
    (b"host", b""),
    (b"if-match", b""),
    (b"if-modified-since", b""),
    (b"if-none-match", b""),
    (b"if-range", b""),
    (b"if-unmodified-since", b""),
    (b"last-modified", b""),
    (b"link", b""),
    (b"location", b""),
    (b"max-forwards", b""),
    (b"proxy-authenticate", b""),
    (b"proxy-authorization", b""),
    (b"range", b""),
    (b"referer", b""),
    (b"refresh", b""),
    (b"retry-after", b""),
    (b"server", b""),
    (b"set-cookie", b""),
    (b"strict-transport-security", b""),
    (b"transfer-encoding", b""),
    (b"user-agent", b""),
    (b"vary", b""),
    (b"via", b""),
    (b"www-authenticate", b""),
];

/// The static table's length: dynamic indices start after it.
pub const STATIC_LEN: usize = 61;

/// The octets an entry counts for (RFC 7541, "Entry Size").
pub const ENTRY_OVERHEAD: usize = 32;

/// What one stored entry costs in the backing store beyond its name and
/// value: their two lengths, two octets each.
const RECORD_HEAD: usize = 4;

/// A dynamic table whose maximum size never exceeds `CAP` (nor 65,535,
/// since each length is stored in two octets). Entries are records
/// `[name length][value length][name][value]`, oldest first; every entry
/// counts 32 octets of overhead and stores four, so the records always fit
/// `CAP`. Eviction moves the remaining records down: at most `CAP` octets
/// for one insertion.
#[derive(Clone, Debug)]
pub struct DynamicTable<const CAP: usize> {
    store: [u8; CAP],
    /// Octets of `store` in use.
    used: usize,
    /// Entries held.
    count: usize,
    /// The table's size as RFC 7541 counts it.
    size: usize,
    /// The current maximum size, at most `CAP`.
    max_size: usize,
}

impl<const CAP: usize> Default for DynamicTable<CAP> {
    fn default() -> Self {
        Self::new(CAP)
    }
}

impl<const CAP: usize> DynamicTable<CAP> {
    /// The largest maximum size this table can take.
    pub const LIMIT: usize = if CAP < 65_535 { CAP } else { 65_535 };

    /// An empty table whose maximum size is `max_size`, cut to `LIMIT`.
    #[must_use]
    pub fn new(max_size: usize) -> Self {
        DynamicTable {
            store: [0; CAP],
            used: 0,
            count: 0,
            size: 0,
            max_size: max_size.min(Self::LIMIT),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The table's size as RFC 7541 counts it.
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    #[must_use]
    pub fn max_size(&self) -> usize {
        self.max_size
    }

    /// Change the maximum size, evicting until the table fits. A size
    /// over `LIMIT` is refused and changes nothing.
    pub fn set_max_size(&mut self, max_size: usize) -> Result<(), TooSmall> {
        if max_size > Self::LIMIT {
            return Err(TooSmall);
        }
        self.max_size = max_size;
        while self.size > self.max_size {
            if !self.evict() {
                break;
            }
        }
        Ok(())
    }

    /// The record at `position` from the oldest: its offset, name length
    /// and value length.
    fn record(&self, position: usize) -> Option<(usize, usize, usize)> {
        let mut offset = 0usize;
        for _ in 0..position {
            let (_, name, value) = self.record_at(offset)?;
            offset = offset
                .checked_add(RECORD_HEAD)?
                .checked_add(name)?
                .checked_add(value)?;
        }
        self.record_at(offset)
    }

    fn record_at(&self, offset: usize) -> Option<(usize, usize, usize)> {
        if offset >= self.used {
            return None;
        }
        let head = self.store.get(offset..)?.first_chunk::<RECORD_HEAD>()?;
        let [n0, n1, v0, v1] = *head;
        Some((
            offset,
            usize::from(u16::from_le_bytes([n0, n1])),
            usize::from(u16::from_le_bytes([v0, v1])),
        ))
    }

    fn fields(&self, offset: usize, name: usize, value: usize) -> Option<(&[u8], &[u8])> {
        let start = offset.checked_add(RECORD_HEAD)?;
        let middle = start.checked_add(name)?;
        let end = middle.checked_add(value)?;
        Some((self.store.get(start..middle)?, self.store.get(middle..end)?))
    }

    /// The entry at dynamic `index`, 1 being the newest.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<(&[u8], &[u8])> {
        let position = self.count.checked_sub(index)?;
        if index == 0 {
            return None;
        }
        let (offset, name, value) = self.record(position)?;
        self.fields(offset, name, value)
    }

    /// Each entry newest first, with its dynamic index.
    pub fn entries(&self) -> impl Iterator<Item = (usize, &[u8], &[u8])> + '_ {
        let mut offset = 0usize;
        let mut position = 0usize;
        core::iter::from_fn(move || {
            let (at, name, value) = self.record_at(offset)?;
            let (n, v) = self.fields(at, name, value)?;
            offset = at
                .checked_add(RECORD_HEAD)?
                .checked_add(name)?
                .checked_add(value)?;
            position += 1;
            Some((self.count.checked_sub(position)?.checked_add(1)?, n, v))
        })
    }

    /// Drop the oldest entry, if any.
    fn evict(&mut self) -> bool {
        let Some((_, name, value)) = self.record_at(0) else {
            return false;
        };
        let stored = RECORD_HEAD.saturating_add(name).saturating_add(value);
        if stored > self.used {
            return false;
        }
        self.store.copy_within(stored..self.used, 0);
        self.used -= stored;
        self.count -= 1;
        self.size = self
            .size
            .saturating_sub(ENTRY_OVERHEAD.saturating_add(name).saturating_add(value));
        true
    }

    /// Add an entry as the newest, evicting the oldest until it fits
    /// (RFC 7541, "Entry Eviction When Adding New Entries"). An entry
    /// larger than the maximum size empties the table and is not added.
    /// `name` and `value` must not borrow from this table.
    pub fn add(&mut self, name: &[u8], value: &[u8]) {
        let needed = ENTRY_OVERHEAD
            .saturating_add(name.len())
            .saturating_add(value.len());
        if needed > self.max_size {
            self.clear();
            return;
        }
        while self.size.saturating_add(needed) > self.max_size {
            if !self.evict() {
                self.clear();
                break;
            }
        }
        // Both lengths are below `max_size`, at most 65,535.
        let (Ok(name_len), Ok(value_len)) = (u16::try_from(name.len()), u16::try_from(value.len()))
        else {
            return;
        };
        let start = self.used;
        let stored = RECORD_HEAD + name.len() + value.len();
        let Some(slot) = start
            .checked_add(stored)
            .and_then(|end| self.store.get_mut(start..end))
        else {
            return;
        };
        let (head, rest) = slot.split_at_mut(RECORD_HEAD.min(slot.len()));
        let [n0, n1] = name_len.to_le_bytes();
        let [v0, v1] = value_len.to_le_bytes();
        head.copy_from_slice(&[n0, n1, v0, v1]);
        let (name_slot, value_slot) = rest.split_at_mut(name.len().min(rest.len()));
        name_slot.copy_from_slice(name);
        value_slot.copy_from_slice(value);
        self.used += stored;
        self.count += 1;
        self.size += needed;
    }

    pub fn clear(&mut self) {
        self.used = 0;
        self.count = 0;
        self.size = 0;
    }
}

/// The entry at `index` of the combined index space: the static table,
/// then the dynamic table newest first.
pub fn lookup<const CAP: usize>(
    dynamic: &DynamicTable<CAP>,
    index: usize,
) -> Option<(&[u8], &[u8])> {
    if index == 0 {
        return None;
    }
    match STATIC.get(index - 1) {
        Some(&(name, value)) => Some((name, value)),
        None => dynamic.get(index - STATIC_LEN),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn the_static_table_is_rfc_7541s() {
        assert_eq!(STATIC.len(), STATIC_LEN);
        assert_eq!(STATIC[0], (&b":authority"[..], &b""[..]));
        assert_eq!(STATIC[1], (&b":method"[..], &b"GET"[..]));
        assert_eq!(STATIC[15], (&b"accept-encoding"[..], &b"gzip, deflate"[..]));
        assert_eq!(STATIC[60], (&b"www-authenticate"[..], &b""[..]));
    }

    #[test]
    fn entries_are_indexed_newest_first_and_evicted_oldest_first() {
        let mut table = DynamicTable::<256>::new(256);
        table.add(b"a", b"1");
        table.add(b"bb", b"22");
        assert_eq!(table.size(), 34 + 36);
        assert_eq!(table.get(1), Some((&b"bb"[..], &b"22"[..])));
        assert_eq!(table.get(2), Some((&b"a"[..], &b"1"[..])));
        assert_eq!(table.get(3), None);
        assert_eq!(table.get(0), None);
        assert_eq!(lookup(&table, 62), Some((&b"bb"[..], &b"22"[..])));
        assert_eq!(lookup(&table, 63), Some((&b"a"[..], &b"1"[..])));
        assert_eq!(lookup(&table, 64), None);
        assert_eq!(lookup(&table, 0), None);
        let listed: Vec<_> = table.entries().map(|(i, n, _)| (i, n.to_vec())).collect();
        assert_eq!(listed, vec![(2, b"a".to_vec()), (1, b"bb".to_vec())]);
        // 70 + 190 > 256: "a" goes, "bb" stays.
        table.add(b"c", &[b'x'; 157]);
        assert_eq!(table.len(), 2);
        assert_eq!(table.get(2), Some((&b"bb"[..], &b"22"[..])));
        assert_eq!(table.size(), 36 + 190);
        // Shrinking evicts until the table fits.
        table.set_max_size(200).unwrap();
        assert_eq!(table.len(), 1);
        assert_eq!(table.size(), 190);
        table.set_max_size(0).unwrap();
        assert!(table.is_empty());
        assert_eq!(table.set_max_size(257), Err(TooSmall));
    }

    #[test]
    fn an_entry_larger_than_the_table_empties_it() {
        let mut table = DynamicTable::<64>::new(64);
        table.add(b"k", b"v");
        assert_eq!(table.len(), 1);
        table.add(b"name", &[0u8; 29]);
        assert!(table.is_empty());
        assert_eq!(table.size(), 0);
        // Exactly the maximum fits.
        table.add(b"name", &[0u8; 28]);
        assert_eq!(table.size(), 64);
    }

    #[test]
    fn a_full_table_of_least_entries_fits_its_store() {
        let mut table = DynamicTable::<4096>::new(4096);
        for _ in 0..1000 {
            table.add(b"", b"");
        }
        assert_eq!(table.len(), 128);
        assert_eq!(table.size(), 4096);
        assert_eq!(table.get(128), Some((&b""[..], &b""[..])));
        let limit = DynamicTable::<70_000>::LIMIT;
        assert_eq!(limit, 65_535);
    }
}
