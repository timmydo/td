//! A bitmap whose storage is allocated up front and grown only on
//! request, through td-alloc.

pub(crate) struct Bits {
    words: Vec<u64>,
    len: u64,
}

impl Bits {
    pub(crate) fn new(len: u64) -> Result<Self, td_alloc::Error> {
        Ok(Self {
            words: td_alloc::filled(words(len)?, 0)?,
            len,
        })
    }

    /// Reserve room to grow to `len` bits, so a later `set_len` to at most
    /// `len` cannot fail.
    pub(crate) fn make_room(&mut self, len: u64) -> Result<(), td_alloc::Error> {
        let need = words(len)?.saturating_sub(self.words.len());
        td_alloc::reserve_exact(&mut self.words, need)
    }

    /// Grow or truncate to `len` bits; new bits are clear.
    pub(crate) fn set_len(&mut self, len: u64) -> Result<(), td_alloc::Error> {
        td_alloc::resize(&mut self.words, words(len)?, 0)?;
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

    pub(crate) fn clear(&mut self) {
        self.words.fill(0);
    }

    pub(crate) fn count(&self) -> u64 {
        self.words.iter().map(|w| u64::from(w.count_ones())).sum()
    }

    pub(crate) fn words(&self) -> &[u64] {
        &self.words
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
        let mut b = Bits::new(200).unwrap();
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
    fn resize_clears_new_and_cut_bits() {
        let mut b = Bits::new(70).unwrap();
        for i in 0..70 {
            b.set(i, true);
        }
        b.set_len(66).unwrap();
        assert_eq!(b.count(), 66);
        b.set_len(300).unwrap();
        assert!(b.get(65) && !b.get(66));
        assert!(!b.get(250));
        b.set(1000, true);
        assert!(!b.get(1000));
        assert_eq!(b.count(), 66);
    }
}
