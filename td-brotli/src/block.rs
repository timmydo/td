//! Compressed meta-blocks, RFC 7932 §§4–10.
use crate::{code::Codes, dictionary, Arena, Bits, Invalid, Read};
mod context;

// Only this state and the caller's output survive a meta-block.
pub(super) struct Stream {
    pub window: usize,
    pub recent: [usize; 4],
    pub written: usize,
}
impl Stream {
    pub fn compressed(&mut self, bits: &mut Bits, out: &mut [u8], scratch: &mut [u16]) -> Read<()> {
        let arena = &mut Arena(scratch);
        let mut literals = Switch::parse(bits, arena)?;
        let mut commands = Switch::parse(bits, arena)?;
        let mut distances = Switch::parse(bits, arena)?;
        let postfix = bits.get(2)?;
        let direct = bits.get(4)? << postfix;
        let modes = arena.take(literals.types)?;
        for mode in modes.iter_mut() {
            *mode = bits.get(2)? as u16;
        }
        let lit = context::Map::parse(bits, arena, 64 * literals.types)?;
        let dist = context::Map::parse(bits, arena, 4 * distances.types)?;
        let literal = Codes::parse(bits, arena, lit.trees, 256)?;
        let command = Codes::parse(bits, arena, commands.types, 704)?;
        let distance = Codes::parse(bits, arena, dist.trees, 16 + direct + (48 << postfix))?;
        while self.written < out.len() {
            bits.charge(1)?;
            let tree = commands.next(bits)?;
            let op = command.symbol(bits, tree)?;
            let (insert, copy) = lengths(bits, op)?;
            if insert > out.len() - self.written {
                return Err(Invalid);
            }
            for _ in 0..insert {
                let block = literals.next(bits)?;
                let mode = *modes.get(block).ok_or(Invalid)?;
                let cid = context::literal(mode, out.get(..self.written).ok_or(Invalid)?);
                let tree = lit.index(64 * block + cid)?;
                *out.get_mut(self.written).ok_or(Invalid)? = literal.symbol(bits, tree)? as u8;
                self.written += 1;
            }
            if self.written == out.len() {
                break;
            }
            let code = if op < 128 {
                0
            } else {
                let block = distances.next(bits)?;
                let tree = dist.index(4 * block + (copy - 2).min(3))?;
                distance.symbol(bits, tree)?
            };
            let back = self.distance(bits, code, direct, postfix)?;
            let history = self.written.min(self.window);
            if back > history {
                let dst = out.get_mut(self.written..).ok_or(Invalid)?;
                self.written += dictionary::write(copy, back - history - 1, dst)?;
            } else {
                if code != 0 {
                    self.recent.rotate_right(1);
                    *self.recent.first_mut().ok_or(Invalid)? = back;
                }
                if copy > out.len() - self.written {
                    return Err(Invalid);
                }
                // The source may include the bytes copied earlier in this run.
                for _ in 0..copy {
                    let byte = *out.get(self.written - back).ok_or(Invalid)?;
                    *out.get_mut(self.written).ok_or(Invalid)? = byte;
                    self.written += 1;
                }
            }
        }
        literals.finish()?;
        commands.finish()?;
        distances.finish()
    }
    fn distance(&self, bits: &mut Bits, code: usize, direct: usize, postfix: usize) -> Read<usize> {
        if code < 4 {
            return self.recent.get(code).copied().ok_or(Invalid);
        }
        if code < 16 {
            let base = *self.recent.get((code - 4) / 6).ok_or(Invalid)?;
            let delta = 1 + ((code - 4) % 6) / 2;
            return if code & 1 == 1 {
                Ok(base + delta)
            } else {
                base.checked_sub(delta).filter(|&d| d != 0).ok_or(Invalid)
            };
        }
        if code < 16 + direct {
            return Ok(code - 15);
        }
        let x = code - 16 - direct;
        let hi = x >> postfix;
        let lo = x & ((1 << postfix) - 1);
        let width = 1 + (hi >> 1);
        let start = ((2 + (hi & 1)) << width) - 4;
        Ok(((start + bits.get(width)?) << postfix) + lo + direct + 1)
    }
}

fn length(bits: &mut Bits, ranges: &[(usize, usize)], code: usize) -> Read<usize> {
    let &(base, width) = ranges.get(code).ok_or(Invalid)?;
    Ok(base + bits.get(width)?)
}

fn lengths(bits: &mut Bits, op: usize) -> Read<(usize, usize)> {
    const GROUPS: &[(usize, usize)] = &[
        (0, 0),
        (0, 8),
        (0, 0),
        (0, 8),
        (8, 0),
        (8, 8),
        (0, 16),
        (16, 0),
        (8, 16),
        (16, 8),
        (16, 16),
    ];
    const INSERT: &[(usize, usize)] = &[
        (0, 0),
        (1, 0),
        (2, 0),
        (3, 0),
        (4, 0),
        (5, 0),
        (6, 1),
        (8, 1),
        (10, 2),
        (14, 2),
        (18, 3),
        (26, 3),
        (34, 4),
        (50, 4),
        (66, 5),
        (98, 5),
        (130, 6),
        (194, 7),
        (322, 8),
        (578, 9),
        (1090, 10),
        (2114, 12),
        (6210, 14),
        (22594, 24),
    ];
    const COPY: &[(usize, usize)] = &[
        (2, 0),
        (3, 0),
        (4, 0),
        (5, 0),
        (6, 0),
        (7, 0),
        (8, 0),
        (9, 0),
        (10, 1),
        (12, 1),
        (14, 2),
        (18, 2),
        (22, 3),
        (30, 3),
        (38, 4),
        (54, 4),
        (70, 5),
        (102, 5),
        (134, 6),
        (198, 7),
        (326, 8),
        (582, 9),
        (1094, 10),
        (2118, 24),
    ];
    let &(i, c) = GROUPS.get(op >> 6).ok_or(Invalid)?;
    Ok((
        length(bits, INSERT, i + ((op >> 3) & 7))?,
        length(bits, COPY, c + (op & 7))?,
    ))
}

struct Switch<'a> {
    types: usize,
    pair: Option<(Codes<'a>, Codes<'a>)>,
    previous: usize,
    current: usize,
    left: usize,
    seen: [bool; 256],
}
impl<'a> Switch<'a> {
    fn parse(bits: &mut Bits, arena: &mut Arena<'a>) -> Read<Self> {
        let types = bits.count()?;
        let (pair, left) = if types == 1 {
            (None, 0)
        } else {
            let kind = Codes::parse(bits, arena, 1, types + 2)?;
            let count = Codes::parse(bits, arena, 1, 26)?;
            let left = count.block_size(bits)?;
            (Some((kind, count)), left)
        };
        let mut seen = [false; 256];
        *seen.first_mut().ok_or(Invalid)? = true;
        Ok(Self {
            types,
            pair,
            previous: 1,
            current: 0,
            left,
            seen,
        })
    }
    fn next(&mut self, bits: &mut Bits) -> Read<usize> {
        let Some((kind, count)) = &self.pair else {
            return Ok(0);
        };
        if self.left == 0 {
            let next = match kind.symbol(bits, 0)? {
                0 => self.previous,
                1 => (self.current + 1) % self.types,
                k => k - 2,
            };
            self.previous = self.current;
            self.current = next;
            *self.seen.get_mut(next).ok_or(Invalid)? = true;
            self.left = count.block_size(bits)?;
        }
        self.left -= 1;
        Ok(self.current)
    }
    fn finish(self) -> Read<()> {
        if self.seen.iter().take(self.types).all(|&b| b) {
            Ok(())
        } else {
            Err(Invalid)
        }
    }
}
impl Codes<'_> {
    fn block_size(&self, bits: &mut Bits) -> Read<usize> {
        const COUNTS: &[(usize, usize)] = &[
            (1, 2),
            (5, 2),
            (9, 2),
            (13, 2),
            (17, 3),
            (25, 3),
            (33, 3),
            (41, 3),
            (49, 4),
            (65, 4),
            (81, 4),
            (97, 4),
            (113, 5),
            (145, 5),
            (177, 5),
            (209, 5),
            (241, 6),
            (305, 6),
            (369, 7),
            (497, 8),
            (753, 9),
            (1265, 10),
            (2289, 11),
            (4337, 12),
            (8433, 13),
            (16625, 24),
        ];
        let code = self.symbol(bits, 0)?;
        length(bits, COUNTS, code)
    }
}
