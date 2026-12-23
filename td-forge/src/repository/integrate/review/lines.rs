//! Bounded text comparison for one selected replay change.
use super::*;

const MAX_BYTES: usize = 128 << 10;
const MAX_LINES: usize = 4096;

fn split<'a>(a: &impl Reservations, text: &'a str, out: &mut Vec<&'a str>) -> Render {
    for line in text.split_inclusive('\n') {
        if out.len() == MAX_LINES {
            return Err(Error::Limit);
        }
        td_alloc::push_in(a, out, line)?;
    }
    Ok(())
}

fn row(
    page: &mut Page<'_, impl Reservations>,
    sign: char,
    old: usize,
    new: usize,
    line: &str,
) -> Render {
    let class = match sign {
        '+' => "add",
        '-' => "del",
        _ => "same",
    };
    page.markup(format_args!("<span class=\"{class}\"><i>"))?;
    for n in [old, new] {
        if n == 0 {
            page.text("     ")?;
        } else {
            page.markup(format_args!("{n:4} "))?;
        }
    }
    page.markup(format_args!("</i>{sign}"))?;
    let content = line.strip_suffix('\n').unwrap_or(line);
    page.review_text(content.as_bytes(), true)?;
    if !line.ends_with('\n') {
        page.text("<em> · No final LF</em>")?;
    }
    page.text("</span>\n")
}

fn score(table: &[u16], pos: usize) -> Result<u16, Error> {
    table.get(pos).copied().ok_or(Error::Limit)
}

trait Rows<'l> {
    fn begin(&mut self, exact: bool) -> Render;
    fn line(&mut self, sign: char, old: usize, new: usize, line: &'l str) -> Render;
}

impl<'l, A: Reservations> Rows<'l> for Page<'_, A> {
    fn begin(&mut self, exact: bool) -> Render {
        if !exact {
            self.text("<p>Large change. Showing the changed region as one replacement.</p>")?;
        }
        self.text("<pre class=\"patch\">")
    }

    fn line(&mut self, sign: char, old: usize, new: usize, line: &str) -> Render {
        row(self, sign, old, new, line)
    }
}

// A provider receives only exact changed lines. Never fall back to
// transmitting possibly unchanged material as one large replacement.
impl<'l> Rows<'l> for &mut [u8] {
    fn begin(&mut self, exact: bool) -> Render {
        if exact {
            Ok(())
        } else {
            Err(Error::Limit)
        }
    }

    fn line(&mut self, sign: char, old: usize, new: usize, line: &str) -> Render {
        if sign == ' ' {
            return Ok(());
        }
        let marker = if line.ends_with('\n') {
            ""
        } else {
            "\n\\ No final LF\n"
        };
        write!(self, "{sign}{} {line}{marker}", old.max(new)).map_err(|_| Error::Limit)
    }
}

const MAX_CELLS: usize = 1 << 20;
const MAX_WORK: usize = 32 << 20;

/// The middle left after trimming common ends, with its comparison cost.
struct Span<'s, 'l> {
    prefix: usize,
    suffix: usize,
    a: &'s [&'l str],
    b: &'s [&'l str],
    cells: usize,
    work: usize,
}

impl<'s, 'l> Span<'s, 'l> {
    fn new(old: &'s [&'l str], new: &'s [&'l str]) -> Result<Self, Error> {
        let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take(old.len().min(new.len()) - prefix)
            .take_while(|(a, b)| a == b)
            .count();
        let a = old.get(prefix..old.len() - suffix).ok_or(Error::Limit)?;
        let b = new.get(prefix..new.len() - suffix).ok_or(Error::Limit)?;
        let cells = (a.len() + 1).saturating_mul(b.len() + 1);
        // Bound both table size and worst-case bytes compared on long lines.
        let work = |a: &[&str], b: &[&str]| {
            a.iter()
                .map(|s| s.len())
                .sum::<usize>()
                .saturating_mul(b.len())
        };
        let work = work(a, b).min(work(b, a));
        Ok(Self {
            prefix,
            suffix,
            a,
            b,
            cells,
            work,
        })
    }

    fn exact(&self) -> bool {
        self.cells <= MAX_CELLS && self.work <= MAX_WORK
    }
}

fn compare<'l>(
    admission: &impl Reservations,
    rows: &mut impl Rows<'l>,
    old: &[&'l str],
    new: &[&'l str],
) -> Render {
    let span = Span::new(old, new)?;
    let exact = span.exact();
    let Span {
        prefix,
        suffix,
        a,
        b,
        cells,
        ..
    } = span;
    let width = b.len() + 1;
    let mut table = Vec::new();
    if exact {
        td_alloc::resize_in(admission, &mut table, cells, 0u16)?;
        for (i, x) in a.iter().enumerate().rev() {
            for (j, y) in b.iter().enumerate().rev() {
                let pos = i * width + j;
                let value = if x == y {
                    1 + score(&table, pos + width + 1)?
                } else {
                    score(&table, pos + 1)?.max(score(&table, pos + width)?)
                };
                *table.get_mut(pos).ok_or(Error::Limit)? = value;
            }
        }
    }
    rows.begin(exact)?;
    for (i, s) in old.iter().take(prefix).enumerate() {
        rows.line(' ', i + 1, i + 1, s)?;
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let (x, y) = (prefix + i + 1, prefix + j + 1);
        let pos = i * width + j;
        match (a.get(i), b.get(j)) {
            (Some(l), Some(r)) if exact && l == r => {
                rows.line(' ', x, y, l)?;
                i += 1;
                j += 1;
            }
            (Some(l), _)
                if j == b.len()
                    || !exact
                    || score(&table, pos + width)? >= score(&table, pos + 1)? =>
            {
                rows.line('-', x, 0, l)?;
                i += 1;
            }
            (_, Some(r)) => {
                rows.line('+', 0, y, r)?;
                j += 1;
            }
            _ => return Err(Error::Index),
        }
    }
    for n in 0..suffix {
        let i = old.len() - suffix + n;
        rows.line(
            ' ',
            i + 1,
            new.len() - suffix + n + 1,
            old.get(i).ok_or(Error::Limit)?,
        )?;
    }
    Ok(())
}

fn lines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|c| **c == b'\n').count()
        + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"))
}

// Only the length is needed, so keep one row of the table.
fn common(admission: &impl Reservations, a: &[&str], b: &[&str]) -> Result<usize, Error> {
    if a.is_empty() || b.is_empty() {
        return Ok(0);
    }
    let mut row = Vec::new();
    td_alloc::resize_in(admission, &mut row, b.len() + 1, 0u16)?;
    for x in a {
        let mut diagonal = 0;
        for (j, y) in b.iter().enumerate() {
            let up = score(&row, j + 1)?;
            let value = if x == y {
                diagonal + 1
            } else {
                up.max(score(&row, j)?)
            };
            diagonal = up;
            *row.get_mut(j + 1).ok_or(Error::Limit)? = value;
        }
    }
    score(&row, b.len()).map(usize::from)
}

/// Count the rows the file view shows as added and removed. Data that
/// view shows as binary, over its limits or as one replacement has no
/// count.
pub(super) fn count(
    admission: &impl Reservations,
    old: &[u8],
    new: &[u8],
    budget: &mut stat::PageBudget,
) -> Result<stat::Stat, Error> {
    use stat::Stat;
    if old == new {
        return Ok(Stat::Lines {
            added: 0,
            removed: 0,
        });
    }
    // The same order as the file view: its limits, then binary data.
    if [old, new]
        .iter()
        .any(|b| b.len() > MAX_BYTES || lines(b) > MAX_LINES)
    {
        return Ok(Stat::Large);
    }
    let text = |bytes| {
        std::str::from_utf8(bytes)
            .ok()
            .filter(|s| !s.contains('\0'))
    };
    let (Some(old), Some(new)) = (text(old), text(new)) else {
        return Ok(Stat::Binary);
    };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    split(admission, old, &mut a)?;
    split(admission, new, &mut b)?;
    let span = Span::new(&a, &b)?;
    if !span.exact() {
        return Ok(Stat::Replaced);
    }
    if !budget.compare(span.cells, span.work) {
        return Ok(Stat::Uncounted);
    }
    let same = common(admission, span.a, span.b)?;
    Ok(Stat::Lines {
        added: span.b.len() - same,
        removed: span.a.len() - same,
    })
}

pub(super) fn changed(
    admission: &impl Reservations,
    out: &mut &mut [u8],
    old: &[u8],
    new: &[u8],
) -> Render {
    fn content(data: &[u8]) -> Result<&str, Error> {
        if data.len() > MAX_BYTES || data.contains(&0) {
            return Err(Error::Limit);
        }
        std::str::from_utf8(data).map_err(|_| Error::Limit)
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    split(admission, content(old)?, &mut a)?;
    split(admission, content(new)?, &mut b)?;
    compare(admission, out, &a, &b)
}

pub(super) fn preview<'a>(
    old: &'a [u8],
    new: &'a [u8],
) -> Result<(&'a str, &'a str), &'static str> {
    if old == new {
        return Err("<p>No content change.</p>");
    }
    if [old, new]
        .iter()
        .any(|b| b.len() > MAX_BYTES || lines(b) > MAX_LINES)
    {
        return Err("<p>Text preview limit exceeded. Inspect this change with the CLI.</p>");
    }
    let text = |bytes| {
        std::str::from_utf8(bytes)
            .ok()
            .filter(|s| !s.contains('\0'))
    };
    let (Some(old), Some(new)) = (text(old), text(new)) else {
        return Err("<p>Binary content. Inspect the blobs with the CLI.</p>");
    };
    Ok((old, new))
}

/// Whether the comparison takes this content: bounded text.
pub(in crate::repository::integrate) fn comparable(data: &[u8]) -> bool {
    preview(data, b"").is_ok() || data.is_empty()
}

/// Visits each line an exact comparison adds or removes.
struct Tally<F>(F);

impl<'l, F: FnMut(char, &str)> Rows<'l> for Tally<F> {
    fn begin(&mut self, exact: bool) -> Render {
        if exact {
            Ok(())
        } else {
            Err(Error::Limit)
        }
    }

    fn line(&mut self, sign: char, _old: usize, _new: usize, line: &'l str) -> Render {
        if sign != ' ' {
            (self.0)(sign, line);
        }
        Ok(())
    }
}

/// Visit each line that is added (`+`) or removed (`-`). Whether the file
/// view can compare the contents exactly; if not, nothing was counted.
pub(in crate::repository::integrate) fn tally(
    admission: &impl Reservations,
    old: &[u8],
    new: &[u8],
    visit: impl FnMut(char, &str),
) -> Result<bool, Error> {
    if old == new {
        return Ok(true);
    }
    let Ok((old, new)) = preview(old, new) else {
        return Ok(false);
    };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    split(admission, old, &mut a)?;
    split(admission, new, &mut b)?;
    if !Span::new(&a, &b)?.exact() {
        return Ok(false);
    }
    compare(admission, &mut Tally(visit), &a, &b)?;
    Ok(true)
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    old: &[u8],
    new: &[u8],
) -> Result<bool, Error> {
    let (old, new) = match preview(old, new) {
        Ok(pair) => pair,
        Err(msg) => {
            page.text(msg)?;
            return Ok(false);
        }
    };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    split(page.admission, old, &mut a)?;
    split(page.admission, new, &mut b)?;
    compare(page.admission, page, &a, &b)?;
    page.text("</pre>")?;
    Ok(true)
}

/// One row of an exact comparison.
#[derive(Clone, Copy)]
struct Row<'l> {
    sign: char,
    text: &'l str,
}

/// Collects an exact comparison's rows to cut into hunks.
struct Script<'a, 'l, A> {
    admission: &'a A,
    rows: Vec<Row<'l>>,
}

impl<'l, A: Reservations> Rows<'l> for Script<'_, 'l, A> {
    fn begin(&mut self, exact: bool) -> Render {
        if exact {
            Ok(())
        } else {
            Err(Error::Limit)
        }
    }

    fn line(&mut self, sign: char, _old: usize, _new: usize, text: &'l str) -> Render {
        td_alloc::push_in(self.admission, &mut self.rows, Row { sign, text })?;
        Ok(())
    }
}

// Unchanged lines shown around a change, as Git's default.
const CONTEXT: usize = 3;

/// A file's changes in Git's unified form: hunks of changed lines with
/// three lines of context, each opened by a header linking itself.
/// Runs of removed and added lines are one element each; unchanged
/// lines are bare text, so a line costs its sign and its LF.
pub(super) fn hunks(
    page: &mut Page<'_, impl Reservations>,
    old: &[u8],
    new: &[u8],
    budget: &mut stat::PageBudget,
    file: usize,
) -> Render {
    use super::diff::{REPLACED, SPENT};
    hunks_saying(page, old, new, budget, file, REPLACED, SPENT)
}

/// `hunks`, with what to say of a change too large to compare and of one
/// past the page's budget.
pub(super) fn hunks_saying(
    page: &mut Page<'_, impl Reservations>,
    old: &[u8],
    new: &[u8],
    budget: &mut stat::PageBudget,
    file: usize,
    replaced: &str,
    spent: &str,
) -> Render {
    let (old, new) = match preview(old, new) {
        Ok(pair) => pair,
        Err(msg) => return page.text(msg),
    };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    split(page.admission, old, &mut a)?;
    split(page.admission, new, &mut b)?;
    let span = Span::new(&a, &b)?;
    if !span.exact() {
        return page.text(replaced);
    }
    if !budget.compare(span.cells, span.work) {
        return page.text(spent);
    }
    let mut script = Script {
        admission: page.admission,
        rows: Vec::new(),
    };
    compare(page.admission, &mut script, &a, &b)?;
    unified(page, &script.rows, file)
}

fn unified(page: &mut Page<'_, impl Reservations>, rows: &[Row<'_>], file: usize) -> Render {
    let changed = |i: usize| rows.get(i).is_some_and(|r| r.sign != ' ');
    let old = |r: &&Row<'_>| r.sign != '+';
    let new = |r: &&Row<'_>| r.sign != '-';
    page.text("<pre class=\"diff\">")?;
    let (mut olds, mut news, mut at, mut hunk) = (0, 0, 0, 0);
    while let Some(first) = (at..rows.len()).find(|&i| changed(i)) {
        // Changes whose unchanged gap fits both contexts share a hunk.
        let mut last = first;
        while let Some(next) = (last + 1..rows.len()).find(|&i| changed(i)) {
            if next - last - 1 > 2 * CONTEXT {
                break;
            }
            last = next;
        }
        let start = first.saturating_sub(CONTEXT).max(at);
        let end = (last + 1 + CONTEXT).min(rows.len());
        let before = rows.get(at..start).ok_or(Error::Limit)?;
        olds += before.iter().filter(old).count();
        news += before.iter().filter(new).count();
        let shown = rows.get(start..end).ok_or(Error::Limit)?;
        let (o, n) = (
            shown.iter().filter(old).count(),
            shown.iter().filter(new).count(),
        );
        // Git names the line before an empty side.
        let from = |seen: usize, count: usize| seen + usize::from(count > 0);
        hunk += 1;
        page.markup(format_args!(
            "<a class=\"hunk\" id=\"f{file}-{hunk}\" href=\"#f{file}-{hunk}\">@@ -{},{o} +{},{n} @@</a>\n",
            from(olds, o),
            from(news, n)
        ))?;
        let mut run = ' ';
        for row in shown {
            if row.sign != run {
                page.text(match run {
                    '-' => "</del>",
                    '+' => "</ins>",
                    _ => "",
                })?;
                page.text(match row.sign {
                    '-' => "<del>-",
                    '+' => "<ins>+",
                    _ => " ",
                })?;
                run = row.sign;
            } else {
                page.text(match row.sign {
                    '-' => "-",
                    '+' => "+",
                    _ => " ",
                })?;
            }
            let content = row.text.strip_suffix('\n').unwrap_or(row.text);
            page.review_text(content.as_bytes(), true)?;
            if !row.text.ends_with('\n') {
                page.text("<em> · No final LF</em>")?;
            }
            page.text("\n")?;
        }
        page.text(match run {
            '-' => "</del>",
            '+' => "</ins>",
            _ => "",
        })?;
        olds += o;
        news += n;
        at = end;
    }
    page.text("</pre>")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    fn patch(old: &[u8], new: &[u8], n: usize) -> Result<String, Error> {
        let mut page = Page {
            admission: &Alloc::new(n),
            body: Vec::new(),
        };
        show(&mut page, old, new)?;
        Ok(String::from_utf8(page.body).unwrap())
    }
    #[test]
    fn changed_rows_omit_context_and_refuse_partial_inputs() {
        let admission = Alloc::UNLIMITED;
        let mut buf = [0; 128];
        let mut dst = buf.as_mut_slice();
        changed(
            &admission,
            &mut dst,
            b"secret\nold\nkeep\n",
            b"secret\nnew\nkeep\n",
        )
        .unwrap();
        let n = 128 - dst.len();
        assert_eq!(buf.get(..n), Some(b"-2 old\n+2 new\n".as_slice()));
        let mut dst = buf.as_mut_slice();
        let old = b"a\n".repeat(1024);
        let new = b"b\n".repeat(1024);
        assert_eq!(changed(&admission, &mut dst, &old, &new), Err(Error::Limit));
        assert_eq!(dst.len(), 128);
        assert_eq!(
            changed(&Alloc::new(0), &mut dst, b"old", b"new"),
            Err(Error::Allocation)
        );
        assert_eq!(
            changed(&admission, &mut &mut [0; 2][..], b"old", b"new"),
            Err(Error::Limit)
        );
    }
    #[test]
    fn line_endings_controls_and_memory() {
        let old = b"before\nkeep\nend\n";
        let new = "after\nkeep\nend\r\n<&\u{202e}".as_bytes();
        let got = patch(old, new, usize::MAX).unwrap();
        for value in [
            "-before",
            "+after",
            " keep",
            "-end",
            "+end<em>U+000D",
            "&lt;&amp;<em>U+202E",
            "No final LF",
        ] {
            assert!(got.contains(value), "{got}");
        }
        let n = (0..64)
            .find(|&n| match patch(old, new, n) {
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
    fn work_limit_preserves_common_ends() {
        let old = format!(
            "first\n{}last\n",
            format!("a{}\n", "x".repeat(300)).repeat(400)
        );
        let new = old.replace("ax", "bx");
        let text = patch(old.as_bytes(), new.as_bytes(), usize::MAX).unwrap();
        for value in ["one replacement", "</i> first", "</i> last"] {
            assert!(text.contains(value));
        }
        let short = "a\n".repeat(400);
        for (a, b) in [(&old, &short), (&short, &old)] {
            assert!(!patch(a.as_bytes(), b.as_bytes(), usize::MAX)
                .unwrap()
                .contains("one replacement"));
        }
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
    fn counted(old: &[u8], new: &[u8]) -> stat::Stat {
        let admission = Alloc::UNLIMITED;
        count(&admission, old, new, &mut stat::PageBudget::starting_now()).unwrap()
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
            let text = patch(old, new, usize::MAX).unwrap();
            let stat = stat::Stat::Lines {
                added: text.matches("</i>+").count(),
                removed: text.matches("</i>-").count(),
            };
            assert_eq!(counted(old, new), stat, "{text}");
        }
        assert_eq!(
            counted(b"same\n", b"same\n"),
            stat::Stat::Lines {
                added: 0,
                removed: 0
            }
        );
    }

    #[test]
    fn counts_are_bounded_per_file_and_per_page() {
        use stat::{PageBudget, Stat};
        for binary in [&b"a\0b"[..], b"\xff\n"] {
            assert_eq!(counted(b"text\n", binary), Stat::Binary);
            assert_eq!(counted(binary, b""), Stat::Binary);
        }
        let mut lines = b"\n".repeat(MAX_LINES);
        assert!(matches!(counted(b"", &lines), Stat::Lines { added, .. } if added == MAX_LINES));
        lines.push(b'!');
        assert_eq!(counted(b"", &lines), Stat::Large);
        assert_eq!(counted(&vec![b'a'; MAX_BYTES + 1], b""), Stat::Large);
        // Oversized binary data is large, as the file view calls it.
        let big = vec![0; MAX_BYTES + 1];
        assert_eq!(counted(&big, b""), Stat::Large);
        assert!(patch(&big, &[], usize::MAX).unwrap().contains("limit"));
        // 1025 by 1025 distinct middle lines exceed the cell bound.
        let side = |c| {
            (0..1025)
                .flat_map(|n: u32| format!("{c}{n}\n").into_bytes())
                .collect::<Vec<u8>>()
        };
        assert_eq!(counted(&side('a'), &side('b')), Stat::Replaced);
        let (old, new) = (side('a'), side('b'));
        let (old, new) = (
            old.get(..old.len() / 2).unwrap(),
            new.get(..new.len() / 2).unwrap(),
        );
        assert!(matches!(counted(old, new), Stat::Lines { .. }));

        let mut spent = PageBudget::starting_now();
        assert!(spent.compare(stat::PAGE_CELLS, 0));
        let admission = Alloc::UNLIMITED;
        assert_eq!(
            count(&admission, b"a\n", b"b\n", &mut spent),
            Ok(Stat::Uncounted)
        );
        // An addition costs a single row of cells; the page budget still
        // closes once spent.
        assert_eq!(
            count(&admission, b"", b"b\n", &mut spent),
            Ok(Stat::Uncounted)
        );
        assert!(!spent.open());
        let n = (0..64)
            .find(|&n| {
                count(
                    &Alloc::new(n),
                    b"a\nb\n",
                    b"a\nc\n",
                    &mut PageBudget::starting_now(),
                ) != Err(Error::Allocation)
            })
            .unwrap();
        assert!(n >= 3);
    }

    #[test]
    fn text_limits_and_large_region_fallback() {
        let old = b"a\n".repeat(1024);
        let new = b"b\n".repeat(1024);
        let text = patch(&old, &new, usize::MAX).unwrap();
        assert!(text.contains("one replacement"));
        assert_eq!(text.matches("</i>-a").count(), 1024);
        assert_eq!(text.matches("</i>+b").count(), 1024);
        let mut lines = b"\n".repeat(MAX_LINES);
        lines.push(b'!');
        for oversized in [lines, vec![b'a'; MAX_BYTES + 1]] {
            assert!(patch(&[], &oversized, 1).unwrap().contains("limit"));
        }
        for binary in [b"\0", b"\xff"] {
            assert!(patch(&[], binary, 1).unwrap().contains("Binary"));
        }
        assert!(patch(&old, &old, 1).unwrap().contains("No content change"));
    }
}
