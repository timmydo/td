//! The superblock and its four copies in two alternating pairs
//! (DESIGN.md §3).

use crate::bytes::{array, put, put_u32, put_u64, u32_at, u64_at};
use crate::checksum::H128;
use crate::error::Error;
use crate::io::Storage;
use crate::layout::{Pointer, BLOCK64, SECTOR};

pub const MAGIC: &[u8; 8] = b"TDDBSUP1";
/// Bumped whenever the store may hold what an earlier build would
/// misread (DESIGN.md §3): 2 lets a receipt list 520 statements, which
/// a build of format 1 reads as corrupt; 3 adds overflow values and the
/// directory's count of their pages, which a build of format 2 reads
/// as corrupt.
pub const FORMAT: u32 = 3;
/// Bytes of a superblock copy that carry data; the rest of its block is
/// zero and never read.
pub const LEN: usize = SECTOR;

pub const FLAG_BARRIER: u64 = 1;
/// The log is archived (DESIGN.md §17): `archived_lsn` bounds the
/// ring's reclaim. Set and cleared only by the offline archive commands.
pub const FLAG_ARCHIVE: u64 = 4;
/// Bit 1 is unused: a copy that sets it is refused like any unknown bit.
pub(crate) const KNOWN_FLAGS: u64 = FLAG_BARRIER | FLAG_ARCHIVE;

/// A place in the log: the LSN after an entry, the last commit sequence
/// before it, and the chain value there (the checksum of the entry
/// that ends there).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogPos {
    pub lsn: u64,
    pub seq: u64,
    pub chain: H128,
}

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
    /// Under [`FLAG_ARCHIVE`], the LSN the archive had copied and
    /// synced to when this checkpoint was taken; else zero, which
    /// [`Superblock::encode`] writes whatever this holds.
    pub archived_lsn: u64,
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
        // Zero without the flag, so no copy is written that would not
        // decode. Every byte from 224 on is zero; the catalog's head is
        // the schema's one record (§15).
        if self.flags & FLAG_ARCHIVE != 0 {
            let _ = put_u64(out, 216, self.archived_lsn);
        }
        let checksum = H128::of(out.get(16..).unwrap_or_default());
        let _ = put(out, 0, &checksum.0);
    }

    /// Decode copy `copy`. `None` is no copy for that slot: no magic, a
    /// checksum that does not verify, or another slot's copy. A copy
    /// that verifies is a writer's, not a torn write, so what this
    /// build would not write refuses it: an unknown format or flag bit
    /// is `Format`; a byte from 224 on not zero, an archived LSN without
    /// the archive flag, or a log or archived LSN out of bounds is
    /// `Corrupt`. The format is judged before the slot, and the slot
    /// before the rest: an unknown format refuses whatever slot it
    /// names, and a copy of this format for another slot is no copy
    /// whatever else it holds.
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
        if u32_at(buf, 28) != Some(copy) {
            return Ok(None);
        }
        if buf.get(224..).is_some_and(|t| t.iter().any(|&b| b != 0)) {
            return Err(Error::corrupt("superblock reserved bytes", 0));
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
            archived_lsn: field(216),
        };
        if sb.flags & !KNOWN_FLAGS != 0 {
            return Err(Error::Format("superblock flags"));
        }
        if !lsn_fits(sb.log_lsn, sb.log_blocks) {
            return Err(Error::corrupt("superblock log LSN", 0));
        }
        let archived_ok = if sb.flags & FLAG_ARCHIVE != 0 {
            archived_fits(sb.archived_lsn, sb.log_lsn, sb.log_blocks)
        } else {
            sb.archived_lsn == 0
        };
        if !archived_ok {
            return Err(Error::corrupt("superblock archived LSN", 0));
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

/// Whether `lsn` can be a checkpoint's log position with a ring of
/// `log_blocks`: at a sector, with a ring's bytes and a sector more
/// still short of 2^64 (DESIGN.md §3). The one bound: every LSN the log
/// reaches from a checkpoint, an entry's end, the probe past the last
/// and the ring's end, is then a `u64`. A superblock that does not hold
/// it does not decode, and no checkpoint writes one.
pub(crate) fn lsn_fits(lsn: u64, log_blocks: u64) -> bool {
    let ring = (log_blocks / 2).saturating_mul(BLOCK64);
    lsn.is_multiple_of(SECTOR as u64)
        && ring
            .checked_add(SECTOR as u64)
            .and_then(|r| lsn.checked_add(r))
            .is_some()
}

/// Whether `archived`, an archived LSN, lies in the log a checkpoint at
/// `log_lsn` with a ring of `log_blocks` keeps: at a sector, not past
/// the checkpoint nor a ring behind it (DESIGN.md §17). A superblock
/// that does not hold this does not decode, so no checkpoint writes one.
pub(crate) fn archived_fits(archived: u64, log_lsn: u64, log_blocks: u64) -> bool {
    let ring = (log_blocks / 2).saturating_mul(BLOCK64);
    archived.is_multiple_of(SECTOR as u64) && archived <= log_lsn && log_lsn - archived <= ring
}

/// The oldest LSN whose log the checkpoint `sb` keeps live in the ring:
/// its `log_lsn`, or under the archive flag the archived LSN, which is
/// never past it (DESIGN.md §5). Ring room is counted from here.
pub(crate) fn kept_from(sb: &Superblock) -> u64 {
    if sb.flags & FLAG_ARCHIVE != 0 {
        sb.log_lsn.min(sb.archived_lsn)
    } else {
        sb.log_lsn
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
    let (superblock, slot) = choose(storage)?;
    let repaired = repair(storage, &superblock, slot)?;
    Ok(Selected {
        superblock,
        repaired,
    })
}

/// [`select`] writing nothing: `repaired` says that the newest copy's
/// twin would be rewritten, which an open does (DESIGN.md §17's
/// offline verify).
pub fn select_read_only(storage: &dyn Storage) -> Result<Selected, Error> {
    let (superblock, slot) = choose(storage)?;
    Ok(Selected {
        superblock,
        repaired: slot.is_some(),
    })
}

pub(crate) fn choose(storage: &dyn Storage) -> Result<(Superblock, Option<u32>), Error> {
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
    let slot = slots
        .into_iter()
        .zip(twins)
        .find_map(|(slot, twin)| (twin != Some(sb)).then_some(slot));
    Ok((sb, slot))
}

pub(crate) fn repair(
    storage: &dyn Storage,
    sb: &Superblock,
    slot: Option<u32>,
) -> Result<bool, Error> {
    let Some(slot) = slot else {
        return Ok(false);
    };
    let mut buf = [0; LEN];
    sb.encode(slot, &mut buf);
    storage.write_at(&buf, u64::from(slot) * BLOCK64)?;
    storage.sync()?;
    Ok(true)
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
            flags: FLAG_BARRIER | FLAG_ARCHIVE,
            archived_lsn: 4096 * sequence.saturating_sub(1),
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

    /// Encode `sb` as copy `copy` with `f` applied to its bytes, the
    /// checksum made again.
    fn bytes_with(sb: &Superblock, copy: u32, f: impl Fn(&mut [u8; LEN])) -> [u8; LEN] {
        let mut buf = [0u8; LEN];
        sb.encode(copy, &mut buf);
        f(&mut buf);
        let checksum = H128::of(&buf[16..]);
        buf[..16].copy_from_slice(&checksum.0);
        buf
    }

    /// Bytes 216..224 hold the archived LSN; every byte from 224 on is
    /// zero. A copy whose checksum verifies with one that is not was
    /// written so, not torn: it is `Corrupt`, and open refuses rather
    /// than fall back to the older pair. The same byte changed without
    /// its checksum is no copy (DESIGN.md §3).
    #[test]
    fn the_archived_lsn_is_its_bytes_and_the_rest_zero() {
        let sb = sample(4);
        let mut buf = [0u8; LEN];
        sb.encode(2, &mut buf);
        assert_eq!(u64_at(&buf, 216), Some(3 * 4096));
        assert!(buf[224..].iter().all(|&b| b == 0));
        let refused = Error::corrupt("superblock reserved bytes", 0);
        for at in [224, 255, 256, 300, LEN - 1] {
            let other = bytes_with(&sb, 2, |b| b[at] = 0xAB);
            assert_eq!(Superblock::decode(&other, 2), Err(refused), "byte {at}");
            let mut torn = buf;
            torn[at] = 0xAB;
            assert_eq!(Superblock::decode(&torn, 2), Ok(None), "byte {at}");
        }
        for at in [224, 300] {
            let s = store();
            write_pair(&s, &sample(3)).unwrap();
            for slot in pair_slots(sb.sequence) {
                let copy = bytes_with(&sb, slot, |b| b[at] = 0xAB);
                s.write_at(&copy, u64::from(slot) * BLOCK64).unwrap();
            }
            assert_eq!(select(&s).err(), Some(refused), "byte {at}");
        }
        // The format is judged before the slot, the slot before the rest.
        let misplaced = bytes_with(&sb, 2, |b| b[224] = 0xAB);
        assert_eq!(Superblock::decode(&misplaced, 0), Ok(None));
        for format in [FORMAT - 1, FORMAT + 1] {
            let foreign = bytes_with(&sb, 2, |b| b[24..28].copy_from_slice(&format.to_le_bytes()));
            assert_eq!(
                Superblock::decode(&foreign, 0),
                Err(Error::Format("superblock format"))
            );
        }
    }

    /// Without FLAG_ARCHIVE the archived LSN is zero: written zero
    /// whatever the caller holds, so every copy a store writes decodes,
    /// and a copy that has it otherwise is refused `Corrupt`.
    #[test]
    fn without_the_archive_flag_the_archived_lsn_is_zero() {
        let sb = Superblock {
            flags: FLAG_BARRIER,
            archived_lsn: 0,
            ..sample(4)
        };
        let mut buf = [0u8; LEN];
        let held = Superblock {
            archived_lsn: 4096,
            ..sb
        };
        held.encode(2, &mut buf);
        assert!(buf[216..].iter().all(|&b| b == 0));
        assert_eq!(Superblock::decode(&buf, 2).unwrap(), Some(sb));
        assert_eq!(held.body_hash(), sb.body_hash());
        for at in [216, 223] {
            let bad = bytes_with(&sb, 2, |b| b[at] = 0x10);
            assert_eq!(
                Superblock::decode(&bad, 2),
                Err(Error::corrupt("superblock archived LSN", 0)),
                "byte {at}"
            );
        }
        let a = bytes_with(&sb, 0, |b| b[216..224].fill(0xAB));
        let s = store();
        s.write_at(&a, 0).unwrap();
        write_pair(&s, &Superblock { sequence: 3, ..sb }).unwrap();
        assert_eq!(
            select(&s),
            Err(Error::corrupt("superblock archived LSN", 0))
        );
    }

    /// Every bit of a copy is read: one flipped, its checksum made
    /// again, is refused or decodes as another superblock, with the
    /// archive flag and without.
    #[test]
    fn no_byte_of_a_copy_is_ignored() {
        for sb in [
            sample(4),
            Superblock {
                flags: FLAG_BARRIER,
                archived_lsn: 0,
                ..sample(4)
            },
        ] {
            for at in 16..LEN {
                for bit in 0..8 {
                    let bad = bytes_with(&sb, 2, |b| b[at] ^= 1 << bit);
                    let r = Superblock::decode(&bad, 2);
                    assert!(r != Ok(Some(sb)), "byte {at} bit {bit}: {r:?}");
                }
            }
        }
    }

    /// With the flag, an archived LSN the checkpoint's log cannot hold
    /// is refused: off a sector, past the checkpoint, or more than a
    /// ring behind it.
    #[test]
    fn an_archived_lsn_outside_the_log_refuses() {
        let sb = sample(4);
        let ring = (sb.log_blocks / 2) * BLOCK64;
        let at = |log_lsn, archived_lsn| Superblock {
            log_lsn,
            archived_lsn,
            ..sb
        };
        let far = sb.log_lsn + ring;
        for g in [
            at(sb.log_lsn, 0),
            at(sb.log_lsn, sb.log_lsn),
            at(far, far - ring),
        ] {
            let mut buf = [0u8; LEN];
            g.encode(1, &mut buf);
            assert_eq!(Superblock::decode(&buf, 1).unwrap(), Some(g));
        }
        for b in [
            at(sb.log_lsn, 100),
            at(sb.log_lsn, sb.log_lsn + 4096),
            at(far, far - ring - 4096),
        ] {
            let mut buf = [0u8; LEN];
            b.encode(1, &mut buf);
            assert!(
                matches!(Superblock::decode(&buf, 1), Err(Error::Corrupt(_))),
                "{}",
                b.archived_lsn
            );
        }
    }

    #[test]
    fn unknown_format_and_flags_refuse() {
        let mut sb = sample(1);
        let mut buf = [0u8; LEN];
        // Bit 1 is unused: a copy that sets it is refused like any
        // other unknown flag.
        for flags in [2, FLAG_BARRIER | 2 | FLAG_ARCHIVE, 8] {
            sb.flags = flags;
            sb.encode(1, &mut buf);
            assert_eq!(
                Superblock::decode(&buf, 1),
                Err(Error::Format("superblock flags")),
                "{flags:#x}"
            );
        }
        sb.flags = 0;
        sb.encode(1, &mut buf);
        buf[24..28].copy_from_slice(&(FORMAT + 1).to_le_bytes());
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

    /// A log LSN off a sector, or one a ring and a sector short of 2^64,
    /// does not decode; the last that leaves that room does.
    #[test]
    fn a_log_lsn_off_a_sector_or_at_the_end_does_not_decode() {
        let sb = Superblock {
            flags: FLAG_BARRIER,
            archived_lsn: 0,
            ..sample(4)
        };
        let ring = sb.log_blocks / 2 * BLOCK64;
        let sector = SECTOR as u64;
        let last = (u64::MAX - ring - sector) / sector * sector;
        for (log_lsn, ok) in [
            (sb.log_lsn + 1, false),
            (u64::MAX - sector + 1, false),
            (last + sector, false),
            (last, true),
        ] {
            let mut buf = [0u8; LEN];
            Superblock { log_lsn, ..sb }.encode(2, &mut buf);
            let r = Superblock::decode(&buf, 2);
            assert_eq!(r.is_ok(), ok, "{log_lsn:#x}: {r:?}");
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
