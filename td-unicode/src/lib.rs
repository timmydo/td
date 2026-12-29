//! Fixed Unicode 17 lookups. Decomposition is recursive, without reordering.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
mod unicode_tables;
use core::cmp::Ordering;
use unicode_tables as tables;

pub use tables::{Bidi, LineBreak};

/// The Unicode Line_Break property, before tailoring (UAX #14, LB1).
pub fn line_break(value: char) -> LineBreak {
    let end = tables::LINE_BREAK.partition_point(|&(start, _)| start <= u32::from(value));
    end.checked_sub(1)
        .and_then(|i| tables::LINE_BREAK.get(i))
        .map_or(LineBreak::Xx, |row| row.1)
}

/// The assigned scalar's Bidi_Class. Unassigned values default to L.
pub fn bidi_class(value: char) -> Bidi {
    let code = u32::from(value);
    let index = tables::BIDI.partition_point(|row| row.1 < code);
    tables::BIDI
        .get(index)
        .filter(|row| row.0 <= code)
        .map_or(Bidi::L, |row| row.2)
}

/// Isolated, final, initial and medial forms of a single Arabic letter
/// where Unicode defines those presentation characters.
pub fn arabic_forms(value: char) -> Option<[Option<char>; 4]> {
    let index = tables::ARABIC_FORMS
        .binary_search_by_key(&u32::from(value), |row| row.0)
        .ok()?;
    Some(
        tables::ARABIC_FORMS
            .get(index)?
            .1
            .map(|v| char::from_u32(u32::from(v)).filter(|&c| c != '\0')),
    )
}

/// Table-free scalar classification; callers own filtering and diagnostics.
pub fn is_noncharacter(value: char) -> bool {
    let code = u32::from(value);
    matches!(code, 0xfdd0..=0xfdef) || (code & 0xffff) >= 0xfffe
}

/// A compiled table violated its checked generation contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidTable;
impl core::fmt::Display for InvalidTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("invalid compiled Unicode table")
    }
}
impl core::error::Error for InvalidTable {}

/// A nonempty scalar sequence in source order. The canonical bound is four.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decomposition<const N: usize = 4> {
    values: [char; N],
    len: u8,
}
impl<const N: usize> Decomposition<N> {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = char> + '_ {
        self.values.iter().copied().take(usize::from(self.len))
    }
}
fn sequence<const N: usize>(
    values: impl IntoIterator<Item = u32>,
) -> Result<Decomposition<N>, InvalidTable> {
    let mut result = Decomposition {
        values: ['\0'; N],
        len: 0,
    };
    for value in values {
        let slot = result
            .values
            .get_mut(usize::from(result.len))
            .ok_or(InvalidTable)?;
        *slot = char::from_u32(value).ok_or(InvalidTable)?;
        result.len += 1;
    }
    if result.len == 0 {
        return Err(InvalidTable);
    }
    Ok(result)
}

/// No work meter is changed; the enclosing cursor charges this bounded lookup.
pub fn decompose(value: char) -> Result<Decomposition, InvalidTable> {
    decomposition(value)
}

/// Fully expanded compatibility mappings can contain up to 18 scalars.
pub fn normalization_decomposition(
    value: char,
    compatibility: bool,
) -> Result<Decomposition<18>, InvalidTable> {
    if !compatibility {
        return decomposition(value);
    }
    match mapping(value, tables::COMPATIBILITY, tables::COMPATIBLE)? {
        Some(result) => Ok(result),
        None => decomposition(value),
    }
}

fn decomposition<const N: usize>(value: char) -> Result<Decomposition<N>, InvalidTable> {
    let code = u32::from(value);
    if (0xac00..=0xd7a3).contains(&code) {
        let index = code - 0xac00;
        let values = [
            0x1100 + index / 588,
            0x1161 + (index % 588) / 28,
            0x11a7 + index % 28,
        ];
        return sequence(values.into_iter().take(if index % 28 == 0 { 2 } else { 3 }));
    }
    match mapping(value, tables::DECOMPOSITION, tables::DECOMPOSED)? {
        Some(result) => Ok(result),
        None => sequence([code]),
    }
}

fn mapping<const N: usize>(
    value: char,
    rows: &[(u32, u16, u8)],
    pool: &[u32],
) -> Result<Option<Decomposition<N>>, InvalidTable> {
    let Ok(index) = rows.binary_search_by_key(&u32::from(value), |row| row.0) else {
        return Ok(None);
    };
    let &(_, start, len) = rows.get(index).ok_or(InvalidTable)?;
    let start = usize::from(start);
    let end = start.checked_add(usize::from(len)).ok_or(InvalidTable)?;
    sequence(pool.get(start..end).ok_or(InvalidTable)?.iter().copied()).map(Some)
}

pub fn combining_class(value: char) -> Result<u8, InvalidTable> {
    let code = u32::from(value);
    match tables::CLASSES.binary_search_by(|&(start, end, _)| {
        if code < start {
            Ordering::Greater
        } else if code > end {
            Ordering::Less
        } else {
            Ordering::Equal
        }
    }) {
        Err(_) => Ok(0),
        Ok(index) => tables::CLASSES
            .get(index)
            .map(|row| row.2)
            .ok_or(InvalidTable),
    }
}

/// Return a canonical pair composition; the caller enforces blocking/order.
pub fn compose(left: char, right: char) -> Result<Option<char>, InvalidTable> {
    let left = u32::from(left);
    let right = u32::from(right);
    let hangul = if (0x1100..=0x1112).contains(&left) && (0x1161..=0x1175).contains(&right) {
        Some(0xac00 + (left - 0x1100) * 588 + (right - 0x1161) * 28)
    } else if (0xac00..=0xd7a3).contains(&left)
        && (left - 0xac00) % 28 == 0
        && (0x11a8..=0x11c2).contains(&right)
    {
        Some(left + right - 0x11a7)
    } else {
        None
    };
    if let Some(code) = hangul {
        return char::from_u32(code).map(Some).ok_or(InvalidTable);
    }
    match tables::COMPOSITION.binary_search_by_key(&(left, right), |row| (row.0, row.1)) {
        Err(_) => Ok(None),
        Ok(index) => {
            let row = tables::COMPOSITION.get(index).ok_or(InvalidTable)?;
            char::from_u32(row.2).map(Some).ok_or(InvalidTable)
        }
    }
}

/// Simple lowercase, not full folding, contextual casing or normalization.
pub fn simple_lowercase(value: char) -> Result<char, InvalidTable> {
    simple_map(value, tables::LOWERCASE)
}

pub fn simple_fold(value: char) -> Result<char, InvalidTable> {
    simple_map(value, tables::FOLDING)
}

/// The equivalence class of an already canonical code point. The
/// non-Unicode mode in ECMA-262 §22.2 uses single-unit uppercase with
/// the non-ASCII to ASCII exclusion. Lone surrogates map to themselves.
pub fn regexp_equivalents(canonical: u32, unicode: bool) -> impl Iterator<Item = u32> {
    let rows = if unicode {
        tables::UNFOLD
    } else {
        tables::UNUPPER
    };
    let first = rows.partition_point(|&(key, _)| key < canonical);
    core::iter::once(canonical).chain(
        rows.iter()
            .skip(first)
            .take_while(move |row| row.0 == canonical)
            .map(|row| row.1),
    )
}

fn simple_map(value: char, rows: &[(u32, u32)]) -> Result<char, InvalidTable> {
    char::from_u32(map_code(value.into(), rows)).ok_or(InvalidTable)
}
fn map_code(value: u32, rows: &[(u32, u32)]) -> u32 {
    rows.binary_search_by_key(&value, |row| row.0)
        .ok()
        .and_then(|i| rows.get(i))
        .map_or(value, |row| row.1)
}

/// Default unconditional mapping. The caller handles Final_Sigma.
pub fn full_lowercase(value: char) -> Result<Decomposition<2>, InvalidTable> {
    let (special, a, b) = tables::SPECIAL_LOWERCASE;
    if u32::from(value) == special {
        sequence([a, b])
    } else {
        sequence([u32::from(simple_lowercase(value)?)])
    }
}

pub fn full_uppercase(value: char) -> Result<Decomposition<3>, InvalidTable> {
    match mapping(value, tables::UPPERCASE, tables::UPPER)? {
        Some(result) => Ok(result),
        None => sequence([u32::from(value)]),
    }
}

fn contains(value: char, ranges: &[(u32, u32)]) -> bool {
    contains_code(value.into(), ranges)
}
fn contains_code(code: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .binary_search_by(|&(start, end)| {
            if code < start {
                Ordering::Greater
            } else if code > end {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

/// The longest Unicode 17 emoji property sequence in code points.
pub const MAX_EMOJI: usize = 10;

/// One exact ECMA-262 Unicode property escape, without braces.
/// The caller enforces mode restrictions for properties of strings.
#[derive(Clone, Copy, Debug)]
pub struct RegExpProperty {
    start: u16,
    end: u16,
    mask: u8,
    lengths: u16,
}
impl RegExpProperty {
    pub fn parse(name: &[u8]) -> Option<Self> {
        let rows = tables::PROPERTY_NAMES;
        let index = rows
            .binary_search_by(|row| row.0.as_bytes().cmp(name))
            .ok()?;
        let &(_, start, end, mask, lengths) = rows.get(index)?;
        Some(Self {
            start,
            end,
            mask,
            lengths,
        })
    }
    pub fn has_strings(self) -> bool {
        self.mask != 0
    }
    /// Single code points, including lone surrogates.
    pub fn accepts(self, code: u32) -> bool {
        tables::PROPERTY_RANGES
            .get(usize::from(self.start)..usize::from(self.end))
            .is_some_and(|rows| contains_code(code, rows))
    }
    /// All candidate lengths in descending order.
    pub fn lengths(self) -> impl Iterator<Item = usize> {
        (2..=MAX_EMOJI)
            .rev()
            .filter(move |&n| self.lengths & (1 << n) != 0)
            .chain((self.start != self.end).then_some(1))
    }
    /// The pinned pool remains strictly ordered under simple folding.
    pub fn accepts_sequence(self, values: &[u32], ignore_case: bool) -> bool {
        if !self.has_strings() || !(2..=MAX_EMOJI).contains(&values.len()) {
            return false;
        }
        let rows = tables::EMOJI_SEQUENCES;
        let Ok(i) = rows.binary_search_by(|&(offset, len, _)| {
            let first = usize::from(offset);
            let end = first + usize::from(len);
            tables::EMOJI_VALUES
                .get(first..end)
                .map_or(Ordering::Less, |candidate| {
                    if ignore_case {
                        let fold = |&code: &u32| map_code(code, tables::FOLDING);
                        candidate.iter().map(fold).cmp(values.iter().map(fold))
                    } else {
                        candidate.cmp(values)
                    }
                })
        }) else {
            return false;
        };
        rows.get(i).is_some_and(|row| row.2 & self.mask != 0)
    }
}

pub fn is_id_start(value: char) -> bool {
    contains(value, tables::ID_START)
}
pub fn is_id_continue(value: char) -> bool {
    contains(value, tables::ID_CONTINUE)
}
pub fn is_cased(value: char) -> bool {
    contains(value, tables::CASED)
}
pub fn is_case_ignorable(value: char) -> bool {
    contains(value, tables::CASE_IGNORABLE)
}
pub fn is_white_space(value: char) -> bool {
    contains(value, tables::WHITE_SPACE)
}
pub fn is_space_separator(value: char) -> bool {
    contains(value, tables::SEPARATORS)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    #[test]
    fn noncharacter_classification_is_exact_across_all_scalar_values() {
        for value in (0..=0x10ffff).filter_map(char::from_u32) {
            let code = u32::from(value);
            let expected = (0xfdd0..=0xfdef).contains(&code)
                || (0..=16)
                    .any(|plane| code == plane * 65536 + 65534 || code == plane * 65536 + 65535);
            assert_eq!(is_noncharacter(value), expected, "{code:x}");
        }
    }
    #[test]
    fn every_table_entry_and_class_boundary_is_reachable() {
        assert!(std::mem::size_of::<Decomposition>() <= 20);
        for &(code, offset, len) in tables::DECOMPOSITION {
            let value = char::from_u32(code).unwrap();
            let expected = tables::DECOMPOSED
                .get(usize::from(offset)..usize::from(offset) + usize::from(len))
                .unwrap();
            assert!(decompose(value)
                .unwrap()
                .iter()
                .map(u32::from)
                .eq(expected.iter().copied()));
        }
        for &(left, right, value) in tables::COMPOSITION {
            assert_eq!(
                compose(
                    char::from_u32(left).unwrap(),
                    char::from_u32(right).unwrap()
                )
                .unwrap(),
                char::from_u32(value)
            );
        }
        for &(code, lower) in tables::LOWERCASE {
            assert_eq!(
                simple_lowercase(char::from_u32(code).unwrap()).unwrap(),
                char::from_u32(lower).unwrap()
            );
        }
        for &(start, end, class) in tables::CLASSES {
            for code in start..=end {
                assert_eq!(
                    combining_class(char::from_u32(code).unwrap()).unwrap(),
                    class
                );
            }
            for edge in [start.checked_sub(1), end.checked_add(1)]
                .into_iter()
                .flatten()
                .filter_map(char::from_u32)
            {
                let expected = tables::CLASSES
                    .iter()
                    .find(|&&(a, b, _)| (a..=b).contains(&u32::from(edge)))
                    .map_or(0, |row| row.2);
                assert_eq!(combining_class(edge).unwrap(), expected);
            }
        }
    }
    #[test]
    fn pinned_examples_identity_exclusions_and_hangul_edges() {
        for (value, expected) in [
            ('é', "e\u{301}"),
            ('\u{212b}', "A\u{30a}"),
            ('\u{1fa}', "A\u{30a}\u{301}"),
            ('\u{ac00}', "\u{1100}\u{1161}"),
            ('\u{d7a3}', "\u{1112}\u{1175}\u{11c2}"),
        ] {
            assert!(decompose(value).unwrap().iter().eq(expected.chars()));
        }
        for value in [
            '\0',
            '\u{378}',
            '\u{fdd0}',
            '\u{10ffff}',
            '\u{fb01}',
            '\u{ac00}',
            '\u{abff}',
            '\u{d7a4}',
        ] {
            assert_eq!(simple_lowercase(value).unwrap(), value);
            assert_eq!(combining_class(value).unwrap(), 0);
            if value != '\u{ac00}' {
                assert!(decompose(value).unwrap().iter().eq([value]));
            }
        }
        assert_eq!(simple_lowercase('\u{130}').unwrap(), 'i');
        assert_eq!(simple_lowercase('\u{10400}').unwrap(), '\u{10428}');
        assert_eq!(compose('\u{0b47}', '\u{0b3e}').unwrap(), Some('\u{0b4b}'));
        assert_eq!(compose('\u{0915}', '\u{093c}').unwrap(), None);
        for (left, right) in [
            ('\u{10ff}', '\u{1161}'),
            ('\u{1113}', '\u{1161}'),
            ('\u{1100}', '\u{1160}'),
            ('\u{1100}', '\u{1176}'),
            ('\u{ac00}', '\u{11a7}'),
            ('\u{ac00}', '\u{11c3}'),
            ('\u{ac01}', '\u{11a8}'),
            ('\u{abff}', '\u{11a8}'),
            ('\u{d7a4}', '\u{11a8}'),
        ] {
            assert_eq!(compose(left, right).unwrap(), None);
        }
        assert!(sequence::<4>([]).is_err());
        assert!(sequence::<4>([0xd800]).is_err());
        assert!(sequence::<4>([0x110000]).is_err());
        assert!(sequence::<4>([0x41; 5]).is_err());
    }
}
