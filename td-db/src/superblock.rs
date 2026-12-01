//! The superblock and its four copies in two alternating pairs
//! (DESIGN.md §3).

use crate::bytes::{array, put, put_u32, put_u64, u32_at, u64_at};
use crate::checksum::H128;
use crate::error::Error;
use crate::io::Storage;
use crate::layout::{Pointer, BLOCK64, SECTOR};

pub const MAGIC: &[u8; 8] = b"TDDBSUP1";
pub const FORMAT: u32 = 1;
/// Bytes of a superblock copy that carry data; the rest of its block is
/// zero and never read.
pub const LEN: usize = SECTOR;

pub const FLAG_BARRIER: u64 = 1;
pub const FLAG_FOLLOWER: u64 = 2;
pub(crate) const KNOWN_FLAGS: u64 = FLAG_BARRIER | FLAG_FOLLOWER;

/// One checkpoint's root of trust.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    pub sequence: u64,
    /// H128 of bytes 32..4096 of the superblock of `sequence - 1`.
    pub parent: H128,
    pub block_count: u64,
    pub log_first: u64,
    pub log_blocks: u64,
    pub commit_seq: u64,
    pub log_lsn: u64,
    pub log_chain: H128,
    pub now_ms: i64,
    pub directory_root: Pointer,
    pub free_set_root: Pointer,
    pub blocks_used: u64,
    pub flags: u64,
}

/// The copy slots: pair A at blocks 0 and 2, pair B at 1 and 3.
pub fn pair_slots(sequence: u64) -> [u32; 2] {
    if sequence.is_multiple_of(2) {
        [0, 2]
    } else {
        [1, 3]
    }
}

impl Superblock {
    /// Encode as copy `copy` (0..4).
    pub fn encode(&self, copy: u32, out: &mut [u8; LEN]) {
        out.fill(0);
        // Every field lies inside LEN bytes.
        let _ = put(out, 16, MAGIC);
        let _ = put_u32(out, 24, FORMAT);
        let _ = put_u32(out, 28, copy);
        let _ = put(out, 32, &self.store_id);
        let _ = put(out, 48, &self.store_epoch);
        let _ = put_u64(out, 64, self.sequence);
        let _ = put(out, 72, &self.parent.0);
        let _ = put_u64(out, 88, self.block_count);
        let _ = put_u64(out, 96, self.log_first);
        let _ = put_u64(out, 104, self.log_blocks);
        let _ = put_u64(out, 112, self.commit_seq);
        let _ = put_u64(out, 120, self.log_lsn);
        let _ = put(out, 128, &self.log_chain.0);
        let _ = put(out, 144, &self.now_ms.to_le_bytes());
        let _ = self.directory_root.encode(out, 152);
        let _ = self.free_set_root.encode(out, 176);
        let _ = put_u64(out, 200, self.blocks_used);
        let _ = put_u64(out, 208, self.flags);
        // 216..256 are reserved: written zero, ignored on read. The
        // catalog's head is the schema's one record (DESIGN.md §15).
        let checksum = H128::of(out.get(16..).unwrap_or_default());
        let _ = put(out, 0, &checksum.0);
    }

    /// Decode copy `copy`; `None` if it is not a valid copy for that
    /// slot. A known magic with an unknown format is `Err`.
    pub fn decode(buf: &[u8; LEN], copy: u32) -> Result<Option<Self>, Error> {
        if array::<8>(buf, 16).as_ref() != Some(MAGIC) {
            return Ok(None);
        }
        if H128(array(buf, 0).unwrap_or_default()) != H128::of(buf.get(16..).unwrap_or_default()) {
            return Ok(None);
        }
        if u32_at(buf, 24) != Some(FORMAT) {
            return Err(Error::Format("superblock format"));
        }
        if u32_at(buf, 28) != Some(copy)
            || buf.get(256..).is_some_and(|t| t.iter().any(|&b| b != 0))
        {
            return Ok(None);
        }
        let field = |at| u64_at(buf, at).unwrap_or_default();
        let sb = Self {
            store_id: array(buf, 32).unwrap_or_default(),
            store_epoch: array(buf, 48).unwrap_or_default(),
            sequence: field(64),
            parent: H128(array(buf, 72).unwrap_or_default()),
            block_count: field(88),
            log_first: field(96),
            log_blocks: field(104),
            commit_seq: field(112),
            log_lsn: field(120),
            log_chain: H128(array(buf, 128).unwrap_or_default()),
            now_ms: i64::from_le_bytes(array(buf, 144).unwrap_or_default()),
            directory_root: Pointer::decode(buf, 152).unwrap_or_default(),
            free_set_root: Pointer::decode(buf, 176).unwrap_or_default(),
            blocks_used: field(200),
            flags: field(208),
        };
        if sb.flags & !KNOWN_FLAGS != 0 {
            return Err(Error::Format("superblock flags"));
        }
        Ok(Some(sb))
    }

    /// The value the next superblock's `parent` must carry.
    pub fn body_hash(&self) -> H128 {
        let mut buf = [0u8; LEN];
        self.encode(0, &mut buf);
        H128::of(buf.get(32..).unwrap_or_default())
    }
}

/// Write both copies of `sb`'s pair, then sync once. On return the
/// checkpoint is durable.
pub fn write_pair(storage: &dyn Storage, sb: &Superblock) -> Result<(), Error> {
    let mut buf = [0u8; LEN];
    for copy in pair_slots(sb.sequence) {
        sb.encode(copy, &mut buf);
        storage.write_at(&buf, u64::from(copy) * BLOCK64)?;
    }
    storage.sync()?;
    Ok(())
}

/// The superblock open selected, and what it found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    pub superblock: Superblock,
    /// The newest copy's twin was missing or older and was rewritten.
    pub repaired: bool,
}

/// Read all four copies and choose the newest valid one; if its twin is
/// not an identical valid copy, rewrite that twin alone and sync before
/// returning. The copy that is already right is never written, so a
/// crash during the repair leaves it.
///
/// A newest checkpoint present in only one copy is complete: its pages
/// were synced before either copy was written (DESIGN.md §6).
pub fn select(storage: &dyn Storage) -> Result<Selected, Error> {
    choose(storage, true)
}

/// [`select`] writing nothing: `repaired` says that the newest copy's
/// twin would be rewritten, which an open does (DESIGN.md §17's
/// offline verify).
pub fn select_read_only(storage: &dyn Storage) -> Result<Selected, Error> {
    choose(storage, false)
}

fn choose(storage: &dyn Storage, repair: bool) -> Result<Selected, Error> {
    let mut copies: [Option<Superblock>; 4] = [None; 4];
    let mut buf = [0u8; LEN];
    let mut marked = false;
    for (slot, out) in (0u32..).zip(copies.iter_mut()) {
        // An unreadable copy is a missing copy; another may serve.
        if storage.read_at(&mut buf, u64::from(slot) * BLOCK64).is_ok() {
            marked |= array::<8>(&buf, 16).as_ref() == Some(MAGIC);
            *out = Superblock::decode(&buf, slot)?;
        }
    }
    let mut newest: Option<Superblock> = None;
    for sb in copies.iter().flatten() {
        if let Some(n) = newest {
            if sb.store_id != n.store_id {
                return Err(Error::corrupt("superblock store id", 0));
            }
            if sb.sequence == n.sequence && sb != &n {
                return Err(Error::corrupt("superblock twins disagree", 0));
            }
        }
        if newest.is_none_or(|n| sb.sequence > n.sequence) {
            newest = Some(*sb);
        }
    }
    let sb = match newest {
        Some(sb) => sb,
        None if marked => return Err(Error::corrupt("every superblock copy", 0)),
        None => return Err(Error::Format("no valid superblock")),
    };
    // The newest pair's slot parity must match its sequence.
    let slots = pair_slots(sb.sequence);
    let twins = slots.map(|s| copies.get(s as usize).copied().flatten());
    if twins.iter().all(|t| *t != Some(sb)) {
        return Err(Error::corrupt("superblock in the wrong pair", 0));
    }
    let mut repaired = false;
    for (slot, twin) in slots.into_iter().zip(twins) {
        if twin != Some(sb) {
            if repair {
                sb.encode(slot, &mut buf);
                storage.write_at(&buf, u64::from(slot) * BLOCK64)?;
            }
            repaired = true;
        }
    }
    if repaired && repair {
        storage.sync()?;
    }
    Ok(Selected {
        superblock: sb,
        repaired,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::sim::{Fate, SimStorage};

    fn sample(sequence: u64) -> Superblock {
        Superblock {
            store_id: [1; 16],
            store_epoch: [2; 16],
            sequence,
            parent: H128::of(b"p"),
            block_count: 8192,
            log_first: 4,
            log_blocks: 2048,
            commit_seq: 10 + sequence,
            log_lsn: 4096 * sequence,
            log_chain: H128::of(b"c"),
            now_ms: -5,
            directory_root: Pointer {
                address: 9000,
                checksum: H128::of(b"d"),
            },
            free_set_root: Pointer {
                address: 9001,
                checksum: H128::of(b"f"),
            },
            blocks_used: 77,
            flags: FLAG_BARRIER,
        }
    }

    #[test]
    fn round_trip_and_slot_binding() {
        let sb = sample(4);
        let mut buf = [0u8; LEN];
        sb.encode(2, &mut buf);
        assert_eq!(Superblock::decode(&buf, 2).unwrap(), Some(sb));
        assert_eq!(Superblock::decode(&buf, 0).unwrap(), None);
        for i in 0..LEN {
            let mut bad = buf;
            bad[i] ^= 1;
            assert!(
                matches!(Superblock::decode(&bad, 2), Ok(None) | Err(_)),
                "byte {i}"
            );
        }
    }

    /// Bytes 216..256, where a schema version and digest once were,
    /// are written zero and ignored on read: the catalog's head is the
    /// schema's one record (DESIGN.md §3, §15).
    #[test]
    fn the_reserved_bytes_are_zero_and_ignored() {
        let sb = sample(4);
        let mut buf = [0u8; LEN];
        sb.encode(2, &mut buf);
        assert!(buf[216..256].iter().all(|&b| b == 0));
        buf[216..256].fill(0xAB);
        let checksum = H128::of(&buf[16..]);
        buf[..16].copy_from_slice(&checksum.0);
        assert_eq!(Superblock::decode(&buf, 2).unwrap(), Some(sb));
    }

    #[test]
    fn unknown_format_and_flags_refuse() {
        let mut sb = sample(1);
        let mut buf = [0u8; LEN];
        sb.flags = 4;
        sb.encode(1, &mut buf);
        assert!(Superblock::decode(&buf, 1).is_err());
        sb.flags = 0;
        sb.encode(1, &mut buf);
        buf[24] = 2;
        let checksum = H128::of(&buf[16..]);
        buf[..16].copy_from_slice(&checksum.0);
        assert_eq!(
            Superblock::decode(&buf, 1),
            Err(Error::Format("superblock format"))
        );
    }

    fn store() -> SimStorage {
        SimStorage::new(4 * BLOCK64, 4 * BLOCK64, 1).unwrap()
    }

    #[test]
    fn newest_pair_wins_and_damaged_twin_is_repaired() {
        let s = store();
        write_pair(&s, &sample(6)).unwrap();
        write_pair(&s, &sample(7)).unwrap();
        assert_eq!(select(&s).unwrap().superblock.sequence, 7);
        // Damage copy B1 (slot 3): B0 still serves, and B1 is rewritten.
        s.rot(3 * BLOCK64 + 40, 1).unwrap();
        let got = select(&s).unwrap();
        assert_eq!((got.superblock.sequence, got.repaired), (7, true));
        assert!(!select(&s).unwrap().repaired);
        // Both copies of pair B gone: the older pair serves.
        s.rot(BLOCK64 + 40, 1).unwrap();
        s.rot(3 * BLOCK64 + 40, 1).unwrap();
        assert_eq!(select(&s).unwrap().superblock.sequence, 6);
    }

    #[test]
    fn a_torn_pair_write_falls_back_or_completes() {
        // Every crash during the write of sequence 9 leaves 8 or 9.
        for keep in 0u32..16 {
            let s = store();
            write_pair(&s, &sample(8)).unwrap();
            s.power_off_after(2).unwrap();
            let _ = write_pair(&s, &sample(9));
            let mut i = 0;
            s.crash_with(|_| {
                i += 1;
                if keep & (1 << (i % 4)) != 0 {
                    Fate::Keep
                } else {
                    Fate::Garbage
                }
            })
            .unwrap();
            let seq = select(&s).unwrap().superblock.sequence;
            assert!(seq == 8 || seq == 9);
        }
    }

    #[test]
    fn a_crash_during_repair_never_goes_back() {
        for cut in 0..4 {
            for fate in [Fate::Keep, Fate::Drop, Fate::Garbage] {
                let s = store();
                write_pair(&s, &sample(6)).unwrap();
                write_pair(&s, &sample(7)).unwrap();
                s.rot(3 * BLOCK64 + 40, 1).unwrap();
                s.power_off_after(cut).unwrap();
                let _ = select(&s);
                s.crash_with(|_| fate).unwrap();
                assert_eq!(select(&s).unwrap().superblock.sequence, 7, "{cut} {fate:?}");
            }
        }
    }

    #[test]
    fn seeded_mutations_never_panic() {
        let mut rng = crate::sim::Rng::new(4);
        let mut buf = [0u8; LEN];
        sample(3).encode(1, &mut buf);
        for _ in 0..2000 {
            let mut bad = buf;
            for _ in 0..1 + rng.below(8) {
                let at = rng.below(LEN as u64) as usize;
                bad[at] = rng.next_u64() as u8;
            }
            let _ = Superblock::decode(&bad, 1);
        }
    }

    #[test]
    fn damaged_copies_are_corrupt_not_absent() {
        let s = store();
        write_pair(&s, &sample(2)).unwrap();
        s.rot(40, 1).unwrap();
        s.rot(2 * BLOCK64 + 40, 1).unwrap();
        assert!(matches!(select(&s), Err(Error::Corrupt(_))));
    }

    #[test]
    fn disagreement_and_absence_refuse() {
        let s = store();
        assert_eq!(select(&s), Err(Error::Format("no valid superblock")));
        write_pair(&s, &sample(2)).unwrap();
        let mut other = sample(3);
        other.store_id = [9; 16];
        write_pair(&s, &other).unwrap();
        assert!(matches!(select(&s), Err(Error::Corrupt(_))));
    }
}
