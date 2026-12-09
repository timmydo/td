//! HPACK's static Huffman code (RFC 7541, "Huffman Code"). The code is
//! canonical: within one length the codes are consecutive in symbol
//! order, which the tests check, so a code is decoded from its length's
//! first code, count and place in `SORTED`.

use crate::TooSmall;

/// Why a Huffman string was refused (RFC 7541, "String Literal
/// Representation"): each is a decoding error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HuffmanError {
    /// The string contains the EOS symbol.
    Eos,
    /// Padding longer than seven bits, or not the most significant bits
    /// of EOS.
    Padding,
    /// The decoded string is longer than the caller's buffer.
    TooLong,
}

/// Each symbol's code, right-aligned, and its length in bits; symbol 256
/// is EOS.
const CODES: [(u32, u8); 257] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
    (0x3fffffff, 30),
];

/// Every symbol, sorted by code length and then by symbol.
const SORTED: [u16; 257] = [
    48, 49, 50, 97, 99, 101, 105, 111, 115, 116, 32, 37, 45, 46, 47, 51, 52, 53, 54, 55, 56, 57,
    61, 65, 95, 98, 100, 102, 103, 104, 108, 109, 110, 112, 114, 117, 58, 66, 67, 68, 69, 70, 71,
    72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 89, 106, 107, 113, 118, 119,
    120, 121, 122, 38, 42, 44, 59, 88, 90, 33, 34, 40, 41, 63, 39, 43, 124, 35, 62, 0, 36, 64, 91,
    93, 126, 94, 125, 60, 96, 123, 92, 195, 208, 128, 130, 131, 162, 184, 194, 224, 226, 153, 161,
    167, 172, 176, 177, 179, 209, 216, 217, 227, 229, 230, 129, 132, 133, 134, 136, 146, 154, 156,
    160, 163, 164, 169, 170, 173, 178, 181, 185, 186, 187, 189, 190, 196, 198, 228, 232, 233, 1,
    135, 137, 138, 139, 140, 141, 143, 147, 149, 150, 151, 152, 155, 157, 158, 165, 166, 168, 174,
    175, 180, 182, 183, 188, 191, 197, 231, 239, 9, 142, 144, 145, 148, 159, 171, 206, 215, 225,
    236, 237, 199, 207, 234, 235, 192, 193, 200, 201, 202, 205, 210, 213, 218, 219, 238, 240, 242,
    243, 255, 203, 204, 211, 212, 214, 221, 222, 223, 241, 244, 245, 246, 247, 248, 250, 251, 252,
    253, 254, 2, 3, 4, 5, 6, 7, 8, 11, 12, 14, 15, 16, 17, 18, 19, 20, 21, 23, 24, 25, 26, 27, 28,
    29, 30, 31, 127, 220, 249, 10, 13, 22, 256,
];
/// For each code length: its first code, how many symbols have that
/// length, and where they start in `SORTED`.
const LENGTHS: [(u32, u16, u16); 31] = [
    (0x0, 0, 0),
    (0x0, 0, 0),
    (0x0, 0, 0),
    (0x0, 0, 0),
    (0x0, 0, 0),
    (0x0, 10, 0),
    (0x14, 26, 10),
    (0x5c, 32, 36),
    (0xf8, 6, 68),
    (0x0, 0, 74),
    (0x3f8, 5, 74),
    (0x7fa, 3, 79),
    (0xffa, 2, 82),
    (0x1ff8, 6, 84),
    (0x3ffc, 2, 90),
    (0x7ffc, 3, 92),
    (0x0, 0, 95),
    (0x0, 0, 95),
    (0x0, 0, 95),
    (0x7fff0, 3, 95),
    (0xfffe6, 8, 98),
    (0x1fffdc, 13, 106),
    (0x3fffd2, 26, 119),
    (0x7fffd8, 29, 145),
    (0xffffea, 12, 174),
    (0x1ffffec, 4, 186),
    (0x3ffffe0, 15, 190),
    (0x7ffffde, 19, 205),
    (0xfffffe2, 29, 224),
    (0x0, 0, 253),
    (0x3ffffffc, 4, 253),
];

/// Visit each decoded octet of `input`.
fn walk(
    input: &[u8],
    mut emit: impl FnMut(u8) -> Result<(), HuffmanError>,
) -> Result<(), HuffmanError> {
    let mut code: u32 = 0;
    let mut length: usize = 0;
    for &byte in input {
        for shift in (0..8).rev() {
            code = (code << 1) | u32::from((byte >> shift) & 1);
            length += 1;
            // Every 30-bit sequence completes a code, so no length past
            // thirty is reached; one would be refused as padding.
            let Some(&(first, count, offset)) = LENGTHS.get(length) else {
                return Err(HuffmanError::Padding);
            };
            let Some(index) = code.checked_sub(first).filter(|&i| i < u32::from(count)) else {
                continue;
            };
            let place = usize::from(offset).saturating_add(index as usize);
            let symbol = SORTED.get(place).copied().ok_or(HuffmanError::Eos)?;
            let octet = u8::try_from(symbol).map_err(|_| HuffmanError::Eos)?;
            emit(octet)?;
            code = 0;
            length = 0;
        }
    }
    // What is left is padding: at most seven bits, all ones (EOS's prefix).
    if length > 7 || code != (1u32 << length) - 1 {
        return Err(HuffmanError::Padding);
    }
    Ok(())
}

/// The length `input` decodes to, checking it as `decode` does.
pub fn decoded_len(input: &[u8]) -> Result<usize, HuffmanError> {
    let mut length = 0usize;
    walk(input, |_| {
        length = length.saturating_add(1);
        Ok(())
    })?;
    Ok(length)
}

/// Decode `input` into `out`, returning the octets written.
pub fn decode(input: &[u8], out: &mut [u8]) -> Result<usize, HuffmanError> {
    let mut written = 0usize;
    walk(input, |octet| {
        let slot = out.get_mut(written).ok_or(HuffmanError::TooLong)?;
        *slot = octet;
        written += 1;
        Ok(())
    })?;
    Ok(written)
}

fn code(octet: u8) -> (u32, u8) {
    CODES.get(usize::from(octet)).copied().unwrap_or((0, 0))
}

/// The octets `input` takes Huffman-coded, padding included.
#[must_use]
pub fn encoded_len(input: &[u8]) -> usize {
    let bits: usize = input.iter().map(|&octet| usize::from(code(octet).1)).sum();
    bits.div_ceil(8)
}

/// Huffman-code `input` into `out`, padded with EOS's leading ones,
/// returning the octets written.
pub fn encode(input: &[u8], out: &mut [u8]) -> Result<usize, TooSmall> {
    let total = encoded_len(input);
    let out = out.get_mut(..total).ok_or(TooSmall)?;
    let mut slots = out.iter_mut();
    let mut pending: u64 = 0;
    let mut bits: u32 = 0;
    for &octet in input {
        let (value, length) = code(octet);
        pending = (pending << length) | u64::from(value);
        bits += u32::from(length);
        while bits >= 8 {
            bits -= 8;
            let slot = slots.next().ok_or(TooSmall)?;
            *slot = (pending >> bits) as u8;
        }
        pending &= (1u64 << bits) - 1;
    }
    if bits > 0 {
        let pad = 8 - bits;
        let slot = slots.next().ok_or(TooSmall)?;
        *slot = ((pending << pad) | ((1u64 << pad) - 1)) as u8;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn the_code_is_canonical_and_the_tables_follow_from_it() {
        let mut sorted: Vec<usize> = (0..257).collect();
        sorted.sort_by_key(|&s| (CODES[s].1, s));
        assert_eq!(
            sorted,
            SORTED.iter().map(|&s| usize::from(s)).collect::<Vec<_>>()
        );
        let mut offset = 0usize;
        for (length, &(first, count, start)) in LENGTHS.iter().enumerate() {
            assert_eq!(usize::from(start), offset);
            let members: Vec<usize> = sorted
                .iter()
                .copied()
                .filter(|&s| usize::from(CODES[s].1) == length)
                .collect();
            assert_eq!(members.len(), usize::from(count));
            for (k, &symbol) in members.iter().enumerate() {
                assert_eq!(CODES[symbol].0, first + k as u32);
            }
            offset += members.len();
        }
        assert_eq!(offset, 257);
        // Kraft equality: the code is complete.
        let kraft: u64 = CODES.iter().map(|&(_, l)| 1u64 << (30 - l)).sum();
        assert_eq!(kraft, 1u64 << 30);
        assert_eq!(CODES[256], (0x3fff_ffff, 30));
    }

    #[test]
    fn every_octet_round_trips() {
        let all: Vec<u8> = (0..=255).collect();
        let mut coded = vec![0u8; encoded_len(&all)];
        assert_eq!(encode(&all, &mut coded), Ok(coded.len()));
        let mut back = vec![0u8; 256];
        assert_eq!(decode(&coded, &mut back), Ok(256));
        assert_eq!(back, all);
        assert_eq!(decoded_len(&coded), Ok(256));
    }

    #[test]
    fn rfc_strings_encode_as_the_examples_show() {
        // RFC 7541, "Request Examples with Huffman Coding".
        let cases: &[(&[u8], &[u8])] = &[
            (
                b"www.example.com",
                &[
                    0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
                ],
            ),
            (b"no-cache", &[0xa8, 0xeb, 0x10, 0x64, 0x9c, 0xbf]),
            (
                b"custom-key",
                &[0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xa9, 0x7d, 0x7f],
            ),
            (
                b"custom-value",
                &[0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xb8, 0xe8, 0xb4, 0xbf],
            ),
            (b"307", &[0x64, 0x0e, 0xff]),
        ];
        for &(plain, coded) in cases {
            let mut out = vec![0u8; 64];
            let n = encode(plain, &mut out).unwrap();
            assert_eq!(&out[..n], coded);
            let n = decode(coded, &mut out).unwrap();
            assert_eq!(&out[..n], plain);
        }
    }

    #[test]
    fn bad_padding_and_eos_are_refused() {
        // "0" is 00000 and three padding ones fill the octet.
        let mut out = [0u8; 8];
        assert_eq!(decode(&[0b0000_0111], &mut out), Ok(1));
        // Padding not all ones.
        assert_eq!(decode(&[0b0000_0110], &mut out), Err(HuffmanError::Padding));
        // A whole octet of padding: eight bits of EOS's prefix.
        assert_eq!(
            decode(&[0b0000_0111, 0xff], &mut out),
            Err(HuffmanError::Padding)
        );
        // EOS itself, thirty ones then two padding ones.
        assert_eq!(
            decode(&[0xff, 0xff, 0xff, 0xff], &mut out),
            Err(HuffmanError::Eos)
        );
        // The empty string is empty.
        assert_eq!(decode(&[], &mut out), Ok(0));
        // A string longer than the buffer.
        assert_eq!(
            decode(&[0x00, 0x00, 0x00], &mut out[..2]),
            Err(HuffmanError::TooLong)
        );
        // Encoding refuses a short buffer and writes nothing past it.
        assert_eq!(encode(b"www.example.com", &mut out), Err(TooSmall));
    }
}
