//! CRC-32/ISO-HDLC (the zlib/PNG/GPT/xz polynomial, reflected 0xEDB88320) —
//! `core` alone, the one copy shared by every td format that needs it.
//!
//! Two unrelated on-disk formats in this tree want the same checksum: the xz
//! decoder verifies stream/index/block CRCs with it, and the GPT writer
//! computes its header and partition-array CRCs with it. A second private copy
//! is exactly what the engine crate exists to prevent.
//!
//! The table, on the xz decoder's per-block hot path, is a static built by
//! a `const fn`: it needs no `std` lock, so a `no_std` crate can mount this
//! file.

/// Incremental CRC-32, used when an XZ block is decoded directly into its
/// consumer instead of retained as one byte slice.
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self { state: 0xffff_ffff }
    }

    pub fn update(&mut self, input: &[u8]) {
        for b in input {
            // Masked to a byte, so the lookup is always in range.
            let idx = ((self.state ^ u32::from(*b)) & 0xff) as usize;
            self.state = (self.state >> 8) ^ TABLE.get(idx).copied().unwrap_or(0);
        }
    }

    pub fn finalize(self) -> u32 {
        !self.state
    }
}

/// CRC-32 of `input`, initial value all-ones and final complement — the form
/// GPT §5.3 and xz both specify.
pub fn crc32(input: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(input);
    crc.finalize()
}

static TABLE: [u32; 256] = table();

const fn table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut rest: &mut [u32] = &mut table;
    let mut crc_of: u32 = 0;
    while let Some((slot, tail)) = rest.split_first_mut() {
        let mut crc = crc_of;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xedb8_8320
            };
            bit += 1;
        }
        *slot = crc;
        rest = tail;
        crc_of += 1;
    }
    table
}

/// Adler-32 (RFC 1950 §9), summed in runs short enough that neither sum
/// can overflow before its reduction; the decoder's too.
pub fn adler32(data: &[u8]) -> u32 {
    adler32_update(1, data)
}

pub(crate) fn adler32_update(previous: u32, data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    // The most bytes summed before s2 could pass u32 (zlib's NMAX).
    const RUN: usize = 5552;
    let (mut s1, mut s2) = (previous & 0xffff, previous >> 16);
    for run in data.chunks(RUN) {
        for &b in run {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD;
        s2 %= MOD;
    }
    (s2 << 16) | s1
}

#[cfg(test)]
mod tests {
    use super::{crc32, Crc32};

    /// The check value every CRC-32/ISO-HDLC catalogue entry publishes.
    #[test]
    fn matches_the_published_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn empty_input_is_zero() {
        assert_eq!(crc32(b""), 0);
    }

    /// Known zlib/PNG vectors, which pin the reflection and the final
    /// complement together — a mirrored-but-uncomplemented variant agrees with
    /// neither.
    #[test]
    fn matches_known_vectors() {
        assert_eq!(crc32(b"a"), 0xe8b7_be43);
        assert_eq!(crc32(b"abc"), 0x3524_41c2);
        assert_eq!(crc32(&[0u8; 32]), 0x190a_55ad);
        assert_eq!(crc32(&[0xffu8; 32]), 0xff6c_ab0b);
    }

    #[test]
    fn chunks_have_the_same_crc_as_one_slice() {
        let mut crc = Crc32::new();
        crc.update(b"123");
        crc.update(b"456");
        crc.update(b"789");
        assert_eq!(crc.finalize(), crc32(b"123456789"));
    }

    /// A buffer long enough to walk the whole table, against zlib's answer for
    /// the same bytes — the short vectors above exercise only a handful of the
    /// 256 entries, so a table wrong in its tail passes all of them.
    #[test]
    fn a_long_buffer_matches_zlib() {
        let long: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        assert_eq!(crc32(&long), 0xa291_2082);
        // Flipping one bit in the middle must change it — and to zlib's value
        // for THAT buffer, not merely to something else.
        let mut flipped = long;
        if let Some(b) = flipped.get_mut(2000) {
            *b ^= 1;
        }
        assert_eq!(crc32(&flipped), 0x26b8_801b);
    }
}
