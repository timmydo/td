use td_ui::editor_error::Error;
use td_ui::editor_keys::Profile;
use td_ui::editor_layout::{Affinity, Position};
use td_ui::editor_model::{Command, Editor, Selection};
use td_ui::editor_render::{Geometry, Label, Scene, View};
use td_ui::font;
use td_ui::raster::{self as raster, Primitive, Raster, Rect, Scale, Surface, Weight};

#[allow(clippy::unwrap_used, reason = "bounded test geometry")]
fn geometry(width: usize, height: usize, scale: u8) -> Geometry {
    Geometry::new(width, height, Scale::new(scale).unwrap()).unwrap()
}

#[allow(clippy::unwrap_used, reason = "valid text fixture")]
fn editor(input: &str, selection: Selection) -> Editor {
    let mut editor = Editor::default();
    let id = editor.load_bytes(input.as_bytes()).unwrap();
    editor.dispatch(id, 0, Command::Select(selection)).unwrap();
    editor
}

#[allow(clippy::unwrap_used, reason = "validated test scene")]
fn pixels(editor: &Editor, geometry: Geometry, view: View) -> Vec<u8> {
    let font = font::pinned().unwrap();
    // The buffer is the surface's: a pane's surface encloses its rectangle.
    let (w, h) = (geometry.surface().width, geometry.surface().height);
    let mut pixels = vec![0xaa; w * h * 4];
    let scene = Scene::new(editor, geometry, view, &[], Profile::Windows).unwrap();
    Raster::new(&mut pixels, &font, geometry.surface(), w * 4)
        .unwrap()
        .paint(&scene, geometry.bounds())
        .unwrap();
    pixels
}

#[allow(clippy::unwrap_used, reason = "test reads a known in-frame coordinate")]
fn color(pixels: &[u8], width: usize, x: usize, y: usize) -> u32 {
    let at = (y * width + x) * 4;
    u32::from_le_bytes(pixels.get(at..at + 4).unwrap().try_into().unwrap())
}

fn inside(rect: Rect, x: usize, y: usize) -> bool {
    // A per-pixel i128 reference, independent of production intersection math.
    x as i128 >= i128::from(rect.x)
        && y as i128 >= i128::from(rect.y)
        && (x as i128) < i128::from(rect.x) + i128::from(rect.width)
        && (y as i128) < i128::from(rect.y) + i128::from(rect.height)
}

#[test]
#[allow(clippy::unwrap_used, reason = "bounded scrollbar fixtures")]
fn scrollbar_geometry_and_pixels_are_bounded_at_every_scale() {
    for scale in 1..=4 {
        let s = usize::from(scale);
        let geometry = geometry(400 * s, 240 * s, scale);
        let rows = geometry.grid().1;
        for total in [0, 1, rows, rows + 1, 1000, usize::MAX] {
            for origin in [0, 1, usize::MAX] {
                let bar = geometry.scrollbar(total, origin).unwrap();
                assert_eq!(bar.track.intersection(geometry.bounds()), Some(bar.track));
                assert_eq!(bar.thumb.intersection(bar.track), Some(bar.thumb));
                assert_eq!(bar.track.intersection(geometry.document()), None);
                assert_eq!(bar.enabled(), total > rows);
                if origin == usize::MAX {
                    assert_eq!(
                        bar.thumb.y + i64::from(bar.thumb.height),
                        bar.track.y + i64::from(bar.track.height)
                    );
                }
            }
        }
        let doc = editor(&"row\n".repeat(99), Selection::default());
        let pixels = pixels(&doc, geometry, View::default());
        let bar = geometry.scrollbar(100, 0).unwrap();
        assert_eq!(
            color(&pixels, 400 * s, bar.thumb.x as usize, bar.thumb.y as usize),
            raster::LINE_NUMBER | 0xff000000
        );
        assert_eq!(
            color(
                &pixels,
                400 * s,
                bar.track.x as usize,
                (bar.track.y + i64::from(bar.track.height) - 1) as usize
            ),
            raster::CHROME | 0xff000000
        );
    }
    for width in 1..40 {
        assert!(geometry(width, 70, 1).scrollbar(100, 0).is_none());
    }
}

#[test]
#[allow(clippy::unwrap_used, reason = "bounded horizontal scrollbar fixtures")]
fn horizontal_scrollbar_has_its_own_pixels_and_never_overlaps_other_regions() {
    for scale in 1..=4 {
        let s = usize::from(scale);
        for (w, h) in [(1, 1), (40 * s, 104 * s), (400 * s, 240 * s)] {
            let geometry = geometry(w, h, scale).with_horizontal_scrollbar(true);
            for total in [0, 1, 1001, usize::MAX] {
                for origin in [0, usize::MAX] {
                    if let Some(bar) = geometry.horizontal_scrollbar(total, origin) {
                        assert_eq!(bar.track.intersection(geometry.bounds()), Some(bar.track));
                        assert_eq!(bar.thumb.intersection(bar.track), Some(bar.thumb));
                        assert_eq!(bar.track.intersection(geometry.document()), None);
                        assert_eq!(bar.track.intersection(geometry.status()), None);
                        assert_eq!(
                            bar.track
                                .intersection(geometry.scrollbar(100, 0).unwrap().track),
                            None
                        );
                    }
                }
            }
        }
        let geometry = geometry(400 * s, 240 * s, scale).with_horizontal_scrollbar(true);
        let doc = editor(&"x".repeat(1000), Selection::default());
        let view = View {
            soft_wrap: false,
            ..View::default()
        };
        let full = pixels(&doc, geometry, view);
        let bar = geometry.horizontal_scrollbar(1001, 0).unwrap();
        assert_eq!(
            color(&full, 400 * s, bar.thumb.x as usize, bar.thumb.y as usize),
            raster::LINE_NUMBER | 0xff000000
        );
        assert_eq!(
            color(
                &full,
                400 * s,
                (bar.track.x + i64::from(bar.track.width) - 1) as usize,
                bar.track.y as usize
            ),
            raster::CHROME | 0xff000000
        );
        let font = font::pinned().unwrap();
        let scene = Scene::new(&doc, geometry, view, &[], Profile::Windows).unwrap();
        let mut damaged = vec![0; full.len()];
        let mut raster = Raster::new(&mut damaged, &font, geometry.surface(), 400 * s * 4).unwrap();
        for x in (0..400 * s).step_by(13) {
            raster
                .paint(
                    &scene,
                    Rect {
                        x: x as i64,
                        y: 0,
                        width: 13,
                        height: (240 * s) as u32,
                    },
                )
                .unwrap();
        }
        assert_eq!(damaged, full);
    }
}

#[test]
#[allow(clippy::unwrap_used, reason = "validated renderer fixtures")]
fn notices_change_only_status_pixels_at_every_scale_and_restore_cleanly() {
    let font = font::pinned().unwrap();
    let editor = editor("first line\nsecond line\nthird line", Selection::default());
    for scale in 1..=4 {
        for (width, height) in [(400 * usize::from(scale), 200 * usize::from(scale)), (7, 9)] {
            let geometry = geometry(width, height, scale);
            let scene =
                Scene::new(&editor, geometry, View::default(), &[], Profile::Windows).unwrap();
            let mut original = vec![0u8; width * height * 4];
            Raster::new(&mut original, &font, geometry.surface(), width * 4)
                .unwrap()
                .paint(&scene, geometry.bounds())
                .unwrap();
            let scene = scene.notice(Some(
                "Paste completed. This feedback must never cover the text.",
            ));
            let mut actual = original.clone();
            Raster::new(&mut actual, &font, geometry.surface(), width * 4)
                .unwrap()
                .paint(&scene, geometry.bounds())
                .unwrap();
            for (index, (before, after)) in original.iter().zip(&actual).enumerate() {
                if before != after {
                    assert!(inside(
                        geometry.status(),
                        index / 4 % width,
                        index / (4 * width)
                    ));
                }
            }
            if width > 7 {
                assert_ne!(actual, original, "status feedback was not drawn");
            }
            Raster::new(&mut actual, &font, geometry.surface(), width * 4)
                .unwrap()
                .paint(&scene.notice(None), geometry.bounds())
                .unwrap();
            assert_eq!(
                actual, original,
                "dismissal did not restore ordinary status"
            );
        }
    }
}

#[test]
#[allow(clippy::unwrap_used, reason = "validated renderer fixture")]
fn notice_status_uses_whole_cells_and_marks_truncation() {
    let editor = Editor::default();
    let status_text = |width, text: &str| {
        let geometry = geometry(width, 160, 1);
        let scene = Scene::new(&editor, geometry, View::default(), &[], Profile::Windows)
            .unwrap()
            .notice(Some(text));
        let mut shown = String::new();
        scene.emit(geometry.bounds(), &mut |draw| {
            if let Primitive::Glyph { y, scalar, .. } = draw.primitive {
                if y == geometry.status().y + 4 {
                    shown.push(scalar);
                }
            }
        });
        shown
    };
    assert_eq!(status_text(80, "Paste completed."), "Paste c…");
    assert_eq!(status_text(80, "12345678"), "12345678");
    assert_eq!(status_text(80, "hi\nx\ty"), "hi x y");
    assert_eq!(status_text(8192, &"é".repeat(512)), "é".repeat(512));
    assert_eq!(
        status_text(8192, &"é".repeat(513)),
        format!("{}…", "é".repeat(511))
    );
}

#[test]
fn geometry_axis_and_frame_errors_are_the_toolkits_before_any_layout() {
    for (w, h) in [(0, 1), (1, 0), (8193, 1), (1, 8193), (usize::MAX, 1)] {
        assert_eq!(
            Geometry::new(w, h, Scale::new(1).unwrap()),
            Err(Error::InvalidArgument)
        );
    }
    assert_eq!(
        Geometry::new(8192, 8192, Scale::new(1).unwrap()),
        Err(Error::Limit)
    );
    let geometry = Geometry::new(4096, 2048, Scale::new(4).unwrap()).unwrap();
    assert_eq!(
        geometry.surface(),
        Surface::new(4096, 2048, Scale::new(4).unwrap()).unwrap()
    );
    assert_eq!(geometry.bounds(), geometry.surface().bounds());
    assert_eq!(
        Geometry::default().surface(),
        Surface::new(800, 600, Scale::default()).unwrap()
    );
}

#[test]
fn status_columns_reset_after_newlines_and_expand_tabs() {
    let source = "a long first line\t\nab\tc\n\tz";
    let editor = editor(
        source,
        Selection {
            anchor: source.len(),
            caret: source.len(),
        },
    );
    let geometry = geometry(800, 600, 1);
    let scene = Scene::new(&editor, geometry, View::default(), &[], Profile::Windows).unwrap();
    let mut status = String::new();
    scene.emit(geometry.bounds(), &mut |draw| {
        if let Primitive::Glyph { y: 580, scalar, .. } = draw.primitive {
            status.push(scalar);
        }
    });
    assert!(
        status.starts_with("Ln 3, Col 10   LF   Fill:off   Windows"),
        "{status}"
    );
}

#[test]
fn newline_selection_requires_a_full_visible_cell() {
    for scale in 1..=4 {
        let s = usize::from(scale);
        let width = 64 * s + 8 * s - 1;
        let geometry = geometry(width, 96 * s, scale);
        for (source, left, soft_wrap) in [("abcd\n", 0, true), ("abcdefghi\n", 5, false)] {
            let editor = editor(
                source,
                Selection {
                    anchor: source.len() - 1,
                    caret: source.len(),
                },
            );
            let data = pixels(
                &editor,
                geometry,
                View {
                    origin: Position {
                        row: 0,
                        column: left,
                    },
                    soft_wrap,
                    caret_visible: false,
                    ..View::default()
                },
            );
            for y in 48 * s..64 * s {
                for x in 40 * s..width - 24 * s {
                    assert_eq!(color(&data, width, x, y), 0xff000000 | raster::PAPER);
                }
            }
        }
    }
}

#[test]
fn tabs_and_logical_newlines_have_exact_selection_backgrounds() {
    let editor = editor(
        "a\t\n\n漢z",
        Selection {
            anchor: 1,
            caret: 4,
        },
    );
    let geometry = geometry(112, 136, 1);
    let view = View {
        caret_visible: false,
        ..View::default()
    };
    let focused = pixels(&editor, geometry, view);
    for (x, y) in [(17, 49), (70, 49), (73, 49), (9, 65)] {
        assert_eq!(color(&focused, 112, x, y), 0xff000000 | raster::SELECTED);
    }
    assert_eq!(color(&focused, 112, 81, 49), 0xff000000 | raster::PAPER);
    let inactive = pixels(
        &editor,
        geometry,
        View {
            focused: false,
            ..view
        },
    );
    assert_eq!(
        color(&inactive, 112, 17, 49),
        0xff000000 | raster::INACTIVE_SELECTION
    );
    let doc = editor.document(editor.active().unwrap()).unwrap();
    assert_eq!(doc.text(), "a\t\n\n漢z");
    assert_eq!(
        doc.selection(),
        Selection {
            anchor: 1,
            caret: 4
        }
    );
    assert!(!doc.dirty());
    assert_eq!(doc.revision(), 0);
}

#[test]
fn wrapping_scrolling_and_partial_tabs_use_layout_cell_intervals() {
    let editor = editor(
        "abcd ef",
        Selection {
            anchor: 0,
            caret: 0,
        },
    );
    let geometry = geometry(64, 136, 1);
    let view = View {
        origin: Position {
            row: 1,
            column: 999,
        },
        caret_visible: false,
        ..View::default()
    };
    let scene = Scene::new(&editor, geometry, view, &[], Profile::Windows).unwrap();
    let mut visible = String::new();
    scene.emit(geometry.document(), &mut |draw| {
        if let Primitive::Glyph { scalar, .. } = draw.primitive {
            visible.push(scalar);
        }
    });
    assert_eq!(visible, " ef");
    let editor = self::editor(
        "\tAz\nend",
        Selection {
            anchor: 0,
            caret: 1,
        },
    );
    let actual = pixels(
        &editor,
        geometry,
        View {
            soft_wrap: false,
            origin: Position { row: 0, column: 3 },
            caret_visible: false,
            ..View::default()
        },
    );
    // The tab's left endpoint is offscreen; its remaining span is selected.
    assert_eq!(color(&actual, 64, 8, 48), 0xff000000 | raster::SELECTED);
    assert_eq!(color(&actual, 64, 39, 48), 0xff000000 | raster::SELECTED);
}

#[test]
fn caret_affinity_and_oversized_tabs_stay_visible_at_each_scale() {
    for scale in 1..=4 {
        let s = usize::from(scale);
        let geometry = geometry(48 * s, 120 * s, scale);
        let editor = editor(
            "abx",
            Selection {
                anchor: 2,
                caret: 2,
            },
        );
        for (affinity, x, y) in [(Affinity::Upstream, 23, 48), (Affinity::Downstream, 8, 64)] {
            let actual = pixels(
                &editor,
                geometry,
                View {
                    affinity,
                    ..View::default()
                },
            );
            for offset in 0..s {
                assert_eq!(
                    color(&actual, 48 * s, x * s + offset, y * s),
                    0xff000000 | raster::INK
                );
            }
        }
        let editor = self::editor(
            "\t",
            Selection {
                anchor: 1,
                caret: 1,
            },
        );
        let actual = pixels(
            &editor,
            self::geometry(40 * s, 120 * s, scale),
            View::default(),
        );
        assert_eq!(
            color(&actual, 40 * s, 15 * s, 48 * s),
            0xff000000 | raster::INK
        );
    }
}

#[test]
fn damage_repainting_is_identical_to_a_full_frame() {
    let editor = editor(
        "ab\tcd\nλ",
        Selection {
            anchor: 1,
            caret: 6,
        },
    );
    let geometry = geometry(177, 141, 1);
    let full = pixels(&editor, geometry, View::default());
    let font = font::pinned().unwrap();
    let scene = Scene::new(&editor, geometry, View::default(), &[], Profile::Windows).unwrap();
    let mut damaged = vec![0xaa; full.len()];
    let mut raster = Raster::new(&mut damaged, &font, geometry.surface(), 177 * 4).unwrap();
    for rect in [
        Rect {
            x: 0,
            y: 0,
            width: 83,
            height: 70,
        },
        Rect {
            x: 83,
            y: 0,
            width: 94,
            height: 70,
        },
        Rect {
            x: 0,
            y: 70,
            width: 177,
            height: 71,
        },
    ] {
        raster.paint(&scene, rect).unwrap();
    }
    assert_eq!(damaged, full);
    let before = damaged.clone();
    let wrong = Scene::new(
        &editor,
        self::geometry(177, 141, 2),
        View::default(),
        &[],
        Profile::Windows,
    )
    .unwrap();
    assert_eq!(
        Raster::new(&mut damaged, &font, geometry.surface(), 177 * 4)
            .unwrap()
            .paint(&wrong, geometry.bounds()),
        Err(td_ui::raster::Error::InvalidArgument)
    );
    assert_eq!(damaged, before);
}

#[test]
fn extreme_resizes_and_empty_sessions_only_touch_visible_frame_bytes() {
    let font = font::pinned().unwrap();
    let editor = Editor::default();
    for scale in 1..=4 {
        for (w, h) in [
            (1, 1),
            (15, 20),
            (16, 72),
            (17, 73),
            (8192, 1),
            (1, 8192),
            (800, 600),
        ] {
            let geometry = geometry(w, h, scale);
            let stride = (w + 2) * 4;
            let mut data = vec![0xaa; stride * h + 16];
            let scene =
                Scene::new(&editor, geometry, View::default(), &[], Profile::Windows).unwrap();
            Raster::new(&mut data, &font, geometry.surface(), stride)
                .unwrap()
                .paint(&scene, geometry.bounds())
                .unwrap();
            for row in data.get(..stride * h).unwrap().chunks_exact(stride) {
                assert!(row.get(w * 4..).unwrap().iter().all(|b| *b == 0xaa));
                assert!(row
                    .get(..w * 4)
                    .unwrap()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel.last() == Some(&0xff)));
            }
            assert!(data.get(stride * h..).unwrap().iter().all(|b| *b == 0xaa));
        }
    }
}

#[test]
fn tab_geometry_keeps_the_active_tab_visible_and_labels_are_bounded() {
    let mut editor = Editor::default();
    for _ in 0..64 {
        editor.new_tab().unwrap();
    }
    let geometry = geometry(320, 120, 1);
    assert!(geometry.tab(61, 63, 64).is_none());
    assert_eq!(geometry.tab(62, 63, 64).unwrap().x, 0);
    assert_eq!(geometry.tab(63, 63, 64).unwrap().x, 160);
    assert!(geometry.tab(64, 63, 64).is_none());
    assert!(geometry.tab(0, 0, 65).is_none());
    let tiny = self::geometry(10, 10, 1);
    assert!(tiny.tab(63, 63, 64).is_some());
    let tab = editor.active().unwrap();
    let bad_labels = [Label { tab, title: "a" }, Label { tab, title: "b" }];
    assert!(matches!(
        Scene::new(
            &editor,
            geometry,
            View::default(),
            &bad_labels,
            Profile::Windows
        ),
        Err(Error::InvalidArgument)
    ));
    let too_long = "x".repeat(4097);
    let bad_labels = [Label {
        tab,
        title: &too_long,
    }];
    assert!(matches!(
        Scene::new(
            &editor,
            geometry,
            View::default(),
            &bad_labels,
            Profile::Windows
        ),
        Err(Error::Limit)
    ));
    assert!(matches!(
        Scene::new(
            &editor,
            geometry,
            View {
                origin: Position {
                    row: usize::MAX,
                    column: 0
                },
                ..View::default()
            },
            &[],
            Profile::Windows
        ),
        Err(Error::Limit)
    ));
    let labels = [Label {
        tab,
        title: "a\nb\tc",
    }];
    let too_many: Vec<_> = (0..65).map(|_| Label { tab, title: "x" }).collect();
    assert!(matches!(
        Scene::new(
            &editor,
            geometry,
            View::default(),
            &too_many,
            Profile::Windows
        ),
        Err(Error::Limit)
    ));
    assert!(matches!(
        Scene::new(
            &editor,
            geometry,
            View {
                origin: Position {
                    row: 0,
                    column: td_ui::editor_text::MAX_FILE_BYTES * 8 + 1
                },
                ..View::default()
            },
            &[],
            Profile::Windows,
        ),
        Err(Error::Limit)
    ));
    let scene = Scene::new(
        &editor,
        geometry,
        View::default(),
        &labels,
        Profile::Windows,
    )
    .unwrap();
    let mut replacements = 0;
    scene.emit(geometry.bounds(), &mut |draw| {
        if matches!(
            draw.primitive,
            Primitive::Glyph {
                scalar: '\u{fffd}',
                ..
            }
        ) {
            replacements += 1;
        }
    });
    assert_eq!(replacements, 2);
}

#[test]
fn a_long_unwrapped_document_does_not_emit_offscreen_glyph_operations() {
    let editor = editor(
        &"x".repeat(td_ui::editor_text::MAX_FILE_BYTES),
        Selection {
            anchor: 0,
            caret: 0,
        },
    );
    let geometry = geometry(800, 600, 1);
    let scene = Scene::new(
        &editor,
        geometry,
        View {
            soft_wrap: false,
            caret_visible: false,
            ..View::default()
        },
        &[],
        Profile::Windows,
    )
    .unwrap();
    let mut count = 0;
    scene.emit(geometry.document(), &mut |_| count += 1);
    assert!(count < 110, "emitted {count} draws for 98 visible cells");
}

#[test]
fn scene_weight_uses_each_surfaces_own_background_and_keeps_original_ink() {
    let font = font::pinned().unwrap();
    let editor = editor(
        "AAA",
        Selection {
            anchor: 1,
            caret: 2,
        },
    );
    let geometry = geometry(400, 120, 1);
    for focused in [false, true] {
        let scene = Scene::new(
            &editor,
            geometry,
            View {
                focused,
                caret_visible: false,
                ..View::default()
            },
            &[],
            Profile::Windows,
        )
        .unwrap();
        let mut medium = vec![0xaa; 400 * 120 * 4];
        let mut regular = medium.clone();
        let mut weighted = Raster::new(&mut medium, &font, geometry.surface(), 400 * 4).unwrap();
        let mut original = Raster::new(&mut regular, &font, geometry.surface(), 400 * 4).unwrap();
        let mut selected = 0;
        scene.emit(geometry.bounds(), &mut |draw| {
            weighted.draw(draw);
            let mut plain = draw;
            if let Primitive::Glyph { x, y, style, .. } = &mut plain.primitive {
                assert_eq!(style.weight, Weight::Medium);
                if *y == 48 && *x == 16 {
                    assert_eq!(style.ink, if focused { raster::PAPER } else { raster::INK });
                    assert_eq!(
                        style.background,
                        if focused {
                            raster::SELECTED
                        } else {
                            raster::INACTIVE_SELECTION
                        }
                    );
                    selected += 1;
                }
                style.weight = Weight::Regular;
            }
            original.draw(plain);
        });
        assert_eq!(selected, 1);
        let mut added = 0;
        for (position, (new, old)) in medium
            .as_chunks::<4>()
            .0
            .iter()
            .zip(regular.as_chunks::<4>().0)
            .enumerate()
        {
            let old = u32::from_le_bytes(*old) & 0xffffff;
            let new = u32::from_le_bytes(*new) & 0xffffff;
            let selected_ink = focused
                && old == raster::PAPER
                && (16..24).contains(&(position % 400))
                && (48..64).contains(&(position / 400));
            if old == raster::INK || selected_ink {
                assert_eq!(new, old);
            }
            if new != old {
                assert!(matches!(new, 0xb6b1a7 | 0xaea99f | 0x869496 | 0x9d9991));
                added += 1;
            }
        }
        assert!(added > 100, "medium weight must change visible pixels");
    }
}

#[test]
fn medium_weight_partial_repaints_are_idempotent_at_all_scales_and_focus_states() {
    let font = font::pinned().unwrap();
    let editor = editor(
        "ab\tcd\nλ",
        Selection {
            anchor: 1,
            caret: 6,
        },
    );
    for scale in 1..=4 {
        for focused in [false, true] {
            let w = 81 * usize::from(scale) + 1;
            let h = 105 * usize::from(scale) + 1;
            let geometry = geometry(w, h, scale);
            let view = View {
                focused,
                ..View::default()
            };
            let full = pixels(&editor, geometry, view);
            let scene = Scene::new(&editor, geometry, view, &[], Profile::Windows).unwrap();
            let mut actual = vec![0xaa; full.len()];
            let mut raster = Raster::new(&mut actual, &font, geometry.surface(), w * 4).unwrap();
            // Boundaries deliberately cut through source pixels and glyph fringes.
            for x in (0..w).step_by(13) {
                let damage = Rect {
                    x: x as i64,
                    y: 0,
                    width: 13,
                    height: h as u32,
                };
                raster.paint(&scene, damage).unwrap();
                raster.paint(&scene, damage).unwrap();
            }
            assert_eq!(actual, full, "scale {scale}, focus {focused}");
        }
    }
}

#[test]
#[allow(clippy::unwrap_used, reason = "bounded pane fixtures")]
fn a_pane_lays_the_document_out_at_its_origin_without_bands() {
    for scale in 1..=4u8 {
        let s = usize::from(scale);
        let host = Surface::new(400 * s, 240 * s, Scale::new(scale).unwrap()).unwrap();
        let rect = Rect {
            x: (100 * s) as i64,
            y: (40 * s) as i64,
            width: (250 * s) as u32,
            height: (150 * s) as u32,
        };
        let pane = Geometry::pane(rect, host).unwrap();
        assert!(pane.is_pane());
        assert!(!Geometry::default().is_pane());
        assert_eq!(pane.bounds(), rect);
        assert_eq!(pane.dimensions(), (250 * s, 150 * s));
        assert_eq!(pane.surface(), host);
        // No bands: the document starts at the pane's top edge, inset by
        // the left margin, and runs to its foot; no prompt, tab, menu or
        // status geometry exists, even when prompt rows are requested.
        let document = pane.document();
        assert_eq!(document.x, rect.x + (8 * s) as i64);
        assert_eq!(document.y, rect.y);
        assert_eq!(document.width, rect.width - (32 * s) as u32);
        assert_eq!(document.height, rect.height);
        assert_eq!(pane.gutter().width, 0);
        assert_eq!(pane.with_prompt_rows(2).unwrap().prompt().height, 0);
        assert_eq!(pane.with_prompt_rows(2).unwrap().document(), document);
        assert_eq!(pane.prompt().y, rect.y);
        assert_eq!(pane.status().height, 0);
        assert!(!pane
            .status()
            .contains(rect.x, rect.y + i64::from(rect.height) - 1));
        assert_eq!(pane.tab(0, 0, 1), None);
        assert_eq!(pane.tab_close(0, 0, 1), None);
        assert_eq!(pane.menu(0), None);
        let bar = pane.scrollbar(1000, 0).unwrap();
        assert_eq!(bar.track.intersection(rect), Some(bar.track));
        assert_eq!(bar.track.intersection(document), None);
        assert_eq!(
            bar.track.x,
            rect.x + i64::from(rect.width) - (16 * s) as i64
        );
        assert_eq!(bar.track.y, rect.y);
        assert_eq!(bar.track.height, rect.height);
        let wide = pane.with_horizontal_scrollbar(true);
        assert_eq!(wide.document().height, rect.height - (16 * s) as u32);
        let horizontal = wide.horizontal_scrollbar(1000, 0).unwrap();
        assert_eq!(horizontal.track.intersection(rect), Some(horizontal.track));
        assert_eq!(horizontal.track.intersection(wide.document()), None);
        // A pane may be the whole surface.
        let whole = Geometry::pane(host.bounds(), host).unwrap();
        assert_eq!(whole.bounds(), host.bounds());
        assert_eq!(whole.document().y, 0);
    }
    let one = Scale::new(1).unwrap();
    let host = Surface::new(1000, 500, one).unwrap();
    for rect in [
        Rect {
            x: -1,
            y: 0,
            width: 10,
            height: 10,
        },
        Rect {
            x: 0,
            y: -1,
            width: 10,
            height: 10,
        },
        Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 10,
        },
        Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 0,
        },
        // Fits the axis ceiling; not the surface.
        Rect {
            x: 0,
            y: 0,
            width: 1001,
            height: 10,
        },
        Rect {
            x: 995,
            y: 0,
            width: 10,
            height: 10,
        },
        Rect {
            x: 0,
            y: 495,
            width: 10,
            height: 10,
        },
        Rect {
            x: 1000,
            y: 0,
            width: 1,
            height: 1,
        },
        Rect {
            x: 0,
            y: i64::MAX,
            width: 10,
            height: 10,
        },
        Rect {
            x: 0,
            y: 0,
            width: u32::MAX,
            height: u32::MAX,
        },
    ] {
        assert_eq!(
            Geometry::pane(rect, host),
            Err(Error::InvalidArgument),
            "{rect:?}"
        );
    }
    // The surface is checked before the rectangle.
    let rect = Rect {
        x: 0,
        y: 0,
        width: 10,
        height: 10,
    };
    assert_eq!(
        Geometry::pane(
            rect,
            Surface {
                width: 8193,
                height: 10,
                scale: one
            }
        ),
        Err(Error::InvalidArgument)
    );
    assert_eq!(
        Geometry::pane(
            rect,
            Surface {
                width: 8192,
                height: 8192,
                scale: one
            }
        ),
        Err(Error::Limit)
    );
    assert_eq!(
        Geometry::pane(
            rect,
            Surface {
                width: 0,
                height: 10,
                scale: one
            }
        ),
        Err(Error::InvalidArgument)
    );
}

#[test]
#[allow(clippy::unwrap_used, reason = "bounded pane fixtures")]
fn a_pane_paints_exactly_a_windows_document_region_and_nothing_outside_it() {
    let text =
        "alpha beta\n\tgamma\ndelta epsilon zeta eta theta iota kappa lambda mu nu\n".repeat(12);
    let doc = editor(
        &text,
        Selection {
            anchor: 7,
            caret: 30,
        },
    );
    for scale in 1..=4u8 {
        let s = usize::from(scale);
        let (w, h) = (200 * s, 120 * s);
        let (x0, y0) = (36 * s, 20 * s);
        // The host's surface extends past the pane on every side.
        let host =
            Surface::new(x0 + w + 30 * s, y0 + h + 24 * s, Scale::new(scale).unwrap()).unwrap();
        let rect = Rect {
            x: x0 as i64,
            y: y0 as i64,
            width: w as u32,
            height: h as u32,
        };
        let pane = Geometry::pane(rect, host).unwrap();
        // A window of the same width whose document region has the pane's
        // height: its bands are the 72 scaled rows the pane omits.
        let window = geometry(w, h + 72 * s, scale);
        assert_eq!(window.document().height, pane.document().height);
        for focused in [true, false] {
            let view = View {
                origin: Position { row: 1, column: 0 },
                focused,
                ..View::default()
            };
            let painted = pixels(&doc, pane, view);
            let reference = pixels(&doc, window, view);
            let mut outside = 0;
            for y in 0..host.height {
                for x in 0..host.width {
                    let got = color(&painted, host.width, x, y);
                    if inside(rect, x, y) {
                        let want = color(&reference, w, x - x0, y - y0 + 48 * s);
                        assert_eq!(got, want, "scale {scale} at ({x}, {y})");
                    } else {
                        outside += 1;
                        assert_eq!(got, 0xaaaa_aaaa, "scale {scale} at ({x}, {y})");
                    }
                }
            }
            assert_eq!(outside, host.width * host.height - w * h);
        }
    }
}

#[test]
#[allow(clippy::unwrap_used, reason = "validated test scene")]
fn inked_ranges_draw_their_glyphs_in_their_ink_and_a_selection_keeps_its_own() {
    const GREEN: u32 = 0x4d6b3c;
    const RED: u32 = 0x8a2f2f;
    // "αβ" green, "δ" red; "β" selected; "γ" in no range. Scalars the
    // window's own menu and status text never draw.
    let editor = editor(
        "αβ\nγδ",
        Selection {
            anchor: 2,
            caret: 4,
        },
    );
    let inks = [(0..4, GREEN), (7..9, RED)];
    let geometry = geometry(400, 120, 1);
    for focused in [false, true] {
        let scene = Scene::new(
            &editor,
            geometry,
            View {
                focused,
                caret_visible: false,
                ..View::default()
            },
            &[],
            Profile::Windows,
        )
        .unwrap()
        .inks(&inks);
        let mut glyphs = Vec::new();
        scene.emit(geometry.bounds(), &mut |draw| {
            if let Primitive::Glyph { scalar, style, .. } = draw.primitive {
                glyphs.push((scalar, style.ink));
            }
        });
        let ink = |wanted: char| {
            glyphs
                .iter()
                .find(|(scalar, _)| *scalar == wanted)
                .map(|(_, ink)| *ink)
        };
        assert_eq!(ink('α'), Some(GREEN));
        assert_eq!(
            ink('β'),
            Some(if focused { raster::PAPER } else { GREEN }),
            "a focused selection's paper ink wins; an unfocused one keeps the range's"
        );
        assert_eq!(ink('γ'), Some(raster::INK));
        assert_eq!(ink('δ'), Some(RED));
    }
    // A range ending inside "β" (bytes 2..4) leaves it in INK.
    let straddled = [(0..3, GREEN)];
    let scene = Scene::new(
        &editor,
        geometry,
        View {
            focused: false,
            caret_visible: false,
            ..View::default()
        },
        &[],
        Profile::Windows,
    )
    .unwrap()
    .inks(&straddled);
    let mut glyphs = Vec::new();
    scene.emit(geometry.bounds(), &mut |draw| {
        if let Primitive::Glyph { scalar, style, .. } = draw.primitive {
            glyphs.push((scalar, style.ink));
        }
    });
    assert!(glyphs.contains(&('α', GREEN)));
    assert!(glyphs.contains(&('β', raster::INK)));
}

/// A placeholder lies where the text would start while the document is
/// empty, in `LINE_NUMBER` on paper, cut to the columns; text, or an
/// empty placeholder, draws none.
#[test]
#[allow(clippy::unwrap_used, reason = "validated renderer fixtures")]
fn a_placeholder_shows_only_in_an_empty_document() {
    let hint = "Write a message; Return sends";
    let glyphs = |geometry: Geometry, input: &str, placeholder: Option<&str>| {
        let area = geometry.document();
        let editor = editor(input, Selection::default());
        let scene = Scene::new(&editor, geometry, View::default(), &[], Profile::Windows)
            .unwrap()
            .placeholder(placeholder);
        let mut glyphs = Vec::new();
        scene.emit(geometry.bounds(), &mut |draw| {
            if let Primitive::Glyph {
                x,
                y,
                scalar,
                style,
                ..
            } = draw.primitive
            {
                if area.contains(x, y) {
                    glyphs.push((x, y, scalar, style.ink, style.background));
                }
            }
        });
        glyphs
    };
    for scale in 1..=4u8 {
        let wide = geometry(400 * usize::from(scale), 200 * usize::from(scale), scale);
        let area = wide.document();
        let shown = glyphs(wide, "", Some(hint));
        let text: String = shown.iter().map(|g| g.2).collect();
        assert_eq!(text, hint, "{scale}");
        assert_eq!(shown.first().map(|g| (g.0, g.1)), Some((area.x, area.y)));
        assert!(shown
            .iter()
            .all(|g| (g.3, g.4) == (raster::LINE_NUMBER, raster::PAPER)));
        let typed = glyphs(wide, "x", Some(hint));
        assert!(!typed.is_empty() && typed.iter().all(|g| g.2 == 'x'));
        assert!(glyphs(wide, "\n", Some(hint)).is_empty());
        let shown: String = glyphs(wide, "", Some("a\tb\nc"))
            .iter()
            .map(|g| g.2)
            .collect();
        assert_eq!(shown, "abc", "control scalars dropped");
        assert!(glyphs(wide, "", Some("")).is_empty());
        assert!(glyphs(wide, "", None).is_empty());
        // Cut to the columns of a narrow document.
        let narrow = geometry(80 * usize::from(scale), 200 * usize::from(scale), scale);
        let columns = narrow.grid().0;
        assert!(columns > 0 && columns < hint.len());
        let cut: String = glyphs(narrow, "", Some(hint)).iter().map(|g| g.2).collect();
        assert_eq!(
            cut,
            hint.chars().take(columns).collect::<String>(),
            "{scale}"
        );
        // Under the caret: streamed before it, which is drawn over it.
        let empty = editor("", Selection::default());
        let view = View {
            focused: true,
            caret_visible: true,
            ..View::default()
        };
        let scene = Scene::new(&empty, wide, view, &[], Profile::Windows)
            .unwrap()
            .placeholder(Some(hint));
        let (mut glyph, mut caret) = (None, None);
        let mut at = 0;
        scene.emit(wide.bounds(), &mut |draw| {
            match draw.primitive {
                Primitive::Glyph { x, y, .. } if area.contains(x, y) && glyph.is_none() => {
                    glyph = Some(at)
                }
                Primitive::Fill { rect, color }
                    if color == raster::INK && rect.x == area.x && rect.y == area.y =>
                {
                    caret = Some(at)
                }
                _ => {}
            }
            at += 1;
        });
        assert!(
            glyph.is_some() && caret.is_some() && glyph < caret,
            "{scale}"
        );
        // Scrolled as the cells are: from the view's first column, and
        // none once its first row is out of view.
        let from = |origin: Position| {
            let editor = editor("", Selection::default());
            let view = View {
                origin,
                soft_wrap: false,
                ..View::default()
            };
            let scene = Scene::new(&editor, wide, view, &[], Profile::Windows)
                .unwrap()
                .placeholder(Some(hint));
            let mut text = String::new();
            scene.emit(wide.bounds(), &mut |draw| {
                if let Primitive::Glyph { x, y, scalar, .. } = draw.primitive {
                    if area.contains(x, y) {
                        text.push(scalar);
                    }
                }
            });
            text
        };
        assert_eq!(from(Position { row: 0, column: 6 }), &hint[6..]);
        assert_eq!(from(Position { row: 1, column: 0 }), "");
    }
}
