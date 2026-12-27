//! The changed lines of one file, shown in parts that a page can hold.
//!
//! A row is an unchanged, a removed or an added line. The rows of the whole
//! file are numbered from 0, so a place among them means the same however
//! many unchanged lines a page shows around the changes.
use super::*;
use std::fmt::{Display, Formatter};
use td_encoding::visible::{parts, Part};
use td_git::lines::{near, Hunk as Run};

/// The most lines from a side's first change to its last that are compared,
/// for their memory: 16 bytes each.
/// Past them the region is one replacement, shown whole like any other.
const MAX_LINES: usize = 1 << 20;

/// What one part holds: rows, and bytes of the page.
#[derive(Clone, Copy)]
struct Limits {
    rows: usize,
    bytes: usize,
}

const PART: Limits = Limits {
    rows: 2000,
    bytes: 256 << 10,
};

// Unchanged lines around a change: Git's default, some more, and all.
const NEAR: usize = 3;
const WIDE: usize = 20;
const ALL: usize = usize::MAX;
// A link to the lines above a hunk starts at most this far above it.
const ABOVE: usize = 200;
// Text is escaped in pieces of this many bytes between looks at the limit.
const PIECE: usize = 1024;

/// Where a part starts: a row, and the byte in it where the part before
/// ended inside a line longer than a part.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Spot {
    row: usize,
    byte: usize,
}

/// What of a file its own page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct View {
    context: usize,
    from: Spot,
}

impl View {
    pub(super) const START: Self = Self {
        context: NEAR,
        from: Spot { row: 0, byte: 0 },
    };

    /// `[&context=20|all][&from=ROW[.BYTE]]`, as `Display` writes it.
    pub(super) fn parse(mut tail: &str) -> Result<Self, Failure> {
        let mut view = Self::START;
        if let Some(rest) = tail.strip_prefix("&context=") {
            let end = rest.find('&').unwrap_or(rest.len());
            let (value, rest) = rest.split_at_checked(end).ok_or(Failure::Usage)?;
            view.context = match value {
                "20" => WIDE,
                "all" => ALL,
                _ => return Err(Failure::Usage),
            };
            tail = rest;
        }
        if tail.is_empty() {
            return Ok(view);
        }
        let from = tail.strip_prefix("&from=").ok_or(Failure::Usage)?;
        let number = |n: u64| usize::try_from(n).map_err(|_| Failure::Usage);
        let (row, byte) = match from.split_once('.') {
            Some((row, byte)) => (row, number(revision_number(byte)?)?),
            None => (from, 0),
        };
        let row = number(previous_number(row)?)?;
        view.from = Spot { row, byte };
        Ok(view)
    }

    fn at(self, row: usize) -> Self {
        let from = Spot { row, byte: 0 };
        Self { from, ..self }
    }
}

impl Display for View {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.context {
            NEAR => {}
            ALL => f.write_str("&amp;context=all")?,
            n => write!(f, "&amp;context={n}")?,
        }
        let Spot { row, byte } = self.from;
        if self.from != Spot::default() {
            write!(f, "&amp;from={row}")?;
        }
        if byte > 0 {
            write!(f, ".{byte}")?;
        }
        Ok(())
    }
}

/// The page that shows one file by itself: of a PR's or push's diff, or of what
/// changed since an approval.
#[derive(Clone, Copy)]
pub(super) enum File {
    In {
        of: diff::Of,
        step: usize,
        file: usize,
    },
    Since {
        key: Id,
        file: usize,
    },
}

impl Display for File {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::In { of, step, file } => {
                write!(f, "?{of}&amp;step={step}&amp;file={file}")
            }
            Self::Since { key, file } => write!(f, "?since={key}&amp;file={file}"),
        }
    }
}

/// The sizes of two sides that are not both UTF-8 text without NUL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Opaque {
    binary: bool,
    old: usize,
    new: usize,
}

struct Size(usize);

impl Display for Size {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let (unit, name) = match self.0 {
            1 => return f.write_str("1 byte"),
            n if n < 1 << 10 => return write!(f, "{n} bytes"),
            n if n < 1 << 20 => (1 << 10, "KiB"),
            _ => (1 << 20, "MiB"),
        };
        let (whole, tenths) = (self.0 / unit, self.0 % unit * 10 / unit);
        write!(f, "{whole}.{tenths} {name}")
    }
}

impl Opaque {
    pub(super) fn name(self) -> &'static str {
        if self.binary {
            "binary"
        } else {
            "not UTF-8"
        }
    }

    pub(super) fn show(self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.text(if self.binary {
            "<p>Binary data, so it has no lines to show: "
        } else {
            "<p>Not UTF-8 text, so its lines cannot be shown: "
        })?;
        let (old, new) = (Size(self.old), Size(self.new));
        match (self.old, self.new) {
            (0, _) => page.markup(format_args!("{new}.</p>")),
            (_, 0) => page.markup(format_args!("{old} before, nothing now.</p>")),
            _ => page.markup(format_args!("{old} before, {new} now.</p>")),
        }
    }
}

/// The content as text whose lines can be shown.
pub(in crate::repository::integrate) fn readable(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|s| !s.contains('\0'))
}

pub(super) fn pair<'a>(old: &'a [u8], new: &'a [u8]) -> Result<(&'a str, &'a str), Opaque> {
    match (readable(old), readable(new)) {
        (Some(old), Some(new)) => Ok((old, new)),
        _ => Err(Opaque {
            binary: old.contains(&0) || new.contains(&0),
            old: old.len(),
            new: new.len(),
        }),
    }
}

/// Lines of one side, counted from 0, and the bytes that hold them.
#[derive(Clone, Copy, Default)]
struct Span {
    line: usize,
    lines: usize,
    at: usize,
    end: usize,
}

impl Span {
    fn slide(&mut self, bytes: usize) {
        self.line += 1;
        self.at += bytes;
        self.end += bytes;
    }
}

/// Lines that became others. `row` is the first removed one's.
#[derive(Clone, Copy, Default)]
struct Edit {
    row: usize,
    old: Span,
    new: Span,
}

/// A place between two rows: the row and both sides' lines after it, and
/// the byte in the old text.
#[derive(Clone, Copy, Default)]
struct Mark {
    row: usize,
    old: usize,
    new: usize,
    at: usize,
}

/// Neighbouring edits with the unchanged rows around them, from row
/// `start` to `end`.
struct Hunk {
    first: usize,
    last: usize,
    lead: usize,
    tail: usize,
    start: usize,
    end: usize,
}

/// Rows of one kind that follow each other.
struct Rows<'t> {
    sign: char,
    text: &'t str,
    count: usize,
    at: Mark,
}

/// Two texts and every edit from the first to the second.
pub(super) struct Script<'t> {
    old: &'t str,
    new: &'t str,
    edits: Vec<Edit>,
    end: Mark,
}

fn line_count(text: &str) -> usize {
    text.bytes().filter(|b| *b == b'\n').count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

/// The bytes of the whole lines that both texts start with.
fn head(a: &[u8], b: &[u8]) -> usize {
    const BLOCK: usize = 4096;
    let blocks = a.chunks(BLOCK).zip(b.chunks(BLOCK));
    let same = blocks.take_while(|(a, b)| a == b).count() * BLOCK;
    let same = same.min(a.len());
    let (Some(x), Some(y)) = (a.get(same..), b.get(same..)) else {
        return 0;
    };
    let same = same + x.iter().zip(y).take_while(|(a, b)| a == b).count();
    let shared = a.get(..same).unwrap_or_default();
    shared
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1)
}

/// The bytes of the whole lines that both texts, which start a line, end
/// with.
fn tail(a: &[u8], b: &[u8]) -> usize {
    let same = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let starts = |s: &[u8]| {
        s.get(..s.len() - same)
            .is_some_and(|s| s.last().is_none_or(|b| *b == b'\n'))
    };
    if starts(a) && starts(b) {
        return same;
    }
    let shared = a.get(a.len() - same..).unwrap_or_default();
    let feed = shared.iter().position(|b| *b == b'\n');
    feed.map_or(0, |i| same - i - 1)
}

impl<'t> Script<'t> {
    /// Compare two texts. An edit stands for lines left when the steps run
    /// out, so there is one for every difference.
    fn read(
        admission: &impl Reservations,
        old: &'t str,
        new: &'t str,
        steps: &mut usize,
    ) -> Result<Self, Error> {
        let start = head(old.as_bytes(), new.as_bytes());
        let after = |s: &'t str| s.get(start..).ok_or(Error::Index);
        let (a, b) = (after(old)?, after(new)?);
        let cut = tail(a.as_bytes(), b.as_bytes());
        let middle = |s: &'t str| s.get(..s.len() - cut).ok_or(Error::Index);
        let (a, b) = (middle(a)?, middle(b)?);
        let first = line_count(old.get(..start).ok_or(Error::Index)?);
        let (n, m) = (line_count(a), line_count(b));
        let mut edits = Vec::new();
        let mut add = |old: Span, new: Span| {
            let edit = Edit { row: 0, old, new };
            td_alloc::push_in(admission, &mut edits, edit)
        };
        let whole = |lines, text: &str| Span {
            line: first,
            lines,
            at: start,
            end: start + text.len(),
        };
        if n.max(m) > MAX_LINES {
            add(whole(n, a), whole(m, b))?;
        } else if n + m > 0 {
            let split = |text: &'t str, lines| -> Result<Vec<&'t [u8]>, Error> {
                let mut out = td_alloc::with_capacity_in(admission, lines)?;
                for line in text.as_bytes().split_inclusive(|b| *b == b'\n') {
                    td_alloc::push_in(admission, &mut out, line)?;
                }
                Ok(out)
            };
            let (a, b) = (split(a, n)?, split(b, m)?);
            // A span's bytes follow those of the span before it.
            let next = |last: &mut Span, lines: &[&[u8]], (from, to): (usize, usize)| {
                let bytes = |range| -> Result<usize, Error> {
                    let lines: &[&[u8]] = lines.get(range).ok_or(Error::Index)?;
                    Ok(lines.iter().map(|l| l.len()).sum())
                };
                let done = last.line + last.lines - first;
                let at = last.end + bytes(done..from)?;
                *last = Span {
                    line: first + from,
                    lines: to - from,
                    at,
                    end: at + bytes(from..to)?,
                };
                Ok::<_, Error>(*last)
            };
            let (mut x, mut y) = (whole(0, ""), whole(0, ""));
            for Run { old, new } in near(admission, &a, &b, steps)? {
                add(next(&mut x, &a, old)?, next(&mut y, &b, new)?)?;
            }
        }
        slide(&mut edits, old, new);
        let mut added = 0;
        for edit in &mut edits {
            edit.row = edit.old.line + added;
            added += edit.new.lines;
        }
        let lines = line_count(old);
        Ok(Self {
            old,
            new,
            edits,
            end: Mark {
                row: lines + added,
                old: lines,
                new: line_count(new),
                at: old.len(),
            },
        })
    }

    fn counts(&self) -> (usize, usize) {
        let sum = |lines: fn(&Edit) -> usize| self.edits.iter().map(lines).sum();
        (sum(|e| e.new.lines), sum(|e| e.old.lines))
    }

    /// Where the unchanged rows before edit `k` start.
    fn left(&self, k: usize) -> Mark {
        let last = k.checked_sub(1).and_then(|k| self.edits.get(k));
        last.map_or(Mark::default(), |e| Mark {
            row: e.row + e.old.lines + e.new.lines,
            old: e.old.line + e.old.lines,
            new: e.new.line + e.new.lines,
            at: e.old.end,
        })
    }

    /// Where the unchanged rows before edit `k`, or the text, end.
    fn right(&self, k: usize) -> Mark {
        self.edits.get(k).map_or(self.end, |e| Mark {
            row: e.row,
            old: e.old.line,
            new: e.new.line,
            at: e.old.at,
        })
    }

    fn gap(&self, k: usize) -> usize {
        self.right(k).row - self.left(k).row
    }

    /// The hunk whose first edit is `first`. Edits whose unchanged gap fits
    /// both contexts share one.
    fn hunk(&self, first: usize, context: usize) -> Option<Hunk> {
        self.edits.get(first)?;
        let mut last = first;
        while last + 1 < self.edits.len() && self.gap(last + 1) <= context.saturating_mul(2) {
            last += 1;
        }
        let (lead, tail) = (
            self.gap(first).min(context),
            self.gap(last + 1).min(context),
        );
        Some(Hunk {
            first,
            last,
            lead,
            tail,
            start: self.right(first).row - lead,
            end: self.left(last + 1).row + tail,
        })
    }

    fn hunks(&self, context: usize) -> impl Iterator<Item = Hunk> + '_ {
        let mut next = 0;
        std::iter::from_fn(move || {
            let hunk = self.hunk(next, context)?;
            next = hunk.last + 1;
            Some(hunk)
        })
    }

    /// How many rows a view of this context shows before `row`.
    fn before(&self, context: usize, row: usize) -> usize {
        self.hunks(context)
            .map(|h| h.end.min(row).saturating_sub(h.start))
            .sum()
    }

    /// The row that a view of this context shows after `count` others.
    fn row(&self, context: usize, mut count: usize) -> usize {
        for hunk in self.hunks(context) {
            let rows = hunk.end - hunk.start;
            if count < rows {
                return hunk.start + count;
            }
            count -= rows;
        }
        self.end.row
    }

    /// The hunk's rows by kind: the lead, then of each edit the removed
    /// lines, the added ones and the unchanged ones after it.
    fn rows(&self, hunk: &Hunk, n: usize) -> Result<Option<Rows<'t>>, Error> {
        let Some(n) = n.checked_sub(1) else {
            let (from, to) = (self.left(hunk.first), self.right(hunk.first));
            let text = self.old.get(from.at..to.at).ok_or(Error::Index)?;
            // The gap ends with the LF that ends its last line.
            let feed = text.rmatch_indices('\n').nth(hunk.lead);
            let skip = feed.map_or(0, |(i, _)| i + 1);
            return Ok(Some(Rows {
                sign: ' ',
                text: text.get(skip..).ok_or(Error::Index)?,
                count: hunk.lead,
                at: Mark {
                    row: to.row - hunk.lead,
                    old: to.old - hunk.lead,
                    new: to.new - hunk.lead,
                    at: from.at + skip,
                },
            }));
        };
        let k = hunk.first + n / 3;
        let Some(e) = self.edits.get(k).filter(|_| k <= hunk.last) else {
            return Ok(None);
        };
        let start = self.right(k);
        let after = self.left(k + 1);
        let (sign, text, count, at) = match n % 3 {
            0 => ('-', self.old.get(e.old.at..e.old.end), e.old.lines, start),
            1 => (
                '+',
                self.new.get(e.new.at..e.new.end),
                e.new.lines,
                Mark {
                    row: start.row + e.old.lines,
                    old: after.old,
                    ..start
                },
            ),
            _ => (
                ' ',
                self.old.get(after.at..self.right(k + 1).at),
                if k == hunk.last {
                    hunk.tail
                } else {
                    self.gap(k + 1)
                },
                after,
            ),
        };
        Ok(Some(Rows {
            sign,
            text: text.ok_or(Error::Index)?,
            count,
            at,
        }))
    }

    /// Git's header for the hunk's rows from row `from` on.
    fn header(
        &self,
        page: &mut Page<'_, impl Reservations>,
        hunk: &Hunk,
        from: usize,
        id: (usize, usize),
    ) -> Render {
        let mut sides: Option<[(usize, usize); 2]> = None;
        let mut n = 0;
        while let Some(rows) = self.rows(hunk, n)? {
            n += 1;
            let skip = from.saturating_sub(rows.at.row);
            if skip >= rows.count {
                continue;
            }
            let on = |side: char| usize::from(rows.sign == ' ' || rows.sign == side);
            let [old, new] = sides.get_or_insert([
                (rows.at.old + skip * on('-'), 0),
                (rows.at.new + skip * on('+'), 0),
            ]);
            old.1 += (rows.count - skip) * on('-');
            new.1 += (rows.count - skip) * on('+');
        }
        let Some([(old, o), (new, n)]) = sides else {
            return Ok(());
        };
        // Git names the line before an empty side.
        let line = |line: usize, count: usize| line + usize::from(count > 0);
        let (file, hunk) = id;
        page.markup(format_args!(
            "<a class=\"hunk\" id=\"f{file}-{hunk}\" href=\"#f{file}-{hunk}\">@@ -{},{o} +{},{n} @@</a>\n",
            line(old, o),
            line(new, n)
        ))
    }

    /// Show rows from the view's start until a part is full, and say where
    /// the next one starts. A row that does not fit the rest of a part
    /// starts the next; only one that no part holds is split.
    fn part(
        &self,
        page: &mut Page<'_, impl Reservations>,
        style: Style,
        view: View,
        limits: Limits,
    ) -> Result<Option<Spot>, Error> {
        let View { context, from } = view;
        let begin = page.body.len();
        let (mut shown, mut above) = (0, from.row);
        for (i, hunk) in self.hunks(context).enumerate() {
            if hunk.end <= from.row {
                continue;
            }
            let skipped = hunk.start.saturating_sub(above);
            above = hunk.end;
            style.gap(page, skipped, hunk.start - skipped.min(ABOVE))?;
            // A header goes with the first row below it.
            let mut mark = page.body.len();
            if context != ALL {
                self.header(page, &hunk, from.row, (style.file(), i + 1))?;
            }
            let mut n = 0;
            while let Some(rows) = self.rows(&hunk, n)? {
                n += 1;
                let skip = from.row.saturating_sub(rows.at.row);
                let lines = rows.text.split_inclusive('\n').take(rows.count);
                let mut open = false;
                for (i, line) in lines.enumerate().skip(skip) {
                    let row = rows.at.row + i;
                    let byte = if row == from.row { from.byte } else { 0 };
                    let mut rest = Some(byte);
                    if shown < limits.rows {
                        if !open {
                            style.open(page, rows.sign)?;
                        }
                        rest = style.row(page, &rows, i, line, byte, limits.bytes)?;
                    }
                    let over = rest.is_some() || page.body.len() - begin > limits.bytes;
                    if over && shown > 0 {
                        page.body.truncate(mark);
                        if open {
                            style.close(page, rows.sign)?;
                        }
                        return Ok(Some(Spot { row, byte }));
                    }
                    (shown, open, mark) = (shown + 1, true, page.body.len());
                    if let Some(byte) = rest {
                        style.close(page, rows.sign)?;
                        return Ok(Some(Spot { row, byte }));
                    }
                }
                if open {
                    style.close(page, rows.sign)?;
                    mark = page.body.len();
                }
            }
        }
        style.gap(page, self.end.row.saturating_sub(above), above)?;
        Ok(None)
    }
}

/// How rows look: in a section of a full diff, or on the file's own page.
#[derive(Clone, Copy)]
enum Style {
    /// Runs of removed and added lines are one element each and unchanged
    /// lines bare text, so a line costs its sign and its LF.
    Section(File),
    /// Every line has its numbers, which line comments name.
    Page(File),
}

impl Style {
    fn file(self) -> usize {
        let (Self::Section(file) | Self::Page(file)) = self;
        let (File::In { file, .. } | File::Since { file, .. }) = file;
        file
    }

    /// Say how many unchanged lines are left out, and show them from `row`.
    fn gap(self, page: &mut Page<'_, impl Reservations>, count: usize, row: usize) -> Render {
        let Self::Page(file) = self else {
            return Ok(());
        };
        if count == 0 {
            return Ok(());
        }
        let context = ALL;
        let all = View {
            context,
            ..View::START
        }
        .at(row);
        let s = plural(count);
        page.markup(format_args!(
            "<a class=\"gap\" href=\"{file}{all}\">{count} unchanged line{s}</a>\n"
        ))
    }

    fn open(self, page: &mut Page<'_, impl Reservations>, sign: char) -> Render {
        match (self, sign) {
            (Self::Section(_), '-') => page.text("<del>"),
            (Self::Section(_), '+') => page.text("<ins>"),
            _ => Ok(()),
        }
    }

    fn close(self, page: &mut Page<'_, impl Reservations>, sign: char) -> Render {
        match (self, sign) {
            (Self::Section(_), '-') => page.text("</del>"),
            (Self::Section(_), '+') => page.text("</ins>"),
            _ => Ok(()),
        }
    }

    /// The `i`th of `rows` from byte `from` on. Answers where it stops if
    /// that takes more than `limit` bytes of the page.
    fn row(
        self,
        page: &mut Page<'_, impl Reservations>,
        rows: &Rows<'_>,
        i: usize,
        line: &str,
        from: usize,
        limit: usize,
    ) -> Result<Option<usize>, Error> {
        let sign = rows.sign;
        if let Self::Page(_) = self {
            let class = match sign {
                '+' => "add",
                '-' => "del",
                _ => "same",
            };
            page.markup(format_args!("<span class=\"{class}\">"))?;
            for (class, first, other) in [("o", rows.at.old, '+'), ("n", rows.at.new, '-')] {
                page.markup(format_args!("<i class=\"{class}\">"))?;
                if sign == other {
                    page.text("      ")?;
                } else {
                    page.markup(format_args!("{:5} ", first + i + 1))?;
                }
                page.text("</i>")?;
            }
        }
        page.text(match sign {
            '+' => "+",
            '-' => "-",
            _ => " ",
        })?;
        let content = line.strip_suffix('\n').unwrap_or(line);
        // An address may name a byte the line does not have.
        let from = from.min(content.len());
        if from > 0 {
            page.markup(format_args!("<em>from byte {}:</em> ", from + 1))?;
        }
        let rest = piece(page, content, from, limit)?;
        if rest.is_some() {
            page.text("<em> · This line goes on</em>")?;
        } else if !line.ends_with('\n') {
            page.text("<em> · No final LF</em>")?;
        }
        page.text(match self {
            Self::Section(_) => "\n",
            Self::Page(_) => "</span>\n",
        })?;
        Ok(rest)
    }
}

/// Escape and mark a line from byte `from` on until it has taken `limit`
/// bytes of the page. Answers the byte that comes next if some are left.
fn piece(
    page: &mut Page<'_, impl Reservations>,
    line: &str,
    from: usize,
    limit: usize,
) -> Result<Option<usize>, Error> {
    let from = line.floor_char_boundary(from);
    let start = page.body.len();
    let mut end = 0;
    // The whole line decides what is marked, so a split changes no mark.
    for part in parts(line) {
        let mut at = end;
        end += match part {
            Part::Text(text) => text.len(),
            Part::Hidden(c) => c.len_utf8(),
        };
        while at.max(from) < end {
            at = at.max(from);
            if page.body.len() - start >= limit {
                return Ok(Some(at));
            }
            if let Part::Hidden(c) = part {
                page.mark(c)?;
                break;
            }
            let to = line.floor_char_boundary(end.min(at + PIECE));
            let text = line.get(at..to).ok_or(Error::Index)?;
            for (i, text) in text.split('\r').enumerate() {
                if i > 0 {
                    page.mark('\r')?;
                }
                page.escape(text.as_bytes(), true)?;
            }
            at = to;
        }
    }
    Ok(None)
}

/// Move each pure insertion or removal down as far as it still says the
/// same, as Git does, so that a new function starts at its first line. One
/// unchanged line stays before the next edit.
fn slide(edits: &mut [Edit], old: &str, new: &str) {
    let mut limit = None;
    for edit in edits.iter_mut().rev() {
        let text = match (edit.old.lines, edit.new.lines) {
            (0, _) => new,
            (_, 0) => old,
            _ => "",
        };
        loop {
            let span = if edit.old.lines == 0 {
                edit.new
            } else {
                edit.old
            };
            let line = |at| text.get(at..).and_then(|s| s.split_inclusive('\n').next());
            let (Some(first), Some(next)) = (line(span.at), line(span.end)) else {
                break;
            };
            let bytes = next.len();
            if first != next || limit.is_some_and(|at| edit.old.end + bytes >= at) {
                break;
            }
            edit.old.slide(bytes);
            edit.new.slide(bytes);
        }
        limit = Some(edit.old.at);
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Count the lines a file's changes add and remove. Content that is no
/// text, or past the page's budget, has no count.
pub(super) fn count(
    admission: &impl Reservations,
    old: &[u8],
    new: &[u8],
    budget: &mut stat::PageBudget,
) -> Result<stat::Stat, Error> {
    use stat::Stat;
    let (old, new) = match pair(old, new) {
        Ok(pair) => pair,
        Err(opaque) => return Ok(Stat::Opaque(opaque)),
    };
    let script = budget.compare(|steps| Script::read(admission, old, new, steps))?;
    Ok(script.map_or(Stat::Uncounted, |script| {
        let (added, removed) = script.counts();
        Stat::Lines { added, removed }
    }))
}

/// A file's changes in Git's unified form as a page of many files shows
/// them: hunks with three lines of context, each opened by a header linking
/// itself, up to one part. The file's own page goes on from there.
pub(super) fn section(
    page: &mut Page<'_, impl Reservations>,
    old: &[u8],
    new: &[u8],
    budget: &mut stat::PageBudget,
    file: File,
) -> Render {
    if old == new {
        return page.text(if old.is_empty() {
            "<p>An empty file.</p>"
        } else {
            "<p>No content change.</p>"
        });
    }
    let (old, new) = match pair(old, new) {
        Ok(pair) => pair,
        Err(opaque) => return opaque.show(page),
    };
    let admission = page.admission;
    let Some(script) = budget.compare(|steps| Script::read(admission, old, new, steps))? else {
        return spent(page, file);
    };
    page.text("<pre class=\"diff\">")?;
    let next = script.part(page, Style::Section(file), View::START, PART)?;
    page.text("</pre>")?;
    if let Some(from) = next {
        let left = script.before(NEAR, ALL) - script.before(NEAR, from.row);
        let view = View {
            from,
            ..View::START
        };
        let s = plural(left);
        page.markup(format_args!(
            "<p class=\"more\"><a href=\"{file}{view}\">Next lines of this file</a> · {left} more line{s}</p>"
        ))?;
    }
    Ok(())
}

/// What a section says of a file past its page's budget.
pub(super) fn spent(page: &mut Page<'_, impl Reservations>, file: File) -> Render {
    page.markup(format_args!(
        "<p>Not shown here, since this page has read or compared as much as one page may. <a href=\"{file}\">Open the file by itself</a>.</p>"
    ))
}

/// One part of a file's changes on its own page, with line numbers and
/// links to the lines around it. Says whether it shows lines.
pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    old: &[u8],
    new: &[u8],
    file: File,
    view: View,
) -> Result<bool, Error> {
    if old == new {
        page.text(if old.is_empty() {
            "<p>An empty file.</p>"
        } else {
            "<p>No content change.</p>"
        })?;
        return Ok(false);
    }
    let (old, new) = match pair(old, new) {
        Ok(pair) => pair,
        Err(opaque) => {
            opaque.show(page)?;
            return Ok(false);
        }
    };
    let mut steps = stat::FILE_STEPS;
    let script = Script::read(page.admission, old, new, &mut steps)?;
    script.page(page, file, view, PART)?;
    Ok(true)
}

impl Script<'_> {
    fn page(
        &self,
        page: &mut Page<'_, impl Reservations>,
        file: File,
        view: View,
        limits: Limits,
    ) -> Render {
        let View { context, from } = view;
        page.text("<nav class=\"groups\" aria-label=\"Unchanged lines shown\">")?;
        for (other, words) in [
            (NEAR, "Changes"),
            (WIDE, "More around them"),
            (ALL, "Whole file"),
        ] {
            let current = if other == context {
                " aria-current=\"true\""
            } else {
                ""
            };
            let to = View {
                context: other,
                ..View::START
            };
            let to = to.at(from.row);
            page.markup(format_args!("<a href=\"{file}{to}\"{current}>{words}</a>"))?;
        }
        page.text("</nav>")?;
        let (above, total) = (self.before(context, from.row), self.before(context, ALL));
        if from != Spot::default() {
            if above < total {
                let first = above + 1;
                page.markup(format_args!(
                    "<p>From line {first} of the {total} shown.</p>"
                ))?;
            } else {
                let s = plural(total);
                page.markup(format_args!(
                    "<p>Past the last of the {total} line{s} shown.</p>"
                ))?;
            }
        }
        page.text("<pre class=\"patch\">")?;
        let next = self.part(page, Style::Page(file), view, limits)?;
        page.text("</pre>")?;
        if from == Spot::default() && next.is_none() {
            return Ok(());
        }
        page.text("<nav class=\"groups\" aria-label=\"Parts of this file\">")?;
        if from != Spot::default() {
            let to = view.at(self.row(context, above.saturating_sub(limits.rows)));
            let to = if above <= limits.rows { view.at(0) } else { to };
            page.markup(format_args!("<a href=\"{file}{to}\">Previous lines</a>"))?;
        }
        if let Some(from) = next {
            let left = total - self.before(context, from.row);
            let to = View { from, ..view };
            page.markup(format_args!(
                "<a href=\"{file}{to}\">Next lines <small>{left} more</small></a>"
            ))?;
        }
        page.text("</nav>")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    static ALLOC: Alloc = Alloc::UNLIMITED;
    const KEY: Id = Id::Sha256([0; 32]);
    const FILE: File = File::In {
        of: diff::Of::Pr(KEY),
        step: 0,
        file: 7,
    };

    fn page<A: Reservations>(
        admission: &A,
        run: impl FnOnce(&mut Page<'_, A>) -> Render,
    ) -> Result<String, Error> {
        let mut page = Page {
            admission,
            body: Vec::new(),
        };
        run(&mut page)?;
        Ok(String::from_utf8(page.body).unwrap())
    }

    fn read<'t>(old: &'t str, new: &'t str) -> Script<'t> {
        let mut steps = stat::FILE_STEPS;
        Script::read(&ALLOC, old, new, &mut steps).unwrap()
    }

    /// A file page's part and where the next one starts.
    fn part(
        script: &Script<'_>,
        style: Style,
        view: View,
        limits: Limits,
    ) -> (String, Option<Spot>) {
        let mut next = None;
        let html = page(&ALLOC, |page| {
            next = script.part(page, style, view, limits)?;
            Ok(())
        });
        (html.unwrap(), next)
    }

    fn view(context: usize) -> View {
        View {
            context,
            ..View::START
        }
    }

    /// The file's own page.
    fn shown(old: &[u8], new: &[u8], view: View) -> String {
        page(&ALLOC, |page| show(page, old, new, FILE, view).map(drop)).unwrap()
    }

    fn sectioned(old: &[u8], new: &[u8]) -> String {
        let mut budget = stat::PageBudget::starting_now();
        page(&ALLOC, |page| section(page, old, new, &mut budget, FILE)).unwrap()
    }

    fn counted(old: &[u8], new: &[u8]) -> stat::Stat {
        let mut budget = stat::PageBudget::starting_now();
        count(&ALLOC, old, new, &mut budget).unwrap()
    }

    /// The text without its tags. The tests' lines hold no entity.
    fn bare(html: &str) -> String {
        html.split('<')
            .map(|s| s.split_once('>').map_or(s, |(_, text)| text))
            .collect()
    }

    /// Apply a part's hunks to the old text, as a reader of the page would.
    struct Patched<'t> {
        old: Vec<&'t str>,
        at: usize,
        out: String,
    }

    impl Patched<'_> {
        fn hunks(&mut self, text: &str) {
            for line in text.split_inclusive('\n') {
                if let Some(header) = line.strip_prefix("@@ -") {
                    let (old, _) = header.split_once(" +").unwrap();
                    let (from, count) = old.split_once(',').unwrap();
                    let from: usize = from.parse().unwrap();
                    let from = from - usize::from(count != "0");
                    self.out.extend(self.old[self.at..from].iter().copied());
                    self.at = from;
                    continue;
                }
                let (sign, text) = line.split_at(1);
                let text = text.strip_suffix(" · No final LF\n").unwrap_or(text);
                if sign != "+" {
                    assert_eq!(self.old[self.at], text);
                    self.at += 1;
                }
                if sign != "-" {
                    self.out.push_str(text);
                }
            }
        }

        fn end(mut self) -> String {
            self.out.extend(self.old[self.at..].iter().copied());
            self.out
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn line(&mut self) -> String {
            // Few different lines, so that many repeat.
            format!("l{}\n", self.below(12))
        }
    }

    /// A text and another made from it by edits in a few places.
    fn random(seed: u64) -> (String, String) {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let rows = random.below(120);
        let old: Vec<String> = (0..rows).map(|_| random.line()).collect();
        let mut new = old.clone();
        for _ in 0..random.below(6) {
            let at = random.below(new.len() + 1);
            let gone = random.below(5).min(new.len() - at);
            let made: Vec<String> = (0..random.below(5)).map(|_| random.line()).collect();
            new.splice(at..at + gone, made);
        }
        let mut text = |lines: Vec<String>| {
            let mut text = lines.concat();
            if random.below(4) == 0 {
                text.pop();
            }
            text
        };
        (text(old), text(new))
    }

    #[test]
    fn the_shown_hunks_applied_to_the_old_text_give_the_new_one() {
        for seed in 0..4000 {
            let (old, new) = random(seed);
            let script = read(&old, &new);
            let mut random = Random(seed + 1);
            let context = [NEAR, WIDE][random.below(2)];
            let limits = Limits {
                rows: 1 + random.below(40),
                bytes: 20 + random.below(400),
            };
            let mut patched = Patched {
                old: old.split_inclusive('\n').collect(),
                at: 0,
                out: String::new(),
            };
            let mut view = view(context);
            loop {
                let (html, next) = part(&script, Style::Section(FILE), view, limits);
                patched.hunks(&bare(&html));
                let Some(from) = next else { break };
                assert!(from.row > view.from.row && from.byte == 0, "{seed}");
                view.from = from;
            }
            assert_eq!(patched.end(), new, "{seed}: {old:?}");
        }
    }

    /// Read every part of the whole file and check each row's numbers.
    #[test]
    fn the_whole_file_in_parts_holds_every_line_under_its_numbers() {
        for seed in 0..1500 {
            let (old, new) = random(seed);
            let script = read(&old, &new);
            let limits = Limits {
                rows: 1 + Random(seed + 1).below(40),
                bytes: 4096,
            };
            let (before, after): (Vec<&str>, Vec<&str>) = (
                old.split_inclusive('\n').collect(),
                new.split_inclusive('\n').collect(),
            );
            let (mut o, mut n) = (0, 0);
            let mut view = view(ALL);
            loop {
                let (html, next) = part(&script, Style::Page(FILE), view, limits);
                let html = html.replace("<em> · No final LF</em>", "");
                for row in bare(&html).split_inclusive('\n') {
                    if script.edits.is_empty() {
                        break;
                    }
                    let (numbers, row) = row.split_at(12);
                    let (left, right) = numbers.split_at(6);
                    let (sign, text) = row.split_at(1);
                    if sign != "+" {
                        assert_eq!(left.trim(), (o + 1).to_string());
                        assert_eq!(before[o].trim_end(), text.trim_end());
                        o += 1;
                    } else {
                        assert_eq!(left.trim(), "");
                    }
                    if sign != "-" {
                        assert_eq!(right.trim(), (n + 1).to_string());
                        assert_eq!(after[n].trim_end(), text.trim_end());
                        n += 1;
                    } else {
                        assert_eq!(right.trim(), "");
                    }
                }
                let Some(from) = next else { break };
                view.from = from;
            }
            if old != new {
                assert_eq!((o, n), (before.len(), after.len()), "{seed}");
            }
        }
    }

    /// A text of `n` lines and about `bytes` bytes.
    fn big(n: usize, bytes: usize) -> String {
        let pad = "x".repeat(bytes / n - 8);
        (0..n).map(|i| format!("{i:6} {pad}\n")).collect()
    }

    #[test]
    fn small_changes_far_apart_in_a_large_file_are_exact() {
        let old = big(60_000, 4 << 20);
        let line = |n: usize| old.split_inclusive('\n').nth(n - 1).unwrap();
        let new = old.replace(line(11), "eleven\n").replace(line(59_990), "");
        assert!(old.len() > 4_000_000);
        let stat = stat::Stat::Lines {
            added: 1,
            removed: 2,
        };
        assert_eq!(counted(old.as_bytes(), new.as_bytes()), stat);
        for html in [
            sectioned(old.as_bytes(), new.as_bytes()),
            shown(old.as_bytes(), new.as_bytes(), View::START),
        ] {
            assert!(html.contains("@@ -8,7 +8,7 @@"), "{html}");
            assert!(html.contains("@@ -59987,7 +59987,6 @@"), "{html}");
            assert!(html.len() < 12_000, "{}", html.len());
        }
        let html = shown(old.as_bytes(), new.as_bytes(), View::START);
        let gap = |count, from| {
            format!("file=7&amp;context=all&amp;from={from}\">{count} unchanged lines</a>\n")
        };
        let top = "file=7&amp;context=all\">7 unchanged lines</a>\n";
        // Before, between and after: the last lines above each hunk, and
        // the first below the last one.
        for link in [top.to_owned(), gap(59_972, 59_787), gap(7, 59_994)] {
            assert!(html.contains(&link), "{link}\n{html}");
        }
        assert!(html.contains("<i class=\"o\">59990 </i><i class=\"n\">      </i>-"));
        assert!(html.contains("<i class=\"o\">59991 </i><i class=\"n\">59990 </i> "));
    }

    #[test]
    fn a_file_of_very_many_lines_is_compared_by_lines() {
        let old = big(600_000, 8 << 20);
        let line = |i: usize| old.split_inclusive('\n').nth(i).unwrap().to_owned();
        let new = old
            .replacen(&line(3), "three\n", 1)
            .replacen(&line(599_990), "", 1);
        let stat = stat::Stat::Lines {
            added: 1,
            removed: 2,
        };
        assert_eq!(counted(old.as_bytes(), new.as_bytes()), stat);
    }

    #[test]
    fn a_large_change_is_shown_in_parts() {
        let new = big(20_000, 1 << 20);
        let html = sectioned(b"", new.as_bytes());
        assert!(html.contains("@@ -0,0 +1,20000 @@"));
        assert_eq!(html.matches("\n+").count() + 1, PART.rows);
        let more = "file=7&amp;from=2000\">Next lines of this file</a> · 18000 more lines</p>";
        assert!(html.ends_with(more), "{html}");
        let (mut at, mut pages, mut lines) = (View::START, 0, 0);
        loop {
            let html = shown(b"", new.as_bytes(), at);
            assert!(html.len() < 2 * PART.bytes);
            pages += 1;
            lines += html.matches("</i>+").count();
            assert_eq!(html.contains(">Previous lines</a>"), pages > 1);
            let Some((link, _)) = html.split_once("\">Next lines <small>") else {
                break;
            };
            let from = link.rsplit_once("&amp;from=").unwrap().1;
            at = View::parse(&format!("&from={from}")).ok().unwrap();
        }
        assert_eq!((pages, lines), (10, 20_000));
        // The way back: from the third part to the second, then the first.
        for (from, previous) in [(4000, "&amp;from=2000"), (2000, "")] {
            let html = shown(b"", new.as_bytes(), View::START.at(from));
            let link = format!("file=7{previous}\">Previous lines</a>");
            assert!(html.contains(&link), "{link}");
            assert!(html.contains(&format!("From line {} of the 20000 shown", from + 1)));
        }
        // Past the end there is nothing but the way back.
        let html = shown(b"", new.as_bytes(), View::START.at(usize::MAX));
        assert!(html.contains("<pre class=\"patch\"></pre>") && html.contains("Previous lines"));
    }

    #[test]
    fn a_line_longer_than_a_part_is_split() {
        // Marks and escapes make the page longer than the text.
        let long = "<\u{202e}\ré".repeat(60_000);
        let new = format!("short\n{long}\nend\n");
        let script = read("short\nend\n", &new);
        let (mut view, mut text, mut splits) = (view(NEAR), String::new(), 0);
        loop {
            let (html, next) = part(&script, Style::Page(FILE), view, PART);
            assert!(html.len() < PART.bytes + (16 << 10), "{}", html.len());
            for row in html.split("</i>+").skip(1) {
                let row = row.split_once("</span>\n").unwrap().0;
                let row = row.split_once(":</em> ").map_or(row, |(_, row)| row);
                text += row.trim_end_matches("<em> · This line goes on</em>");
            }
            let Some(from) = next else { break };
            splits += usize::from(from.byte > 0);
            view.from = from;
        }
        assert!(splits > 5);
        let whole = "&lt;<em>U+202E</em><em>U+000D</em>é";
        assert_eq!(text, whole.repeat(60_000));
        // Any byte is a good start, also inside a character.
        view.from = Spot { row: 1, byte: 3 };
        let (html, _) = part(&script, Style::Page(FILE), view, PART);
        assert!(html.contains("+<em>from byte 4:</em> <em>U+202E</em><em>U+000D</em>é&lt;"));
    }

    #[test]
    fn an_address_past_the_text_stops_at_its_end() {
        let new = "short\nend\n";
        for (byte, says) in [(3, 4), (5, 6), (6, 6), (usize::MAX, 6)] {
            let from = Spot { row: 0, byte };
            let view = View { context: ALL, from };
            let html = shown(b"end\n", new.as_bytes(), view);
            let first = html.split("</i>+").nth(1).unwrap();
            assert!(
                first.starts_with(&format!("<em>from byte {says}:</em> ")),
                "{html}"
            );
        }
        let most = View::parse("&from=18446744073709551615.18446744073709551615");
        let html = shown(b"end\n", new.as_bytes(), most.ok().unwrap());
        assert!(html.contains("<pre class=\"patch\"></pre>"), "{html}");
    }

    #[test]
    fn a_part_past_the_last_change_names_no_line_there() {
        let old = big(400, 8000);
        let new = old.replace("   200 ", "   changed ");
        let html = |view: View| shown(old.as_bytes(), new.as_bytes(), view);
        // The lines after the last hunk, then only the changes from there.
        let whole = html(view(ALL).at(205));
        assert!(whole.contains("<p>From line 206 of the 401 shown.</p>"));
        for row in [205, 400, 401, usize::MAX] {
            let near = html(View::START.at(row));
            assert!(
                near.contains("<p>Past the last of the 8 lines shown.</p>"),
                "{near}"
            );
            assert!(!near.contains("From line"), "{near}");
        }
        assert!(html(View::START.at(204)).contains("<p>From line 8 of the 8 shown.</p>"));
    }

    #[test]
    fn views_parse_as_they_are_written() {
        let spots = [(0, 0), (0, 5), (12, 0), (12, 5)];
        for context in [NEAR, WIDE, ALL] {
            for (row, byte) in spots {
                let from = Spot { row, byte };
                let view = View { context, from };
                let text = view.to_string().replace("&amp;", "&");
                assert_eq!(View::parse(&text).ok(), Some(view), "{text}");
            }
        }
        for bad in [
            "&context=3",
            "&context=",
            "&context=all&context=all",
            "&from=",
            "&from=01",
            "&from=1.0",
            "&from=1.",
            "&from=1.2.3",
            "&from=1&context=all",
            "&from=-1",
            "&",
            "x",
        ] {
            assert!(View::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unchanged_lines_around_a_change_are_a_choice() {
        let old = big(400, 8000);
        let new = old.replace("   200 ", "   changed ");
        let html = |view| shown(old.as_bytes(), new.as_bytes(), view);
        let rows = |html: &str| html.matches("<span class=").count();
        assert_eq!(rows(&html(View::START)), 8);
        assert_eq!(rows(&html(view(WIDE))), 42);
        let whole = html(view(ALL));
        assert_eq!(rows(&whole), 401);
        assert!(!whole.contains("@@") && !whole.contains("class=\"gap\""));
        assert!(whole.contains("context=all\" aria-current=\"true\">Whole file</a>"));
        for link in [
            "file=7\">Changes</a>",
            "&amp;context=20\">More around them</a>",
        ] {
            assert!(whole.contains(link), "{link}");
        }
    }

    #[test]
    fn a_new_block_starts_at_its_first_line() {
        let old = "1\n2\n3\na {\n}\n\nz {\n}\n";
        let new = "one\n2\n3\na {\n}\n\nb {\n}\n\nz {\n}\n";
        let html = bare(&sectioned(old.as_bytes(), new.as_bytes()));
        assert!(html.ends_with("\n }\n \n+b {\n+}\n+\n z {\n }\n"), "{html}");
    }

    #[test]
    fn line_endings_controls_and_memory() {
        let old = b"before\nkeep\nend\n";
        let new = "after\nkeep\nend\r\n<&\u{202e}".as_bytes();
        let patch = |n| {
            page(&Alloc::new(n), |page| {
                show(page, old, new, FILE, View::START).map(drop)
            })
        };
        let got = patch(usize::MAX).unwrap();
        for value in [
            "</i>-before",
            "</i>+after",
            "</i> keep",
            "</i>-end",
            "</i>+end<em>U+000D",
            "&lt;&amp;<em>U+202E",
            "No final LF",
        ] {
            assert!(got.contains(value), "{got}");
        }
        let n = (0..64)
            .find(|&n| match patch(n) {
                Err(Error::Allocation) => false,
                result => {
                    assert_eq!(result.unwrap(), got);
                    true
                }
            })
            .unwrap();
        assert!(n >= 4);
    }

    #[test]
    fn raw_review_text_keeps_cr() {
        let admission = Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        page.review_text(b"before\xff\r\nafter", true).unwrap();
        page.review_text(b"x\xff\r", false).unwrap();
        assert_eq!(
            page.body,
            b"before\\xff<em>U+000D</em>\nafterx\\xff<em>U+000D</em>"
        );
        page.body.clear();
        page.review_text(b"\xff\r\n\xe2\x80\xae", true).unwrap();
        assert_eq!(page.body, b"\\xff<em>U+000D</em>\n<em>U+202E</em>");
    }

    #[test]
    fn a_row_marks_what_review_text_marks() {
        let line = "a\u{fe0f}\u{2764}\u{fe0f} 1\u{fe0f}\u{20e3}\r\u{fe0f}\u{200b}\u{7f}\t<\u{e000}";
        let want = page(&ALLOC, |page| page.review_text(line.as_bytes(), true));
        let got = page(&ALLOC, |page| {
            assert_eq!(piece(page, line, 0, 4096), Ok(None));
            Ok(())
        });
        assert_eq!(got, want);
    }

    #[test]
    fn counts_match_the_rows_the_file_view_shows() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"a\nb\nc\nd\n", b"a\nx\nc\ny\nz\n"),
            (b"", b"one\ntwo\nthree"),
            (b"gone\nalso gone\n", b""),
            (b"keep\nend", b"keep\nend\n"),
            (b"x\ny\nx\ny\nx\n", b"y\nx\ny\ny\nx\ny\n"),
        ];
        for (old, new) in cases {
            let text = shown(old, new, View::START);
            let stat = stat::Stat::Lines {
                added: text.matches("</i>+").count(),
                removed: text.matches("</i>-").count(),
            };
            assert_eq!(counted(old, new), stat, "{text}");
        }
        let none = stat::Stat::Lines {
            added: 0,
            removed: 0,
        };
        assert_eq!(counted(b"same\n", b"same\n"), none);
    }

    #[test]
    fn what_is_no_text_says_what_it_is_and_how_large() {
        let mib = vec![0; (5 << 20) / 2];
        let cases: &[(&[u8], &[u8], &str)] = &[
            (
                b"text\n",
                b"a\0b",
                "Binary data, so it has no lines to show: 5 bytes before, 3 bytes now.",
            ),
            (
                b"",
                &mib,
                "Binary data, so it has no lines to show: 2.5 MiB.",
            ),
            (
                &mib[..1600],
                b"",
                "Binary data, so it has no lines to show: 1.5 KiB before, nothing now.",
            ),
            (
                b"\xff",
                b"\xfe\n",
                "Not UTF-8 text, so its lines cannot be shown: 1 byte before, 2 bytes now.",
            ),
        ];
        for (old, new, words) in cases {
            assert_eq!(sectioned(old, new), format!("<p>{words}</p>"));
            assert_eq!(shown(old, new, View::START), format!("<p>{words}</p>"));
            let name = if words.starts_with("Binary") {
                "binary"
            } else {
                "not UTF-8"
            };
            assert!(matches!(counted(old, new), stat::Stat::Opaque(o) if o.name() == name));
        }
        assert_eq!(sectioned(b"", b""), "<p>An empty file.</p>");
        assert_eq!(sectioned(b"a", b"a"), "<p>No content change.</p>");
    }

    /// Every line differs, or the lines repeat: the most a comparison of
    /// two texts of 2 MiB may take, and it still says what changed.
    #[test]
    fn a_rewrite_is_bounded_in_steps_and_still_a_patch() {
        let text = |c: char| -> String { (0..60_000).map(|i| format!("{c}{}\n", i * 7)).collect() };
        let blank = |n: usize| -> String {
            (0..60_000)
                .map(|i| if i % n == 0 { "x\n" } else { "\n" })
                .collect()
        };
        for (old, new) in [(text('a'), text('b')), (blank(3), blank(5))] {
            let mut steps = stat::FILE_STEPS;
            let script = Script::read(&ALLOC, &old, &new, &mut steps).unwrap();
            eprintln!("{} steps, {:?}", stat::FILE_STEPS - steps, script.counts());
            assert!(steps > 0);
            let mut out = String::new();
            let mut at = 0;
            for e in &script.edits {
                out += &old[at..e.old.at];
                out += &new[e.new.at..e.new.end];
                at = e.old.end;
            }
            assert!(out + &old[at..] == new);
        }
        // Past the lines compared, the region is one replacement.
        let (old, new) = ("a\n".repeat(MAX_LINES + 1), "b\n".repeat(3));
        let script = read(&old, &new);
        assert_eq!(
            (script.edits.len(), script.counts()),
            (1, (3, MAX_LINES + 1))
        );
    }

    #[test]
    fn counts_stop_with_the_page_budget() {
        use stat::{PageBudget, Stat};
        let admission = Alloc::UNLIMITED;
        let mut spent = PageBudget::starting_now();
        spent.close();
        assert_eq!(
            count(&admission, b"a\n", b"b\n", &mut spent),
            Ok(Stat::Uncounted)
        );
        let html = page(&admission, |page| {
            section(page, b"a\n", b"b\n", &mut spent, FILE)
        });
        assert!(html
            .unwrap()
            .contains("&amp;file=7\">Open the file by itself</a>"));
    }
}
