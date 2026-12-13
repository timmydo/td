//! Visible scene text on the surface's fixed-cell grid.

use crate::{Composition, Draw, Primitive, Rect, Surface, TextFamily};
use td_font::prose::{GeometryError, CELL_HEIGHT, CELL_WIDTH};
use td_std::vec::Vec;

/// Reusable storage for a single scene's text. Only growth needs admission.
#[derive(Default)]
pub struct TextScratch {
    cells: Vec<char>,
    paint: Vec<(usize, bool)>,
    prose: Vec<ProseGlyph>,
}

impl TextScratch {
    /// Overwrite scratch with one complete reading. Discard contents on error.
    pub fn read(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        scene: &(impl Composition + ?Sized),
    ) -> Result<Text<'_>, GeometryError> {
        let layout = Grid::new(scene.surface())?;
        let refused = |_| GeometryError::Limit;
        td_alloc::resize_in(admission, &mut self.cells, layout.slots(), ' ').map_err(refused)?;
        td_alloc::resize_in(admission, &mut self.paint, layout.slots(), (0, false))
            .map_err(refused)?;
        layout.reader(&mut self.cells, &mut self.paint)?.read_with(
            |bounds, sink| scene.emit(bounds, sink),
            &mut self.prose,
            |entries, glyph| td_alloc::push_in(admission, entries, glyph).map_err(refused),
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Grid {
    surface: Surface,
    rows: usize,
    columns: usize,
    cell_width: usize,
    cell_height: usize,
}

impl Grid {
    pub fn new(surface: Surface) -> Result<Self, GeometryError> {
        surface.check()?;
        let cell_width = CELL_WIDTH * surface.scale.value();
        let cell_height = CELL_HEIGHT * surface.scale.value();
        Ok(Self {
            surface,
            rows: surface.height / cell_height,
            columns: surface.width / cell_width,
            cell_width,
            cell_height,
        })
    }

    pub fn rows(self) -> usize {
        self.rows
    }
    pub fn columns(self) -> usize {
        self.columns
    }
    pub fn cell_width(self) -> usize {
        self.cell_width
    }
    pub fn cell_height(self) -> usize {
        self.cell_height
    }

    /// Proportional lines may extend to twice the physical column count.
    pub fn row_slots(self) -> usize {
        self.columns * 2
    }
    pub fn slots(self) -> usize {
        self.rows * self.row_slots()
    }

    pub fn text(self, cells: &[char]) -> Result<Text<'_>, GeometryError> {
        let cells = cells.get(..self.slots()).ok_or(GeometryError::Limit)?;
        Ok(Text {
            cells,
            grid: self,
            line_width: self.row_slots(),
        })
    }
}

/// Rows with trailing whitespace removed, up to the last nonblank row.
pub struct Text<'a> {
    cells: &'a [char],
    grid: Grid,
    line_width: usize,
}

impl Text<'_> {
    pub fn grid(&self) -> Grid {
        self.grid
    }

    fn lines(&self) -> impl Iterator<Item = (usize, &[char])> {
        self.cells
            .chunks(self.grid.row_slots().max(1))
            .enumerate()
            .filter_map(|(i, row)| {
                let row = row.get(..self.line_width)?;
                let end = row.iter().rposition(|c| !c.is_whitespace())?;
                Some((i, row.get(..=end)?))
            })
    }

    pub fn utf8_len(&self) -> usize {
        let (bytes, breaks) = self.lines().fold((0, 0), |(bytes, _), (i, row)| {
            (bytes + row.iter().map(|c| c.len_utf8()).sum::<usize>(), i)
        });
        bytes + breaks
    }

    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        let mut previous = 0;
        self.lines().flat_map(move |(index, row)| {
            let breaks = index - previous;
            previous = index;
            core::iter::repeat_n('\n', breaks).chain(row.iter().copied())
        })
    }

    /// Write complete UTF-8. Short storage remains untouched.
    pub fn encode_into<'a>(&self, storage: &'a mut [u8]) -> Result<&'a str, GeometryError> {
        let output = storage
            .get_mut(..self.utf8_len())
            .ok_or(GeometryError::Limit)?;
        let mut remaining = &mut *output;
        for scalar in self.chars() {
            let (slot, rest) = remaining
                .split_at_mut_checked(scalar.len_utf8())
                .ok_or(GeometryError::Limit)?;
            scalar.encode_utf8(slot);
            remaining = rest;
        }
        core::str::from_utf8(output).map_err(|_| GeometryError::InvalidArgument)
    }
}

/// A proportional glyph as the stream drew it: where its baseline about
/// falls (its top and its size's em), its pixel column, its em, its
/// place in the stream and, once grouped, its line's grid row.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProseGlyph {
    anchor: i64,
    top: i64,
    x: usize,
    em: usize,
    place: usize,
    scalar: char,
    line: usize,
}

impl Grid {
    /// A proportional glyph whose origin can contribute to a visible row.
    /// The caller first checks the glyph against its draw clip. Horizontal
    /// placement in the extended row is resolved with its run.
    pub fn prose_glyph(
        self,
        x: i64,
        top: i64,
        em: u16,
        place: usize,
        scalar: char,
    ) -> Option<ProseGlyph> {
        let x = usize::try_from(x).ok()?;
        if usize::try_from(top).ok()? / self.cell_height >= self.rows {
            return None;
        }
        Some(ProseGlyph {
            anchor: top.saturating_add(i64::from(em)),
            top,
            x,
            em: usize::from(em),
            place,
            scalar,
            line: 0,
        })
    }

    /// Resolve proportional lines over the fixed cells. Each paint entry
    /// records its last stream position and whether that draw was a glyph.
    pub fn place_prose<'a>(
        self,
        prose: &mut [ProseGlyph],
        grid: &'a mut [char],
        last: &[(usize, bool)],
    ) -> Result<Text<'a>, GeometryError> {
        let grid = grid.get_mut(..self.slots()).ok_or(GeometryError::Limit)?;
        let last = last.get(..self.slots()).ok_or(GeometryError::Limit)?;
        Ok(self.resolve(prose, grid, last))
    }

    fn resolve<'a>(
        self,
        prose: &mut [ProseGlyph],
        grid: &'a mut [char],
        last: &[(usize, bool)],
    ) -> Text<'a> {
        read_prose(prose, grid, last, self);
        Text {
            cells: grid,
            grid: self,
            line_width: self.row_slots(),
        }
    }
}

/// Reads proportional glyphs onto `grid`, `last` holding each slot's
/// place of the last cell glyph or fill there and whether it was a glyph:
/// - Glyphs whose estimated baselines (top plus em) lie within a third of
///   an em of the one before are one line, so text of several sizes on a
///   baseline is one; its grid row is its highest top's, and a line never
///   shares a row with the line above it, taking the next.
/// - Along a line by pixel, a glyph within an em and a half of the one
///   before continues its run, a scalar a cell after it; another starts
///   a run in the cell its origin names, or the first after what the
///   line has read.
/// - A run's own grounds and lines come between its glyphs; what was
///   drawn after its last glyph is over it: a glyph whose own cell that
///   later paint holds is hidden, the run going on past it at its own
///   column. A glyph read past its own cell, toward one later text holds,
///   is read in the first after it, never over that text. One only later
///   paint cleared takes it if none of the run is hidden, so a line reads
///   whole past a scrollbar's thumb in its gutter; a run partly under a
///   panel passes over all the panel holds.
///
/// A consumer that draws no glyph for a space reads its words together.
fn read_prose(prose: &mut [ProseGlyph], grid: &mut [char], last: &[(usize, bool)], cells: Grid) {
    prose.sort_unstable_by_key(|glyph| (glyph.anchor, glyph.place));
    // Lines first, numbered in order of their baselines.
    let mut number = 0usize;
    let mut before: Option<i64> = None;
    for glyph in prose.iter_mut() {
        let near = before
            .is_some_and(|anchor| glyph.anchor.saturating_sub(anchor) <= (glyph.em / 3) as i64);
        if before.is_some() && !near {
            number = number.saturating_add(1);
        }
        glyph.line = number;
        before = Some(glyph.anchor);
    }
    // Then each line's row: its highest top's, below the line above.
    let mut above: Option<usize> = None;
    let mut start = 0;
    while start < prose.len() {
        let Some(number) = prose.get(start).map(|glyph| glyph.line) else {
            break;
        };
        let mut end = start;
        while prose.get(end).is_some_and(|glyph| glyph.line == number) {
            end += 1;
        }
        let line = prose.get_mut(start..end).unwrap_or(&mut []);
        let top = line
            .iter()
            .map(|glyph| usize::try_from(glyph.top).unwrap_or(0) / cells.cell_height.max(1))
            .min()
            .unwrap_or(0);
        let row = above.map_or(top, |above| top.max(above.saturating_add(1)));
        for glyph in line.iter_mut() {
            glyph.line = row;
        }
        above = Some(row);
        start = end;
    }
    // A line's glyphs together, left to right; a line moved to a row of
    // its own stays apart from the one above by its row.
    prose.sort_unstable_by_key(|glyph| (glyph.line, glyph.x, glyph.place));
    let mut start = 0;
    while start < prose.len() {
        let Some(line) = prose.get(start).map(|glyph| glyph.line) else {
            break;
        };
        let mut end = start;
        while prose.get(end).is_some_and(|glyph| glyph.line == line) {
            end += 1;
        }
        read_line(
            prose.get(start..end).unwrap_or(&[]),
            line,
            grid,
            last,
            cells,
        );
        start = end;
    }
}

/// One line's glyphs, left to right, onto grid row `row`.
fn read_line(
    glyphs: &[ProseGlyph],
    row: usize,
    grid: &mut [char],
    last: &[(usize, bool)],
    cells: Grid,
) {
    if row >= cells.rows {
        return;
    }
    let base = row.saturating_mul(cells.row_slots());
    let mut next = 0;
    let mut start = 0;
    while start < glyphs.len() {
        // A run: glyphs each within an em and a half of the one before.
        let mut end = start + 1;
        while let (Some(before), Some(glyph)) = (glyphs.get(end - 1), glyphs.get(end)) {
            if glyph.x > before.x.saturating_add(before.em.saturating_mul(3) / 2) {
                break;
            }
            end += 1;
        }
        let run = glyphs.get(start..end).unwrap_or(&[]);
        let latest = run.iter().map(|glyph| glyph.place).max().unwrap_or(0);
        // Whether later paint holds a slot, and whether later text does.
        let over = |column: usize, text: bool| {
            column < cells.row_slots()
                && last
                    .get(base.saturating_add(column))
                    .is_some_and(|&(place, glyph)| place > latest && (glyph || !text))
        };
        // A run later paint covers in part lies under a panel: its tail
        // passes over all that paint holds, not only text, so it never
        // reads into the panel.
        let own = |glyph: &ProseGlyph| glyph.x / cells.cell_width.max(1);
        let under = run.iter().any(|glyph| over(own(glyph), false));
        let mut first = true;
        for glyph in run {
            let own = own(glyph);
            if over(own, false) {
                // Under later paint: the run goes on past it at its own
                // column.
                next = next.max(own.saturating_add(1));
                first = true;
                continue;
            }
            let mut column = if first { next.max(own) } else { next };
            first = false;
            // Later text, or under a panel any later paint, is passed
            // over, the run read on after it rather than over it or lost.
            while column < cells.row_slots() && over(column, !under) {
                column += 1;
            }
            if let Some(slot) = grid
                .get_mut(base.saturating_add(column))
                .filter(|_| column < cells.row_slots())
            {
                *slot = glyph.scalar;
            }
            next = column.saturating_add(1);
        }
        start = end;
    }
}

impl Grid {
    /// Start a fresh draw stream in caller storage. Validate both prefixes
    /// before clearing either one, leaving excess slots intact.
    #[inline]
    pub fn reader<'a, 'p>(
        self,
        cells: &'a mut [char],
        paint: &'p mut [(usize, bool)],
    ) -> Result<Reader<'a, 'p>, GeometryError> {
        let cells = cells.get_mut(..self.slots()).ok_or(GeometryError::Limit)?;
        let paint = paint.get_mut(..self.slots()).ok_or(GeometryError::Limit)?;
        cells.fill(' ');
        paint.fill((0, false));
        Ok(Reader {
            layout: self,
            cells,
            paint,
            order: 0,
        })
    }
}

/// Records fixed cells and paint in draw order. Retain each proportional
/// glyph returned by `draw` and lend them to `finish` after the last draw.
pub struct Reader<'a, 'p> {
    layout: Grid,
    cells: &'a mut [char],
    paint: &'p mut [(usize, bool)],
    order: usize,
}

impl<'a> Reader<'a, '_> {
    /// Invoke the emitter once at the grid bounds. If storing a proportional
    /// glyph fails, ignore subsequent draws and propagate the first error.
    pub fn record(
        &mut self,
        emit: impl FnOnce(Rect, &mut dyn FnMut(Draw)),
        mut store: impl FnMut(ProseGlyph) -> Result<(), GeometryError>,
    ) -> Result<(), GeometryError> {
        let mut result = Ok(());
        emit(self.layout.surface.bounds(), &mut |draw| {
            if result.is_ok() {
                if let Some(glyph) = self.draw(draw) {
                    result = store(glyph);
                }
            }
        });
        result
    }

    #[inline]
    pub fn draw(&mut self, draw: Draw) -> Option<ProseGlyph> {
        self.order = self.order.saturating_add(1);
        let layout = self.layout;
        match draw.primitive {
            Primitive::Fill { rect, .. } | Primitive::Image { rect, .. } => {
                let covered = draw.clip.intersection(rect)?;
                let span =
                    covered_cells(covered.x, covered.width, layout.cell_width, layout.columns);
                if span.is_empty() {
                    return None;
                }
                for row in covered_cells(covered.y, covered.height, layout.cell_height, layout.rows)
                {
                    let base = row * layout.row_slots();
                    let start = base + span.start;
                    let end = base + span.end;
                    self.cells.get_mut(start..end)?.fill(' ');
                    self.paint.get_mut(start..end)?.fill((self.order, false));
                }
            }
            Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            } => {
                let left = usize::try_from(x).ok()?;
                let top = usize::try_from(y).ok()?;
                if left >= layout.surface.width || top >= layout.surface.height {
                    return None;
                }
                if !draw.clip.contains(x, y) {
                    draw.clip.intersection(Rect {
                        x,
                        y,
                        width: (layout.surface.width - left).min(layout.cell_width) as u32,
                        height: (layout.surface.height - top).min(layout.cell_height) as u32,
                    })?;
                }
                if style.family != TextFamily::Cell {
                    return layout.prose_glyph(
                        x,
                        y,
                        style.size.pixels(layout.surface.scale),
                        self.order,
                        scalar,
                    );
                }
                let column = left / layout.cell_width;
                let row = top / layout.cell_height;
                if column < layout.columns && row < layout.rows {
                    self.set(row, column, scalar, true);
                }
            }
            Primitive::Mark { .. } => {}
        }
        None
    }

    fn set(&mut self, row: usize, column: usize, scalar: char, glyph: bool) {
        let index = row * self.layout.row_slots() + column;
        if let (Some(cell), Some(paint)) = (self.cells.get_mut(index), self.paint.get_mut(index)) {
            *cell = scalar;
            *paint = (self.order, glyph);
        }
    }

    pub fn finish(self, prose: &mut [ProseGlyph]) -> Text<'a> {
        if prose.is_empty() {
            // Fixed-cell draws never write into the extra proportional columns.
            return Text {
                cells: self.cells,
                grid: self.layout,
                line_width: self.layout.columns,
            };
        }
        self.layout.resolve(prose, self.cells, self.paint)
    }
}

/// The cells along one axis that a span from `start` for `length` pixels
/// wholly covers, on a grid of `count` cells each `cell` pixels long.
fn covered_cells(start: i64, length: u32, cell: usize, count: usize) -> core::ops::Range<usize> {
    let cell = i64::try_from(cell).unwrap_or(i64::MAX).max(1);
    let end = start.saturating_add(i64::from(length)).max(0);
    let first = start.max(0).saturating_add(cell - 1) / cell;
    let first = usize::try_from(first).unwrap_or(usize::MAX).min(count);
    let last = usize::try_from(end / cell).unwrap_or(usize::MAX).min(count);
    first..last.max(first)
}

/// Read a complete composition without allocating. Each grid buffer needs
/// `Grid::slots()` entries. Prose scratch needs one entry per collected
/// proportional glyph. On prose overflow, discard the partial scratch and
/// retry with more space. Only the cell buffer backs the returned text.
pub fn read_into<'a>(
    scene: &(impl Composition + ?Sized),
    cells: &'a mut [char],
    paint: &mut [(usize, bool)],
    prose: &mut [ProseGlyph],
) -> Result<Text<'a>, GeometryError> {
    let grid = Grid::new(scene.surface())?;
    grid.reader(cells, paint)?.read_with(
        |bounds, sink| scene.emit(bounds, sink),
        prose,
        |_, _| Err(GeometryError::Limit),
    )
}

impl<'a> Reader<'a, '_> {
    /// Record one complete stream. Reuse the prose prefix, asking the caller
    /// to append one glyph only when all slots are occupied. Discard scratch
    /// contents on refusal. Only the cells back the returned text.
    pub fn read_with<P: AsMut<[ProseGlyph]> + ?Sized>(
        mut self,
        emit: impl FnOnce(Rect, &mut dyn FnMut(Draw)),
        prose: &mut P,
        mut append: impl FnMut(&mut P, ProseGlyph) -> Result<(), GeometryError>,
    ) -> Result<Text<'a>, GeometryError> {
        let mut used = 0;
        self.record(emit, |glyph| {
            if let Some(slot) = prose.as_mut().get_mut(used) {
                *slot = glyph;
            } else {
                append(prose, glyph)?;
            }
            used += 1;
            Ok(())
        })?;
        Ok(self.finish(prose.as_mut().get_mut(..used).ok_or(GeometryError::Limit)?))
    }
}
