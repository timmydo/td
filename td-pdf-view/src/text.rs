//! Page text in content order. Byte offsets refer to the original UTF-8,
//! even when one glyph stands for several scalars or a search folds case.

use std::sync::atomic::{AtomicBool, Ordering};

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};
use td_pdf::{
    Area, Device, Error, Face, FillRule, Glyph, Image, Line, Matrix, Rgba, Segment, Shading,
};
use td_pdf_paint::{extent, page_matrix, Faces};
use td_ui::raster::Rect;

pub const MAX_QUERY: usize = 256;
pub const MAX_HITS: usize = 10_000;
const SEARCH_BYTES: usize = 2 << 20;
const PAGE_BYTES: usize = 2 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub page: usize,
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn through(self, other: Self) -> Self {
        Self {
            page: self.page,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

#[derive(Clone, Copy)]
struct Cell {
    start: usize,
    end: usize,
    // Points from the top left of the turned, cropped page.
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Cell {
    fn overlaps(&self, span: Span) -> bool {
        self.start < span.end && span.start < self.end
    }

    fn rect(&self, x: i64, y: i64, zoom: f64) -> Rect {
        let left = (self.left * zoom).floor();
        let top = (self.top * zoom).floor();
        Rect {
            x: x.saturating_add(left as i64),
            y: y.saturating_add(top as i64),
            width: ((self.right * zoom).ceil() - left).max(1.0) as u32,
            height: ((self.bottom * zoom).ceil() - top).max(1.0) as u32,
        }
    }
}

pub struct PageText {
    pub value: BudgetString,
    cells: BudgetVec<Cell>,
}

impl PageText {
    pub fn read(
        page: &td_pdf::Page,
        faces: &Faces<'_>,
        window: &Budget,
        cancel: &AtomicBool,
        play: impl FnOnce(&mut dyn Device) -> Result<(), Error>,
    ) -> Result<Self, Error> {
        let budget = window.child(PAGE_BYTES)?;
        let mut reader = Reader {
            text: Self {
                value: BudgetString::new(&budget)?,
                cells: BudgetVec::new(&budget)?,
            },
            faces,
            cancel,
            matrix: page_matrix(page, 1.0),
            size: extent(page, 1.0),
            previous: None,
            span_start: None,
            pending: BudgetString::new(&budget)?,
        };
        play(&mut reader)?;
        Ok(reader.text)
    }

    pub fn at(&self, page: usize, x: f64, y: f64, nearest: bool) -> Option<Span> {
        let distance = |c: &Cell| {
            let dx = (c.left - x).max(x - c.right).max(0.0);
            let dy = (c.top - y).max(y - c.bottom).max(0.0);
            dx * dx + dy * dy
        };
        let cell = if nearest {
            self.cells
                .iter()
                .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        } else {
            self.cells.iter().find(|c| distance(c) == 0.0)
        }?;
        Some(Span {
            page,
            start: cell.start,
            end: cell.end,
        })
    }

    pub fn origin(&self, span: Span) -> Option<(f64, f64)> {
        let cell = self.cells.iter().find(|c| c.overlaps(span))?;
        Some((cell.left, cell.top))
    }

    pub fn marks(
        &self,
        place: (i64, i64, f64),
        selection: Option<Span>,
        hits: &[Span],
        mut draw: impl FnMut(Rect, bool),
    ) {
        let (x, y, zoom) = place;
        let mut matches = hits.iter().peekable();
        for cell in self.cells.as_slice() {
            while matches.peek().is_some_and(|hit| hit.end <= cell.start) {
                matches.next();
            }
            let selected = selection.is_some_and(|s| cell.overlaps(s));
            if selected || matches.peek().is_some_and(|hit| cell.overlaps(**hit)) {
                draw(cell.rect(x, y, zoom), selected);
            }
        }
    }
}

struct Reader<'a, 'f> {
    text: PageText,
    faces: &'a Faces<'f>,
    cancel: &'a AtomicBool,
    matrix: Matrix,
    size: (f64, f64),
    previous: Option<Baseline>,
    span_start: Option<usize>,
    pending: BudgetString,
}

struct Baseline {
    end: (f64, f64),
    along: (f64, f64),
    height: f64,
}

impl Baseline {
    fn gap(&self, m: Matrix) -> &'static str {
        let (x, y) = (m.e - self.end.0, m.f - self.end.1);
        let (a, b) = self.along;
        let em = a.hypot(b);
        if (y * a - x * b).abs() > 0.5 * self.height * em {
            "\n"
        } else if x * a + y * b > 0.2 * em * em {
            " "
        } else {
            ""
        }
    }
}

impl Reader<'_, '_> {
    fn check(&self) -> Result<(), Error> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn add(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        if !glyph.continuation {
            self.span_start = None;
            self.pending.clear();
        }
        let m = glyph.em.then(&glyph.ctm).then(&self.matrix);
        let (dx, dy) = glyph.advance;
        let end = m.apply(dx, dy);
        if glyph.text.is_empty() && self.span_start.is_none() && self.pending.is_empty() {
            return Ok(());
        }
        let (along, height) = if dy != 0.0 {
            ((-m.c, -m.d), m.a.hypot(m.b))
        } else {
            ((m.a, m.b), m.c.hypot(m.d))
        };
        // Use the advance for width and a common ascent and descent, even
        // on an invisible OCR layer, where there may be no outline.
        let width = if dx != 0.0 {
            dx
        } else if dy != 0.0 {
            1.0
        } else {
            0.5
        };
        let (x, y) = m.apply(0.0, -0.2);
        let (w, h) = (m.a * width, m.b * width);
        let left = (x + w.min(0.0) + m.c.min(0.0)).max(0.0);
        let top = (y + h.min(0.0) + m.d.min(0.0)).max(0.0);
        let right = (x + w.max(0.0) + m.c.max(0.0)).min(self.size.0);
        let bottom = (y + h.max(0.0) + m.d.max(0.0)).min(self.size.1);
        if !m.is_finite()
            || !end.0.is_finite()
            || !end.1.is_finite()
            || left >= right
            || top >= bottom
        {
            // A later glyph of the same replacement span can be visible.
            if !glyph.continuation {
                self.pending.try_push_str(glyph.text)?;
            }
            return Ok(());
        }
        let previous = Option::replace(&mut self.previous, Baseline { end, along, height });
        let value = &mut self.text.value;
        let start = if let Some(start) = self.span_start {
            start
        } else {
            let content = if glyph.continuation {
                self.pending.as_str()
            } else {
                glyph.text
            };
            if let Some(last) = previous {
                let gap = last.gap(m);
                if !value.is_empty()
                    && (gap == "\n"
                        || (!value.ends_with(char::is_whitespace)
                            && !content.starts_with(char::is_whitespace)))
                {
                    value.try_push_str(gap)?;
                }
            }
            let start = value.len();
            value.try_push_str(content)?;
            self.span_start = Some(start);
            start
        };
        self.text.cells.try_push(Cell {
            start,
            end: value.len(),
            left,
            top,
            right,
            bottom,
        })?;
        Ok(())
    }
}

// A list can be replayed without interpreting the page again. A page
// without a list calls the same device directly.
impl Device for Reader<'_, '_> {
    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        self.check()?;
        self.add(glyph)
    }
    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        self.faces.advance(face, scalar)
    }
    fn fill(&mut self, _: &[Segment], _: FillRule, _: &Matrix, _: Rgba) -> Result<(), Error> {
        self.check()
    }
    fn stroke(&mut self, _: &[Segment], _: &Line<'_>, _: &Matrix, _: Rgba) -> Result<(), Error> {
        self.check()
    }
    fn push_clip(&mut self, _: &[Segment], _: FillRule, _: &Matrix) -> Result<(), Error> {
        self.check()
    }
    fn pop_clip(&mut self) -> Result<(), Error> {
        self.check()
    }
    fn image(&mut self, _: &Image<'_>, _: &Matrix) -> Result<(), Error> {
        self.check()
    }
    fn push_text_clip(&mut self) -> Result<(), Error> {
        self.check()
    }
    fn begin_group(&mut self, _: Option<[f64; 4]>, _: &Matrix, _: f32) -> Result<(), Error> {
        self.check()
    }
    fn end_group(&mut self) -> Result<(), Error> {
        self.check()
    }
    fn shade(&mut self, _: Area<'_>, _: &Shading<'_>) -> Result<(), Error> {
        self.check()
    }
}

pub struct Search {
    needle: BudgetString,
    pub hits: BudgetVec<Span>,
    pub next: usize,
    pub incomplete: bool,
    pub current: Option<usize>,
}

// Keep one scalar per source scalar so a match maps back to the original
// bytes even when folding changes the UTF-8 length.
fn fold(value: &str, memory: &Budget) -> Result<BudgetString, BudgetError> {
    let mut out = td_alloc::BudgetString::with_capacity(memory, value.len())?;
    for c in value.chars() {
        let mut lower = char::to_lowercase(c);
        out.try_push(match (lower.next(), lower.next()) {
            _ if c.is_whitespace() => ' ',
            (Some(one), None) => one,
            _ => c,
        })?;
    }
    Ok(out)
}

impl Search {
    pub fn new(query: &str, budget: &Budget) -> Result<Self, BudgetError> {
        let scratch = budget.child(SEARCH_BYTES)?;
        Ok(Self {
            needle: fold(query, &scratch)?,
            hits: td_alloc::BudgetVec::with_capacity(&scratch, MAX_HITS)?,
            next: 0,
            incomplete: false,
            current: None,
        })
    }

    pub fn pending(&self, pages: usize) -> bool {
        self.next < pages && self.hits.len() < MAX_HITS
    }

    pub fn scan(&mut self, text: Option<&PageText>) {
        let page = self.next;
        self.next += 1;
        let Some(text) = text else {
            self.incomplete = true;
            return;
        };
        let value = text.value.as_str();
        let Ok(folded) = fold(value, self.hits.budget()) else {
            self.incomplete = true;
            return;
        };
        let mut positions = folded.char_indices().zip(value.char_indices()).peekable();
        for (from, s) in folded.match_indices(self.needle.as_str()) {
            let mut offset = |at| {
                while positions.peek().is_some_and(|((i, _), _)| *i < at) {
                    positions.next();
                }
                positions.peek().map_or(value.len(), |(_, (i, _))| *i)
            };
            let span = Span {
                page,
                start: offset(from),
                end: offset(from + s.len()),
            };
            if self.hits.push_within_capacity(span).is_err() || self.hits.len() >= MAX_HITS {
                break;
            }
        }
    }

    pub fn step(&mut self, backwards: bool) -> Option<Span> {
        let n = self.hits.len();
        if n == 0 {
            return None;
        }
        let at = if backwards {
            self.current.unwrap_or(0).checked_sub(1).unwrap_or(n - 1)
        } else {
            self.current.map_or(0, |i| (i + 1) % n)
        };
        self.current = Some(at);
        self.hits.get(at).copied()
    }

    pub fn on(&self, page: usize) -> &[Span] {
        let start = self.hits.partition_point(|s| s.page < page);
        let end = self.hits.partition_point(|s| s.page <= page);
        self.hits.get(start..end).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn folded_matches_keep_source_offsets_and_page_boundaries() {
        let memory = Budget::new(4 << 20).unwrap();
        let page = |s| PageText {
            value: BudgetString::copy(&memory, s).unwrap(),
            cells: BudgetVec::new(&memory).unwrap(),
        };
        let mut search = Search::new("kß", &memory).unwrap();
        let text = page("KßkßK");
        search.scan(Some(&text));
        search.scan(Some(&page("ß")));
        search.scan(None);
        assert!(search.incomplete);
        assert!(search.on(1).is_empty());
        assert_eq!(search.hits.len(), 2);
        let first = search.step(false).unwrap();
        assert_eq!(text.value.get(first.start..first.end), Some("Kß"));
        let last = search.step(true).unwrap();
        assert_eq!(text.value.get(last.start..last.end), Some("kß"));
    }

    #[test]
    fn search_stops_at_its_hit_limit_and_returns_its_scratch() {
        let memory = Budget::new(4 << 20).unwrap();
        let page = PageText {
            value: BudgetString::copy(&memory, &"a".repeat(2 * MAX_HITS + 2)).unwrap(),
            cells: BudgetVec::new(&memory).unwrap(),
        };
        let before = memory.used();
        let mut search = Search::new("aa", &memory).unwrap();
        search.scan(Some(&page));
        assert_eq!(search.hits.len(), MAX_HITS);
        assert_eq!(search.hits.last().unwrap().end, MAX_HITS * 2);
        assert!(!search.pending(2));
        drop(search);
        assert_eq!(memory.used(), before);
        assert!(Search::new("a", &Budget::new(4096).unwrap()).is_err());
    }
}
