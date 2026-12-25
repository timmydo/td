//! Damage for a parser to survive, the same on every run: a fixed seed and a
//! count, never a clock. td-tls's tests share it.

pub struct Mutator(u64);

impl Mutator {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    /// xorshift64*, whose low bits are its worst.
    fn next(&mut self) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize
    }

    pub fn below(&mut self, limit: usize) -> usize {
        self.next() % limit.max(1)
    }

    /// Bytes that lengths, tags and signs turn on, as often as any other.
    fn byte(&mut self) -> u8 {
        let edges = [
            0, 1, 2, 0x30, 0x7f, 0x80, 0x81, 0x82, 0x84, 0xa0, 0xa3, 0xff,
        ];
        match self.next() % 2 {
            0 => edges[self.below(edges.len())],
            _ => self.next() as u8,
        }
    }

    /// A stretch of `bytes`, mostly short.
    fn stretch(&mut self, bytes: &[u8]) -> std::ops::Range<usize> {
        let from = self.below(bytes.len() + 1);
        let most = [1, 4, 32, bytes.len()][self.below(4)];
        from..(from + self.below(most + 1)).min(bytes.len())
    }

    /// One to four changes to `bytes`, some of them parts of `other`.
    pub fn damage(&mut self, bytes: &mut Vec<u8>, other: &[u8]) {
        for _ in 0..=self.below(4) {
            let place = self.stretch(bytes);
            match self.below(6) {
                0 | 1 => {
                    let byte = self.byte();
                    if let Some(at) = bytes.get_mut(place.start) {
                        *at = byte;
                    }
                }
                // A length one off is likelier to be believed than any other.
                2 => {
                    let step = [1, 0xff][self.below(2)];
                    if let Some(at) = bytes.get_mut(place.start) {
                        *at = at.wrapping_add(step);
                    }
                }
                3 => drop(bytes.drain(place)),
                4 => {
                    let copy = bytes[place.clone()].to_vec();
                    bytes.splice(place.start..place.start, copy);
                }
                _ => {
                    let part = other[self.stretch(other)].to_vec();
                    bytes.splice(place, part);
                }
            }
        }
    }
}
