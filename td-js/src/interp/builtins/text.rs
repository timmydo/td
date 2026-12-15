//! Scratch for a built-in assembling UTF-16 from many pieces. Retain
//! only the copied units, not the source strings and their rope trees.
use super::super::{Engine, ErrorKind, Host, Piece, X};
use crate::{StrRef, StrView, MAX_STRING};
use td_alloc::BudgetVec;

pub(super) type Text = BudgetVec<u16>;

impl Engine {
    pub(super) fn text_buffer(&self) -> X<Text> {
        Ok(Text::new(&self.heap.budget).map_err(crate::Termination::from)?)
    }

    pub(super) fn text_room(&mut self, out: &mut Text, n: usize) -> X<()> {
        if n > MAX_STRING.saturating_sub(out.len()) {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid string length")]));
        }
        self.heap
            .retry(|_| Ok(out.try_reserve(n)?))
            .map_err(Into::into)
    }

    /// The caller roots s through flattening and output growth.
    pub(super) fn append_string(&mut self, h: &mut dyn Host, out: &mut Text, s: StrRef) -> X<()> {
        let len = self.heap.string_len(s)?;
        self.heap.flatten(s)?;
        self.text_room(out, len)?;
        for i in 0..len {
            self.charge(h, 1)?;
            let unit = self.unit_at(s, i)?;
            out.push_within_capacity(unit)
                .map_err(|_| super::super::fault())?;
        }
        Ok(())
    }

    pub(super) fn unit_at(&self, s: StrRef, i: usize) -> X<u16> {
        match self.heap.string(s)? {
            StrView::Latin1(b) => b.get(i).copied().map(u16::from),
            StrView::Utf16(u) => u.get(i).copied(),
        }
        .ok_or_else(super::super::fault)
    }
}
