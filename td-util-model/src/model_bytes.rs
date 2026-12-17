//! Byte comparison, octal dump formatting and xargs records.
use crate::allocation::format_into;
use crate::allocation::{self, push_in, Reservations};
use core::fmt;
use td_std::vec::Vec;

pub struct Difference {
    pub offset: usize,
    pub line: u64,
    pub left: u8,
    pub right: u8,
}
/// Count lines on the left only. Length mismatches are reported separately.
pub fn differences<'a>(left: &'a [u8], right: &'a [u8]) -> impl Iterator<Item = Difference> + 'a {
    let mut line = 1u64;
    left.iter()
        .zip(right)
        .enumerate()
        .filter_map(move |(i, (&x, &y))| {
            let diff = (x != y).then_some(Difference {
                offset: i + 1,
                line,
                left: x,
                right: y,
            });
            if x == b'\n' {
                line = line.saturating_add(1);
            }
            diff
        })
}

#[derive(Clone, Copy)]
pub enum Radix {
    None,
    Oct,
    Dec,
    Hex,
}

#[derive(Clone, Copy)]
pub enum Type {
    Hex,
    Oct,
    Unsigned,
    Signed,
}

struct Row<'a> {
    radix: Radix,
    addr: u64,
    ty: Type,
    bytes: &'a [u8],
}
impl fmt::Display for Row<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let addr = self.addr;
        match self.radix {
            Radix::None => Ok(()),
            Radix::Oct => write!(f, "{addr:07o}"),
            Radix::Dec => write!(f, "{addr:07}"),
            Radix::Hex => write!(f, "{addr:06x}"),
        }?;
        for &b in self.bytes {
            match self.ty {
                Type::Hex => write!(f, " {b:02x}"),
                Type::Oct => write!(f, " {b:03o}"),
                Type::Unsigned => write!(f, " {b:3}"),
                Type::Signed => write!(f, " {:4}", i8::from_ne_bytes([b])),
            }?;
        }
        f.write_str("\n")
    }
}

pub fn dump_row<'a>(
    out: &'a mut [u8],
    radix: Radix,
    addr: u64,
    ty: Type,
    bytes: &[u8],
) -> Result<&'a str, fmt::Error> {
    format_into(
        out,
        format_args!(
            "{}",
            Row {
                radix,
                addr,
                ty,
                bytes
            }
        ),
    )
}

/// Input records for xargs. Delimited input never interprets quotes.
#[derive(Clone, Copy)]
pub enum Split {
    Posix,
    Delim(u8),
}
#[derive(Debug, PartialEq, Eq)]
pub enum SplitError {
    Memory,
    Quote(u8),
}
impl From<allocation::Error> for SplitError {
    fn from(_: allocation::Error) -> Self {
        Self::Memory
    }
}

/// Finish parsing before the first invocation. A malformed final quote
/// must prevent even a complete earlier batch from running.
pub fn arguments(
    a: &impl Reservations,
    input: &[u8],
    how: Split,
    lines: bool,
    items: &mut Vec<Vec<u8>>,
) -> Result<(), SplitError> {
    let start = items.len();
    let result = match how {
        Split::Delim(d) => {
            let mut parts = input.split(|&b| b == d).peekable();
            let mut result = Ok(());
            while let Some(part) = parts.next() {
                if part.is_empty() && parts.peek().is_none() {
                    break;
                }
                if let Err(e) = allocation::copy_vec(a, part).and_then(|v| push_in(a, items, v)) {
                    result = Err(e.into());
                    break;
                }
            }
            result
        }
        Split::Posix if lines => input
            .split(|&b| b == b'\n')
            .try_for_each(|line| words(a, line, true, items)),
        Split::Posix => words(a, input, false, items),
    };
    if result.is_err() {
        items.truncate(start);
    }
    result
}

/// In replacement mode the caller has already split physical lines.
/// Keep blanks after the first token, including trailing blanks.
fn words(
    a: &impl Reservations,
    input: &[u8],
    line: bool,
    items: &mut Vec<Vec<u8>>,
) -> Result<(), SplitError> {
    let mut cur = Vec::new();
    let mut started = false;
    let mut quote = None;
    let mut bytes = input.iter().copied();
    while let Some(b) = bytes.next() {
        if let Some(q) = quote {
            match b {
                b'\n' => return Err(SplitError::Quote(q)),
                _ if b == q => quote = None,
                _ => push_in(a, &mut cur, b)?,
            }
            continue;
        }
        match b {
            b' ' | b'\t' | b'\n' if !line || !started => {
                if started {
                    push_in(a, items, core::mem::take(&mut cur))?;
                }
                started = false;
                continue;
            }
            b'\'' | b'"' => quote = Some(b),
            b'\\' => {
                if let Some(next) = bytes.next() {
                    push_in(a, &mut cur, next)?;
                }
            }
            _ => push_in(a, &mut cur, b)?,
        }
        started = true;
    }
    if let Some(q) = quote {
        return Err(SplitError::Quote(q));
    }
    if started {
        push_in(a, items, cur)?;
    }
    Ok(())
}
/// The command occupies all operands before ';' or the final '{} +'.
pub fn exec_operands<'a>(words: impl Iterator<Item = &'a [u8]>) -> Option<(usize, bool)> {
    let mut placeholder = false;
    for (i, word) in words.enumerate() {
        if word == b";" {
            return Some((i, false));
        }
        if placeholder && word == b"+" {
            return Some((i.checked_sub(1)?, true));
        }
        placeholder = word == b"{}";
    }
    None
}

/// Expand find's single-path command into caller storage. The return
/// value tells the walker whether it must recheck the displayed path.
pub fn exec_arguments_in<'a, T>(
    admission: &impl Reservations,
    argv: impl ExactSizeIterator<Item = &'a [u8]>,
    path: &[u8],
    convert: impl Fn(Vec<u8>) -> T,
    out: &mut Vec<T>,
) -> Result<bool, allocation::Error> {
    let start = out.len();
    allocation::reserve_vec(admission, out, argv.len())?;
    let mut uses_path = false;
    for raw in argv {
        let mut bytes = Vec::new();

        uses_path |= raw.windows(2).any(|pair| pair == b"{}");
        if let Err(e) = replace_in(admission, raw, b"{}", path, &mut bytes)
            .and_then(|()| allocation::push_in(admission, out, convert(bytes)))
        {
            out.truncate(start);
            return Err(e);
        }
    }
    Ok(uses_path)
}

/// Find charges only paths. An oversized path runs alone.
#[derive(Default)]
pub struct PathBatch(usize);
impl PathBatch {
    pub fn admit(&mut self, len: usize) -> bool {
        const LIMIT: usize = 128 * 1024;
        let cost = len.saturating_add(1);
        let flush = self.0 != 0 && self.0.saturating_add(cost) > LIMIT;
        self.0 = if flush {
            cost
        } else {
            self.0.saturating_add(cost)
        };
        flush
    }
}

/// Byte budget includes one terminating NUL per argument, including
/// the command and its fixed operands.
pub struct Batch {
    base: usize,
    used: usize,
    count: usize,
    limit: usize,
    max_args: Option<usize>,
}
#[derive(Debug, Eq, PartialEq)]
pub struct TooLong;
impl Batch {
    pub fn new(base: usize, limit: usize, max_args: Option<usize>) -> Self {
        Self {
            base,
            used: base,
            count: 0,
            limit,
            max_args,
        }
    }

    /// Admit the next item, reporting whether to first flush the current
    /// batch. An individually oversized item must fail before any flush.
    pub fn admit(&mut self, len: usize) -> Result<bool, TooLong> {
        let cost = len.checked_add(1).ok_or(TooLong)?;
        let first = self
            .base
            .checked_add(cost)
            .filter(|n| *n <= self.limit)
            .ok_or(TooLong)?;
        let flush = self.count != 0
            && (cost > self.limit - self.used || self.max_args.is_some_and(|n| self.count >= n));
        if flush {
            self.count = 1;
            self.used = first;
        } else {
            self.count += 1;
            self.used += cost;
        }
        Ok(flush)
    }
}

/// Append non-overlapping replacements. Never rescan replacement bytes.
pub fn replace_in(
    admission: &impl Reservations,
    arg: &[u8],
    from: &[u8],
    to: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), allocation::Error> {
    if from.is_empty() {
        return allocation::extend_from_slice_in(admission, out, arg);
    }
    let start = out.len();
    let mut rest = arg;
    while let Some((first, tail)) = rest.split_first() {
        let result = if let Some(after) = rest.strip_prefix(from) {
            rest = after;
            allocation::extend_from_slice_in(admission, out, to)
        } else {
            rest = tail;
            push_in(admission, out, *first)
        };
        if let Err(e) = result {
            out.truncate(start);
            return Err(e);
        }
    }
    Ok(())
}

/// Pager display units, wrapping and matching in original byte coordinates.
pub mod pager {
    use super::{allocation, Vec};
    use allocation::Alloc;
    const TAB: usize = 8;
    const HEX: &[u8] = b"0123456789ABCDEF";
    /// The bytes a line shows: without its newline, or the CR before one.
    /// A CR with no newline after it is not a line end, and is shown as `^M`.
    pub fn shown(line: &[u8]) -> &[u8] {
        match line.strip_suffix(b"\n") {
            Some(text) => text.strip_suffix(b"\r").unwrap_or(text),
            None => line,
        }
    }

    /// What one run of a line's bytes is on screen.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Piece {
        /// A printable character, sent as is.
        Text(usize),
        Tab,
        /// A C0 control byte, shown as `^` and a letter.
        Caret,
        /// A byte that is not a printable character — a C1 control, or not
        /// well-formed UTF-8 — shown as `<9B>`.
        Hex,
        /// `ESC [ ... m`, a colour change: sent through, zero columns.
        Sgr,
    }

    /// The piece starting at `i`, and how many bytes it spans.
    pub fn piece(text: &[u8], i: usize) -> (Piece, usize) {
        match text.get(i).copied().unwrap_or(b' ') {
            b'\t' => (Piece::Tab, 1),
            0x1b => match sgr_len(text, i) {
                Some(n) => (Piece::Sgr, n),
                None => (Piece::Caret, 1),
            },
            0..=0x1f | 0x7f => (Piece::Caret, 1),
            0x20..=0x7e => (Piece::Text(1), 1),
            // U+0080..U+009F are the C1 controls: a terminal in UTF-8 mode takes
            // U+009B as CSI exactly as it takes ESC [.
            _ => match utf8(text, i) {
                Some((n, c)) if c >= 0xa0 => (Piece::Text(1), n),
                _ => (Piece::Hex, 1),
            },
        }
    }

    /// The well-formed UTF-8 sequence at `i`: its length and code point. Overlong
    /// forms, surrogates and code points past U+10FFFF are not.
    fn utf8(text: &[u8], i: usize) -> Option<(usize, u32)> {
        let lead = *text.get(i)?;
        let (len, mut c, low, high) = match lead {
            0xc2..=0xdf => (2, u32::from(lead & 0x1f), 0x80, 0xbf),
            0xe0 => (3, 0, 0xa0, 0xbf),
            0xe1..=0xec | 0xee..=0xef => (3, u32::from(lead & 0x0f), 0x80, 0xbf),
            0xed => (3, 0x0d, 0x80, 0x9f),
            0xf0 => (4, 0, 0x90, 0xbf),
            0xf1..=0xf3 => (4, u32::from(lead & 0x07), 0x80, 0xbf),
            0xf4 => (4, 4, 0x80, 0x8f),
            _ => return None,
        };
        for k in 1..len {
            let b = *text.get(i + k)?;
            let (min, max) = if k == 1 { (low, high) } else { (0x80, 0xbf) };
            if !(min..=max).contains(&b) {
                return None;
            }
            c = (c << 6) | u32::from(b & 0x3f);
        }
        Some((len, c))
    }

    /// The length of the colour sequence at `i`, if that is what is there. Bounded,
    /// so a stray `ESC [` before a run of digits is not read as one forever.
    fn sgr_len(text: &[u8], i: usize) -> Option<usize> {
        if text.get(i + 1) != Some(&b'[') {
            return None;
        }
        for j in i + 2..text.len().min(i + 64) {
            match text.get(j)? {
                b'0'..=b'9' | b';' | b':' => {}
                b'm' => return Some(j - i + 1),
                _ => return None,
            }
        }
        None
    }

    /// Columns a piece takes at column `col` of a `cols`-wide row. A tab runs to the
    /// next stop but never past the edge; at the edge it takes a whole stop, which is
    /// what moves it to the next row.
    pub fn width(p: Piece, col: usize, cols: usize) -> usize {
        match p {
            Piece::Text(w) => w,
            Piece::Tab if col >= cols => TAB,
            Piece::Tab => (TAB - col % TAB).min(cols - col),
            Piece::Caret => 2,
            Piece::Hex => 4,
            Piece::Sgr => 0,
        }
    }

    /// Append a piece as it is shown. A tab is sent as a tab: where columns matter,
    /// `render_row` expands it.
    pub fn put_shown(
        admission: &Alloc,
        frame: &mut Vec<u8>,
        p: Piece,
        bytes: &[u8],
    ) -> Result<(), allocation::Error> {
        let b = bytes.first().copied().unwrap_or(b'?');
        match p {
            Piece::Caret => allocation::extend_from_slice_in(admission, frame, &[b'^', b ^ 0x40]),
            Piece::Hex => {
                let digit = |n: u8| HEX.get(usize::from(n)).copied().unwrap_or(b'?');
                allocation::extend_from_slice_in(
                    admission,
                    frame,
                    &[b'<', digit(b >> 4), digit(b & 0x0f), b'>'],
                )
            }
            Piece::Text(_) | Piece::Tab | Piece::Sgr => {
                allocation::extend_from_slice_in(admission, frame, bytes)
            }
        }
    }

    /// Where each screen row of `text` starts, wrapped at `cols`. Always at least one
    /// row: an empty line still takes one.
    ///
    /// A character the terminal draws two columns wide is counted as one, so such a
    /// row can reach past the edge; the page is drawn with autowrap off, so it is cut
    /// there rather than pushing every row below it down.
    pub fn breaks(
        admission: &Alloc,
        text: &[u8],
        cols: usize,
        out: &mut Vec<usize>,
    ) -> Result<(), allocation::Error> {
        let start = out.len();
        allocation::push_in(admission, out, 0)?;
        let (mut i, mut col) = (0usize, 0usize);
        while i < text.len() {
            let (p, n) = piece(text, i);
            let w = width(p, col, cols);
            if col > 0 && col + w > cols {
                if let Err(e) = allocation::push_in(admission, out, i) {
                    out.truncate(start);
                    return Err(e);
                }
                col = 0;
                continue;
            }
            col += w;
            i += n;
        }
        Ok(())
    }

    /// `text` with its colour sequences taken out, which is what a search matches,
    /// and where each byte left came from.
    pub fn plain_text(
        admission: &Alloc,
        text: &[u8],
        plain: &mut Vec<u8>,
        map: &mut Vec<usize>,
    ) -> Result<(), allocation::Error> {
        allocation::reserve_vec(admission, plain, text.len())?;
        allocation::reserve_vec(admission, map, text.len())?;
        let mut i = 0usize;
        while i < text.len() {
            let (p, n) = piece(text, i);
            if p != Piece::Sgr {
                for k in i..i + n {
                    allocation::push_in(admission, plain, text.get(k).copied().unwrap_or(b' '))?;
                    allocation::push_in(admission, map, k)?;
                }
            }
            i += n;
        }
        Ok(())
    }

    /// Every place `pattern` occurs in `text`, without overlaps. The pattern is
    /// literal text.
    fn find_all(
        admission: &Alloc,
        text: &[u8],
        pattern: &[u8],
        fold: bool,
        out: &mut Vec<(usize, usize)>,
    ) -> Result<(), allocation::Error> {
        if pattern.is_empty() {
            return Ok(());
        }
        let mut i = 0usize;
        while i + pattern.len() <= text.len() {
            if same(text.get(i..i + pattern.len()), pattern, fold) {
                allocation::push_in(admission, out, (i, i + pattern.len()))?;
                i += pattern.len();
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    /// The matches of the search in `text`, as ranges of `text`'s own bytes: found in
    /// the plain text, then mapped back, so a match that spans a colour change covers
    /// it.
    pub fn find_matches(
        admission: &Alloc,
        text: &[u8],
        pattern: &[u8],
        fold: bool,
        plain: &mut Vec<u8>,
        map: &mut Vec<usize>,
        out: &mut Vec<(usize, usize)>,
    ) -> Result<(), allocation::Error> {
        if pattern.is_empty() {
            return Ok(());
        }
        let (p, m, start) = (plain.len(), map.len(), out.len());
        plain_text(admission, text, plain, map)?;
        let fresh = plain.get(p..).unwrap_or_default();
        if let Err(e) = find_all(admission, fresh, pattern, fold, out) {
            plain.truncate(p);
            map.truncate(m);
            out.truncate(start);
            return Err(e);
        }
        let map = map.get(m..).unwrap_or_default();
        for m in out.iter_mut().skip(start) {
            let start = map.get(m.0).copied().unwrap_or(0);
            let end = map.get(m.1.saturating_sub(1)).map_or(start, |e| e + 1);
            *m = (start, end);
        }
        Ok(())
    }

    pub fn contains(text: &[u8], pattern: &[u8], fold: bool) -> bool {
        !pattern.is_empty()
            && text
                .windows(pattern.len())
                .any(|w| same(Some(w), pattern, fold))
    }

    fn same(window: Option<&[u8]>, pattern: &[u8], fold: bool) -> bool {
        window.is_some_and(|w| {
            if fold {
                w.eq_ignore_ascii_case(pattern)
            } else {
                w == pattern
            }
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn colour_sequences_are_recognised_and_bounded() {
            assert_eq!(sgr_len(b"\x1b[m", 0), Some(3));
            assert_eq!(sgr_len(b"\x1b[1;38:5:208m", 0), Some(13));
            assert_eq!(sgr_len(b"\x1b[2J", 0), None, "only colour passes");
            assert_eq!(sgr_len(b"\x1b[", 0), None);
            let mut long = b"\x1b[".to_vec();
            long.extend_from_slice(&[b'1'; 100]);
            long.push(b'm');
            assert_eq!(sgr_len(&long, 0), None);
        }

        #[test]
        fn utf8_is_decoded_strictly() {
            assert_eq!(utf8("é".as_bytes(), 0), Some((2, 0xe9)));
            assert_eq!(utf8("✓".as_bytes(), 0), Some((3, 0x2713)));
            assert_eq!(utf8("\u{10FFFF}".as_bytes(), 0), Some((4, 0x10ffff)));
            assert_eq!(utf8(b"\xc0\xaf", 0), None, "overlong");
            assert_eq!(utf8(b"\xe0\x80\xaf", 0), None, "overlong");
            assert_eq!(utf8(b"\xed\xa0\x80", 0), None, "a surrogate");
            assert_eq!(utf8(b"\xf4\x90\x80\x80", 0), None, "past U+10FFFF");
            assert_eq!(utf8(b"\xe2\x9c", 0), None, "cut short");
            assert_eq!(utf8(b"\x9c", 0), None, "a continuation alone");
        }

        #[test]
        fn refusal_does_not_change_the_next_search() {
            let run = |a: &Alloc| {
                let text = b"a\x1b[31mB";
                let mut matches = vec![(5, 8)];
                let mut plain = vec![b'a', b'b'];
                let mut map = vec![8];
                let result = find_matches(a, text, b"ab", true, &mut plain, &mut map, &mut matches);
                if result.is_err() {
                    assert_eq!(plain, b"ab");
                    assert_eq!(map, [8]);
                    assert_eq!(matches, [(5, 8)]);
                }
                result?;
                assert_eq!(matches, [(5, 8), (0, text.len())]);
                assert_eq!(plain, b"abaB");
                assert_eq!(map, [8, 0, 6]);
                let mut rows = vec![9];
                let result = breaks(a, text, 1, &mut rows);
                if result.is_err() {
                    assert_eq!(rows, [9]);
                }
                result?;
                assert_eq!(rows, [9, 0, 6]);
                let mut frame = Vec::new();
                put_shown(a, &mut frame, Piece::Hex, b"\xff")?;
                assert_eq!(frame, b"<FF>");
                Ok::<_, allocation::Error>(())
            };
            assert!(matches!(
                (0..32).position(|n| run(&Alloc::new(n)).is_ok()),
                Some(1..)
            ));
            let a = Alloc::UNLIMITED;
            assert_eq!(run(&a), Ok(()));
        }
    }
}

#[cfg(test)]
mod argument_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use allocation::Alloc;
    fn parse(input: &[u8], how: &Split, lines: bool) -> Result<Vec<Vec<u8>>, SplitError> {
        let mut out = Vec::new();
        let a = Alloc::UNLIMITED;
        arguments(&a, input, *how, lines, &mut out)?;
        Ok(out)
    }
    fn posix_split(input: &[u8]) -> Result<Vec<Vec<u8>>, SplitError> {
        parse(input, &Split::Posix, false)
    }
    fn split(input: &[u8], how: &Split) -> Result<Vec<Vec<u8>>, SplitError> {
        parse(input, how, false)
    }
    fn lines(input: &[u8], how: &Split) -> Result<Vec<Vec<u8>>, SplitError> {
        parse(input, how, true)
    }
    #[test]
    fn batching_charges_terminators_and_rejects_before_flushing() {
        let mut batch = Batch::new(5, 10, Some(2));
        assert_eq!(batch.admit(3), Ok(false));
        assert_eq!(batch.admit(0), Ok(false));
        assert_eq!(batch.admit(5), Err(TooLong));
        assert_eq!(batch.admit(usize::MAX), Err(TooLong));
        assert_eq!(batch.admit(0), Ok(true));
        assert_eq!(batch.admit(0), Ok(false));
        assert_eq!(batch.admit(0), Ok(true));
        assert_eq!(batch.admit(4), Ok(true));
    }
    #[test]
    fn replacement_rolls_back_each_refusal() {
        let run = |a: &Alloc| {
            let mut out = vec![b'!'];
            let result = replace_in(a, b"<{}>{}", b"{}", b"Q{}Q", &mut out);
            if result.is_err() {
                assert_eq!(out, b"!");
            } else {
                assert_eq!(out, b"!<Q{}Q>Q{}Q");
            }
            result
        };
        assert!(matches!(
            (0..16).position(|n| run(&Alloc::new(n)).is_ok()),
            Some(1..)
        ));
        let a = Alloc::UNLIMITED;
        assert_eq!(run(&a), Ok(()));
        let mut out = Vec::new();
        assert_eq!(replace_in(&a, b"aaaa", b"aa", b"b", &mut out), Ok(()));
        assert_eq!(replace_in(&a, b"xy", b"", b"q", &mut out), Ok(()));
        assert_eq!(out, b"bbxy");
    }
    #[test]
    fn exec_arguments_preserve_prefix_and_do_not_rescan_paths() {
        let a = Alloc::UNLIMITED;
        let mut out = vec![b"prefix".to_vec()];
        let argv = [b"echo".as_slice(), b"{}{}"];
        assert_eq!(
            exec_arguments_in(
                &Alloc::new(0),
                argv.into_iter(),
                b"{}",
                core::convert::identity,
                &mut out
            ),
            Err(allocation::Error)
        );
        assert_eq!(out, [b"prefix".to_vec()]);
        assert_eq!(
            exec_arguments_in(
                &a,
                argv.into_iter(),
                b"\xff{}",
                core::convert::identity,
                &mut out
            ),
            Ok(true)
        );
        assert_eq!(
            out.last().map(Vec::as_slice),
            Some(b"\xff{}\xff{}".as_slice())
        );
    }
    #[test]
    fn exec_stops_at_a_semicolon_or_placeholder_plus() {
        let parse = |a: &[&str]| exec_operands(a.iter().map(|s| s.as_bytes()));
        assert_eq!(parse(&["echo", "+", "{}", ";", "-print"]), Some((3, false)));
        assert_eq!(parse(&["echo", "{}", "+", ";"]), Some((1, true)));
        assert_eq!(parse(&["{}", "+"]), Some((0, true)));
        assert_eq!(parse(&["echo", "{}"]), None);
        let mut batch = PathBatch::default();
        assert!(!batch.admit(128 * 1024 - 1));
        assert!(batch.admit(0));
        assert!(batch.admit(usize::MAX));
        assert!(batch.admit(2));
        assert!(!batch.admit(5));
    }

    fn s(v: &[&str]) -> Vec<Vec<u8>> {
        v.iter().map(|x| x.as_bytes().to_vec()).collect()
    }

    #[test]
    fn posix_splitting_honours_quotes_and_escapes() {
        assert_eq!(posix_split(b"a b\n\tc").unwrap(), s(&["a", "b", "c"]));
        assert_eq!(
            posix_split(b"'a b' \"c d\" e\\ f").unwrap(),
            s(&["a b", "c d", "e f"])
        );
        assert_eq!(posix_split(b"'' x").unwrap(), s(&["", "x"]));
        assert!(posix_split(b"'open").is_err());
        assert!(posix_split(b"\"a\nb\"").is_err());
        assert!(posix_split(b"  \n ").unwrap().is_empty());
    }

    #[test]
    fn delimited_splitting_and_lines() {
        assert_eq!(
            split(b"a b\0c\0", &Split::Delim(0)).unwrap(),
            s(&["a b", "c"])
        );
        assert_eq!(
            split(b"a,,b", &Split::Delim(b',')).unwrap(),
            s(&["a", "", "b"])
        );
        assert_eq!(lines(b"  x y\n\nz\n", &Split::Posix), Ok(s(&["x y", "z"])));

        assert_eq!(
            lines(b"  ''  \n\\\nx\n", &Split::Posix),
            Ok(s(&["  ", "", "x"]))
        );
        assert_eq!(posix_split(b"\\\nx"), Ok(s(&["\nx"])));
        assert_eq!(split(b"", &Split::Delim(0)), Ok(vec![]));
    }

    #[test]
    fn rejected_input_restores_the_destination() {
        for (mode, line) in [
            (Split::Delim(b','), true),
            (Split::Posix, true),
            (Split::Posix, false),
        ] {
            let input = b"one, two,\nthree";
            let expected = parse(input, &mode, line).unwrap();
            let run = |n| {
                let mut dest = s(&["prefix"]);
                let result = arguments(&Alloc::new(n), input, mode, line, &mut dest);
                if result.is_err() {
                    assert_eq!(result, Err(SplitError::Memory));
                    assert_eq!(dest, s(&["prefix"]));
                } else {
                    assert!(dest.iter().skip(1).eq(expected.iter()));
                }
                result
            };
            assert!(matches!((0..64).position(|n| run(n).is_ok()), Some(1..)));
            assert_eq!(run(usize::MAX), Ok(()));
        }
        let mut dest = s(&["prefix"]);
        let a = Alloc::UNLIMITED;
        assert_eq!(
            arguments(&a, b"one 'two", Split::Posix, false, &mut dest),
            Err(SplitError::Quote(b'\''))
        );
        assert_eq!(dest, s(&["prefix"]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newline_differences_are_counted_after_the_byte() {
        let diffs: Vec<_> = differences(b"a\nb\n", b"axy")
            .map(|d| (d.offset, d.line, d.left, d.right))
            .collect();
        assert_eq!(diffs, [(2, 1, b'\n', b'x'), (3, 2, b'b', b'y')]);
    }
    #[test]
    fn signed_bytes_and_largest_address_fit_the_line_buffer() {
        let mut buf = [0; 103];
        assert_eq!(
            dump_row(&mut buf, Radix::None, 0, Type::Signed, &[128, 255]),
            Ok(" -128   -1\n")
        );
        assert_eq!(
            dump_row(&mut buf, Radix::Oct, u64::MAX, Type::Signed, &[128; 16]).map(str::len),
            Ok(103)
        );
        assert!(dump_row(
            &mut [0; 102],
            Radix::Oct,
            u64::MAX,
            Type::Signed,
            &[128; 16]
        )
        .is_err());
    }
}
