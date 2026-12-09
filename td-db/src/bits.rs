//! A bitmap whose storage is allocated up front and grown only on
//! request, through td-alloc.

#[derive(Default)]
pub(crate) struct Bits {
    words: Vec<u64>,
    len: u64,
}

impl Bits {
    /// `len` clear bits, with room to grow to `room` (DESIGN.md §10): a
    /// later `set_len` to at most `room` cannot fail. One allocation.
    pub(crate) fn with_room(
        admission: &(impl td_alloc::Reservations + ?Sized),
        len: u64,
        room: u64,
    ) -> Result<Self, td_alloc::Error> {
        let mut bits = Self {
            words: td_alloc::with_capacity_in(admission, words(len.max(room))?)?,
            len: 0,
        };
        bits.set_len(len)?;
        Ok(bits)
    }

    /// Reserve room to grow to `len` bits, so a later `set_len` to at most
    /// `len` cannot fail.
    pub(crate) fn make_room(
        &mut self,
        admission: &(impl td_alloc::Reservations + ?Sized),
        len: u64,
    ) -> Result<(), td_alloc::Error> {
        let need = words(len)?.saturating_sub(self.words.len());
        td_alloc::reserve_vec_exact(admission, &mut self.words, need)
    }

    /// Set the length within reserved storage; new bits are clear.
    pub(crate) fn set_len(&mut self, len: u64) -> Result<(), td_alloc::Error> {
        td_alloc::resize_in(&td_alloc::Alloc::new(0), &mut self.words, words(len)?, 0)?;
        self.len = len;
        // Clear the bits past `len` in the last word.
        if let Some(last) = self.words.last_mut() {
            if !len.is_multiple_of(64) {
                *last &= (1u64 << (len % 64)) - 1;
            }
        }
        Ok(())
    }

    pub(crate) fn get(&self, i: u64) -> bool {
        i < self.len
            && usize::try_from(i / 64)
                .ok()
                .and_then(|w| self.words.get(w))
                .is_some_and(|w| w & (1 << (i % 64)) != 0)
    }

    pub(crate) fn set(&mut self, i: u64, on: bool) {
        if i >= self.len {
            return;
        }
        if let Some(w) = usize::try_from(i / 64)
            .ok()
            .and_then(|w| self.words.get_mut(w))
        {
            if on {
                *w |= 1 << (i % 64);
            } else {
                *w &= !(1 << (i % 64));
            }
        }
    }

    /// Set word `i`, bits `64 i` to `64 i + 63`, to `w`; the caller
    /// sets none past the length.
    pub(crate) fn set_word(&mut self, i: usize, w: u64) {
        if let Some(word) = self.words.get_mut(i) {
            *word = w;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.words.fill(0);
    }

    pub(crate) fn count(&self) -> u64 {
        self.words.iter().map(|w| u64::from(w.count_ones())).sum()
    }

    /// Words it has room for without allocating.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.words.capacity()
    }

    pub(crate) fn words(&self) -> &[u64] {
        &self.words
    }

    /// Make this an exact copy of `other`, which has the same length.
    pub(crate) fn copy_from(&mut self, other: &Bits) -> Result<(), td_alloc::Error> {
        if other.len != self.len {
            return Err(td_alloc::Error);
        }
        self.words.copy_from_slice(&other.words);
        Ok(())
    }

    /// Call `f` with every set bit, ascending.
    pub(crate) fn each(&self, mut f: impl FnMut(u64)) {
        for (i, &w) in (0u64..).zip(self.words.iter()) {
            let mut w = w;
            while w != 0 {
                f(i * 64 + u64::from(w.trailing_zeros()));
                w &= w - 1;
            }
        }
    }

    /// The lowest clear bit in `from..to`.
    pub(crate) fn first_clear(&self, from: u64, to: u64) -> Option<u64> {
        let to = to.min(self.len);
        let mut i = from;
        while i < to {
            let word = *self.words.get(usize::try_from(i / 64).ok()?)?;
            // Bits below `i` in this word count as set.
            let masked = word | ((1u64 << (i % 64)) - 1);
            if masked != u64::MAX {
                let found = (i / 64) * 64 + u64::from((!masked).trailing_zeros());
                return (found < to).then_some(found);
            }
            i = (i / 64 + 1) * 64;
        }
        None
    }

    /// The highest clear bit in `from..to`.
    pub(crate) fn last_clear(&self, from: u64, to: u64) -> Option<u64> {
        let mut end = to.min(self.len);
        while end > from {
            let i = end - 1;
            let word = *self.words.get(usize::try_from(i / 64).ok()?)?;
            // Bits above `i` in this word count as set.
            let above = if i % 64 == 63 {
                0
            } else {
                u64::MAX << (i % 64 + 1)
            };
            let masked = word | above;
            if masked != u64::MAX {
                let found = (i / 64) * 64 + 63 - u64::from((!masked).leading_zeros());
                return (found >= from).then_some(found);
            }
            end = (i / 64) * 64;
        }
        None
    }

    /// The highest set bit in `from..to`.
    pub(crate) fn last_set(&self, from: u64, to: u64) -> Option<u64> {
        let mut end = to.min(self.len);
        while end > from {
            let i = end - 1;
            let word = *self.words.get(usize::try_from(i / 64).ok()?)?;
            // Bits above `i` in this word count as clear.
            let below = if i % 64 == 63 {
                u64::MAX
            } else {
                !(u64::MAX << (i % 64 + 1))
            };
            let masked = word & below;
            if masked != 0 {
                let found = (i / 64) * 64 + 63 - u64::from(masked.leading_zeros());
                return (found >= from).then_some(found);
            }
            end = (i / 64) * 64;
        }
        None
    }
}

fn words(len: u64) -> Result<usize, td_alloc::Error> {
    usize::try_from(len.div_ceil(64)).map_err(|_| td_alloc::Error)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn set_count_each() {
        let mut b = Bits::with_room(&td_alloc::Alloc::new(1), 200, 0).unwrap();
        for i in [0, 3, 64, 130, 199] {
            b.set(i, true);
        }
        b.set(3, false);
        assert_eq!(b.count(), 4);
        let mut seen = Vec::new();
        b.each(|i| seen.push(i));
        assert_eq!(seen, [0, 64, 130, 199]);
    }

    #[test]
    fn last_set_finds_the_top_of_a_run() {
        let mut b = Bits::with_room(&td_alloc::Alloc::new(1), 200, 0).unwrap();
        assert_eq!(b.last_set(0, 200), None);
        for i in [3, 64, 130, 131] {
            b.set(i, true);
        }
        assert_eq!(b.last_set(0, 200), Some(131));
        assert_eq!(b.last_set(0, 131), Some(130));
        assert_eq!(b.last_set(0, 130), Some(64));
        assert_eq!(b.last_set(65, 130), None);
        assert_eq!(b.last_set(0, 64), Some(3));
        assert_eq!(b.last_set(4, 64), None);
    }

    #[test]
    fn search_both_ways() {
        let mut b = Bits::with_room(&td_alloc::Alloc::new(1), 200, 0).unwrap();
        for i in 0..200 {
            b.set(i, true);
        }
        assert_eq!(b.first_clear(0, 200), None);
        assert_eq!(b.last_clear(0, 200), None);
        for i in [3, 64, 130, 199] {
            b.set(i, false);
        }
        assert_eq!(b.first_clear(0, 200), Some(3));
        assert_eq!(b.first_clear(4, 200), Some(64));
        assert_eq!(b.first_clear(65, 130), None);
        assert_eq!(b.first_clear(65, 131), Some(130));
        assert_eq!(b.last_clear(0, 200), Some(199));
        assert_eq!(b.last_clear(0, 199), Some(130));
        assert_eq!(b.last_clear(131, 199), None);
        assert_eq!(b.last_clear(0, 64), Some(3));
        assert_eq!(b.last_clear(4, 64), None);
    }

    #[test]
    fn resize_clears_new_and_cut_bits() {
        let mut b = Bits::with_room(&td_alloc::Alloc::new(1), 70, 0).unwrap();
        for i in 0..70 {
            b.set(i, true);
        }
        b.set_len(66).unwrap();
        assert_eq!(b.count(), 66);
        assert!(b.set_len(300).is_err());
        b.make_room(&td_alloc::Alloc::new(1), 300).unwrap();
        b.set_len(300).unwrap();
        assert!(b.get(65) && !b.get(66));
        assert!(!b.get(250));
        b.set(1000, true);
        assert!(!b.get(1000));
        assert_eq!(b.count(), 66);
    }
}
