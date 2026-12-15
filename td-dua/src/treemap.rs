//! The treemap: every directory's rectangle divided among its entries in
//! proportion to their size, by the squarified layout (Bruls, Huizing and
//! van Wijk), down to tiles too small to divide. A file's tile is coloured
//! by its extension, the extensions taking the most space first taking the
//! palette's colours, as WinDirStat does. Pure.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use td_ui::raster::{fill, Draw, Rect};

use crate::tree::{Kind, Measure, NodeId, Tree};

pub use td_dua_model::treemap::{Ext, Tile, DIRECTORY, DOOMED, MAX_TILES, OTHER, PALETTE, SPECIAL};

#[derive(Debug, Default)]
pub struct Treemap {
    pub area: Option<Rect>,
    pub unavailable: bool,
    pub tiles: Vec<Tile>,
    /// Each laid-out node's rectangle, directories that were divided too.
    pub frames: HashMap<NodeId, Rect>,
}

pub fn extension(name: &OsStr) -> Option<Ext> {
    td_dua_model::treemap::extension(name.as_bytes())
}

/// The palette's colour for each of the extensions holding the most space.
pub fn palette(tree: &Tree, measure: Measure) -> HashMap<Ext, u32> {
    let mut sizes: HashMap<Ext, u64> = HashMap::new();
    for id in 0..tree.len() {
        let Some(node) = tree.get(id as NodeId) else {
            continue;
        };
        if node.kind != Kind::File {
            continue;
        }
        if let Some(ext) = extension(&node.name) {
            let slot = sizes.entry(ext).or_default();
            *slot = slot.saturating_add(node.own.get(measure));
        }
    }
    let mut ranked: Vec<(Ext, u64)> = sizes.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .zip(PALETTE)
        .map(|((ext, _), color)| (ext, color))
        .collect()
}

fn file_color(tree: &Tree, id: NodeId, colors: &HashMap<Ext, u32>) -> u32 {
    let Some(node) = tree.get(id) else {
        return OTHER;
    };
    match node.kind {
        Kind::File => extension(&node.name)
            .and_then(|ext| colors.get(&ext).copied())
            .unwrap_or(OTHER),
        Kind::Dir => DIRECTORY,
        Kind::Symlink | Kind::Other | Kind::Mount => SPECIAL,
    }
}

/// Keep the attempted area on refusal so painting does not retry until
/// the tree, measure or geometry changes.
pub fn layout(tree: &Tree, measure: Measure, area: Rect, min_side: f64) -> Treemap {
    let admission = td_alloc::Alloc::UNLIMITED;
    layout_in(&admission, tree, measure, area, min_side)
}

fn layout_in(
    admission: &impl td_alloc::Reservations,
    tree: &Tree,
    measure: Measure,
    area: Rect,
    min_side: f64,
) -> Treemap {
    let colors = palette(tree, measure);
    let mut frames = HashMap::new();
    let Ok(tiles) = td_dua_model::treemap::layout(
        admission,
        tree,
        measure,
        area,
        min_side,
        |id| file_color(tree, id, &colors),
        |id, rect| {
            frames.insert(id, rect);
        },
    ) else {
        return Treemap {
            area: Some(area),
            unavailable: true,
            ..Treemap::default()
        };
    };
    Treemap {
        area: Some(area),
        unavailable: false,
        tiles,
        frames,
    }
}

impl Treemap {
    /// The node whose tile holds the point.
    pub fn hit(&self, x: i64, y: i64) -> Option<NodeId> {
        self.tiles
            .iter()
            .find(|tile| tile.rect.contains(x, y))
            .map(|tile| tile.node)
    }
}

fn blend(color: u32, toward: u32, part: u32) -> u32 {
    let channel = |shift: u32| {
        let a = (color >> shift) & 0xff;
        let b = (toward >> shift) & 0xff;
        ((a * (256 - part) + b * part) >> 8) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// A tile with a light top and left edge and a dark bottom and right one,
/// so neighbours of one colour still read apart.
pub fn emit_tile(rect: Rect, color: u32, damage: Rect, sink: &mut dyn FnMut(Draw)) {
    fill(rect, color, damage, sink);
    if rect.width < 4 || rect.height < 4 {
        return;
    }
    let light = blend(color, 0xffffff, 80);
    let dark = blend(color, 0x000000, 90);
    fill(Rect { height: 1, ..rect }, light, damage, sink);
    fill(Rect { width: 1, ..rect }, light, damage, sink);
    fill(
        Rect {
            y: rect.y + i64::from(rect.height) - 1,
            height: 1,
            ..rect
        },
        dark,
        damage,
        sink,
    );
    fill(
        Rect {
            x: rect.x + i64::from(rect.width) - 1,
            width: 1,
            ..rect
        },
        dark,
        damage,
        sink,
    );
}

/// A frame `thick` pixels wide inside `rect`.
pub fn emit_outline(rect: Rect, thick: u32, color: u32, damage: Rect, sink: &mut dyn FnMut(Draw)) {
    let t = thick.min(rect.width / 2).min(rect.height / 2).max(1);
    let ti = i64::from(t);
    fill(Rect { height: t, ..rect }, color, damage, sink);
    fill(
        Rect {
            y: rect.y + i64::from(rect.height) - ti,
            height: t,
            ..rect
        },
        color,
        damage,
        sink,
    );
    fill(Rect { width: t, ..rect }, color, damage, sink);
    fill(
        Rect {
            x: rect.x + i64::from(rect.width) - ti,
            width: t,
            ..rect
        },
        color,
        damage,
        sink,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Identity, Node, Size, ROOT};

    fn file(name: &str, bytes: u64) -> Node {
        Node::new(
            name.into(),
            Kind::File,
            Size {
                allocated: bytes,
                apparent: bytes,
            },
            0,
            Identity::default(),
        )
    }

    fn dir(name: &str) -> Node {
        Node::new(
            name.into(),
            Kind::Dir,
            Size::default(),
            0,
            Identity::default(),
        )
    }

    #[test]
    fn reservation_refusals_discard_partial_frames_and_tiles() {
        let mut tree = Tree::new("/r".into(), dir("r"));
        let first = tree.push(ROOT, file("a.txt", 1)).unwrap();
        let second = tree.push(ROOT, file("b.txt", 1)).unwrap();
        tree.sum();
        let area = Rect {
            x: -10,
            y: 0,
            width: 21,
            height: 8,
        };
        let expected = layout(&tree, Measure::Allocated, area, 1.0);
        assert_eq!(expected.hit(-10, 0), Some(first));
        assert_eq!(expected.hit(1, 0), Some(second));
        for limit in 0..32 {
            let map = layout_in(
                &td_alloc::Alloc::new(limit),
                &tree,
                Measure::Allocated,
                area,
                1.0,
            );
            assert_eq!(map.area, Some(area));
            if !map.unavailable {
                assert!(limit > 0);
                assert_eq!(map.frames, expected.frames);
                assert_eq!(map.tiles, expected.tiles);
                return;
            }
            assert!(map.frames.is_empty() && map.tiles.is_empty());
        }
        panic!("layout never admitted");
    }

    #[test]
    fn extensions() {
        assert_eq!(
            extension(OsStr::new("a.TXT")).map(|e| e.as_bytes().to_vec()),
            Some(b"txt".to_vec())
        );
        assert_eq!(extension(OsStr::new(".bashrc")), None);
        assert_eq!(extension(OsStr::new("noext")), None);
        assert_eq!(extension(OsStr::new("a.")), None);
    }

    #[test]
    fn tiles_cover_the_area_in_proportion() {
        let mut tree = Tree::new("/r".into(), dir("r"));
        let sub = tree.push(ROOT, dir("sub")).unwrap();
        for (index, size) in [600u64, 300, 100].iter().enumerate() {
            tree.push(ROOT, file(&format!("f{index}.a"), *size))
                .unwrap();
        }
        tree.push(sub, file("g.b", 1000)).unwrap();
        tree.push(sub, file("h.b", 1000)).unwrap();
        tree.sum();
        let area = Rect {
            x: 10,
            y: 20,
            width: 300,
            height: 100,
        };
        let map = layout(&tree, Measure::Allocated, area, 4.0);
        let covered: u64 = map
            .tiles
            .iter()
            .map(|t| u64::from(t.rect.width) * u64::from(t.rect.height))
            .sum();
        assert_eq!(covered, 300 * 100);
        for tile in &map.tiles {
            assert!(area.intersection(tile.rect) == Some(tile.rect));
        }
        for (i, a) in map.tiles.iter().enumerate() {
            for b in map.tiles.iter().skip(i + 1) {
                assert!(a.rect.intersection(b.rect).is_none(), "{a:?} {b:?}");
            }
        }
        // The sub directory holds two thirds of the bytes.
        let frame = map.frames[&sub];
        let share = f64::from(frame.width) * f64::from(frame.height) / 30_000.0;
        assert!((share - 2.0 / 3.0).abs() < 0.02, "{share}");
        // The .b extension holds the most, so it takes the first colour.
        let g = map
            .tiles
            .iter()
            .find(|t| tree.get(t.node).unwrap().name == "g.b")
            .unwrap();
        assert_eq!(g.color, PALETTE[0]);
        assert_eq!(map.hit(g.rect.x, g.rect.y), Some(g.node));
    }

    #[test]
    fn a_directory_past_the_tile_budget_is_one_tile() {
        let mut tree = Tree::new("/r".into(), dir("r"));
        let wide = tree.push(ROOT, dir("wide")).unwrap();
        for index in 0..MAX_TILES {
            tree.push(wide, file(&format!("{index}"), 1)).unwrap();
        }
        tree.sum();
        let area = Rect {
            x: 0,
            y: 0,
            width: 4096,
            height: 1024,
        };
        let map = layout(&tree, Measure::Allocated, area, 1.0);
        assert!(map.tiles.len() <= MAX_TILES);
        assert_eq!(map.tiles.len(), 1);
        assert_eq!(map.tiles[0].node, wide);
    }

    #[test]
    fn extreme_ratios_and_tiny_areas_stay_inside() {
        let mut tree = Tree::new("/r".into(), dir("r"));
        tree.push(ROOT, file("huge", u64::MAX / 4)).unwrap();
        tree.push(ROOT, file("tiny", 1)).unwrap();
        tree.push(ROOT, file("zero", 0)).unwrap();
        tree.sum();
        for (width, height) in [(1, 1), (1, 500), (500, 1), (3, 2), (800, 600)] {
            let area = Rect {
                x: 5,
                y: 7,
                width,
                height,
            };
            let map = layout(&tree, Measure::Allocated, area, 3.0);
            for tile in &map.tiles {
                assert_eq!(area.intersection(tile.rect), Some(tile.rect));
            }
        }
    }

    #[test]
    fn a_small_directory_is_one_tile() {
        let mut tree = Tree::new("/r".into(), dir("r"));
        let sub = tree.push(ROOT, dir("sub")).unwrap();
        tree.push(sub, file("a", 1)).unwrap();
        tree.push(sub, file("b", 1)).unwrap();
        tree.push(ROOT, file("big", 100_000)).unwrap();
        tree.sum();
        let area = Rect {
            x: 0,
            y: 0,
            width: 200,
            height: 100,
        };
        let map = layout(&tree, Measure::Allocated, area, 4.0);
        assert!(map.tiles.iter().all(|t| t.node != sub + 1));
    }
}
