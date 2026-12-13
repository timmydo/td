//! Visible-cell-only semantic painting for the tree table.
use crate::tree_table::{Controller, Focus};
use crate::tree_table_geometry::{CellRect, INDENT};
use crate::tree_table_model::{Cell, Lead};
use td_draw::palette::{
    ACCENT, BORDER, CHROME, INACTIVE_SELECTION, INK, LINE_NUMBER, MISSPELLED, PAPER, SELECTED,
    WARNING,
};
use td_draw::{fill, Draw, GlyphStyle, Rect};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Ascending,
    Descending,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sort {
    pub column: usize,
    pub direction: Direction,
}
/// The disclosure mark in a slot whose top left is `(x, y)`: a box nine
/// logical pixels square with a minus, and a plus while collapsed, drawn
/// as fills so it is one crisp mark at every scale in either face. The
/// offsets place it in the `INDENT`-wide slot of a `ROW`-tall row (16 by
/// 24), centred on the row's text; no two fills cover the same pixel.
fn disclosure_box(x: i64, y: i64, scale: u32, expanded: bool) -> [Option<Rect>; 7] {
    let s = i64::from(scale);
    let rect = |left: i64, top: i64, width: u32, height: u32| Rect {
        x: x + left * s,
        y: y + top * s,
        width: width * scale,
        height: height * scale,
    };
    [
        Some(rect(3, 8, 9, 1)),
        Some(rect(3, 16, 9, 1)),
        Some(rect(3, 9, 1, 7)),
        Some(rect(11, 9, 1, 7)),
        Some(rect(5, 12, 5, 1)),
        (!expanded).then(|| rect(7, 10, 1, 2)),
        (!expanded).then(|| rect(7, 13, 1, 2)),
    ]
}
impl<I: Copy + Ord> Controller<I> {
    fn text(
        &self,
        text: &str,
        cell: CellRect,
        origin: i64,
        style: GlyphStyle,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let scale = self.surface().scale;
        let cw = (td_font::prose::CELL_WIDTH * scale.value()) as i64;
        let skip = (cell.clip.x.saturating_sub(origin) / cw).max(0) as usize;
        let x = origin.saturating_add(skip as i64 * cw);
        let y = cell.rect.y + 4 * scale.value() as i64;
        td_draw::text_run(
            scale,
            text.chars().skip(skip),
            (x, y),
            cell.clip,
            style,
            damage,
            sink,
        );
    }
    /// Visit only intersecting visible cells; the consumer retains cell values.
    /// A sort indicator describes the consumer's ordering and never sorts rows.
    pub fn emit<'a>(
        &self,
        sort: Option<Sort>,
        damage: Rect,
        values: &mut impl FnMut(I, usize) -> Cell<'a>,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(g) = self.geometry() else {
            return;
        };
        let Some(damage) = damage.intersection(g.rect()) else {
            return;
        };
        let scale = self.surface().scale.value() as u32;
        let inset = (td_font::prose::CELL_WIDTH as u32 * scale) as i64;
        fill(g.rect(), PAPER, damage, sink);
        fill(
            Rect {
                width: g.rect().width,
                ..g.header()
            },
            CHROME,
            damage,
            sink,
        );
        if let Some(bar) = g.horizontal() {
            fill(
                Rect {
                    x: g.vertical().track.x,
                    width: g.vertical().track.width,
                    ..bar.track
                },
                CHROME,
                damage,
                sink,
            );
        }
        for (column, heading) in self.model().columns().iter().enumerate() {
            let Some(cell) = g.header_cell(column) else {
                continue;
            };
            if cell.clip.intersection(damage).is_none() {
                continue;
            }
            let focused = self.focus() == Focus::Header(column);
            let background = if focused { SELECTED } else { CHROME };
            if focused {
                fill(cell.clip, background, damage, sink);
            }
            let style = GlyphStyle::medium(if focused { PAPER } else { INK }, background);
            self.text(
                heading.title(),
                cell,
                cell.rect.x + inset,
                style,
                damage,
                sink,
            );
            if let Some(sort) = sort.filter(|sort| sort.column == column) {
                let mark = if sort.direction == Direction::Ascending {
                    "^"
                } else {
                    "v"
                };
                self.text(
                    mark,
                    cell,
                    cell.rect.x + i64::from(cell.rect.width) - inset - i64::from(scale),
                    style,
                    damage,
                    sink,
                );
            }
            let right = Rect {
                x: cell.rect.x + i64::from(cell.rect.width - scale),
                width: scale,
                ..cell.rect
            };
            if let Some(right) = right.intersection(cell.clip) {
                fill(right, BORDER, damage, sink);
            }
        }
        fill(
            Rect {
                y: g.header().y + i64::from(g.header().height - scale),
                width: g.rect().width,
                height: scale,
                ..g.header()
            },
            BORDER,
            damage,
            sink,
        );
        let end = g
            .first()
            .saturating_add(g.visible())
            .min(self.model().rows().len());
        for index in g.first()..end {
            let Some(row) = self.model().rows().get(index) else {
                continue;
            };
            let Some(band) = g.row(index) else {
                continue;
            };
            if band.intersection(damage).is_none() {
                continue;
            }
            let selected = self.selected() == Some(row.id);
            let background = if selected {
                if self.focus() == Focus::Rows {
                    SELECTED
                } else {
                    INACTIVE_SELECTION
                }
            } else {
                PAPER
            };
            let ink = if selected && self.focus() == Focus::Rows {
                PAPER
            } else {
                INK
            };
            if selected {
                fill(band, background, damage, sink);
            }
            let style = GlyphStyle::medium(ink, background);
            for (column, heading) in self.model().columns().iter().enumerate() {
                let Some(cell) = g.cell(index, column) else {
                    continue;
                };
                if cell.clip.intersection(damage).is_none() {
                    continue;
                }
                let value = values(row.id, column);
                let text = value.text();
                let indent = if column == 0 {
                    i64::from((u32::from(row.depth) + 1) * INDENT * scale)
                } else {
                    0
                };
                let origin = if heading.numeric() {
                    (cell.rect.x + i64::from(cell.rect.width)
                        - inset
                        - text.chars().count() as i64 * inset)
                        .max(cell.rect.x + indent + inset)
                } else {
                    cell.rect.x + indent + inset
                };
                // A lead's mark, its first scalar, apart from the rest.
                let mut rest = text.chars();
                match (value.lead(), rest.next()) {
                    (Some(lead), Some(scalar)) => {
                        let mark = text.get(..scalar.len_utf8()).unwrap_or_default();
                        let rest = rest.as_str();
                        let cw = i64::from(td_font::prose::CELL_WIDTH as u32 * scale);
                        let mark_style = match lead {
                            Lead::Badge => {
                                // Inverted on a focused selection, where an
                                // accent box would all but vanish.
                                let (box_ink, glyph) = if background == SELECTED {
                                    (PAPER, SELECTED)
                                } else {
                                    (ACCENT, PAPER)
                                };
                                let badge = Rect {
                                    x: origin,
                                    y: cell.rect.y + i64::from(4 * scale),
                                    width: cw as u32,
                                    height: td_font::prose::CELL_HEIGHT as u32 * scale,
                                };
                                // Exactly when its glyph is: a run drops a
                                // glyph cut at the right, and clips one cut
                                // at the left, as the box is.
                                let drawn = origin + cw <= cell.clip.x + i64::from(cell.clip.width);
                                if let Some(clip) = cell.clip.intersection(damage).filter(|_| drawn)
                                {
                                    fill(badge, box_ink, clip, sink);
                                }
                                GlyphStyle::medium(glyph, box_ink)
                            }
                            _ if selected => style,
                            Lead::Quiet => GlyphStyle::medium(LINE_NUMBER, background),
                            Lead::Accent => GlyphStyle::medium(ACCENT, background),
                            Lead::Warning => GlyphStyle::medium(WARNING, background),
                            Lead::Alert => GlyphStyle::medium(MISSPELLED, background),
                        };
                        self.text(mark, cell, origin, mark_style, damage, sink);
                        self.text(rest, cell, origin + cw, style, damage, sink);
                    }
                    _ => self.text(text, cell, origin, style, damage, sink),
                }
                if column == 0 && row.children {
                    if let Some(clip) = g
                        .disclosure(index, row.depth)
                        .and_then(|disclosure| disclosure.intersection(damage))
                    {
                        let x = cell.rect.x + i64::from(u32::from(row.depth) * INDENT * scale);
                        for rect in disclosure_box(x, cell.rect.y, scale, row.expanded)
                            .into_iter()
                            .flatten()
                        {
                            fill(rect, ink, clip, sink);
                        }
                    }
                }
            }
        }
        for bar in core::iter::once(g.vertical()).chain(g.horizontal()) {
            fill(bar.track, CHROME, damage, sink);
            fill(
                bar.thumb,
                if bar.enabled() { BORDER } else { CHROME },
                damage,
                sink,
            );
        }
    }
}
