//! BigInts use a separate value tag over canonical weak atoms. The
//! sign marker keeps even a small magnitude in contiguous u16 storage.
use super::{Fault, Heap, StrView, Termination};
use crate::Value;

pub(crate) const MAX_BITS: usize = 1 << 20;
pub(crate) const SIGN: u16 = 256;

#[derive(Clone, Copy)]
pub(crate) struct Big<'a> {
    pub(crate) neg: bool,
    pub(crate) mag: &'a [u16],
}
impl Big<'_> {
    pub(crate) fn bits(self) -> usize {
        self.mag
            .last()
            .map_or(0, |d| self.mag.len() * 16 - d.leading_zeros() as usize)
    }
    pub(crate) fn word(self, i: usize) -> u16 {
        self.mag.get(i).copied().unwrap_or(0)
    }
    pub(crate) fn bit(self, i: usize) -> bool {
        self.word(i / 16) & (1 << (i % 16)) != 0
    }
    pub(crate) fn any_below(self, i: usize) -> bool {
        self.mag.iter().take(i / 16).any(|&x| x != 0)
            || (self.word(i / 16) & ((1u16 << (i % 16)) - 1)) != 0
    }
}

impl Heap {
    pub(crate) fn big(&self, v: Value) -> Result<Big<'_>, Termination> {
        let atom = v.bigint().ok_or(Fault::Corrupt)?;
        let StrView::Utf16(units) = self.string(atom)? else {
            return Err(Fault::Corrupt.into());
        };
        let (&sign, mag) = units.split_last().ok_or(Fault::Corrupt)?;
        if !self.is_atom(atom)?
            || !(SIGN..=SIGN + 1).contains(&sign)
            || mag.len() > MAX_BITS / 16
            || mag.last() == Some(&0)
            || mag.is_empty() && sign != SIGN
        {
            return Err(Fault::Corrupt.into());
        }
        Ok(Big {
            neg: sign != SIGN,
            mag,
        })
    }
}
