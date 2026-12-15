//! Treemap geometry, independent of filesystem paths and the window.
use crate::tree::{Arena, Kind, Measure, NodeId, ROOT};
use td_math::f64::round;
use td_pixels::Rect;
use td_std::vec::Vec;

/// The tile budget: a directory is divided only while the tiles made, the
/// rectangles still to lay and its own entries stay under it, so a layout
/// makes at most this many tiles.
pub const MAX_TILES: usize = 250_000;

/// The extensions' colours, in rank order.
pub const PALETTE: [u32; 12] = [
    0x3d6fb6, 0xc8463d, 0x4e9a4b, 0xe0962e, 0x8a56ac, 0x2a9d8f, 0xd2691e, 0xb8a21b, 0xd0508a,
    0x7b5e4f, 0x1f93b8, 0x6a8a3a,
];
/// A file whose extension ranks past the palette, or that has none.
pub const OTHER: u32 = 0x9a948a;
/// A directory too small to divide, or a directory's own blocks.
pub const DIRECTORY: u32 = 0x6e675c;
/// Links, devices and mounts.
pub const SPECIAL: u32 = 0xbdb6a8;
/// What the delete list holds.
pub const DOOMED: u32 = 0x3b3833;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tile {
    pub rect: Rect,
    pub node: NodeId,
    pub color: u32,
}

#[derive(Clone, Copy, Debug)]
struct F {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl F {
    /// Edges rounded on their own, so neighbours share a pixel edge and
    /// nothing gaps or overlaps.
    fn pixels(self) -> Option<Rect> {
        let (x0, y0) = (round(self.x) as i64, round(self.y) as i64);
        let (x1, y1) = (round(self.x + self.w) as i64, round(self.y + self.h) as i64);
        (x1 > x0 && y1 > y0).then(|| Rect {
            x: x0,
            y: y0,
            width: u32::try_from(x1 - x0).unwrap_or(0),
            height: u32::try_from(y1 - y0).unwrap_or(0),
        })
    }
}

/// A lowercased extension, held inline so ranking a tree's files makes no
/// allocation per file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Ext {
    len: u8,
    bytes: [u8; 16],
}

impl Ext {
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

/// A lowercased extension of at most 16 bytes after the last dot; a name
/// that only starts with a dot has none.
pub fn extension(bytes: &[u8]) -> Option<Ext> {
    let dot = bytes.iter().rposition(|b| *b == b'.')?;
    let ext = bytes.get(dot + 1..)?;
    if dot == 0 || ext.is_empty() || ext.len() > 16 {
        return None;
    }
    let mut out = Ext {
        len: u8::try_from(ext.len()).ok()?,
        bytes: [0; 16],
    };
    for (slot, byte) in out.bytes.iter_mut().zip(ext) {
        *slot = byte.to_ascii_lowercase();
    }
    Some(out)
}

#[derive(Clone, Copy, Debug)]
enum Item {
    /// An entry, laid out by its subtree.
    Child(NodeId, usize),
    /// A directory's own blocks.
    Own(NodeId),
}

fn worst(max: f64, min: f64, sum: f64, side: f64) -> f64 {
    let (side2, sum2) = (side * side, sum * sum);
    if min <= 0.0 || sum2 <= 0.0 {
        return f64::INFINITY;
    }
    (side2 * max / sum2).max(sum2 / (side2 * min))
}

/// Lays `items`, sorted by weight descending, all positive, into `area`.
fn squarify(
    admission: &impl td_alloc::Reservations,
    items: &[(f64, Item)],
    area: F,
    out: &mut Vec<(F, Item)>,
) -> Result<(), td_alloc::Error> {
    let sum: f64 = items.iter().map(|(w, _)| *w).sum();
    if sum <= 0.0 || area.w <= 0.0 || area.h <= 0.0 {
        return Ok(());
    }
    let scale = area.w * area.h / sum;
    let mut rect = area;
    let mut start = 0;
    while start < items.len() {
        let side = rect.w.min(rect.h);
        let mut end = start;
        let mut row = 0.0;
        let mut best = f64::INFINITY;
        let first = items.get(start).map_or(0.0, |(w, _)| w * scale);
        while let Some((weight, _)) = items.get(end) {
            let area = weight * scale;
            let next = worst(first, area, row + area, side);
            if end > start && next > best {
                break;
            }
            best = next;
            row += area;
            end += 1;
        }
        let row_items = items.get(start..end).unwrap_or(&[]);
        let last = end == items.len();
        if rect.w >= rect.h {
            // A column at the left, as wide as the row's share.
            let thick = if last || rect.h <= 0.0 {
                rect.w
            } else {
                row / rect.h
            };
            let mut y = rect.y;
            for (index, (weight, item)) in row_items.iter().enumerate() {
                let h = if index + 1 == row_items.len() {
                    rect.y + rect.h - y
                } else {
                    weight * scale / thick
                };
                td_alloc::push_in(
                    admission,
                    out,
                    (
                        F {
                            x: rect.x,
                            y,
                            w: thick,
                            h,
                        },
                        *item,
                    ),
                )?;
                y += h;
            }
            rect.x += thick;
            rect.w -= thick;
        } else {
            let thick = if last || rect.w <= 0.0 {
                rect.h
            } else {
                row / rect.w
            };
            let mut x = rect.x;
            for (index, (weight, item)) in row_items.iter().enumerate() {
                let w = if index + 1 == row_items.len() {
                    rect.x + rect.w - x
                } else {
                    weight * scale / thick
                };
                td_alloc::push_in(
                    admission,
                    out,
                    (
                        F {
                            x,
                            y: rect.y,
                            w,
                            h: thick,
                        },
                        *item,
                    ),
                )?;
                x += w;
            }
            rect.y += thick;
            rect.h -= thick;
        }
        start = end;
    }
    Ok(())
}

/// Lays the whole tree into `area`. A directory narrower or shorter than
/// `min_side` pixels is one tile.
/// The caller discards all emitted frames if layout fails.
pub fn layout<N: Clone + Default + Eq>(
    admission: &impl td_alloc::Reservations,
    tree: &Arena<N>,
    measure: Measure,
    area: Rect,
    min_side: f64,
    mut color: impl FnMut(NodeId) -> u32,
    mut frame: impl FnMut(NodeId, Rect),
) -> Result<Vec<Tile>, td_alloc::Error> {
    let mut tiles = Vec::new();
    let mut stack = Vec::new();
    td_alloc::push_in(
        admission,
        &mut stack,
        (
            ROOT,
            F {
                x: area.x as f64,
                y: area.y as f64,
                w: f64::from(area.width),
                h: f64::from(area.height),
            },
        ),
    )?;
    let mut items: Vec<(f64, Item)> = Vec::new();
    let mut placed: Vec<(F, Item)> = Vec::new();
    while let Some((id, rect)) = stack.pop() {
        let Some(node) = tree.get(id) else {
            continue;
        };
        let Some(pixels) = rect.pixels() else {
            continue;
        };
        frame(id, pixels);
        let divisible = node.kind == Kind::Dir
            && rect.w >= min_side
            && rect.h >= min_side
            && tiles.len() + stack.len() + node.children.len() < MAX_TILES;
        if !divisible {
            td_alloc::push_in(
                admission,
                &mut tiles,
                Tile {
                    rect: pixels,
                    node: id,
                    color: color(id),
                },
            )?;
            continue;
        }
        items.clear();
        for (index, child) in node.children.iter().enumerate() {
            if let Some(size) = tree
                .get(*child)
                .map(|entry| entry.total.get(measure))
                .filter(|size| *size > 0)
            {
                td_alloc::push_in(
                    admission,
                    &mut items,
                    (size as f64, Item::Child(*child, index)),
                )?;
            }
        }
        let own = node.own.get(measure);
        if own > 0 {
            td_alloc::push_in(admission, &mut items, (own as f64, Item::Own(id)))?;
        }
        if items.is_empty() {
            td_alloc::push_in(
                admission,
                &mut tiles,
                Tile {
                    rect: pixels,
                    node: id,
                    color: DIRECTORY,
                },
            )?;
            continue;
        }
        // Preserve sibling order and put own blocks last on ties without sort scratch.
        let order = |item: Item| match item {
            Item::Child(_, index) => index,
            Item::Own(_) => usize::MAX,
        };
        items.sort_unstable_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| order(a.1).cmp(&order(b.1)))
        });
        placed.clear();
        squarify(admission, &items, rect, &mut placed)?;
        for (rect, item) in placed.drain(..) {
            match item {
                Item::Child(child, _) => td_alloc::push_in(admission, &mut stack, (child, rect))?,
                Item::Own(dir) => {
                    if let Some(pixels) = rect.pixels() {
                        td_alloc::push_in(
                            admission,
                            &mut tiles,
                            Tile {
                                rect: pixels,
                                node: dir,
                                color: DIRECTORY,
                            },
                        )?;
                    }
                }
            }
        }
    }
    Ok(tiles)
}
