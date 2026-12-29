//! Context maps and previous-byte classes, RFC 7932 §7.
use crate::{code::Codes, Arena, Bits, Invalid, Read};

pub(super) struct Map<'a> {
    pub trees: usize,
    values: &'a [u16],
}
impl<'a> Map<'a> {
    pub fn index(&self, slot: usize) -> Read<usize> {
        if self.trees == 1 {
            return Ok(0);
        }
        self.values
            .get(slot)
            .copied()
            .map(usize::from)
            .ok_or(Invalid)
    }
    pub fn parse(bits: &mut Bits, arena: &mut Arena<'a>, size: usize) -> Read<Self> {
        let trees = bits.count()?;
        if trees == 1 {
            return Ok(Self { trees, values: &[] });
        }
        if trees > size {
            return Err(Invalid);
        }
        bits.charge(size)?;
        let values = arena.take(size)?;
        let rle = if bits.get(1)? == 0 {
            0
        } else {
            bits.get(4)? + 1
        };
        let mut temp = [0u16; 16 + 256 + 16];
        let codes = Codes::parse(bits, &mut Arena(&mut temp), 1, trees + rle)?;
        let mut rest = &mut values[..];
        while !rest.is_empty() {
            let code = codes.symbol(bits, 0)?;
            let (n, value) = if code <= rle {
                ((1 << code) + bits.get(code)?, 0)
            } else {
                (1, code - rle)
            };
            let (run, tail) = rest.split_at_mut_checked(n).ok_or(Invalid)?;
            run.fill(value as u16);
            rest = tail;
        }
        if bits.get(1)? != 0 {
            let mut order: [u16; 256] = core::array::from_fn(|i| i as u16);
            for slot in values.iter_mut() {
                let index = *slot as usize;
                bits.charge(index)?;
                let prefix = order.get_mut(..=index).ok_or(Invalid)?;
                *slot = *prefix.last().ok_or(Invalid)?;
                prefix.rotate_right(1);
            }
        }
        let mut seen = [false; 256];
        for &index in values.iter() {
            *seen.get_mut(index as usize).ok_or(Invalid)? = true;
        }
        if !seen.iter().take(trees).all(|&b| b) {
            return Err(Invalid);
        }
        Ok(Self { trees, values })
    }
}

pub(super) fn literal(mode: u16, history: &[u8]) -> usize {
    let mut bytes = history.iter().rev().copied();
    let p = bytes.next().unwrap_or(0);
    let q = bytes.next().unwrap_or(0);
    match mode {
        0 => (p & 63) as usize,
        1 => (p >> 2) as usize,
        2 => (first(p) | second(q)) as usize,
        _ => ((signed(p) << 3) | signed(q)) as usize,
    }
}

fn first(b: u8) -> u8 {
    match b {
        9 | 10 | 13 => 4,
        0..=31 | 127 => 0,
        b' ' => 8,
        b'"' | b'\'' => 16,
        b'%' => 20,
        b'(' | b'<' | b'[' | b'{' => 24,
        b')' | b'>' | b']' | b'}' => 28,
        b',' | b':' | b';' => 32,
        b'.' => 36,
        b'=' => 40,
        b'0'..=b'9' => 44,
        b'A' | b'E' | b'I' | b'O' | b'U' => 48,
        b'A'..=b'Z' => 52,
        b'a' | b'e' | b'i' | b'o' | b'u' => 56,
        b'a'..=b'z' => 60,
        128..=191 => b & 1,
        192.. => 2 | (b & 1),
        _ => 12,
    }
}
fn second(b: u8) -> u8 {
    match b {
        0..=32 | 127..=223 => 0,
        b'0'..=b'9' | b'A'..=b'Z' | 224.. => 2,
        b'a'..=b'z' => 3,
        _ => 1,
    }
}
fn signed(b: u8) -> u8 {
    match b {
        0 => 0,
        1..=15 => 1,
        16..=63 => 2,
        64..=127 => 3,
        128..=191 => 4,
        192..=239 => 5,
        240..=254 => 6,
        255 => 7,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc_lookup_checksums() {
        for (model, digest) in [
            (first as fn(u8) -> u8, 0x8e91efb7),
            (second, 0xd01a32f4),
            (signed, 0x0dd7a0d6),
        ] {
            let table: [u8; 256] = core::array::from_fn(|i| model(i as u8));
            assert_eq!(crate::crc32::crc32(&table), digest);
        }
    }
}
