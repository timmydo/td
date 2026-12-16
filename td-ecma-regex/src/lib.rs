//! ECMAScript §22.2 patterns over possibly ill-formed UTF-16.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod compile;
mod sets;
mod vm;

use sets::Test;
use td_alloc::{BudgetError, BudgetVec};
pub use vm::Scratch;

pub const MAX_PATTERN: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Syntax,
    TooLong,
    Storage(BudgetError),
    Fuel,
    InvalidState,
}
impl From<BudgetError> for Error {
    fn from(e: BudgetError) -> Self {
        Self::Storage(e)
    }
}
type R<T> = Result<T, Error>;
type Fuel<'a> = &'a mut dyn FnMut() -> bool;
fn step(fuel: Fuel<'_>) -> R<()> {
    if fuel() {
        Ok(())
    } else {
        Err(Error::Fuel)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flags(pub u8);
impl Flags {
    pub const HAS_INDICES: u8 = 1;
    pub const GLOBAL: u8 = 2;
    pub const IGNORE_CASE: u8 = 4;
    pub const MULTILINE: u8 = 8;
    pub const DOT_ALL: u8 = 16;
    pub const UNICODE: u8 = 32;
    pub const UNICODE_SETS: u8 = 64;
    pub const STICKY: u8 = 128;

    pub fn parse(units: impl IntoIterator<Item = u16>) -> R<Self> {
        let mut bits = 0;
        for u in units {
            let bit =
                Self::bit(char::from_u32(u.into()).ok_or(Error::Syntax)?).ok_or(Error::Syntax)?;
            if bits & bit != 0 {
                return Err(Error::Syntax);
            }
            bits |= bit;
        }
        Self(bits).validate()
    }
    pub fn bit(c: char) -> Option<u8> {
        Some(match c {
            'd' => Self::HAS_INDICES,
            'g' => Self::GLOBAL,
            'i' => Self::IGNORE_CASE,
            'm' => Self::MULTILINE,
            's' => Self::DOT_ALL,
            'u' => Self::UNICODE,
            'v' => Self::UNICODE_SETS,
            'y' => Self::STICKY,
            _ => return None,
        })
    }
    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
    fn validate(self) -> R<Self> {
        if self.has(Self::UNICODE) && self.has(Self::UNICODE_SETS) {
            Err(Error::Syntax)
        } else {
            Ok(self)
        }
    }
    pub fn full_unicode(self) -> bool {
        self.has(Self::UNICODE | Self::UNICODE_SETS)
    }
    fn canonical(self, c: u32) -> R<u32> {
        if !self.has(Self::IGNORE_CASE) {
            return Ok(c);
        }
        let Some(ch) = char::from_u32(c) else {
            return Ok(c);
        };
        if self.full_unicode() {
            return Ok(td_unicode::simple_fold(ch)
                .map_err(|_| Error::InvalidState)?
                .into());
        }
        let upper = td_unicode::full_uppercase(ch).map_err(|_| Error::InvalidState)?;
        let mut chars = upper.iter();
        let mapped = chars.next().ok_or(Error::InvalidState)?;
        Ok(
            if chars.len() != 0 || mapped.len_utf16() != 1 || (mapped.is_ascii() && !ch.is_ascii())
            {
                c
            } else {
                mapped.into()
            },
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Text<'a> {
    Latin1(&'a [u8]),
    Utf16(&'a [u16]),
}
impl Text<'_> {
    fn len(self) -> usize {
        match self {
            Self::Latin1(t) => t.len(),
            Self::Utf16(t) => t.len(),
        }
    }
    fn unit(self, i: usize) -> Option<u32> {
        match self {
            Self::Latin1(t) => t.get(i).copied().map(u32::from),
            Self::Utf16(t) => t.get(i).copied().map(u32::from),
        }
    }
    fn read(self, at: usize, rev: bool, unicode: bool) -> Option<(u32, usize)> {
        let i = if rev { at.checked_sub(1)? } else { at };
        let a = self.unit(i)?;
        let next = if rev { i } else { i + 1 };
        if unicode && (0xd800..=0xdfff).contains(&a) {
            if rev {
                if let Some(pair) = i
                    .checked_sub(1)
                    .and_then(|j| self.unit(j))
                    .and_then(|b| pair(b, a))
                {
                    return Some((pair, i - 1));
                }
            } else if let Some(pair) = self.unit(next).and_then(|b| pair(a, b)) {
                return Some((pair, next + 1));
            }
        }
        Some((a, next))
    }
    /// AdvanceStringIndex, also advancing beyond the end on an empty match.
    pub fn advance(self, at: usize, unicode: bool) -> usize {
        self.read(at, false, unicode)
            .map_or_else(|| at.saturating_add(1), |(_, next)| next)
    }
}
fn pair(a: u32, b: u32) -> Option<u32> {
    if (0xd800..0xdc00).contains(&a) && (0xdc00..0xe000).contains(&b) {
        Some(0x10000 + ((a - 0xd800) << 10) + (b - 0xdc00))
    } else {
        None
    }
}
fn line(c: u32) -> bool {
    matches!(c, 10 | 13 | 0x2028 | 0x2029)
}
fn word(c: u32) -> bool {
    matches!(c,48..=57|65..=90|95|97..=122)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}
impl Span {
    fn slice<T>(self, data: &[T]) -> R<&[T]> {
        data.get(self.start..self.end).ok_or(Error::InvalidState)
    }
}
#[derive(Clone, Copy)]
struct Name {
    slot: usize,
    text: Span,
}

type Pc = Option<usize>;
#[derive(Clone, Copy)]
enum Group {
    Plain,
    Capture(usize),
    Look { positive: bool, behind: bool },
}
#[derive(Clone, Copy)]
enum Op {
    Split(Pc, Pc),
    Group(Group, Pc),
    Begin,
    End,
    Boundary(bool),
    Dot,
    Char(u32),
    Set(Span, Span),
    Ref(usize),
    Named(Span),
}
#[derive(Clone, Copy)]
struct Quant {
    min: u64,
    max: u64,
    lazy: bool,
}
impl Quant {
    const ONCE: Self = Self {
        min: 1,
        max: 1,
        lazy: false,
    };
}
#[derive(Clone, Copy)]
struct Node {
    op: Op,
    next: Pc,
    quant: Quant,
    clear: Span,
    flags: Flags,
}

pub struct Program {
    flags: Flags,
    entry: Pc,
    nodes: BudgetVec<Node>,
    tests: BudgetVec<Test>,
    strings: BudgetVec<u32>,
    lengths: BudgetVec<usize>,
    slots: usize,
    names: BudgetVec<Name>,
    text: BudgetVec<u16>,
}
impl Program {
    pub fn flags(&self) -> Flags {
        self.flags
    }
    pub fn captures(&self) -> usize {
        self.slots
    }
    pub fn names(&self) -> impl ExactSizeIterator<Item = (usize, &[u16])> {
        self.names.iter().map(|n| {
            (
                n.slot,
                self.text.get(n.text.start..n.text.end).unwrap_or_default(),
            )
        })
    }
}

#[cfg(test)]
mod tests;
