//! IETF RFC 7932 §8, Appendix A and Appendix B (see data/README.md).
use crate::{Invalid, Read};

const DATA: &[u8] = include_bytes!("../data/dictionary.bin");
const DEPTHS: &[usize] = &[
    10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5,
];

pub(super) fn write(length: usize, id: usize, dst: &mut [u8]) -> Read<usize> {
    let i = length.checked_sub(4).ok_or(Invalid)?;
    let depth = *DEPTHS.get(i).ok_or(Invalid)?;
    let offset: usize = DEPTHS
        .iter()
        .take(i)
        .enumerate()
        .map(|(k, &d)| (k + 4) << d)
        .sum();
    let at = offset + length * (id & ((1 << depth) - 1));
    let word = DATA.get(at..at + length).ok_or(Invalid)?;
    let &(prefix, op, suffix) = TRANSFORMS.get(id >> depth).ok_or(Invalid)?;
    let middle = match op {
        3..=11 => word.get((op - 2).min(length)..),
        12..=20 => word.get(..length.saturating_sub(op - 11)),
        _ => Some(word),
    }
    .ok_or(Invalid)?;
    let n = prefix.len() + middle.len() + suffix.len();
    let (start, rest) = dst
        .get_mut(..n)
        .ok_or(Invalid)?
        .split_at_mut_checked(prefix.len())
        .ok_or(Invalid)?;
    let (body, end) = rest.split_at_mut_checked(middle.len()).ok_or(Invalid)?;
    start.copy_from_slice(prefix);
    body.copy_from_slice(middle);
    end.copy_from_slice(suffix);
    if op == 1 || op == 2 {
        ferment(body, op == 2);
    }
    Ok(n)
}

// The format flips selected bits, even for non-UTF-8 byte strings.
fn ferment(mut bytes: &mut [u8], all: bool) {
    while let Some(&first) = bytes.first() {
        let (at, mask) = match first {
            b'a'..=b'z' => (0, 32),
            0..=191 => (0, 0),
            192..=223 => (1, 32),
            _ => (2, 5),
        };
        let Some(byte) = bytes.get_mut(at) else { break };
        *byte ^= mask;
        if !all {
            break;
        }
        let Some(tail) = bytes.get_mut(at + 1..) else {
            break;
        };
        bytes = tail;
    }
}

// Transform IDs are positions. Operations use Appendix B's check values.
const TRANSFORMS: &[(&[u8], usize, &[u8])] = &[
    (b"", 0, b""),
    (b"", 0, b" "),
    (b" ", 0, b" "),
    (b"", 3, b""),
    (b"", 1, b" "),
    (b"", 0, b" the "),
    (b" ", 0, b""),
    (b"s ", 0, b" "),
    (b"", 0, b" of "),
    (b"", 1, b""),
    (b"", 0, b" and "),
    (b"", 4, b""),
    (b"", 12, b""),
    (b", ", 0, b" "),
    (b"", 0, b", "),
    (b" ", 1, b" "),
    (b"", 0, b" in "),
    (b"", 0, b" to "),
    (b"e ", 0, b" "),
    (b"", 0, b"\""),
    (b"", 0, b"."),
    (b"", 0, b"\">"),
    (b"", 0, b"\n"),
    (b"", 14, b""),
    (b"", 0, b"]"),
    (b"", 0, b" for "),
    (b"", 5, b""),
    (b"", 13, b""),
    (b"", 0, b" a "),
    (b"", 0, b" that "),
    (b" ", 1, b""),
    (b"", 0, b". "),
    (b".", 0, b""),
    (b" ", 0, b", "),
    (b"", 6, b""),
    (b"", 0, b" with "),
    (b"", 0, b"'"),
    (b"", 0, b" from "),
    (b"", 0, b" by "),
    (b"", 7, b""),
    (b"", 8, b""),
    (b" the ", 0, b""),
    (b"", 15, b""),
    (b"", 0, b". The "),
    (b"", 2, b""),
    (b"", 0, b" on "),
    (b"", 0, b" as "),
    (b"", 0, b" is "),
    (b"", 18, b""),
    (b"", 12, b"ing "),
    (b"", 0, b"\n\t"),
    (b"", 0, b":"),
    (b" ", 0, b". "),
    (b"", 0, b"ed "),
    (b"", 11, b""),
    (b"", 9, b""),
    (b"", 17, b""),
    (b"", 0, b"("),
    (b"", 1, b", "),
    (b"", 19, b""),
    (b"", 0, b" at "),
    (b"", 0, b"ly "),
    (b" the ", 0, b" of "),
    (b"", 16, b""),
    (b"", 20, b""),
    (b" ", 1, b", "),
    (b"", 1, b"\""),
    (b".", 0, b"("),
    (b"", 2, b" "),
    (b"", 1, b"\">"),
    (b"", 0, b"=\""),
    (b" ", 0, b"."),
    (b".com/", 0, b""),
    (b" the ", 0, b" of the "),
    (b"", 1, b"'"),
    (b"", 0, b". This "),
    (b"", 0, b","),
    (b".", 0, b" "),
    (b"", 1, b"("),
    (b"", 1, b"."),
    (b"", 0, b" not "),
    (b" ", 0, b"=\""),
    (b"", 0, b"er "),
    (b" ", 2, b" "),
    (b"", 0, b"al "),
    (b" ", 2, b""),
    (b"", 0, b"='"),
    (b"", 2, b"\""),
    (b"", 1, b". "),
    (b" ", 0, b"("),
    (b"", 0, b"ful "),
    (b" ", 1, b". "),
    (b"", 0, b"ive "),
    (b"", 0, b"less "),
    (b"", 2, b"'"),
    (b"", 0, b"est "),
    (b" ", 1, b"."),
    (b"", 2, b"\">"),
    (b" ", 0, b"='"),
    (b"", 1, b","),
    (b"", 0, b"ize "),
    (b"", 2, b"."),
    (b"\xc2\xa0", 0, b""),
    (b" ", 0, b","),
    (b"", 1, b"=\""),
    (b"", 2, b"=\""),
    (b"", 0, b"ous "),
    (b"", 2, b", "),
    (b"", 1, b"='"),
    (b" ", 1, b","),
    (b" ", 2, b"=\""),
    (b" ", 2, b", "),
    (b"", 2, b","),
    (b"", 2, b"("),
    (b"", 2, b". "),
    (b" ", 2, b"."),
    (b"", 2, b"='"),
    (b" ", 2, b". "),
    (b" ", 1, b"=\""),
    (b" ", 2, b"='"),
    (b" ", 1, b"='"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crc32::{crc32, Crc32};
    #[test]
    fn rfc_dictionary_and_transform_checksums() {
        assert_eq!(crc32(DATA), 0x5136cb04);
        assert_eq!(
            DEPTHS
                .iter()
                .enumerate()
                .map(|(k, &d)| (k + 4) << d)
                .sum::<usize>(),
            DATA.len()
        );
        let mut crc = Crc32::new();
        let mut bytes = 0;
        for &(before, op, after) in TRANSFORMS {
            crc.update(before);
            crc.update(&[0, op as u8]);
            crc.update(after);
            crc.update(&[0]);
            bytes += before.len() + 3 + after.len();
        }
        assert_eq!(bytes, 648);
        assert_eq!(crc.finalize(), 0x3d965f81);
    }
}
