//! The randomness of one handshake.
use super::Error;
use td_primitives::{ct, random};

/// The random bytes one handshake uses. Wiped when dropped.
pub struct Entropy {
    pub(super) random: [u8; 32],
    pub(super) session: [u8; 32],
    pub(super) first: [u8; 48],
    pub(super) second: [u8; 48],
}

impl Drop for Entropy {
    fn drop(&mut self) {
        ct::zero(&mut self.first);
        ct::zero(&mut self.second);
    }
}

impl Entropy {
    /// From the kernel.
    pub fn system() -> Result<Self, Error> {
        let mut entropy = Self {
            random: [0; 32],
            session: [0; 32],
            first: [0; 48],
            second: [0; 48],
        };
        let Self {
            random,
            session,
            first,
            second,
        } = &mut entropy;
        for part in [&mut random[..], session, first, second] {
            random::fill(part).map_err(|_| Error::Random)?;
        }
        Ok(entropy)
    }

    /// For a test that must come out the same: anyone who knows the seed can
    /// read the connection.
    #[cfg(test)]
    pub(crate) fn fixed(seed: u8) -> Self {
        Self {
            random: [seed; 32],
            session: [seed ^ 0x55; 32],
            first: [seed.wrapping_add(1); 48],
            second: [seed.wrapping_add(2); 48],
        }
    }
}
