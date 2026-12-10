//! The one SHA-256 PCR bank and PCR selections (td-vtpm/DESIGN.md, "PCRs").

use crate::wire::{Reader, Writer};
use crate::{rc, DIGEST, PCRS, PCRS_KEPT};
use td_primitives::sha::{Digest, Sha256};

pub(crate) const SHA256: u16 = 0x000b;
/// Bytes of a selection bitmap that cover every PCR.
pub(crate) const SELECT: u8 = 3;
/// PCR_Read returns at most this many digests, as TPML_DIGEST allows.
const READ_MAX: usize = 8;

pub(crate) struct Bank {
    pub(crate) values: [[u8; DIGEST]; PCRS],
    pub(crate) update_counter: u32,
}

impl Bank {
    /// A TPM Reset: PCRs 17 to 22 start at all ones, the rest at zero.
    pub(crate) fn reset() -> Self {
        let mut values = [[0; DIGEST]; PCRS];
        for value in values.iter_mut().take(23).skip(17) {
            *value = [0xff; DIGEST];
        }
        Self {
            values,
            update_counter: 0,
        }
    }

    /// A TPM Resume keeps PCRs 0 to 15 and the update counter.
    pub(crate) fn resume(kept: &[[u8; DIGEST]; PCRS_KEPT], update_counter: u32) -> Self {
        let mut bank = Self::reset();
        for (value, saved) in bank.values.iter_mut().zip(kept) {
            *value = *saved;
        }
        bank.update_counter = update_counter;
        bank
    }

    pub(crate) fn kept(&self) -> [[u8; DIGEST]; PCRS_KEPT] {
        let mut kept = [[0; DIGEST]; PCRS_KEPT];
        for (saved, value) in kept.iter_mut().zip(&self.values) {
            *saved = *value;
        }
        kept
    }

    pub(crate) fn extend_digest(&mut self, index: usize, digest: &[u8; DIGEST]) {
        if let Some(value) = self.values.get_mut(index) {
            let mut hash = Sha256::new();
            hash.update(value);
            hash.update(digest);
            *value = hash.finalize();
            self.update_counter = self.update_counter.wrapping_add(1);
        }
    }
}

/// Whether `locality` may extend PCR `index` (PC Client Platform TPM
/// Profile, "PCR Attributes").
pub(crate) fn may_extend(index: usize, locality: u8) -> bool {
    match index {
        0..=16 | 23 => true,
        17..=19 => (2..=4).contains(&locality),
        20 => (1..=4).contains(&locality),
        21 | 22 => locality == 2,
        _ => false,
    }
}

/// PCR_Read: the update counter, the selection actually read and its
/// digests. Only SHA-256 is implemented; any other hash refuses.
pub(crate) fn read(bank: &Bank, params: &mut Reader<'_>, out: &mut Writer<'_>) -> Result<(), u32> {
    let short = rc::parameter(rc::INSUFFICIENT, 1);
    let count = params.u32().ok_or(short)?;
    if count > 1 {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    let mut selection = None;
    for _ in 0..count {
        let hash = params.u16().ok_or(short)?;
        let size = params.u8().ok_or(short)?;
        let bits = params.take(usize::from(size)).ok_or(short)?;
        if hash != SHA256 {
            return Err(rc::parameter(rc::HASH, 1));
        }
        if !(SELECT..=SELECT + 1).contains(&size) {
            return Err(rc::parameter(rc::VALUE, 1));
        }
        selection = Some((size, bits));
    }
    if !params.is_empty() {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    let fail = rc::FAILURE;
    out.u32(bank.update_counter).ok_or(fail)?;
    out.u32(count).ok_or(fail)?;
    let mut read = [0u8; 4];
    let mut indices = [0usize; READ_MAX];
    let mut found = 0;
    if let Some((size, bits)) = selection {
        for (byte_at, byte) in bits.iter().enumerate() {
            for bit in 0..8 {
                let index = byte_at * 8 + bit;
                if byte & (1 << bit) == 0 || index >= PCRS || found == READ_MAX {
                    continue;
                }
                if let (Some(slot), Some(mask)) = (indices.get_mut(found), read.get_mut(byte_at)) {
                    *slot = index;
                    *mask |= 1 << bit;
                    found += 1;
                }
            }
        }
        out.u16(SHA256).ok_or(fail)?;
        out.u8(size).ok_or(fail)?;
        out.bytes(read.get(..usize::from(size)).ok_or(fail)?)
            .ok_or(fail)?;
    }
    out.u32(found as u32).ok_or(fail)?;
    for index in indices.iter().take(found) {
        out.sized(bank.values.get(*index).ok_or(fail)?)
            .ok_or(fail)?;
    }
    Ok(())
}

/// PCR_Extend's TPML_DIGEST_VALUES: at most one digest, as there is one
/// bank, and it SHA-256. An empty list extends nothing.
pub(crate) fn digest(params: &mut Reader<'_>) -> Result<Option<[u8; DIGEST]>, u32> {
    let short = rc::parameter(rc::INSUFFICIENT, 1);
    let count = params.u32().ok_or(short)?;
    if count > 1 {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    let mut digest = None;
    if count == 1 {
        if params.u16().ok_or(short)? != SHA256 {
            return Err(rc::parameter(rc::HASH, 1));
        }
        digest = Some(
            params
                .take(DIGEST)
                .ok_or(short)?
                .try_into()
                .map_err(|_| short)?,
        );
    }
    if !params.is_empty() {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used)]
    use super::*;

    #[test]
    fn localities_follow_the_pc_client_profile() {
        for index in (0..=16).chain([23]) {
            assert!(
                (0..=4).all(|locality| may_extend(index, locality)),
                "{index}"
            );
        }
        assert!(!may_extend(17, 1) && may_extend(17, 2) && may_extend(19, 4));
        assert!(!may_extend(20, 0) && may_extend(20, 1));
        assert!(may_extend(21, 2) && !may_extend(21, 3) && !may_extend(22, 4));
        assert!(!may_extend(24, 0));
    }

    #[test]
    fn a_reset_resume_and_extend_give_the_specified_values() {
        let mut bank = Bank::reset();
        assert_eq!(bank.values[16], [0; DIGEST]);
        assert_eq!(bank.values[17], [0xff; DIGEST]);
        assert_eq!(bank.values[22], [0xff; DIGEST]);
        assert_eq!(bank.values[23], [0; DIGEST]);
        bank.extend_digest(4, &[1; DIGEST]);
        let mut expected = Sha256::new();
        expected.update(&[0; DIGEST]);
        expected.update(&[1; DIGEST]);
        assert_eq!(bank.values[4], expected.finalize());
        assert_eq!(bank.update_counter, 1);
        bank.extend_digest(20, &[2; DIGEST]);
        let resumed = Bank::resume(&bank.kept(), bank.update_counter);
        assert_eq!(resumed.values[4], bank.values[4]);
        assert_eq!(resumed.values[20], [0xff; DIGEST]);
        assert_eq!(resumed.update_counter, 2);
    }
}
