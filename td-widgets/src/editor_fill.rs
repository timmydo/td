//! Paragraph reflow. Only two endpoints are mapped; there is no per-scalar
//! offset table or word vector proportional to the document size.

use crate::editor_error::{Error, Result};
use crate::editor_text::{self as text, MAX_FILE_BYTES};
use core::ops::Range;
use td_std::string::String;

#[derive(Debug, Eq, PartialEq)]
pub struct Edit {
    pub range: Range<usize>,
    pub insert: String,
    pub anchor: usize,
    pub caret: usize,
}

fn indent(line: &str) -> &str {
    let len = line
        .bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    line.get(..len).unwrap_or("")
}

/// The indentation, then each mail quote `>` with the blanks after it, so a
/// quote and the reply under it stay apart and a wrap keeps its markers.
fn fill_prefix(line: &str) -> &str {
    let mut len = indent(line).len();
    while let Some(rest) = line.get(len..).and_then(|rest| rest.strip_prefix('>')) {
        len += 1 + indent(rest).len();
    }
    line.get(..len).unwrap_or("")
}

/// A word that would read as a quote marker at the start of a line. It
/// never starts a wrapped one, or the next fill would take it for a prefix.
fn quotes(word: &str) -> bool {
    word.starts_with('>')
}

fn get(text: &str, range: Range<usize>) -> Result<&str> {
    text.get(range).ok_or(Error::InvalidPosition)
}

fn append(admission: &dyn td_alloc::Reservations, out: &mut String, value: &str) -> Result<()> {
    if out
        .len()
        .checked_add(value.len())
        .is_none_or(|n| n > MAX_FILE_BYTES)
    {
        return Err(Error::Limit);
    }
    td_alloc::push_str_in(admission, out, value).map_err(|_| Error::Limit)
}

pub fn paragraph(text: &str, anchor: usize, caret: usize, column: usize) -> Result<Edit> {
    let admission = td_alloc::Alloc::UNLIMITED;
    paragraph_in(text, anchor, caret, column, &admission)
}

pub fn paragraph_in(
    text: &str,
    anchor: usize,
    caret: usize,
    column: usize,
    admission: &dyn td_alloc::Reservations,
) -> Result<Edit> {
    if !(20..=240).contains(&column) {
        return Err(Error::InvalidArgument);
    }
    get(text, anchor..anchor)?;
    let current = text::line(text, caret)?;
    let content = get(text, current.clone())?;
    let prefix = fill_prefix(content);
    if content.len() == prefix.len() {
        return Ok(Edit {
            range: caret..caret,
            insert: String::new(),
            anchor,
            caret,
        });
    }
    let mut range = current;
    while range.start > 0 {
        let previous = text::line(text, range.start - 1)?;
        let line = get(text, previous.clone())?;
        if fill_prefix(line) != prefix || line.len() == prefix.len() {
            break;
        }
        range.start = previous.start;
    }
    while range.end < text.len() {
        let next = text::line(text, range.end + 1)?;
        let line = get(text, next.clone())?;
        if fill_prefix(line) != prefix || line.len() == prefix.len() {
            break;
        }
        range.end = next.end;
    }
    // Leave the paragraph's last newline outside the replacement.
    reflow(text, range, prefix, column, anchor, caret, admission)
}

fn reflow(
    text: &str,
    range: Range<usize>,
    prefix: &str,
    column: usize,
    anchor: usize,
    caret: usize,
    admission: &dyn td_alloc::Reservations,
) -> Result<Edit> {
    let source = get(text, range.clone())?;
    let mut out = String::new();
    append(admission, &mut out, prefix)?;
    let mut col = text::column(prefix);
    let mut first = true;
    let mut mapped = [None, None];
    let points = [anchor, caret];
    for (point, result) in points.iter().zip(mapped.iter_mut()) {
        if *point >= range.start && *point < range.end {
            let line = text::line(text, *point)?;
            if *point < line.start + prefix.len() {
                *result = Some(range.start + point.saturating_sub(line.start).min(prefix.len()));
            }
        }
    }
    let mut at = 0usize;
    // Every line shares the prefix; its quote markers are not words.
    for line in source.split_inclusive('\n') {
        at += prefix.len();
        let body = line.get(prefix.len()..).ok_or(Error::InvalidPosition)?;
        for part in body.split_inclusive([' ', '\t', '\n']) {
            let word = part.trim_end_matches([' ', '\t', '\n']);
            if !word.is_empty() {
                let width = word.chars().count();
                if !first {
                    if col.saturating_add(1).saturating_add(width) > column && !quotes(word) {
                        append(admission, &mut out, "\n")?;
                        append(admission, &mut out, prefix)?;
                        col = text::column(prefix);
                    } else {
                        append(admission, &mut out, " ")?;
                        col += 1;
                    }
                }
                let new_start = range.start + out.len();
                let old_start = range.start + at;
                let old_end = old_start + word.len();
                for (point, result) in points.iter().zip(mapped.iter_mut()) {
                    if result.is_none() && *point >= range.start && *point < old_end {
                        *result = Some(new_start + point.saturating_sub(old_start));
                    }
                }
                append(admission, &mut out, word)?;
                col = col.saturating_add(width);
                first = false;
            }
            at += part.len();
        }
    }
    let map = |point: usize, mapped: Option<usize>| -> usize {
        if point < range.start {
            point
        } else if point >= range.end {
            range.start + out.len() + (point - range.end)
        } else {
            mapped.unwrap_or(range.start + out.len())
        }
    };
    let anchor = map(anchor, mapped.first().copied().flatten());
    let caret = map(caret, mapped.get(1).copied().flatten());
    Ok(Edit {
        range,
        insert: out,
        anchor,
        caret,
    })
}

/// A typed separator and its line wrap are one replacement. The scratch
/// copy covers only the lines intersecting the selection, not the document.
pub fn auto_fill(
    text: &str,
    selection: Range<usize>,
    separator: char,
    column: usize,
) -> Result<Edit> {
    let admission = td_alloc::Alloc::UNLIMITED;
    auto_fill_in(text, selection, separator, column, &admission)
}

pub fn auto_fill_in(
    text: &str,
    selection: Range<usize>,
    separator: char,
    column: usize,
    admission: &dyn td_alloc::Reservations,
) -> Result<Edit> {
    if !matches!(separator, ' ' | '\t') || !(20..=240).contains(&column) {
        return Err(Error::InvalidArgument);
    }
    get(text, selection.clone())?;
    let start = text::line(text, selection.start)?.start;
    let end = text::line(text, selection.end)?.end;
    // The selection consumes every newline between these fragments.
    let left = get(text, start..selection.start)?;
    let right = get(text, selection.end..end)?;
    let separator = if separator == ' ' { " " } else { "\t" };
    let mut working = String::new();
    td_alloc::reserve_string_in(admission, &mut working, left.len() + 1 + right.len())
        .map_err(|_| Error::Limit)?;
    for part in [left, separator, right] {
        td_alloc::push_str_in(admission, &mut working, part).map_err(|_| Error::Limit)?;
    }
    let row_text = working.as_str();
    let caret_in_row = left.len() + 1;
    if text::column(get(row_text, 0..caret_in_row)?) <= column
        || fill_prefix(row_text).len() == row_text.len()
    {
        let caret = selection.start + 1;
        return Ok(Edit {
            range: selection,
            insert: td_alloc::string_in(admission, separator).map_err(|_| Error::Limit)?,
            anchor: caret,
            caret,
        });
    }
    // Wrap only the words reached by typing. Rewrapping the untouched tail
    // can leave a sequence of single-word rows after an interior insertion.
    let prefix = fill_prefix(row_text);
    let mut out = String::new();
    append(admission, &mut out, prefix)?;
    let mut col = text::column(prefix);
    let mut first = true;
    let mut wrapped = false;
    let mut at = prefix.len();
    let mut last_end = at;
    let mut mapped = caret_in_row;
    for part in get(row_text, at..row_text.len())?.split_inclusive([' ', '\t']) {
        let word = part.trim_end_matches([' ', '\t']);
        if !word.is_empty() {
            let gap = get(row_text, last_end..at)?;
            let next_col = gap.bytes().fold(col, |col, b| {
                col.saturating_add(if b == b'\t' {
                    text::TAB_WIDTH - col % text::TAB_WIDTH
                } else {
                    1
                })
            });
            if !first
                && !wrapped
                && !quotes(word)
                && at <= caret_in_row
                && next_col.saturating_add(word.chars().count()) > column
            {
                let split = at.checked_sub(1).ok_or(Error::InvalidPosition)?;
                append(admission, &mut out, get(row_text, last_end..split)?)?;
                append(admission, &mut out, "\n")?;
                append(admission, &mut out, prefix)?;
                if caret_in_row > split {
                    mapped += prefix.len();
                }
                col = text::column(prefix);
                wrapped = true;
            } else {
                append(admission, &mut out, gap)?;
                col = next_col;
            }
            append(admission, &mut out, word)?;
            col = col.saturating_add(word.chars().count());
            first = false;
            last_end = at + word.len();
        }
        at += part.len();
    }
    append(
        admission,
        &mut out,
        get(row_text, last_end..row_text.len())?,
    )?;
    let caret = start + mapped;
    Ok(Edit {
        range: start..end,
        insert: out,
        anchor: caret,
        caret,
    })
}
