//! Canonical prefix codes, RFC 7932 §3.
use crate::{Arena, Bits, Invalid, Read};

// A leaf count for each length 0..15, then symbols in code order.
// A single leaf at length zero consumes no bits.
pub(super) struct Codes<'a> {
    table: &'a [u16],
    stride: usize,
}

impl<'a> Codes<'a> {
    pub fn parse(
        bits: &mut Bits,
        arena: &mut Arena<'a>,
        count: usize,
        alphabet: usize,
    ) -> Read<Self> {
        let stride = 16 + alphabet;
        let size = count * stride;
        bits.charge(size)?;
        let table = arena.take(size)?;
        for tree in table.chunks_exact_mut(stride) {
            parse(bits, tree, alphabet)?;
        }
        Ok(Self { table, stride })
    }
    pub fn symbol(&self, bits: &mut Bits, tree: usize) -> Read<usize> {
        symbol(
            bits,
            self.table
                .chunks_exact(self.stride)
                .nth(tree)
                .ok_or(Invalid)?,
        )
    }
}
fn symbol(bits: &mut Bits, table: &[u16]) -> Read<usize> {
    let (counts, values) = table.split_at_checked(16).ok_or(Invalid)?;
    let mut path = 0;
    let mut at = 0;
    for (len, &count) in counts.iter().enumerate() {
        if len != 0 {
            path = 2 * path + bits.get(1)?;
        }
        let leaves = count as usize;
        if path < leaves {
            return Ok(*values.get(at + path).ok_or(Invalid)? as usize);
        }
        path -= leaves;
        at += leaves;
    }
    Err(Invalid)
}

fn parse(bits: &mut Bits, table: &mut [u16], alphabet: usize) -> Read<()> {
    let skip = bits.get(2)?;
    let mut storage = [0u8; 704];
    let lengths = storage.get_mut(..alphabet).ok_or(Invalid)?;
    if skip == 1 {
        let n = bits.get(2)? + 1;
        let width = alphabet.next_power_of_two().trailing_zeros() as usize;
        let mut symbols = [0usize; 4];
        let symbols = symbols.get_mut(..n).ok_or(Invalid)?;
        for entry in symbols.iter_mut() {
            *entry = bits.get(width)?;
        }
        let shape: &[u8] = match n {
            1 => &[1],
            2 => &[1, 1],
            3 => &[1, 2, 2],
            _ if bits.get(1)? == 0 => &[2, 2, 2, 2],
            _ => &[1, 2, 3, 3],
        };
        for (&index, &len) in symbols.iter().zip(shape) {
            let slot = lengths.get_mut(index).ok_or(Invalid)?;
            if *slot != 0 {
                return Err(Invalid);
            }
            *slot = len;
        }
    } else {
        complex(bits, lengths, skip)?;
    }
    build(table, lengths)
}

// Stable counting sort orders equal lengths by symbol.
fn build(table: &mut [u16], lengths: &[u8]) -> Read<()> {
    let (counts, symbols) = table.split_at_mut_checked(16).ok_or(Invalid)?;
    counts.fill(0);
    for &len in lengths {
        if len != 0 {
            *counts.get_mut(len as usize).ok_or(Invalid)? += 1;
        }
    }
    let mut offsets = [0usize; 16];
    let mut n = 0;
    for (offset, &count) in offsets.iter_mut().zip(counts.iter()) {
        *offset = n;
        n += count as usize;
    }
    if n == 0 {
        return Err(Invalid);
    }
    if n == 1 {
        counts.fill(0);
        *counts.first_mut().ok_or(Invalid)? = 1;
    }
    for (index, &len) in lengths.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let at = offsets.get_mut(len as usize).ok_or(Invalid)?;
        *symbols.get_mut(*at).ok_or(Invalid)? = index as u16;
        *at += 1;
    }
    Ok(())
}

fn complex(bits: &mut Bits, mut lengths: &mut [u8], skip: usize) -> Read<()> {
    const ORDER: &[usize] = &[1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let mut codes = [0u8; 18];
    let mut slots = 32usize;
    let mut used = 0;
    for &i in ORDER.iter().skip(skip) {
        let len = match bits.get(2)? {
            0 => 0,
            1 => 4,
            2 => 3,
            _ if bits.get(1)? == 0 => 2,
            _ if bits.get(1)? == 0 => 1,
            _ => 5,
        };
        if len > 0 {
            *codes.get_mut(i).ok_or(Invalid)? = len;
            used += 1;
            slots = slots.checked_sub(32 >> len).ok_or(Invalid)?;
            if slots == 0 {
                break;
            }
        }
    }
    if used != 1 && slots != 0 {
        return Err(Invalid);
    }
    let mut table = [0u16; 16 + 18];
    build(&mut table, &codes)?;
    let mut left = 1usize << 15;
    let mut previous = 8;
    let mut repeat = None;
    while left != 0 {
        let value = symbol(bits, &table)?;
        let (len, n) = if value < 16 {
            repeat = None;
            if value != 0 {
                previous = value;
            }
            (value, 1)
        } else {
            let (len, width) = if value == 16 { (previous, 2) } else { (0, 3) };
            let old = match repeat {
                Some((code, count)) if code == value => count,
                _ => 0usize,
            };
            let total = (old.saturating_sub(2) << width) + 3 + bits.get(width)?;
            repeat = Some((value, total));
            (len, total - old)
        };
        let (run, tail) = lengths.split_at_mut_checked(n).ok_or(Invalid)?;
        run.fill(len as u8);
        lengths = tail;
        if len != 0 {
            left = left.checked_sub(n * ((1 << 15) >> len)).ok_or(Invalid)?;
        }
    }
    Ok(())
}
