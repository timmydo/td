#![allow(clippy::unwrap_used)]

use td_draw::readback::Grid;
use td_draw::Surface;

#[test]
fn trimmed_rows_encode_into_exact_caller_storage() {
    let grid = Grid::new(Surface::new(16, 64, Default::default()).unwrap()).unwrap();
    assert_eq!((grid.rows(), grid.columns(), grid.slots()), (4, 2, 16));
    let mut cells = [' '; 18];
    cells[4..8].copy_from_slice(&['雪', '\u{2003}', 'x', '\t']);
    cells[12] = 'é';
    cells[16] = 'Z';
    assert!(grid.text(&cells[..15]).is_err());
    let text = grid.text(&cells).unwrap();
    let expected = "\n雪\u{2003}x\n\né";
    assert_eq!(text.utf8_len(), expected.len());
    let mut bytes = [0xaa; 20];
    assert!(text
        .encode_into(bytes.get_mut(..expected.len() - 1).unwrap())
        .is_err());
    assert_eq!(bytes, [0xaa; 20]);
    assert_eq!(
        text.encode_into(bytes.get_mut(..expected.len()).unwrap())
            .unwrap(),
        expected
    );
    assert_eq!(text.encode_into(&mut bytes).unwrap(), expected);
    assert!(bytes
        .get(expected.len()..)
        .unwrap()
        .iter()
        .all(|&b| b == 0xaa));
    let narrow = Grid::new(Surface::new(4, 32, Default::default()).unwrap()).unwrap();
    assert_eq!((narrow.rows(), narrow.columns()), (2, 0));
    assert_eq!(
        narrow.text(&cells).unwrap().encode_into(&mut []).unwrap(),
        ""
    );
}

#[test]
fn proportional_runs_use_stream_order_and_skip_later_cell_paint() {
    let layout = Grid::new(Surface::new(32, 32, Default::default()).unwrap()).unwrap();
    let mut glyphs = [
        layout.prose_glyph(4, 0, 16, 2, 'β').unwrap(),
        layout.prose_glyph(0, 0, 16, 1, 'A').unwrap(),
        layout.prose_glyph(0, 16, 16, 4, '雪').unwrap(),
    ];
    assert!(layout.prose_glyph(-1, 0, 16, 5, 'X').is_none());
    assert!(layout.prose_glyph(0, 32, 16, 5, 'X').is_none());
    let mut cells = [' '; 17];
    cells[1] = 'T';
    cells[16] = 'Z';
    let mut paint = [(0, false); 16];
    paint[1] = (3, true);
    let original = cells;
    assert!(layout
        .place_prose(&mut glyphs, &mut cells, &paint[..15])
        .is_err());
    assert_eq!(cells, original);
    let text = layout.place_prose(&mut glyphs, &mut cells, &paint).unwrap();
    assert_eq!(text.encode_into(&mut [0; 16]).unwrap(), "ATβ\n雪");
    assert_eq!(cells[16], 'Z');
}

#[test]
fn recording_draws_clears_only_whole_cells_in_the_active_buffers() {
    use td_draw::{Draw, GlyphStyle, Primitive, Rect};

    let surface = Surface::new(24, 16, Default::default()).unwrap();
    let layout = Grid::new(surface).unwrap();
    let bounds = surface.bounds();
    let mut cells = ['!'; 8];
    let mut paint = [(99, true); 8];
    assert!(layout.reader(&mut cells, &mut paint[..5]).is_err());
    assert_eq!(cells, ['!'; 8]);
    let mut reader = layout.reader(&mut cells, &mut paint).unwrap();
    let glyph = |x, scalar| Primitive::Glyph {
        x,
        y: 0,
        scalar,
        style: GlyphStyle::regular(1, 0),
    };
    for (clip, primitive) in [
        (bounds, glyph(0, 'A')),
        (bounds, glyph(8, 'B')),
        (bounds, glyph(16, 'C')),
        (
            bounds,
            Primitive::Image {
                rect: Rect {
                    x: 4,
                    y: 0,
                    width: 16,
                    height: 16,
                },
                id: 0,
            },
        ),
        (bounds, glyph(-1, 'x')),
        (Rect { x: 16, ..bounds }, glyph(0, 'y')),
        (
            bounds,
            Primitive::Mark {
                x: 0,
                y: 0,
                scalar: 'z',
                ink: 1,
            },
        ),
    ] {
        assert!(reader.draw(Draw { clip, primitive }).is_none());
    }
    assert_eq!(
        reader.finish(&mut []).encode_into(&mut [0; 3]).unwrap(),
        "A C"
    );
    assert_eq!(cells.get(6..).unwrap(), ['!', '!']);
    assert_eq!(paint.get(6..).unwrap(), [(99, true); 2]);
}

#[test]
fn proportional_ink_must_meet_the_actual_surface_before_using_the_extended_row() {
    use td_draw::{Draw, GlyphStyle, Primitive, Rect, TextFamily};
    let surface = Surface::new(25, 16, Default::default()).unwrap();
    let layout = Grid::new(surface).unwrap();
    let mut cells = [' '; 6];
    let mut paint = [(0, false); 6];
    let mut reader = layout.reader(&mut cells, &mut paint).unwrap();
    let draw = |x| Draw {
        clip: Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 16,
        },
        primitive: Primitive::Glyph {
            x,
            y: 0,
            scalar: 'x',
            style: GlyphStyle::regular(1, 0).with_family(TextFamily::Sans),
        },
    };
    assert!(reader.draw(draw(25)).is_none());
    let mut edge = draw(24);
    edge.clip.x = 25;
    assert!(reader.draw(edge).is_none());
    edge.clip.x = 24;
    edge.clip.width = 1;
    let partial = reader.draw(edge).unwrap();
    assert_eq!(
        reader
            .finish(&mut [partial])
            .encode_into(&mut [0; 4])
            .unwrap(),
        "   x"
    );
}

#[test]
fn bounded_composition_capture_reuses_scratch_and_emits_once_per_read() {
    use core::cell::Cell;
    use td_draw::readback::{read_into, ProseGlyph};
    use td_draw::{Composition, Draw, GlyphStyle, Primitive, Rect, TextFamily};

    struct Scene(Cell<usize>);
    impl Composition for Scene {
        fn surface(&self) -> Surface {
            Surface::new(16, 16, Default::default()).unwrap()
        }
        fn emit(&self, clip: Rect, sink: &mut dyn FnMut(Draw)) {
            self.0.set(self.0.get() + 1);
            for (x, scalar, family) in [
                (0, 'A', TextFamily::Cell),
                (8, '猫', TextFamily::Sans),
                (0, 'B', TextFamily::Cell),
            ] {
                sink(Draw {
                    clip,
                    primitive: Primitive::Glyph {
                        x,
                        y: 0,
                        scalar,
                        style: GlyphStyle::regular(1, 0).with_family(family),
                    },
                });
            }
        }
    }
    let scene = Scene(Cell::new(0));
    let mut cells = ['x'; 5];
    let mut paint = [(99, true); 4];
    assert!(read_into(&scene, &mut cells[..3], &mut paint, &mut []).is_err());
    assert_eq!(scene.0.get(), 0);
    assert!(read_into(&scene, &mut cells, &mut paint, &mut []).is_err());
    assert_eq!(scene.0.get(), 1);
    assert_eq!(cells[0], 'A', "ignore the B after the refused glyph");
    let text = read_into(&scene, &mut cells, &mut paint, &mut [ProseGlyph::default()]).unwrap();
    paint.fill((123, true));
    assert_eq!((text.grid().rows(), text.grid().columns()), (1, 2));
    assert_eq!(text.encode_into(&mut [0; 4]).unwrap(), "B猫");
    assert_eq!(cells[4], 'x');
    assert_eq!(scene.0.get(), 2);

    let mut prose = Vec::new();
    let grid = Grid::new(scene.surface()).unwrap();
    for attempts in [1, 0] {
        let admission = td_alloc::Alloc::new(attempts);
        let text = grid
            .reader(&mut cells, &mut paint)
            .unwrap()
            .read_with(
                |bounds, sink| scene.emit(bounds, sink),
                &mut prose,
                |entries, glyph| {
                    td_alloc::push_in(&admission, entries, glyph)
                        .map_err(|_| td_font::prose::GeometryError::Limit)
                },
            )
            .unwrap();
        assert_eq!(text.encode_into(&mut [0; 4]).unwrap(), "B猫");
    }
    let empty = grid
        .reader(&mut cells, &mut paint)
        .unwrap()
        .read_with(
            |_, _| {},
            &mut prose,
            |_, _| Err(td_font::prose::GeometryError::Limit),
        )
        .unwrap();
    assert_eq!(empty.utf8_len(), 0);
    assert_eq!(scene.0.get(), 4);
}

#[test]
fn retained_text_recovers_after_refused_growth_and_clears_unused_slots() {
    use td_draw::readback::TextScratch;
    use td_draw::{Composition, Draw, GlyphStyle, Primitive, Rect, TextFamily};
    use td_font::prose::GeometryError;

    struct Scene(usize, &'static str);
    impl Composition for Scene {
        fn surface(&self) -> Surface {
            Surface::new(self.0, 16, Default::default()).unwrap()
        }

        fn emit(&self, clip: Rect, sink: &mut dyn FnMut(Draw)) {
            for (column, scalar) in (0..).zip(self.1.chars()) {
                sink(Draw {
                    clip,
                    primitive: Primitive::Glyph {
                        x: column * 8,
                        y: 0,
                        scalar,
                        style: GlyphStyle::regular(1, 0).with_family(TextFamily::Sans),
                    },
                });
            }
        }
    }

    let scene = Scene(16, "猫A");
    let unlimited = td_alloc::Alloc::UNLIMITED;
    for attempts in 0..3 {
        let mut scratch = TextScratch::default();
        assert_eq!(
            scratch.read(&td_alloc::Alloc::new(attempts), &scene).err(),
            Some(GeometryError::Limit)
        );
        let text = scratch.read(&unlimited, &scene).unwrap();
        assert_eq!(text.encode_into(&mut [0; 4]).unwrap(), "猫A");
    }
    let mut scratch = TextScratch::default();
    let none = td_alloc::Alloc::new(0);
    scratch.read(&td_alloc::Alloc::new(3), &scene).unwrap();
    assert_eq!(
        scratch.read(&none, &Scene(8192, "")).err(),
        Some(GeometryError::Limit)
    );
    for (scene, expected) in [(Scene(8, "B"), "B"), (Scene(16, ""), ""), (scene, "猫A")] {
        let text = scratch.read(&none, &scene).unwrap();
        assert_eq!(text.encode_into(&mut [0; 4]).unwrap(), expected);
    }
}
