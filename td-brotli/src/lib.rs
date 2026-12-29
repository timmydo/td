//! RFC 7932 decoding with caller-owned storage.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

/// A scratch area this large admits any standard stream.
pub const SCRATCH_WORDS: usize =
    3 * (16 + 258 + 16 + 26) + 256 * (1 + 64 + 4 + 3 * 16 + 256 + 704 + 520);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    Truncated,
    Invalid,
    Output,
    Scratch,
    Work,
}

mod block;
mod code;
mod dictionary;

type Read<T> = Result<T, Error>;
use Error::{Invalid, Truncated};

/// Decode exactly one RFC 7932 stream. Return bytes written. Ignore
/// partial output on failure. Scratch can be reused without clearing.
/// See DESIGN.md for the work units charged against this one stream.
pub fn decode(input: &[u8], output: &mut [u8], scratch: &mut [u16], work: usize) -> Read<usize> {
    let mut bits = Bits {
        bytes: input,
        shift: 0,
        work,
    };
    let window = match bits.get(1)? {
        0 => 16,
        _ => match bits.get(3)? {
            0 => match bits.get(3)? {
                0 => 17,
                1 => return Err(Invalid),
                k => 8 + k,
            },
            k => 17 + k,
        },
    };
    let mut stream = block::Stream {
        window: (1 << window) - 16,
        recent: [4, 11, 15, 16],
        written: 0,
    };
    loop {
        bits.charge(1)?;
        let last = bits.get(1)? != 0;
        if last && bits.get(1)? != 0 {
            break;
        }
        let n = bits.get(2)?;
        if n == 3 {
            if bits.get(1)? != 0 {
                return Err(Invalid);
            }
            let width = bits.get(2)? * 8;
            let size = if width == 0 {
                0
            } else {
                bits.size(width, 8, 8)?
            };
            bits.charge(size)?;
            bits.bytes(size)?;
        } else {
            let size = bits.size(16 + n * 4, 16, 4)?;
            let end = stream.written.checked_add(size).ok_or(Error::Output)?;
            let out = output.get_mut(..end).ok_or(Error::Output)?;
            bits.charge(size)?;
            if !last && bits.get(1)? != 0 {
                out.get_mut(stream.written..)
                    .ok_or(Invalid)?
                    .copy_from_slice(bits.bytes(size)?);
                stream.written = end;
            } else {
                stream.compressed(&mut bits, out, scratch)?;
            }
        }
        if last {
            break;
        }
    }
    bits.bytes(0)?;
    if !bits.bytes.is_empty() {
        return Err(Invalid);
    }
    Ok(stream.written)
}

struct Bits<'a> {
    bytes: &'a [u8],
    shift: usize,
    work: usize,
}
impl<'a> Bits<'a> {
    fn charge(&mut self, n: usize) -> Read<()> {
        self.work = self.work.checked_sub(n).ok_or(Error::Work)?;
        Ok(())
    }
    // Fields have at most 24 bits. Keep the cursor within the first byte.
    fn get(&mut self, mut n: usize) -> Read<usize> {
        let mut value = 0;
        let mut have = 0;
        while n > 0 {
            let (&byte, after) = self.bytes.split_first().ok_or(Truncated)?;
            let take = n.min(8 - self.shift);
            value |= (((byte as usize) >> self.shift) & ((1 << take) - 1)) << have;
            self.shift += take;
            if self.shift == 8 {
                self.shift = 0;
                self.bytes = after;
            }
            have += take;
            n -= take;
        }
        Ok(value)
    }
    fn bytes(&mut self, n: usize) -> Read<&'a [u8]> {
        if self.shift > 0 && self.get(8 - self.shift)? != 0 {
            return Err(Invalid);
        }
        let (part, tail) = self.bytes.split_at_checked(n).ok_or(Truncated)?;
        self.bytes = tail;
        Ok(part)
    }
    fn size(&mut self, width: usize, min: usize, step: usize) -> Read<usize> {
        let minus = self.get(width)?;
        if width > min && minus >> (width - step) == 0 {
            return Err(Invalid);
        }
        Ok(minus + 1)
    }
    fn count(&mut self) -> Read<usize> {
        if self.get(1)? == 0 {
            return Ok(1);
        }
        let k = self.get(3)?;
        Ok(1 + (1 << k) + self.get(k)?)
    }
}

// Partition the caller's scratch afresh at each meta-block.
struct Arena<'a>(&'a mut [u16]);
impl<'a> Arena<'a> {
    fn take(&mut self, n: usize) -> Read<&'a mut [u16]> {
        let (space, tail) = core::mem::take(&mut self.0)
            .split_at_mut_checked(n)
            .ok_or(Error::Scratch)?;
        self.0 = tail;
        Ok(space)
    }
}

#[cfg(test)]
#[allow(dead_code, clippy::indexing_slicing)]
#[path = "../../engine/src/crc32.rs"]
mod crc32;
