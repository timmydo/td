//! CMaps (DESIGN.md §6.4): an embedded encoding's codespace and CID
//! mappings, and a `/ToUnicode` map's destinations, read from the PostScript
//! subset ISO 32000-2 §9.7.5 and §9.10.3 use, one token at a time.

use crate::lex::{Lexer, Token};
use crate::store::decode_hex;
use crate::{Effort, Error};
use td_alloc::{Budget, BudgetVec};

/// A code of one to four bytes, big-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Code {
    pub(crate) len: u8,
    pub(crate) value: u32,
}

/// A hex string as a code; none past four bytes or of none.
pub(crate) fn code_of(hex: &[u8]) -> Option<Code> {
    let mut value = 0u32;
    let mut len = 0u8;
    let mut over = false;
    decode_hex(hex, &mut |b| match len {
        4 => over = true,
        _ => {
            value = value << 8 | u32::from(b);
            len += 1;
        }
    });
    (len > 0 && !over).then_some(Code { len, value })
}

/// A destination's UTF-16BE units: the first sixteen, which hold any
/// text a code keeps (sixteen bytes of UTF-8 take at most sixteen
/// units), and whether there were more.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Units {
    units: [u16; 16],
    count: u8,
    cut: bool,
}

pub(crate) fn units_of(hex: &[u8]) -> Units {
    let mut out = Units {
        units: [0; 16],
        count: 0,
        cut: false,
    };
    let mut high = None;
    decode_hex(hex, &mut |b| match high.take() {
        None => high = Some(b),
        Some(h) => match out.units.get_mut(usize::from(out.count)) {
            Some(slot) => {
                *slot = u16::from_be_bytes([h, b]);
                out.count += 1;
            }
            None => out.cut = true,
        },
    });
    out
}

impl Units {
    /// The units, the last raised by `offset` as a bfrange's destinations
    /// are; one cut short is not raised, its last unit not being the
    /// destination's.
    pub(crate) fn raised(&self, offset: u32) -> impl Iterator<Item = u16> + '_ {
        let last = usize::from(self.count).saturating_sub(1);
        let raise = !self.cut;
        self.units
            .iter()
            .take(usize::from(self.count))
            .enumerate()
            .map(move |(i, &u)| match (raise, i == last) {
                (true, true) => u.wrapping_add(offset as u16),
                _ => u,
            })
    }
}

/// One entry of a CMap, as it is read.
pub(crate) enum Entry {
    /// A codespace range.
    Space(Code, Code),
    /// Codes `lo..=hi` to CIDs from `cid` on.
    Cid(Code, Code, u32),
    /// Codes `lo..=hi` to text from `dst`, its last unit counting up;
    /// `reach` is the last code of the entry it came from: a `bfrange`
    /// array's, for one of its codes.
    Text(Code, Code, Units, u32),
    /// `usecmap`: a CMap this one builds on, which this reader does not
    /// read.
    Uses,
}

/// Reads a CMap's entries, handing each to `entry`. A malformed entry
/// ends its list.
pub(crate) fn read(
    bytes: &[u8],
    effort: &mut Effort,
    entry: &mut dyn FnMut(Entry, &mut Effort) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut lexer = Lexer::new(bytes, 0);
    loop {
        match lexer.next(effort)? {
            Token::Eof => return Ok(()),
            Token::Keyword(b"usecmap") => entry(Entry::Uses, effort)?,
            Token::Keyword(b"begincodespacerange") => {
                while let Token::Hex(lo) = lexer.next(effort)? {
                    let Token::Hex(hi) = lexer.next(effort)? else {
                        break;
                    };
                    if let (Some(lo), Some(hi)) = (code_of(lo), code_of(hi)) {
                        if lo.len == hi.len {
                            entry(Entry::Space(lo, hi), effort)?;
                        }
                    }
                }
            }
            Token::Keyword(b"begincidchar") => {
                while let Token::Hex(src) = lexer.next(effort)? {
                    let Token::Int(cid) = lexer.next(effort)? else {
                        break;
                    };
                    if let (Some(src), Ok(cid)) = (code_of(src), u32::try_from(cid)) {
                        entry(Entry::Cid(src, src, cid), effort)?;
                    }
                }
            }
            Token::Keyword(b"begincidrange") => {
                while let Token::Hex(lo) = lexer.next(effort)? {
                    let Token::Hex(hi) = lexer.next(effort)? else {
                        break;
                    };
                    let Token::Int(cid) = lexer.next(effort)? else {
                        break;
                    };
                    if let (Some(lo), Some(hi), Ok(cid)) =
                        (code_of(lo), code_of(hi), u32::try_from(cid))
                    {
                        if lo.len == hi.len && lo.value <= hi.value {
                            entry(Entry::Cid(lo, hi, cid), effort)?;
                        }
                    }
                }
            }
            Token::Keyword(b"beginbfchar") => {
                while let Token::Hex(src) = lexer.next(effort)? {
                    // A destination may be a glyph name, which gives no
                    // text here.
                    match lexer.next(effort)? {
                        Token::Hex(dst) => {
                            if let Some(src) = code_of(src) {
                                entry(Entry::Text(src, src, units_of(dst), src.value), effort)?;
                            }
                        }
                        Token::Name(_) => {}
                        _ => break,
                    }
                }
            }
            Token::Keyword(b"beginbfrange") => {
                while let Token::Hex(lo) = lexer.next(effort)? {
                    let Token::Hex(hi) = lexer.next(effort)? else {
                        break;
                    };
                    let range = match (code_of(lo), code_of(hi)) {
                        (Some(lo), Some(hi)) if lo.len == hi.len => Some((lo, hi)),
                        _ => None,
                    };
                    match lexer.next(effort)? {
                        Token::Hex(dst) => {
                            if let Some((lo, hi)) = range.filter(|(lo, hi)| lo.value <= hi.value) {
                                entry(Entry::Text(lo, hi, units_of(dst), hi.value), effort)?;
                            }
                        }
                        // One destination a code, to `hi` and no further;
                        // a name, which gives no text, keeps its place.
                        Token::ArrayOpen => {
                            let mut next = range.map(|(lo, _)| lo);
                            loop {
                                let dst = match lexer.next(effort)? {
                                    Token::Hex(dst) => Some(dst),
                                    Token::Name(_) => None,
                                    _ => break,
                                };
                                if let (Some(code), Some((_, hi)), Some(dst)) = (next, range, dst) {
                                    if code.value <= hi.value {
                                        entry(
                                            Entry::Text(code, code, units_of(dst), hi.value),
                                            effort,
                                        )?;
                                    }
                                }
                                next = next.and_then(|c| {
                                    Some(Code {
                                        len: c.len,
                                        value: c.value.checked_add(1)?,
                                    })
                                });
                            }
                        }
                        _ => break,
                    }
                }
            }
            _ => {}
        }
    }
}

/// A range of codes to something.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Range<T> {
    lo: Code,
    hi: u32,
    /// Its place in the document: a later range overrides an earlier.
    order: u32,
    /// The highest code any range sorted up to this one, of its length,
    /// reaches: where a search back for a range holding a code stops.
    reach: u32,
    to: T,
}

/// Ranges looked up by code, sorted by length and low code once read.
/// Ranges may overlap, as a `cidchar` inside a `cidrange` or a `/W` entry
/// inside a range does: the one given last that holds a code is its.
pub(crate) struct Ranges<T> {
    ranges: BudgetVec<Range<T>>,
}

impl<T: Copy> Ranges<T> {
    pub(crate) fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Ranges {
            ranges: BudgetVec::new(budget)?,
        })
    }

    pub(crate) fn put(&mut self, lo: Code, hi: u32, to: T) -> Result<(), Error> {
        let order = u32::try_from(self.ranges.len()).unwrap_or(u32::MAX);
        self.ranges.try_push(Range {
            lo,
            hi,
            order,
            reach: hi,
            to,
        })?;
        Ok(())
    }

    /// Sorts the ranges once they are all read, and marks how far those
    /// before each reach; charged as work.
    pub(crate) fn order(&mut self, effort: &mut Effort) -> Result<(), Error> {
        let n = self.ranges.len();
        effort.charge_len(n.saturating_mul(usize::BITS as usize))?;
        self.ranges.sort_unstable_by_key(|r| (r.lo, r.order));
        let mut reach: Option<(u8, u32)> = None;
        for range in self.ranges.iter_mut() {
            let before = match reach {
                Some((len, r)) if len == range.lo.len => r.max(range.hi),
                _ => range.hi,
            };
            range.reach = before;
            reach = Some((range.lo.len, before));
        }
        Ok(())
    }

    /// The range given last that holds `code`, and the code's offset into
    /// it: the ranges at or below it are searched back while any before
    /// them can still reach it, each step charged.
    pub(crate) fn find(&self, code: Code, effort: &mut Effort) -> Result<Option<(T, u32)>, Error> {
        // The search down to the code, its depth charged.
        effort.charge(u64::from(usize::BITS - self.ranges.len().leading_zeros()).max(1))?;
        let mut at = self.ranges.partition_point(|r| r.lo <= code);
        let mut best: Option<&Range<T>> = None;
        while let Some(range) = at.checked_sub(1).and_then(|i| self.ranges.get(i)) {
            if range.lo.len != code.len || range.reach < code.value {
                break;
            }
            effort.charge(1)?;
            if code.value <= range.hi && best.is_none_or(|b| range.order > b.order) {
                best = Some(range);
            }
            at -= 1;
        }
        Ok(best.map(|r| (r.to, code.value - r.lo.value)))
    }
}

/// The codespace: ranges of one to four bytes, each byte within its
/// position's bounds (ISO 32000-2 §9.7.6.2).
pub(crate) struct Codespace {
    ranges: BudgetVec<([u8; 4], [u8; 4], u8)>,
}

impl Codespace {
    pub(crate) fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Codespace {
            ranges: BudgetVec::new(budget)?,
        })
    }

    /// Adds a range; one inverted at any byte holds nothing and is not
    /// kept.
    pub(crate) fn put(&mut self, lo: Code, hi: Code) -> Result<(), Error> {
        let n = usize::from(lo.len);
        let bytes = |c: Code| {
            let mut out = [0u8; 4];
            let be = c.value.to_be_bytes();
            for (i, slot) in out.iter_mut().take(n).enumerate() {
                *slot = be.get(4 - n + i).copied().unwrap_or(0);
            }
            out
        };
        let (lo, hi) = (bytes(lo), bytes(hi));
        if lo.iter().zip(hi.iter()).take(n).any(|(l, h)| l > h) {
            return Ok(());
        }
        self.ranges.try_push((lo, hi, n as u8))?;
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.ranges.len()
    }

    /// The next code in `bytes` and whether the codespace holds it: the
    /// shortest prefix a range holds; with none, as many bytes as the
    /// range matching most leading bytes (the shortest such) is long,
    /// never past `bytes`, which map to nothing (§9.7.6.3).
    pub(crate) fn next(&self, bytes: &[u8]) -> (Code, bool) {
        // How many leading bytes of `bytes` a range holds.
        let matched = |range: &([u8; 4], [u8; 4], u8)| {
            (0..usize::from(range.2))
                .take_while(|&i| match (bytes.get(i), range.0.get(i), range.1.get(i)) {
                    (Some(b), Some(lo), Some(hi)) => lo <= b && b <= hi,
                    _ => false,
                })
                .count()
        };
        let value = |n: usize| {
            bytes
                .iter()
                .take(n)
                .fold(0u32, |v, &b| v << 8 | u32::from(b))
        };
        let code = |n: usize| Code {
            len: n as u8,
            value: value(n),
        };
        // One pass: the shortest range holding a prefix, and the shortest
        // of those matching the most leading bytes.
        let mut held: Option<usize> = None;
        let mut partial: Option<(usize, usize)> = None;
        for range in self.ranges.iter() {
            let (m, len) = (matched(range), usize::from(range.2));
            if m == len {
                held = Some(held.map_or(len, |h| h.min(len)));
            } else if partial.is_none_or(|(pm, pl)| m > pm || (m == pm && len < pl)) {
                partial = Some((m, len));
            }
        }
        if let Some(n) = held {
            return (code(n), true);
        }
        let n = partial.map_or(1, |(_, len)| len).min(bytes.len()).max(1);
        (code(n), false)
    }
}
