#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;
use crate::vt_keys as keys;
use std::path::PathBuf;
use std::sync::OnceLock;

/// One decode of the pinned face for the whole spec; `Font` is plain data.
fn face() -> &'static Font {
    static FONT: OnceLock<Font> = OnceLock::new();
    FONT.get_or_init(|| crate::font::pinned().unwrap())
}

fn palette() -> &'static Palette {
    static PALETTE: OnceLock<Palette> = OnceLock::new();
    PALETTE.get_or_init(Palette::pinned)
}

/// The three numbers a viewport reads, as the model reports them.
fn scrollback(terminal: &Terminal) -> keys::Scrollback {
    keys::Scrollback {
        epoch: terminal.history_epoch(),
        pushed: terminal.history_pushed(),
        lines: terminal.history_lines(),
    }
}

fn terminal(rows: usize, columns: usize, input: &[u8]) -> Terminal {
    let mut terminal = Terminal::new(rows, columns).unwrap();
    terminal.feed(input);
    terminal
}

fn surface(rows: usize, columns: usize) -> (usize, usize) {
    (columns * face().width(), rows * face().height())
}

fn draw(snapshot: &Snapshot, width: usize, height: usize) -> Vec<u8> {
    let mut pixels = vec![0; width * height * BYTES_PER_PIXEL];
    render(snapshot, palette(), face(), &mut pixels, width, height).unwrap();
    pixels
}

/// Render one grid at exactly its natural size.
fn draw_grid(snapshot: &Snapshot) -> (Vec<u8>, usize, usize) {
    let (width, height) = surface(snapshot.rows(), snapshot.columns());
    (draw(snapshot, width, height), width, height)
}

fn rgb_at(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 3] {
    let offset = (y * width + x) * BYTES_PER_PIXEL;
    let pixel = pixels.get(offset..offset + BYTES_PER_PIXEL).unwrap();
    [
        *pixel.get(2).unwrap(),
        *pixel.get(1).unwrap(),
        *pixel.first().unwrap(),
    ]
}

fn set_pixels(pixels: &[u8], width: usize, ink: [u8; 3]) -> Vec<(usize, usize)> {
    let height = pixels.len() / BYTES_PER_PIXEL / width;
    let mut found = Vec::new();
    for y in 0..height {
        for x in 0..width {
            if rgb_at(pixels, width, x, y) == ink {
                found.push((x, y));
            }
        }
    }
    found
}

// ---------------------------------------------------------------- palette

#[test]
fn the_palette_pins_foots_sixteen_base_entries() {
    let palette = palette();
    let base = [
        0x242424, 0xf62b5a, 0x47b413, 0xe3c401, 0x24acd4, 0xf2affd, 0x13c299, 0xe6e6e6, 0x616161,
        0xff4d51, 0x35d450, 0xe9e836, 0x5dc5f8, 0xfeabf2, 0x24dfc4, 0xffffff,
    ];
    for (index, rgb) in base.into_iter().enumerate() {
        let [_, red, green, blue] = u32::to_be_bytes(rgb);
        assert_eq!(
            palette.entry(u8::try_from(index).unwrap()),
            [red, green, blue]
        );
    }
}

#[test]
fn the_palette_cube_is_the_six_level_product_of_its_axes() {
    let palette = palette();
    assert_eq!(palette.entry(16), [0, 0, 0]);
    assert_eq!(palette.entry(231), [255, 255, 255]);
    // 16 + 36*1 + 6*2 + 3
    assert_eq!(palette.entry(67), [95, 135, 175]);
    for red in 0..6usize {
        for green in 0..6usize {
            for blue in 0..6usize {
                let index = 16 + 36 * red + 6 * green + blue;
                let entry = palette.entry(u8::try_from(index).unwrap());
                assert_eq!(
                    entry,
                    [
                        CUBE_LEVELS[red % 6],
                        CUBE_LEVELS[green % 6],
                        CUBE_LEVELS[blue % 6]
                    ],
                    "cube entry {index}"
                );
            }
        }
    }
}

#[test]
fn the_palette_regions_tile_all_two_hundred_fifty_six_entries() {
    // `cube_level`'s modulo and the ramp's saturation both turn a moved
    // boundary into a wrong colour rather than a failure, so the three
    // regions are pinned to abut exactly and to cover the space.
    assert_eq!(BASE.len(), CUBE_START);
    assert_eq!(CUBE_START + CUBE_LEVELS.len().pow(3), RAMP_START);
    assert_eq!(RAMP_START + 24, 256);
}

#[test]
fn the_palette_grey_ramp_runs_from_eight_to_two_hundred_thirty_eight() {
    let palette = palette();
    assert_eq!(palette.entry(232), [8, 8, 8]);
    assert_eq!(palette.entry(255), [238, 238, 238]);
    for step in 0..24u8 {
        let grey = 8 + step * 10;
        assert_eq!(palette.entry(232 + step), [grey, grey, grey]);
    }
}

#[test]
fn default_ink_is_its_own_pair_not_a_palette_entry() {
    let palette = palette();
    assert_eq!(palette.foreground(), [0xdc, 0xdc, 0xcc]);
    assert_eq!(palette.background(), [0x22, 0x22, 0x22]);
    for index in 0..=u8::MAX {
        assert_ne!(palette.entry(index), palette.foreground());
        assert_ne!(palette.entry(index), palette.background());
    }
}

#[test]
fn the_palette_resolves_every_color_form() {
    let palette = palette();
    assert_eq!(palette.resolve(Color::Default, [1, 2, 3]), [1, 2, 3]);
    assert_eq!(
        palette.resolve(Color::Indexed(9), [1, 2, 3]),
        [0xff, 0x4d, 0x51]
    );
    assert_eq!(palette.resolve(Color::Rgb(4, 5, 6), [1, 2, 3]), [4, 5, 6]);
}

// ------------------------------------------------------------------- ink

fn attributes() -> Attributes {
    BLANK.attributes
}

#[test]
fn inverse_exchanges_foreground_and_background() {
    let mut plain = attributes();
    plain.foreground = Color::Indexed(1);
    plain.background = Color::Indexed(4);
    let mut inverse = plain;
    inverse.inverse = true;

    let plain = Ink::new(&plain, palette());
    let inverse = Ink::new(&inverse, palette());
    assert_eq!(inverse.foreground, plain.background);
    assert_eq!(inverse.background, plain.foreground);
}

#[test]
fn faint_blends_exactly_halfway_toward_the_background() {
    let mut faint = attributes();
    faint.foreground = Color::Rgb(200, 100, 51);
    faint.background = Color::Rgb(0, 0, 0);
    faint.faint = true;
    let ink = Ink::new(&faint, palette());
    assert_eq!(ink.foreground, [100, 50, 25]);
    assert_eq!(ink.background, [0, 0, 0]);
}

#[test]
fn faint_follows_the_inverse_exchange_rather_than_preceding_it() {
    let mut both = attributes();
    both.foreground = Color::Rgb(255, 255, 255);
    both.background = Color::Rgb(0, 0, 0);
    both.faint = true;
    both.inverse = true;
    let ink = Ink::new(&both, palette());
    // After the exchange the drawn foreground is black, and blending black
    // toward white would brighten it. Faint must dim.
    assert_eq!(ink.background, [255, 255, 255]);
    assert_eq!(ink.foreground, [127, 127, 127]);
}

#[test]
fn blend_half_matches_the_widened_average_for_every_channel_pair() {
    // Deliberately the OTHER formula: `blend_half` splits the halves and
    // carries the low bits to stay in `u8`, so widening here is an
    // independent oracle rather than a restatement of the code.
    for from in 0..=255u8 {
        for to in 0..=255u8 {
            let expected = u8::try_from((u16::from(from) + u16::from(to)) / 2).unwrap();
            assert_eq!(
                blend_half([from, from, from], [to, to, to]),
                [expected; 3],
                "{from}+{to}"
            );
        }
    }
}

#[test]
fn the_shear_leans_only_the_top_half_and_never_past_one_pixel() {
    for height in 1..64usize {
        for row in 0..height {
            let lean = shear(row, height);
            assert!(lean <= 1);
            assert_eq!(lean, usize::from(row < height / 2), "{row} of {height}");
        }
    }
}

// -------------------------------------------------------------- surfaces

#[test]
fn render_rejects_a_surface_whose_length_is_not_its_area() {
    let terminal = terminal(1, 1, b"A");
    let snapshot = Snapshot::new(&terminal, true, false);
    let mut pixels = vec![0; 3];
    let error = render(&snapshot, palette(), face(), &mut pixels, 8, 16).unwrap_err();
    assert!(error.contains("needs 512 bytes, not 3"), "{error}");
}

#[test]
fn render_reports_a_surface_whose_area_overflows() {
    let terminal = terminal(1, 1, b"A");
    let snapshot = Snapshot::new(&terminal, true, false);
    let mut pixels = Vec::new();
    let error = render(
        &snapshot,
        palette(),
        face(),
        &mut pixels,
        usize::MAX,
        usize::MAX,
    )
    .unwrap_err();
    assert!(error.contains("overflows a byte count"), "{error}");
}

#[test]
fn render_leaves_the_unused_byte_of_every_pixel_zero() {
    let terminal = terminal(2, 4, b"\x1b[41mtext");
    let snapshot = Snapshot::new(&terminal, true, true);
    let (pixels, ..) = draw_grid(&snapshot);
    let (chunks, rest) = pixels.as_chunks::<BYTES_PER_PIXEL>();
    assert!(rest.is_empty());
    assert!(chunks.iter().all(|pixel| pixel[3] == 0));
}

#[test]
fn render_paints_a_default_background_outside_the_grid() {
    let terminal = terminal(1, 1, b"A");
    let snapshot = Snapshot::new(&terminal, true, false);
    // Two cells of surface for a one-cell grid; the spare cell is background.
    let (width, height) = (face().width() * 2, face().height());
    let pixels = draw(&snapshot, width, height);
    for y in 0..height {
        for x in face().width()..width {
            assert_eq!(
                rgb_at(&pixels, width, x, y),
                palette().background(),
                "({x},{y})"
            );
        }
    }
}

#[test]
fn render_clips_a_grid_larger_than_its_surface() {
    let grid = terminal(4, 8, b"AAAAAAAA\r\nBBBBBBBB\r\nCCCCCCCC\r\nDDDDDDDD");
    let snapshot = hidden(&grid, false, false);
    // One cell of surface for a 4x8 grid: clipping, not an error.
    let (cell_width, cell_height) = surface(1, 1);
    let clipped = draw(&snapshot, cell_width, cell_height);
    let (full, full_width, _) = draw_grid(&snapshot);
    for y in 0..cell_height {
        for x in 0..cell_width {
            assert_eq!(
                rgb_at(&clipped, cell_width, x, y),
                rgb_at(&full, full_width, x, y),
                "({x},{y})"
            );
        }
    }
}

#[test]
fn render_paints_a_partially_visible_last_row_and_column() {
    let terminal = terminal(2, 2, b"AB\x1b[2;1HCD");
    let snapshot = Snapshot::new(&terminal, false, false);
    // One pixel short of two full cells on each axis: the last row and
    // column are half-drawn rather than dropped.
    let (full_width, full_height) = surface(2, 2);
    let (width, height) = (full_width - 1, full_height - 1);
    let pixels = draw(&snapshot, width, height);
    // Every pixel that survives is the one the full-size render put there,
    // which is stronger than "something was drawn past the first cell".
    let full = draw(&snapshot, full_width, full_height);
    for y in 0..height {
        for x in 0..width {
            assert_eq!(
                rgb_at(&pixels, width, x, y),
                rgb_at(&full, full_width, x, y),
                "({x},{y})"
            );
        }
    }
    let lit = set_pixels(&pixels, width, palette().foreground());
    assert!(
        lit.iter().any(|(x, _)| *x >= face().width()),
        "the clipped last column drew nothing"
    );
    assert!(
        lit.iter().any(|(_, y)| *y >= face().height()),
        "the clipped last row drew nothing"
    );
}

#[test]
fn a_face_with_no_area_does_not_parse() {
    let empty = Font::parse(&[
        0x72, 0xb5, 0x4a, 0x86, 0, 0, 0, 0, 32, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0,
    ]);
    // A zero-height face cannot parse at all, so the guard is unreachable
    // through the pinned reader; it is here because `render` takes any Font.
    assert!(empty.is_err());
}

// ------------------------------------------------------- rendition matrix

const RENDITIONS: &[(&str, &[u8])] = &[
    ("bold", b"\x1b[1m"),
    ("faint", b"\x1b[2m"),
    ("italic", b"\x1b[3m"),
    ("underline", b"\x1b[4m"),
    ("double-underline", b"\x1b[4:2m"),
    ("curly-underline", b"\x1b[4:3m"),
    ("dotted-underline", b"\x1b[4:4m"),
    ("dashed-underline", b"\x1b[4:5m"),
    ("inverse", b"\x1b[7m"),
    ("strike", b"\x1b[9m"),
];

fn cell_of(select: &[u8], scalar: char) -> Vec<u8> {
    let mut input = select.to_vec();
    let mut buffer = [0u8; 4];
    input.extend_from_slice(scalar.encode_utf8(&mut buffer).as_bytes());
    let terminal = terminal(1, 1, &input);
    let snapshot = Snapshot::new(&terminal, false, false).with_cursor(Cursor {
        row: 0,
        column: 0,
        visible: false,
    });
    draw_grid(&snapshot).0
}

#[test]
fn every_claimed_rendition_differs_from_an_otherwise_identical_normal_cell() {
    let normal = cell_of(b"", 'A');
    for (name, select) in RENDITIONS {
        assert_ne!(
            cell_of(select, 'A'),
            normal,
            "{name} renders identically to normal"
        );
    }
}

#[test]
fn the_rendition_matrix_covers_exactly_the_models_attribute_flags() {
    // The destructure is the assertion: a seventh flag on `Attributes` is a
    // compile error here until it is named, so it cannot reach the renderer
    // without a presentation and a blocking case. Comparing the roster to a
    // second hardcoded list would pin nothing the list does not already say.
    let Attributes {
        bold,
        faint,
        italic,
        underline,
        inverse,
        strike,
        foreground: _,
        background: _,
        underline_color: _,
        link: _,
        prompt: _,
    } = attributes();
    let flags = [
        ("bold", bold),
        ("faint", faint),
        ("italic", italic),
        ("inverse", inverse),
        ("strike", strike),
    ];
    // Each underline style is a rendition: the match is exhaustive, so a
    // new style is a compile error until it is named.
    let style = |underline: Underline| match underline {
        Underline::None => None,
        Underline::Single => Some("underline"),
        Underline::Double => Some("double-underline"),
        Underline::Curly => Some("curly-underline"),
        Underline::Dotted => Some("dotted-underline"),
        Underline::Dashed => Some("dashed-underline"),
    };
    let styles = [
        Underline::Single,
        Underline::Double,
        Underline::Curly,
        Underline::Dotted,
        Underline::Dashed,
    ];
    let mut named: Vec<&str> = RENDITIONS.iter().map(|(name, _)| *name).collect();
    let mut declared: Vec<&str> = flags.iter().map(|(name, _)| *name).collect();
    declared.extend(styles.into_iter().filter_map(style));
    named.sort_unstable();
    declared.sort_unstable();
    assert_eq!(named, declared);
    assert!(
        flags.iter().all(|(_, set)| !*set) && style(underline).is_none(),
        "BLANK claims a rendition"
    );
}

#[test]
fn bold_adds_a_one_pixel_rightward_copy_and_removes_nothing() {
    let normal = cell_of(b"", 'A');
    let bold = cell_of(b"\x1b[1m", 'A');
    let width = face().width();
    let ink = palette().foreground();
    let normal_lit = set_pixels(&normal, width, ink);
    let bold_lit = set_pixels(&bold, width, ink);
    assert!(!normal_lit.is_empty());
    for point in &normal_lit {
        assert!(bold_lit.contains(point), "bold dropped {point:?}");
    }
    assert!(bold_lit.len() > normal_lit.len());
    // Every added pixel is one step right of a set one.
    for (x, y) in &bold_lit {
        if normal_lit.contains(&(*x, *y)) {
            continue;
        }
        assert!(
            x.checked_sub(1)
                .is_some_and(|left| normal_lit.contains(&(left, *y))),
            "bold lit ({x},{y}) with nothing to its left"
        );
    }
}

#[test]
fn bold_clips_its_copy_at_the_cells_right_edge() {
    // U+2588 FULL BLOCK sets every column, so bold's copy would land in the
    // next cell if it were not clipped.
    // The spill has to be observable to be tested: within a grid the next
    // cell repaints its own background over anything that bled into it. So
    // this is a ONE-column grid on a two-cell surface, where the column to
    // the right of the glyph belongs to nobody and stays background.
    let heavy = terminal(1, 1, "\x1b[1m\u{2588}".as_bytes());
    let (width, height) = surface(1, 2);
    let pixels = draw(&hidden(&heavy, false, false), width, height);
    for y in 0..height {
        assert_eq!(
            rgb_at(&pixels, width, face().width() - 1, y),
            palette().foreground(),
            "the block's own last column at row {y}"
        );
        for x in face().width()..width {
            assert_eq!(
                rgb_at(&pixels, width, x, y),
                palette().background(),
                "bold bled to ({x},{y})"
            );
        }
    }
}

#[test]
fn italic_shears_the_top_half_one_pixel_right_and_leaves_the_bottom() {
    let normal = cell_of(b"", 'W');
    let italic = cell_of(b"\x1b[3m", 'W');
    let (width, height) = (face().width(), face().height());
    let background = palette().background();
    for y in 0..height {
        for x in 0..width {
            let sheared = rgb_at(&italic, width, x, y);
            if y >= height / 2 {
                assert_eq!(sheared, rgb_at(&normal, width, x, y), "({x},{y}) below");
                continue;
            }
            let expected = match x.checked_sub(1) {
                Some(source) => rgb_at(&normal, width, source, y),
                None => background,
            };
            assert_eq!(sheared, expected, "({x},{y}) above");
        }
    }
}

#[test]
fn underline_and_strike_rule_fixed_full_width_cell_rows() {
    let height = face().height();
    let width = face().width();
    let ink = palette().foreground();
    let background = palette().background();
    for (select, ruled) in [
        (b"\x1b[4m".as_slice(), height - 2),
        (b"\x1b[9m", height / 2),
    ] {
        // A space has no glyph bits, so the rule is the only thing drawn.
        let cell = cell_of(select, ' ');
        for y in 0..height {
            for x in 0..width {
                let expected = if y == ruled { ink } else { background };
                assert_eq!(
                    rgb_at(&cell, width, x, y),
                    expected,
                    "({x},{y}) row {ruled}"
                );
            }
        }
    }
}

/// The rows each underline style lights, across two cells so the
/// patterns that run on the surface's x are seen to meet.
#[test]
fn each_underline_style_draws_its_own_pattern() {
    let (width, height) = (face().width(), face().height());
    assert!(height < 32, "a unit of one pixel");
    let ink = palette().foreground();
    let lit = |select: &[u8]| {
        let mut input = select.to_vec();
        input.extend_from_slice(b"  ");
        let terminal = terminal(1, 2, &input);
        let snapshot = Snapshot::new(&terminal, false, false).with_cursor(Cursor {
            row: 0,
            column: 0,
            visible: false,
        });
        let (pixels, surface, _) = draw_grid(&snapshot);
        set_pixels(&pixels, surface, ink)
    };
    let all = |rule: &dyn Fn(usize) -> Vec<usize>| {
        let mut expected: Vec<(usize, usize)> = (0..width * 2)
            .flat_map(|x| rule(x).into_iter().map(move |y| (x, y)))
            .collect();
        expected.sort_unstable_by_key(|&(x, y)| (y, x));
        expected
    };
    let base = height - 2;
    assert_eq!(lit(b"\x1b[4:1m"), all(&|_| vec![base]));
    assert_eq!(lit(b"\x1b[4:2m"), all(&|_| vec![base - 2, base]));
    let wave = |x: usize| {
        let phase = x % 4;
        let rise = if phase <= 2 { phase } else { 4 - phase };
        vec![height - 1 - rise]
    };
    assert_eq!(lit(b"\x1b[4:3m"), all(&wave));
    let dots = |x: usize| {
        if x.is_multiple_of(2) {
            vec![base]
        } else {
            vec![]
        }
    };
    assert_eq!(lit(b"\x1b[4:4m"), all(&dots));
    let dashes = |x: usize| {
        if x % width < width - width / 4 {
            vec![base]
        } else {
            vec![]
        }
    };
    assert_eq!(lit(b"\x1b[4:5m"), all(&dashes));
    assert!(lit(b"\x1b[4:0m").is_empty());
}

/// A hovered link's cells, and only those, are ruled, black on a light
/// ground and white on a dark one, whatever the cell's own colors: a link
/// colored like its ground still shows its extent. The status line
/// covers it.
#[test]
fn a_hovered_link_is_ruled_to_stand_out_from_its_ground() {
    let terminal = terminal(2, 4, b"\x1b[30;40mab\x1b[47mcd\r\nef");
    let link = LinkSpan {
        row: 0,
        start: 1,
        end: 3,
    };
    let snapshot = Snapshot::new(&terminal, false, false).with_link(Some(Hover::Span(link)));
    let linked: Vec<bool> = (0..4).map(|column| snapshot.linked(0, column)).collect();
    assert_eq!(linked, [false, true, true, false]);
    assert!(!snapshot.linked(1, 1));
    let (pixels, width, _) = draw_grid(&snapshot);
    let (cell_width, row) = (face().width(), face().height() - 2);
    let rule = |column: usize| -> Vec<[u8; 3]> {
        (0..cell_width)
            .map(|x| rgb_at(&pixels, width, column * cell_width + x, row))
            .collect()
    };
    assert_eq!(
        rule(1),
        vec![[255, 255, 255]; cell_width],
        "on the dark ground"
    );
    assert_eq!(rule(2), vec![[0, 0, 0]; cell_width], "on the light ground");
    assert_eq!(rule(0), vec![palette().entry(0); cell_width], "not linked");
    let covered = Snapshot::new(&terminal, false, false)
        .with_link(Some(Hover::Span(link)))
        .with_status(Some("search"), Edge::Top);
    assert!(!covered.linked(0, 1));
}

/// An OSC 8 link is ruled by its id, on every row its cells are on, and
/// no other cell is, an unlinked one included.
#[test]
fn an_osc8_link_is_ruled_by_its_id() {
    let terminal = terminal(
        3,
        8,
        b"\x1b]8;;https://e.example/a\x07abc\r\nde\x1b]8;;\x07f\r\n\x1b]8;;https://e.example/b\x07g",
    );
    let id = terminal.cell(0, 0).unwrap().attributes.link;
    assert_ne!(id, 0);
    let snapshot = Snapshot::new(&terminal, false, false).with_link(Some(Hover::Link(id)));
    let linked: Vec<Vec<bool>> = (0..3)
        .map(|row| (0..4).map(|column| snapshot.linked(row, column)).collect())
        .collect();
    assert_eq!(
        linked,
        [
            [true, true, true, false],
            [true, true, false, false],
            [false, false, false, false]
        ]
    );
    let none = Snapshot::new(&terminal, false, false).with_link(Some(Hover::Link(0)));
    assert!(!none.linked(0, 3), "id 0 is no link");
}

/// The wave's rise and period and the dots' length are units of the
/// cell's height, so a tall cell's are wider; a narrow cell's dash still
/// has its gap.
#[test]
fn the_underline_patterns_scale_with_the_cell() {
    let (width, height) = (24, 48);
    let unit = 3;
    let styled = |underline| Attributes {
        underline,
        ..Attributes::default()
    };
    let curly = styled(Underline::Curly);
    let dotted = styled(Underline::Dotted);
    for x in 0..width * 2 {
        let phase = x % (4 * unit);
        let rise = if phase <= 2 * unit {
            phase
        } else {
            4 * unit - phase
        };
        let rows: Vec<usize> = (0..height)
            .filter(|&row| rule(&curly, (width, height), x, x % width, row).is_some())
            .collect();
        assert_eq!(rows, vec![height - 1 - rise], "curly at {x}");
        assert_eq!(
            rule(&dotted, (width, height), x, x % width, height - 2).is_some(),
            (x / unit) % 2 == 0,
            "dotted at {x}"
        );
    }
    let dashed = styled(Underline::Dashed);
    let lit: Vec<bool> = (0..3)
        .map(|column| rule(&dashed, (3, height), column, column, height - 2).is_some())
        .collect();
    assert_eq!(lit, [true, true, false]);
}

/// An underline color draws the underline alone; without one it is the
/// ink, after inverse.
#[test]
fn an_underline_color_draws_the_underline() {
    let (width, height) = (face().width(), face().height());
    let base = height - 2;
    for (select, expected) in [
        (b"\x1b[4;58;2;1;2;3m".as_slice(), [1, 2, 3]),
        (b"\x1b[4;58:5:1m", palette().entry(1)),
        (b"\x1b[4;7;58;2;1;2;3m", [1, 2, 3]),
        (b"\x1b[4;31m", palette().entry(1)),
        (b"\x1b[4;31;58:5:2;59m", palette().entry(1)),
        (b"\x1b[4;7;44m", palette().entry(4)),
    ] {
        let cell = cell_of(select, ' ');
        for x in 0..width {
            assert_eq!(rgb_at(&cell, width, x, base), expected, "{select:?} ({x})");
        }
    }
    // The strike keeps the foreground.
    let cell = cell_of(b"\x1b[9;58;2;1;2;3m", ' ');
    assert_eq!(rgb_at(&cell, width, 0, height / 2), palette().foreground());
}

#[test]
fn underline_sits_two_rows_above_the_cells_bottom_edge() {
    let height = face().height();
    let cell = cell_of(b"\x1b[4m", ' ');
    let lit = set_pixels(&cell, face().width(), palette().foreground());
    assert!(lit.iter().all(|(_, y)| *y == height - 2));
}

#[test]
fn a_rendition_paints_the_cells_background_over_its_whole_area() {
    // `Cell::blank` keeps colours through an erase, so a coloured
    // background must survive to the pixels even with no glyph bits.
    let cell = cell_of(b"\x1b[44m", ' ');
    let width = face().width();
    for y in 0..face().height() {
        for x in 0..width {
            assert_eq!(rgb_at(&cell, width, x, y), palette().entry(4), "({x},{y})");
        }
    }
}

#[test]
fn twenty_four_bit_and_indexed_colors_reach_the_pixels() {
    let cell = cell_of(b"\x1b[48;2;17;34;51m", ' ');
    let width = face().width();
    assert_eq!(rgb_at(&cell, width, 0, 0), [17, 34, 51]);
    let cell = cell_of(b"\x1b[48;5;208m", ' ');
    assert_eq!(rgb_at(&cell, width, 0, 0), palette().entry(208));
}

#[test]
fn a_glyph_the_face_lacks_renders_a_visible_replacement() {
    // td-term/DESIGN.md §2: a missing glyph renders a visible replacement cell
    // rather than a blank one.
    let missing = char::from_u32(0x10_fffd).unwrap();
    assert!(!face().covers(missing));
    let cell = cell_of(b"", missing);
    let lit = set_pixels(&cell, face().width(), palette().foreground());
    assert!(!lit.is_empty(), "a missing glyph drew nothing");
    assert_ne!(cell, cell_of(b"", ' '), "a missing glyph rendered as blank");
}

#[test]
fn a_glyph_neither_face_has_renders_its_stand_in() {
    // td-ui/DESIGN.md, "Stand-in glyphs": '⏵' draws as '▸', through the
    // bitmap face alone and through an outline face that lacks both.
    let (missing, drawn) = ('\u{23f5}', '\u{25b8}');
    assert!(!face().covers(missing));
    assert_eq!(cell_of(b"", missing), cell_of(b"", drawn));
    assert_ne!(cell_of(b"", missing), cell_of(b"", '\u{fffd}'));
    let mut outline = outline_face();
    let mut draw_one = |scalar: char| {
        let terminal = terminal(1, 1, scalar.to_string().as_bytes());
        draw_outline(&Snapshot::new(&terminal, false, false), &mut outline).0
    };
    assert_eq!(draw_one(missing), draw_one(drawn));
    assert_ne!(draw_one(missing), draw_one('\u{fffd}'));
}

// ---------------------------------------------------------------- cursor

fn cursor_grid(focused: bool, visible: bool) -> Vec<u8> {
    let terminal = terminal(1, 3, b"abc\x1b[1;2H");
    let snapshot = Snapshot::new(&terminal, focused, false).with_cursor(Cursor {
        row: 0,
        column: 1,
        visible,
    });
    draw_grid(&snapshot).0
}

#[test]
fn a_focused_cursor_exchanges_its_cells_ink() {
    let hidden = cursor_grid(true, false);
    let shown = cursor_grid(true, true);
    let width = surface(1, 3).0;
    let (ink, paper) = (palette().foreground(), palette().background());
    for y in 0..face().height() {
        for x in 0..width {
            let under_cursor = (face().width()..face().width() * 2).contains(&x);
            let plain = rgb_at(&hidden, width, x, y);
            let drawn = rgb_at(&shown, width, x, y);
            if !under_cursor {
                assert_eq!(drawn, plain, "({x},{y}) outside the cursor");
            } else if plain == ink {
                assert_eq!(drawn, paper, "({x},{y}) glyph bit not exchanged");
            } else {
                assert_eq!(drawn, ink, "({x},{y}) background not exchanged");
            }
        }
    }
}

#[test]
fn an_unfocused_cursor_is_a_hollow_one_pixel_box() {
    let hidden = cursor_grid(false, false);
    let shown = cursor_grid(false, true);
    let width = surface(1, 3).0;
    let (cell_width, cell_height) = (face().width(), face().height());
    for y in 0..cell_height {
        for x in 0..width {
            let inside = (cell_width..cell_width * 2).contains(&x);
            let local = x.saturating_sub(cell_width);
            let edge =
                inside && (y == 0 || local == 0 || y + 1 == cell_height || local + 1 == cell_width);
            let drawn = rgb_at(&shown, width, x, y);
            if edge {
                assert_eq!(drawn, palette().foreground(), "({x},{y}) edge");
            } else {
                assert_eq!(drawn, rgb_at(&hidden, width, x, y), "({x},{y}) interior");
            }
        }
    }
}

#[test]
fn a_hidden_cursor_draws_nothing() {
    let terminal = terminal(1, 3, b"abc\x1b[?25l\x1b[1;2H");
    assert_eq!(terminal.mode("cursor-visible"), Some(false));
    let derived = Snapshot::new(&terminal, true, false);
    assert_eq!(derived.cursor(), None);
    assert_eq!(draw_grid(&derived).0, cursor_grid(true, false));
}

#[test]
fn a_focused_cursor_over_an_inverse_cell_reads_as_ordinary_text() {
    let inverse = terminal(1, 1, b"\x1b[7mA");
    let plain = terminal(1, 1, b"A");
    let over = Snapshot::new(&inverse, true, false).with_cursor(Cursor {
        row: 0,
        column: 0,
        visible: true,
    });
    let bare = Snapshot::new(&plain, false, false).with_cursor(Cursor {
        row: 0,
        column: 0,
        visible: false,
    });
    assert_eq!(draw_grid(&over).0, draw_grid(&bare).0);
}

#[test]
fn selection_inverts_only_its_inclusive_row_major_range() {
    let mut terminal = Terminal::new(2, 4).unwrap();
    terminal.feed(b"abcdefgh");
    let snapshot = Snapshot::new(&terminal, true, false).with_selection(Some(Selection {
        anchor: (1, 1),
        extent: (0, 2),
    }));
    for (row, column) in [(0, 0), (0, 1), (1, 2), (1, 3)] {
        assert!(!snapshot.cell(row, column).attributes.inverse);
    }
    for (row, column) in [(0, 2), (0, 3), (1, 0), (1, 1)] {
        assert!(snapshot.cell(row, column).attributes.inverse);
    }
}

#[test]
fn pending_wrap_does_not_move_the_drawn_cursor() {
    let terminal = terminal(1, 3, b"abc");
    let (row, column, pending) = terminal.cursor();
    assert!(pending, "the fixture did not reach pending wrap");
    assert_eq!((row, column), (0, 2));
    let snapshot = Snapshot::new(&terminal, true, false);
    assert_eq!(snapshot.cursor(), Some((0, 2)));
}

#[test]
fn a_cursor_outside_the_grid_is_not_drawn() {
    let terminal = terminal(1, 3, b"abc");
    let off_row = Snapshot::new(&terminal, true, false).with_cursor(Cursor {
        row: 4,
        column: 0,
        visible: true,
    });
    assert_eq!(off_row.cursor(), None);
    let off_column = Snapshot::new(&terminal, true, false).with_cursor(Cursor {
        row: 0,
        column: 9,
        visible: true,
    });
    assert_eq!(off_column.cursor(), None);
}

// ------------------------------------------------------------------ bell

#[test]
fn the_visual_bell_inverts_exactly_the_one_pixel_ring() {
    let terminal = terminal(2, 3, b"abcdef");
    let quiet = Snapshot::new(&terminal, false, false);
    let (quiet, width, height) = draw_grid(&quiet);
    let rung = Snapshot::new(&terminal, false, true);
    let rung = draw_grid(&rung).0;
    for y in 0..height {
        for x in 0..width {
            let ring = x == 0 || y == 0 || x + 1 == width || y + 1 == height;
            let [red, green, blue] = rgb_at(&quiet, width, x, y);
            let expected = if ring {
                [!red, !green, !blue]
            } else {
                [red, green, blue]
            };
            assert_eq!(rgb_at(&rung, width, x, y), expected, "({x},{y})");
        }
    }
}

#[test]
fn the_bell_ring_inverts_each_corner_exactly_once() {
    // A corner inverted twice would come back as it was, leaving holes.
    for (width, height) in [(1, 1), (1, 4), (4, 1), (2, 2), (3, 3)] {
        let mut pixels = vec![0; width * height * BYTES_PER_PIXEL];
        invert_ring(&mut pixels, width, height);
        let (chunks, _) = pixels.as_chunks::<BYTES_PER_PIXEL>();
        for (index, pixel) in chunks.iter().enumerate() {
            let (x, y) = (index % width, index / width);
            let ring = x == 0 || y == 0 || x + 1 == width || y + 1 == height;
            let expected = if ring {
                [255, 255, 255, 0]
            } else {
                [0, 0, 0, 0]
            };
            assert_eq!(*pixel, expected, "{width}x{height} ({x},{y})");
        }
    }
}

#[test]
fn the_bell_ring_leaves_the_unused_byte_zero() {
    let mut pixels = vec![0u8; 4 * 4 * BYTES_PER_PIXEL];
    invert_ring(&mut pixels, 4, 4);
    let (chunks, _) = pixels.as_chunks::<BYTES_PER_PIXEL>();
    assert!(chunks.iter().all(|pixel| pixel[3] == 0));
}

#[test]
fn an_empty_surface_rings_without_touching_anything() {
    let mut pixels = Vec::new();
    invert_ring(&mut pixels, 0, 0);
    assert!(pixels.is_empty());
}

// ------------------------------------------------------------- scrollback

/// Fill the history with `lines` distinguishable rows above a live screen.
fn scrolled(rows: usize, columns: usize, lines: usize) -> Terminal {
    let mut input = Vec::new();
    for line in 0..lines + rows {
        let digit = char::from_digit(u32::try_from(line % 10).unwrap(), 10).unwrap();
        for _ in 0..columns {
            input.push(u8::try_from(u32::from(digit)).unwrap());
        }
        if line + 1 < lines + rows {
            input.extend_from_slice(b"\r\n");
        }
    }
    terminal(rows, columns, &input)
}

#[test]
fn the_viewport_shows_history_above_the_live_screen() {
    let terminal = scrolled(2, 3, 3);
    assert_eq!(terminal.history_lines(), 3);
    assert_eq!(terminal.row_text(0).unwrap(), "333");
    assert_eq!(terminal.row_text(1).unwrap(), "444");

    let snapshot = Snapshot::new(&terminal, false, false).scrolled_back(1);
    assert_eq!(snapshot.viewport(), 1);
    // Row 0 is the newest history line, row 1 is the live screen's row 0.
    assert_eq!(snapshot.cell(0, 0).scalar, '2');
    assert_eq!(snapshot.cell(1, 0).scalar, '3');

    let snapshot = Snapshot::new(&terminal, false, false).scrolled_back(2);
    assert_eq!(snapshot.cell(0, 0).scalar, '1');
    assert_eq!(snapshot.cell(1, 0).scalar, '2');
}

#[test]
fn scrolled_back_clamps_to_the_available_history() {
    let deep = scrolled(2, 3, 3);
    let snapshot = Snapshot::new(&deep, false, false).scrolled_back(99);
    assert_eq!(snapshot.viewport(), 3);
    assert_eq!(snapshot.cell(0, 0).scalar, '0');
    let fresh = terminal(2, 3, b"ab");
    assert_eq!(
        Snapshot::new(&fresh, false, false)
            .scrolled_back(4)
            .viewport(),
        0
    );
}

/// The corpus can see the viewport's offset but not what it shows, and the
/// offset is exactly the number the anchor changes. So the property that
/// makes the anchor worth having is asserted here: the same lines stay on
/// screen while the child writes underneath them.
#[test]
fn an_anchored_view_shows_the_same_lines_while_output_arrives() {
    let mut terminal = scrolled(2, 3, 3);
    let mut viewport = keys::Viewport::new();
    let back = keys::Action::Scroll(keys::Scroll::Back);
    let seen = |terminal: &Terminal, viewport: &keys::Viewport| {
        let offset = viewport.offset(scrollback(terminal));
        let snapshot = Snapshot::new(terminal, false, false).scrolled_back(offset);
        (0..snapshot.rows())
            .map(|row| snapshot.cell(row, 0).scalar)
            .collect::<Vec<char>>()
    };

    viewport.apply(&back, terminal.rows(), scrollback(&terminal));
    let before = seen(&terminal, &viewport);
    assert_eq!(before, vec!['2', '3']);

    for line in 5..9 {
        let digit = char::from_digit(line % 10, 10).unwrap();
        let mut bytes = vec![b'\r', b'\n'];
        bytes.extend(std::iter::repeat_n(
            u8::try_from(u32::from(digit)).unwrap(),
            3,
        ));
        terminal.feed(&bytes);
        assert_eq!(
            seen(&terminal, &viewport),
            before,
            "line {line} moved the view"
        );
    }
    // It moved further from the bottom, which is the same thing said the
    // other way: four more lines arrived under it.
    assert_eq!(viewport.offset(scrollback(&terminal)), 5);
}

#[test]
fn the_viewport_pushes_the_cursor_down_and_then_off() {
    let terminal = scrolled(2, 3, 3);
    let live = Snapshot::new(&terminal, true, false);
    assert_eq!(live.cursor(), Some((1, 2)));
    let one = Snapshot::new(&terminal, true, false).scrolled_back(1);
    assert_eq!(one.cursor(), None, "row 1 + 1 is off a two-row grid");
    let zero = Snapshot::new(&terminal, true, false)
        .scrolled_back(1)
        .with_cursor(Cursor {
            row: 0,
            column: 1,
            visible: true,
        });
    assert_eq!(zero.cursor(), Some((1, 1)));
}

#[test]
fn an_open_viewport_reads_the_primary_screen_under_the_alternate() {
    let mut deep = scrolled(2, 3, 3);
    // A full-screen program takes the alternate screen and paints it.
    deep.feed(b"\x1b[?1049h\x1b[HXXX\r\nYYY");
    assert_eq!(deep.mode("alternate-screen"), Some(true));
    assert_eq!(deep.row_text(0).unwrap(), "XXX");

    // Closed, the viewport shows what the program drew.
    let live = Snapshot::new(&deep, false, false);
    assert_eq!(live.cell(0, 0).scalar, 'X');
    assert_eq!(live.cell(1, 0).scalar, 'Y');

    // Open, it is one coherent primary region: history above the split and
    // the PRIMARY screen below it, never the alternate rows.
    let back = Snapshot::new(&deep, false, false).scrolled_back(1);
    assert_eq!(back.cell(0, 0).scalar, '2', "history above the split");
    assert_eq!(back.cell(1, 0).scalar, '3', "primary screen below it");

    let deeper = Snapshot::new(&deep, false, false).scrolled_back(3);
    assert_eq!(deeper.cell(0, 0).scalar, '0');
    assert_eq!(deeper.cell(1, 0).scalar, '1');
}

#[test]
fn leaving_the_alternate_screen_leaves_the_viewport_unchanged() {
    let mut deep = scrolled(2, 3, 3);
    let before = Snapshot::new(&deep, false, false).scrolled_back(2);
    let before = (before.cell(0, 0).scalar, before.cell(1, 0).scalar);
    deep.feed(b"\x1b[?1049h\x1b[HXXX\r\nYYY\x1b[?1049l");
    assert_eq!(deep.mode("alternate-screen"), Some(false));
    let after = Snapshot::new(&deep, false, false).scrolled_back(2);
    assert_eq!((after.cell(0, 0).scalar, after.cell(1, 0).scalar), before);
}

#[test]
fn a_row_past_the_history_and_screen_is_blank() {
    let terminal = terminal(1, 2, b"ab");
    let snapshot = Snapshot::new(&terminal, false, false);
    assert_eq!(snapshot.cell(9, 0), BLANK);
    assert_eq!(snapshot.cell(0, 9), BLANK);
}

#[test]
fn a_history_line_shorter_than_the_grid_blanks_the_rest() {
    // The history stores each line at the width it scrolled off with, so a
    // widening resize leaves the tail of an old line unstored.
    let mut terminal = scrolled(2, 3, 2);
    terminal.resize(2, 6).unwrap();
    let snapshot = Snapshot::new(&terminal, false, false).scrolled_back(1);
    assert_eq!(snapshot.cell(0, 0).scalar, '1');
    assert_eq!(snapshot.cell(0, 5), BLANK);
}

#[test]
fn the_viewport_renders_history_pixels_rather_than_the_live_screen() {
    let terminal = scrolled(2, 3, 3);
    let live = draw_grid(&Snapshot::new(&terminal, false, false)).0;
    let back = draw_grid(&Snapshot::new(&terminal, false, false).scrolled_back(2)).0;
    assert_ne!(live, back);
}

// ------------------------------------------------------- selection units

fn screen_of(text: &str, columns: usize) -> Terminal {
    let mut terminal = Terminal::new(2, columns).unwrap();
    terminal.feed(text.as_bytes());
    terminal
}

#[test]
fn a_word_is_a_run_of_its_class() {
    // 0         1         2
    // 0123456789012345678901
    // ls -la /tmp:foo  (bar)
    let terminal = screen_of("ls -la /tmp:foo  (bar)", 30);
    let view = Snapshot::new(&terminal, false, false);
    let word = |column| view.span(Unit::Word, 0, column);
    assert_eq!(word(0), (0, 1));
    assert_eq!(word(2), (2, 2), "one blank");
    assert_eq!(word(4), (3, 5));
    assert_eq!(word(8), (7, 10), "a slash is part of a word");
    assert_eq!(word(11), (11, 11), "a colon is foot's delimiter");
    assert_eq!(word(13), (12, 14));
    assert_eq!(word(15), (15, 16), "blanks are a run of their own");
    assert_eq!(word(17), (17, 17));
    assert_eq!(word(19), (18, 20));
    assert_eq!(word(21), (21, 21));
    assert_eq!(word(25), (22, 29), "trailing blanks to the edge");
    assert_eq!(word(99), (22, 29), "a column past the edge is the edge");
    assert_eq!(view.span(Unit::Row, 0, 4), (0, 29));
    assert_eq!(view.span(Unit::Cell, 0, 4), (4, 4));
    let terminal = screen_of("a\u{2502}b", 4);
    let view = Snapshot::new(&terminal, false, false);
    assert_eq!(view.span(Unit::Word, 0, 0), (0, 0));
    assert_eq!(view.span(Unit::Word, 0, 1), (1, 1), "box drawing too");
    assert_eq!(view.span(Unit::Word, 0, 2), (2, 2));
    // A run of delimiters is one unit, as foot's is.
    let terminal = screen_of("f((x)):", 8);
    let view = Snapshot::new(&terminal, false, false);
    assert_eq!(view.span(Unit::Word, 0, 1), (1, 2));
    assert_eq!(view.span(Unit::Word, 0, 3), (3, 3));
    assert_eq!(view.span(Unit::Word, 0, 5), (4, 6));
}

/// A row the terminal wrapped says so from wherever the view reads it:
/// the live screen, history above a scrolled-back split, and the primary
/// screen under it while the alternate screen is active. A row the child
/// ended, the view's last row, and a row past the view do not.
#[test]
fn a_view_knows_which_rows_the_terminal_wrapped() {
    let mut terminal = Terminal::new(3, 4).unwrap();
    terminal.feed(b"abcdef\r\nxy");
    let view = Snapshot::new(&terminal, false, false);
    let wrapped = |view: &Snapshot| (0..4).map(|row| view.wrapped(row)).collect::<Vec<_>>();
    assert_eq!(wrapped(&view), [true, false, false, false]);
    // Scrolled into history, the wrap goes with its line.
    terminal.feed(b"\r\n1");
    assert_eq!(terminal.history_lines(), 1);
    assert!(terminal.history_wrapped(0));
    let view = Snapshot::new(&terminal, false, false).scrolled_back(1);
    assert_eq!(wrapped(&view), [true, false, false, false]);
    // The alternate screen's rows are its own; a scrolled-back view reads
    // the primary's beneath the history.
    let mut terminal = Terminal::new(3, 4).unwrap();
    terminal.feed(b"abcdefghij\r\nk");
    terminal.feed(b"\x1b[?1049h\x1b[Hlongword");
    let live = Snapshot::new(&terminal, false, false);
    assert_eq!(wrapped(&live), [true, false, false, false]);
    terminal.feed(b"\x1b[2J");
    let live = Snapshot::new(&terminal, false, false);
    assert_eq!(wrapped(&live), [false, false, false, false]);
    let back = Snapshot::new(&terminal, false, false).scrolled_back(1);
    assert_eq!(wrapped(&back), [true, true, false, false]);
}

/// A mark stands only while its row still reaches the edge as the child
/// wrote it into the row that follows: an erase to the last column, an
/// insert or delete of characters, or a line inserted, deleted or
/// scrolled beneath it takes it away, as does a change of width, which
/// without reflow pads or clips the row. Erasing the row's start, or
/// characters short of the edge, leaves it.
#[test]
fn a_wrap_mark_goes_when_the_row_no_longer_reaches_the_edge() {
    let marks = |text: &[u8]| {
        let mut terminal = Terminal::new(3, 4).unwrap();
        terminal.feed(b"abcdefghij");
        terminal.feed(text);
        (0..3).map(|row| terminal.wrapped(row)).collect::<Vec<_>>()
    };
    assert_eq!(marks(b""), [true, true, false]);
    assert_eq!(marks(b"\x1b[H\x1b[K"), [false, true, false], "EL 0");
    assert_eq!(
        marks(b"\x1b[1;3H\x1b[K"),
        [false, true, false],
        "EL 0 mid-row"
    );
    assert_eq!(marks(b"\x1b[1;2H\x1b[1K"), [true, true, false], "EL 1");
    assert_eq!(marks(b"\x1b[1;3H\x1b[J"), [false, false, false], "ED 0");
    assert_eq!(marks(b"\x1b[H\x1b[2X"), [true, true, false], "ECH short");
    assert_eq!(
        marks(b"\x1b[1;3H\x1b[5X"),
        [false, true, false],
        "ECH to the edge"
    );
    assert_eq!(marks(b"\x1b[H\x1b[@"), [false, true, false], "ICH");
    assert_eq!(marks(b"\x1b[H\x1b[P"), [false, true, false], "DCH");
    assert_eq!(marks(b"\x1b[3;1H\x1b[M"), [true, false, false], "DL");
    assert_eq!(marks(b"\x1b[3;1H\x1b[L"), [true, false, false], "IL");
    assert_eq!(
        marks(b"\x1b[2;3r\x1b[3;1H\n"),
        [false, false, false],
        "a region scrolled beneath it"
    );
    // A region over a status line: a row scrolled to the region's last
    // row, or away from it, no longer goes on below.
    let region = |text: &[u8]| {
        let mut terminal = Terminal::new(4, 4).unwrap();
        terminal.feed(b"\x1b[4;1HSTAT\x1b[1;3r\x1b[2;1Habcdefgh");
        terminal.feed(text);
        (0..4).map(|row| terminal.wrapped(row)).collect::<Vec<_>>()
    };
    assert_eq!(region(b""), [false, true, false, false]);
    assert_eq!(
        region(b"\x1b[1;1H\x1bM"),
        [false, false, false, false],
        "RI"
    );
    assert_eq!(
        region(b"\x1b[1;1H\x1b[L"),
        [false, false, false, false],
        "IL"
    );
    assert_eq!(region(b"\x1b[S"), [true, false, false, false], "SU");
    assert_eq!(region(b"\x1b[2S"), [false, false, false, false], "SU twice");
    // A line wrapped from the region's last row into the row below it
    // before the margins were set: scrolled up, it no longer goes on.
    let mut terminal = Terminal::new(4, 4).unwrap();
    terminal.feed(b"\x1b[3;1Habcdefg\x1b[1;3r\x1b[S");
    let marks: Vec<bool> = (0..4).map(|row| terminal.wrapped(row)).collect();
    assert_eq!(marks, [false, false, false, false], "SU from the last row");
    // Autowrap at the region's last row keeps the line whole as it
    // scrolls, and at the screen's last row too.
    assert_eq!(region(b"ijklmn"), [true, true, false, false]);
    let mut terminal = Terminal::new(2, 4).unwrap();
    terminal.feed(b"abcdefghij");
    assert!(terminal.history_wrapped(0) && terminal.wrapped(0));
    // The newest history line goes on at the first row only until that
    // row is cleared or replaced without a push.
    let newest = |text: &[u8]| {
        let mut terminal = Terminal::new(3, 4).unwrap();
        terminal.feed(b"yyyyzz\r\n\r\n");
        terminal.feed(text);
        let newest = terminal.history_lines().checked_sub(1).unwrap();
        terminal.history_wrapped(newest)
    };
    assert!(newest(b""));
    assert!(newest(b"\x1b[H\x1b[1K"), "EL 1 short of the edge");
    assert!(!newest(b"\x1b[2J"), "ED 2");
    assert!(!newest(b"\x1b[H\x1b[K"), "EL 0 from the first column");
    assert!(!newest(b"\x1b[H\x1b[M"), "DL at the first row");
    assert!(!newest(b"\x1b[H\x1bM"), "RI at the top");
    assert!(
        !newest(b"\x1b[1;2r\x1b[2;1H\n"),
        "a region from the first row"
    );
    // A resize under the alternate screen drops the primary's first rows
    // without pushing them.
    let mut terminal = Terminal::new(3, 4).unwrap();
    terminal.feed(b"yyyyzz\r\n\r\n\x1b[2;1HQQ\x1b[3;1H\x1b[?1049h");
    terminal.resize(2, 4).unwrap();
    terminal.feed(b"\x1b[?1049l");
    assert_eq!(terminal.history_lines(), 1);
    assert!(
        !terminal.history_wrapped(0),
        "a shrink under the alternate screen"
    );
    let mut terminal = Terminal::new(3, 4).unwrap();
    terminal.feed(b"abcdef");
    terminal.resize(4, 4).unwrap();
    assert!(terminal.wrapped(0), "rows alone keep the width");
    terminal.resize(4, 8).unwrap();
    assert!(!terminal.wrapped(0), "widened");
    let mut terminal = Terminal::new(3, 8).unwrap();
    terminal.feed(b"abcdefghij");
    terminal.resize(3, 4).unwrap();
    assert!(!terminal.wrapped(0), "narrowed");
    // History keeps the width a line was stored at.
    let mut terminal = Terminal::new(2, 4).unwrap();
    terminal.feed(b"abcdefghi");
    assert!(terminal.history_wrapped(0));
    terminal.resize(2, 6).unwrap();
    assert!(!terminal.history_wrapped(0));
    terminal.resize(2, 4).unwrap();
    assert!(terminal.history_wrapped(0));
}

/// A word or a row the terminal wrapped is one unit across the wrap, in
/// history and on the screen alike; a row the child ended is not joined
/// to the next, nor is a word whose next row starts with another kind of
/// cell.
#[test]
fn a_word_or_row_goes_on_across_a_wrap() {
    // abcd   <- wrapped
    // efgh   <- wrapped
    // ij k
    // lmno   <- ended by the child
    // pq
    let mut terminal = Terminal::new(5, 4).unwrap();
    terminal.feed(b"abcdefghij k\r\nlmno\r\npq");
    let view = Snapshot::new(&terminal, false, false);
    let range = |anchor, extent| Selection { anchor, extent };
    assert_eq!(
        view.select(Unit::Word, (1, 1), (1, 1)),
        range((0, 0), (2, 1)),
        "a word over two wraps"
    );
    assert_eq!(
        view.select(Unit::Row, (1, 2), (1, 2)),
        range((0, 0), (2, 3))
    );
    assert_eq!(
        view.select(Unit::Row, (2, 0), (3, 0)),
        range((0, 0), (3, 3)),
        "the drag's far row is its own line"
    );
    assert_eq!(
        view.select(Unit::Row, (3, 1), (2, 0)),
        range((3, 3), (0, 0)),
        "backward too"
    );
    assert_eq!(
        view.select(Unit::Word, (2, 3), (2, 3)),
        range((2, 3), (2, 3))
    );
    assert_eq!(
        view.select(Unit::Word, (3, 2), (3, 2)),
        range((3, 0), (3, 3))
    );
    assert_eq!(
        view.select(Unit::Cell, (1, 1), (1, 1)),
        range((1, 1), (1, 1))
    );
    // A blank at the wrap: the word stops at it, though the row goes on.
    let mut terminal = Terminal::new(3, 4).unwrap();
    terminal.feed(b"abc def");
    let view = Snapshot::new(&terminal, false, false);
    assert_eq!(
        view.select(Unit::Word, (0, 1), (0, 1)),
        range((0, 0), (0, 2))
    );
    assert_eq!(
        view.select(Unit::Word, (1, 1), (1, 1)),
        range((1, 0), (1, 2))
    );
    assert_eq!(
        view.select(Unit::Row, (1, 1), (1, 1)),
        range((0, 0), (1, 3))
    );
    // Scrolled back, a word from history runs on into the screen.
    let mut terminal = Terminal::new(2, 4).unwrap();
    terminal.feed(b"abcdefgh\r\nx");
    let view = Snapshot::new(&terminal, false, false).scrolled_back(1);
    assert_eq!(
        view.select(Unit::Word, (0, 2), (0, 2)),
        range((0, 0), (1, 3))
    );
    // The view's last row is wrapped onto a row it does not show: the
    // unit stops at the view's edge.
    let mut terminal = Terminal::new(2, 4).unwrap();
    terminal.feed(b"abcdefghi");
    let view = Snapshot::new(&terminal, false, false).scrolled_back(1);
    assert!(view.wrapped(0));
    assert!(!view.wrapped(1));
    assert_eq!(
        view.select(Unit::Row, (0, 2), (0, 2)),
        range((0, 0), (1, 3))
    );
}

/// A search steps from match to match, older or newer, through history
/// and the screen in one numbering; a lowercase query takes either case
/// and one with a capital only its own; a match runs across a wrap; the
/// alternate screen is searched alone.
#[test]
fn a_search_steps_through_history_and_the_screen() {
    use crate::vt::{Found, Toward, MAX_QUERY};
    let mut terminal = Terminal::new(4, 8).unwrap();
    terminal.feed(b"one Foo\r\ntwo foo\r\nthree\r\nfour foo\r\nxxxxxxfoo");
    // History: "one Foo", "two foo"; the screen: "three", "four foo",
    // "xxxxxxfo" wrapped onto "o".
    assert_eq!(terminal.history_lines(), 2);
    let pushed = terminal.history_pushed();
    let first = pushed - 2;
    let at = |line: u64, column: usize, length: usize| {
        let mut end = (line, column + length - 1);
        if end.1 >= 8 {
            end = (line + 1, end.1 - 8);
        }
        Found {
            start: (line, column),
            end,
        }
    };
    let search = |query: &str, from, toward| terminal.search(query, from, toward);
    let newest = search("foo", None, Toward::Older).unwrap();
    assert_eq!(newest, at(pushed + 2, 6, 3), "across the wrap");
    let older = search("foo", Some(newest.start), Toward::Older).unwrap();
    assert_eq!(older, at(pushed + 1, 5, 3));
    let older = search("foo", Some(older.start), Toward::Older).unwrap();
    assert_eq!(older, at(first + 1, 4, 3));
    let oldest = search("foo", Some(older.start), Toward::Older).unwrap();
    assert_eq!(oldest, at(first, 4, 3), "either case");
    assert_eq!(search("foo", Some(oldest.start), Toward::Older), None);
    assert_eq!(
        search("foo", Some(oldest.start), Toward::Newer),
        Some(at(first + 1, 4, 3))
    );
    assert_eq!(search("foo", None, Toward::Newer), Some(oldest));
    assert_eq!(search("Foo", None, Toward::Older), Some(oldest), "its case");
    assert_eq!(search("FOO", None, Toward::Older), None);
    assert_eq!(search("", None, Toward::Older), None);
    assert_eq!(
        search(&"o".repeat(MAX_QUERY + 1), None, Toward::Older),
        None
    );
    // The match a search starts from is not found again, but one starting
    // a column later is.
    assert_eq!(
        search("oo", Some((first, 6)), Toward::Older),
        Some(at(first, 5, 2))
    );
    // The query's bound, on a line long enough to hold a longer one.
    let mut long = Terminal::new(4, 8).unwrap();
    long.feed(&[b'o'; 300]);
    assert!(long
        .search(&"o".repeat(MAX_QUERY), None, Toward::Older)
        .is_some());
    assert_eq!(
        long.search(&"o".repeat(MAX_QUERY + 1), None, Toward::Older),
        None
    );
    // A match still spells its query until its cells change, or the wrap
    // it ran across goes.
    assert!(terminal.still_matches("foo", newest));
    assert!(!terminal.still_matches("fox", newest));
    assert!(!terminal.still_matches("foo", at(pushed + 1, 4, 3)));
    let mut rewritten = Terminal::new(4, 8).unwrap();
    rewritten.feed(b"xxxxxxfoo");
    let wrapped = rewritten.search("foo", None, Toward::Older).unwrap();
    assert!(rewritten.still_matches("foo", wrapped));
    // The same scalars, the wrap between them gone.
    rewritten.feed(b"\x1b[2;1H\x1b[Lo");
    assert_eq!(rewritten.cell(1, 0).map(|cell| cell.scalar), Some('o'));
    assert!(!rewritten.still_matches("foo", wrapped));
    // A history line wider than the screen is searched as wide as the
    // screen shows it.
    let mut wide = Terminal::new(2, 8).unwrap();
    wide.feed(b"abcdefgh\r\n\r\n");
    wide.resize(2, 4).unwrap();
    assert!(wide.search("ab", None, Toward::Older).is_some());
    assert_eq!(wide.search("gh", None, Toward::Older), None);
    let line = wide.history_pushed() - wide.history_lines() as u64;
    let beyond = Found {
        start: (line, 6),
        end: (line, 6),
    };
    assert!(!wide.still_matches("g", beyond));
    // The alternate screen alone.
    terminal.feed(b"\x1b[?1049h\x1b[Hfoo alt");
    let search = |query: &str, from, toward| terminal.search(query, from, toward);
    assert_eq!(
        search("foo", None, Toward::Older),
        Some(at(terminal.history_pushed(), 0, 3))
    );
    assert_eq!(search("two", None, Toward::Older), None);
}

/// A status line covers the view's last row, or its first, in inverse
/// video, cut at its width, and hides the cursor.
#[test]
fn a_status_line_covers_the_last_row() {
    let terminal = screen_of("hello", 6);
    let view =
        Snapshot::new(&terminal, true, false).with_status(Some("search: abcdef"), Edge::Bottom);
    assert_eq!(view.cursor(), None);
    let row: String = (0..6).map(|column| view.cell(1, column).scalar).collect();
    assert_eq!(row, "search");
    assert!(view.cell(1, 0).attributes.inverse);
    assert_eq!(view.cell(0, 0).scalar, 'h');
    let view = Snapshot::new(&terminal, true, false).with_status(Some("ab"), Edge::Bottom);
    assert_eq!(view.cell(1, 4).scalar, ' ');
    assert!(view.cell(1, 4).attributes.inverse, "to the edge");
    let view = Snapshot::new(&terminal, true, false).with_status(None, Edge::Bottom);
    assert!(view.cursor().is_some());
    // At the top, over the first row, leaving the last.
    let view = Snapshot::new(&terminal, true, false).with_status(Some("ab"), Edge::Top);
    assert_eq!(view.cell(0, 0).scalar, 'a');
    assert!(view.cell(0, 5).attributes.inverse);
    assert_eq!(view.cell(1, 0).scalar, ' ');
    assert!(!view.cell(1, 0).attributes.inverse);
}

#[test]
fn a_drag_by_unit_keeps_the_anchors_whole_unit_either_way() {
    // one two three
    // four five
    let terminal = screen_of("one two three\r\nfour five", 20);
    let view = Snapshot::new(&terminal, false, false);
    let range = |anchor, extent| Selection { anchor, extent };
    assert_eq!(
        view.select(Unit::Word, (0, 9), (0, 9)),
        range((0, 8), (0, 12)),
        "a press selects its word"
    );
    assert_eq!(
        view.select(Unit::Word, (0, 5), (0, 9)),
        range((0, 4), (0, 12))
    );
    assert_eq!(
        view.select(Unit::Word, (0, 5), (0, 1)),
        range((0, 6), (0, 0)),
        "backward keeps the anchor's word"
    );
    assert_eq!(
        view.select(Unit::Word, (0, 5), (1, 6)),
        range((0, 4), (1, 8))
    );
    assert_eq!(
        view.select(Unit::Row, (1, 3), (0, 2)),
        range((1, 19), (0, 0))
    );
    assert_eq!(
        view.select(Unit::Cell, (0, 5), (0, 1)),
        range((0, 5), (0, 1))
    );
}

// ------------------------------------------------------------------- ppm

#[test]
fn ppm_writes_the_exact_p6_header_and_rgb_triples() {
    let pixels = vec![1, 2, 3, 0, 4, 5, 6, 0];
    let encoded = ppm(&pixels, 2, 1).unwrap();
    assert_eq!(encoded, b"P6\n2 1\n255\n\x03\x02\x01\x06\x05\x04");
}

#[test]
fn ppm_round_trips_through_from_ppm() {
    let terminal = terminal(2, 4, b"\x1b[31mhi\x1b[0m\r\nyo");
    let (pixels, width, height) = draw_grid(&Snapshot::new(&terminal, true, true));
    let encoded = ppm(&pixels, width, height).unwrap();
    assert_eq!(from_ppm(&encoded).unwrap(), (pixels, width, height));
}

#[test]
fn ppm_rejects_a_surface_whose_length_is_not_its_area() {
    let error = ppm(&[0, 0, 0, 0], 2, 1).unwrap_err();
    assert!(error.contains("needs 8 bytes, not 4"), "{error}");
    let error = ppm(&[], usize::MAX, usize::MAX).unwrap_err();
    assert!(error.contains("overflows a byte count"), "{error}");
}

#[test]
fn from_ppm_rejects_every_malformed_header() {
    for (bytes, expected) in [
        (b"P3\n1 1\n255\n\0\0\0".as_slice(), "not P6"),
        (b"P6\n1 1\n254\n\0\0\0", "maxval is not 255"),
        (b"P6\nx 1\n255\n\0\0\0", "ppm width"),
        (b"P6\n1 y\n255\n\0\0\0", "ppm height"),
        (b"P6\n1 1\n255\n\0\0", "payload bytes"),
        (b"P6\n1 1\n255\n\0\0\0\0", "payload bytes"),
        (b"P6\n1 1\n255", "unterminated"),
        (b"   ", "ended before its header"),
        // A CRLF header would leave its `\n` at the head of the payload,
        // decoding to the right size with every pixel shifted one byte.
        (b"P6\r\n1 1\r\n255\r\n\0\0\0", "CRLF"),
    ] {
        let error = from_ppm(bytes).unwrap_err();
        assert!(error.contains(expected), "{expected:?} not in {error:?}");
    }
}

#[test]
fn decoding_borrows_the_header_and_admits_just_the_pixels() {
    use td_alloc::Alloc;
    let frame = b"P6\n1 1\n255\n\x11\x22\x33";
    assert!(from_ppm_in(&Alloc::new(0), frame).unwrap_err().is_empty());
    let decoded = from_ppm_in(&Alloc::new(1), frame).unwrap();
    assert_eq!(decoded.0, [0x33, 0x22, 0x11, 0]);
    assert_eq!((decoded.1, decoded.2), (1, 1));
    assert_eq!(from_ppm(frame).unwrap(), decoded);
    let mut buffer = [0; 64];
    let huge =
        td_alloc::format_into(&mut buffer, format_args!("P6\n{} 2\n255\n", usize::MAX)).unwrap();
    assert!(from_ppm(huge.as_bytes()).unwrap_err().contains("overflow"));
    assert!(from_ppm(b"P6\n1 1\n\xff\n").is_err());
}

#[test]
fn from_ppm_keeps_a_payload_whose_first_byte_is_whitespace() {
    // Exactly one whitespace byte follows the maxval; a pixel that happens
    // to be 0x20 belongs to the image, not to the header.
    let (pixels, width, height) = from_ppm(b"P6\n1 1\n255\n\x20\x20\x20").unwrap();
    assert_eq!((width, height), (1, 1));
    assert_eq!(pixels, vec![0x20, 0x20, 0x20, 0]);
}

// ---------------------------------------------------------------- goldens

const GOLDEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/spec/vt_render");
/// td-term/DESIGN.md §6's "beneath the build's temporary output": the
/// crate's own target directory, so parallel worktrees cannot collide on it
/// and no shared `/tmp` name has to be trusted.
const DIFF_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/render-diff");

/// The first differing coordinate and a high-contrast diff image: white
/// where the frames disagree, black where they agree. Split out of
/// `assert_golden` because it only ever runs on failure, which is the worst
/// time to discover it is wrong -- so it has its own cases.
fn diff_frames(pixels: &[u8], wanted: &[u8], width: usize) -> (Option<(usize, usize)>, Vec<u8>) {
    let mut diff = Vec::with_capacity(pixels.len());
    let mut first = None;
    for (index, offset) in (0..pixels.len()).step_by(BYTES_PER_PIXEL).enumerate() {
        let (a, b) = (
            pixels.get(offset..offset + BYTES_PER_PIXEL),
            wanted.get(offset..offset + BYTES_PER_PIXEL),
        );
        let same = a == b;
        if !same && first.is_none() && width != 0 {
            first = Some((index % width, index / width));
        }
        diff.extend_from_slice(if same {
            &[0, 0, 0, 0]
        } else {
            &[255, 255, 255, 0]
        });
    }
    (first, diff)
}

/// td-term/DESIGN.md §6's oracle: compare against the committed image, and
/// on a mismatch report the first differing coordinate and leave the actual
/// frame plus a high-contrast diff under the build's temporary output.
fn assert_golden(name: &str, expected: &[u8], pixels: &[u8], width: usize, height: usize) {
    let actual = ppm(pixels, width, height).unwrap();
    if actual == expected {
        return;
    }
    let out = PathBuf::from(DIFF_DIR);
    std::fs::create_dir_all(&out).unwrap();
    let write = |suffix: &str, bytes: &[u8]| -> PathBuf {
        let path = out.join(format!("{name}.{suffix}.ppm"));
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let actual_path = write("actual", &actual);

    let Ok((wanted, wanted_width, wanted_height)) = from_ppm(expected) else {
        panic!(
            "golden {name}.ppm is not readable P6; actual written to {}",
            actual_path.display()
        );
    };
    assert_eq!(
        (wanted_width, wanted_height),
        (width, height),
        "golden {name} is {wanted_width}x{wanted_height}, rendered {width}x{height}; \
         actual written to {}",
        actual_path.display()
    );
    assert_ne!(
        wanted,
        pixels,
        "golden {name} decodes to identical pixels, so its bytes are not the \
         canonical encoding `ppm` emits; actual written to {}",
        actual_path.display()
    );
    let (first, diff) = diff_frames(pixels, &wanted, width);
    let diff_path = write("diff", &ppm(&diff, width, height).unwrap());
    panic!(
        "golden {name} first differs at {:?}; actual {} diff {}",
        first,
        actual_path.display(),
        diff_path.display()
    );
}

// Each path in full, so that what these tests read can be told.
const RENDITIONS_PPM: &[u8] = include_bytes!("../spec/vt_render/renditions.ppm");
const COLORS_PPM: &[u8] = include_bytes!("../spec/vt_render/colors.ppm");
const CURSOR_FOCUSED_PPM: &[u8] = include_bytes!("../spec/vt_render/cursor-focused.ppm");
const CURSOR_UNFOCUSED_PPM: &[u8] = include_bytes!("../spec/vt_render/cursor-unfocused.ppm");
const BELL_PPM: &[u8] = include_bytes!("../spec/vt_render/bell.ppm");
const SCROLLBACK_PPM: &[u8] = include_bytes!("../spec/vt_render/scrollback.ppm");

macro_rules! golden {
    ($test:ident, $name:literal, $golden:ident, $body:expr) => {
        #[test]
        fn $test() {
            let (pixels, width, height) = $body;
            assert_golden($name, $golden, &pixels, width, height);
        }
    };
}

fn hidden(terminal: &Terminal, focused: bool, bell: bool) -> Snapshot<'_> {
    Snapshot::new(terminal, focused, bell).with_cursor(Cursor {
        row: 0,
        column: 0,
        visible: false,
    })
}

golden!(golden_renditions, "renditions", RENDITIONS_PPM, {
    let terminal = terminal(
        1,
        7,
        b"A\x1b[1mA\x1b[0;2mA\x1b[0;3mA\x1b[0;4mA\x1b[0;9mA\x1b[0;7mA",
    );
    draw_grid(&hidden(&terminal, false, false))
});

golden!(golden_colors, "colors", COLORS_PPM, {
    let terminal = terminal(
        1,
        4,
        b"\x1b[31mR\x1b[42mG\x1b[0;38;5;208mO\x1b[0;48;2;17;34;51mB",
    );
    draw_grid(&hidden(&terminal, false, false))
});

golden!(
    golden_cursor_focused,
    "cursor-focused",
    CURSOR_FOCUSED_PPM,
    {
        let terminal = terminal(1, 3, b"abc\x1b[1;2H");
        draw_grid(&Snapshot::new(&terminal, true, false).with_cursor(Cursor {
            row: 0,
            column: 1,
            visible: true,
        }))
    }
);

golden!(
    golden_cursor_unfocused,
    "cursor-unfocused",
    CURSOR_UNFOCUSED_PPM,
    {
        let terminal = terminal(1, 3, b"abc\x1b[1;2H");
        draw_grid(&Snapshot::new(&terminal, false, false).with_cursor(Cursor {
            row: 0,
            column: 1,
            visible: true,
        }))
    }
);

golden!(golden_bell, "bell", BELL_PPM, {
    let terminal = terminal(1, 3, b"abc");
    draw_grid(&hidden(&terminal, false, true))
});

golden!(golden_scrollback, "scrollback", SCROLLBACK_PPM, {
    let terminal = scrolled(2, 3, 3);
    draw_grid(&hidden(&terminal, false, false).scrolled_back(2))
});

const GOLDENS: &[&str] = &[
    "bell",
    "colors",
    "cursor-focused",
    "cursor-unfocused",
    "renditions",
    "scrollback",
];

#[test]
fn the_committed_goldens_are_exactly_the_ones_a_case_renders() {
    // Read the directory rather than the roster: a `.ppm` left behind by a
    // renamed case still decodes and still passes every other check here,
    // and nothing else would ever look at it again.
    let mut found: Vec<String> = std::fs::read_dir(GOLDEN_DIR)
        .unwrap_or_else(|error| panic!("read {GOLDEN_DIR}: {error}"))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    let expected: Vec<String> = GOLDENS.iter().map(|name| format!("{name}.ppm")).collect();
    assert_eq!(found, expected);
}

#[test]
fn every_golden_decodes_to_the_image_its_header_claims() {
    for name in GOLDENS {
        let path = PathBuf::from(GOLDEN_DIR).join(format!("{name}.ppm"));
        let bytes =
            std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let (pixels, width, height) =
            from_ppm(&bytes).unwrap_or_else(|error| panic!("decode {}: {error}", path.display()));
        assert_eq!(pixels.len(), width * height * BYTES_PER_PIXEL);
        assert!(width > 0 && height > 0);
        // The cell grid divides the surface exactly, so a golden cropped or
        // padded by a stray row would not be a frame this renderer emits.
        assert_eq!(width % face().width(), 0, "{name} width");
        assert_eq!(height % face().height(), 0, "{name} height");
    }
}

#[test]
fn the_diff_reports_the_first_differing_coordinate_in_row_major_order() {
    let width = 3;
    let mut pixels = vec![0u8; width * 2 * BYTES_PER_PIXEL];
    let wanted = pixels.clone();
    assert_eq!(diff_frames(&pixels, &wanted, width), (None, wanted.clone()));

    // Row 1, column 2 -- the last pixel -- and row 1 column 0 before it.
    *pixels.get_mut(5 * BYTES_PER_PIXEL).unwrap() = 9;
    *pixels.get_mut(3 * BYTES_PER_PIXEL).unwrap() = 9;
    let (first, diff) = diff_frames(&pixels, &wanted, width);
    assert_eq!(first, Some((0, 1)), "reported the later pixel first");
    let (chunks, _) = diff.as_chunks::<BYTES_PER_PIXEL>();
    let lit: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, pixel)| **pixel == [255, 255, 255, 0])
        .map(|(index, _)| index)
        .collect();
    assert_eq!(lit, vec![3, 5]);
    assert!(chunks.iter().all(|pixel| pixel[3] == 0));
}

#[test]
fn the_diff_marks_a_truncated_frame_rather_than_reading_past_it() {
    // A golden shorter than the render must not silently compare equal.
    let pixels = vec![0u8; 2 * BYTES_PER_PIXEL];
    let (first, diff) = diff_frames(&pixels, &[], 2);
    assert_eq!(first, Some((0, 0)));
    assert_eq!(diff.len(), pixels.len());
    assert!(diff
        .as_chunks::<BYTES_PER_PIXEL>()
        .0
        .iter()
        .all(|pixel| *pixel == [255, 255, 255, 0]));
}

// -------------------------------------------------------------- selftest

#[test]
fn selftest_renders_the_pinned_face_and_round_trips_through_p6() {
    super::selftest().unwrap();
}

/// The selftest's ink check reads the first cell against the background,
/// which is not black: a frame of background alone, or one inked only in
/// a later cell, where the cursor rests, is not ink.
#[test]
fn the_selftest_finds_ink_only_in_the_first_cell() {
    let background = palette().background();
    let (width, cell, height) = (16, 8, 2);
    let mut pixels = vec![0; width * height * BYTES_PER_PIXEL];
    fill(&mut pixels, background);
    assert!(!first_cell_inked(&pixels, width, cell, background).unwrap());
    let later = (width + cell) * BYTES_PER_PIXEL;
    pixels[later..later + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0]);
    assert!(!first_cell_inked(&pixels, width, cell, background).unwrap());
    let first = (width + cell - 1) * BYTES_PER_PIXEL;
    pixels[first..first + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0]);
    assert!(first_cell_inked(&pixels, width, cell, background).unwrap());
    assert!(first_cell_inked(&pixels, 0, cell, background).is_err());
}

// ---------------------------------------------------------- outline face

use crate::atlas::Style;
use crate::face::{Face, Sizing};
use crate::test_fonts::{Builder, Glyph, Segment};

/// A face whose every glyph advances 500 of 1000 units, so fitted to the
/// 8x16 cell it is 16 px/em with the pen at 0 and the baseline at row 13,
/// and whose '0' is the square (`left`, `bottom`) to (`right`, `top`) in
/// font units: a pixel is 62.5 units, so a square on a multiple of 125
/// covers whole pixels. ' ' is blank; it maps nothing else.
fn outline_style(left: i32, bottom: i32, right: i32, top: i32) -> std::sync::Arc<[u8]> {
    let mut builder = Builder::new(vec![
        Glyph::Empty,
        Glyph::Simple(vec![vec![
            (left, bottom, true),
            (left, top, true),
            (right, top, true),
            (right, bottom, true),
        ]]),
        Glyph::Empty,
    ]);
    builder.advance = Some(500);
    builder.format4 = vec![
        Segment::Delta(0x20, 0x20, 2u16.wrapping_sub(0x20)),
        Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30)),
    ];
    builder.font().into()
}

/// Regular '0' fills columns 0..8 and rows 5..13; bold's is the lower-left
/// 4x4 (rows 9..13), italic's the lower-right, bold italic's the upper-left
/// (rows 5..9), so the pixels say which style drew.
fn outline_face() -> Face {
    Face::fit(
        outline_style(0, 0, 500, 500),
        Some(outline_style(0, 0, 250, 250)),
        face().width(),
        face().height(),
    )
    .unwrap()
    .with_slant(
        Some(outline_style(250, 0, 500, 250)),
        Some(outline_style(0, 250, 250, 500)),
    )
    .unwrap()
}

fn draw_outline(snapshot: &Snapshot, outline: &mut Face) -> (Vec<u8>, usize) {
    let (width, height) = surface(snapshot.rows(), snapshot.columns());
    let mut pixels = vec![0; width * height * BYTES_PER_PIXEL];
    render_with(
        snapshot,
        palette(),
        face(),
        Some(outline),
        &mut pixels,
        width,
        height,
    )
    .unwrap();
    (pixels, width)
}

/// The first cell's inked pixels, as (column, row).
fn first_cell_ink(pixels: &[u8], width: usize, ink: [u8; 3]) -> Vec<(usize, usize)> {
    set_pixels(pixels, width, ink)
        .into_iter()
        .filter(|&(x, _)| x < face().width())
        .collect()
}

fn square(columns: std::ops::Range<usize>, rows: std::ops::Range<usize>) -> Vec<(usize, usize)> {
    let mut pixels = Vec::new();
    for y in rows {
        for x in columns.clone() {
            pixels.push((x, y));
        }
    }
    pixels.sort_by_key(|&(x, y)| (y, x));
    pixels
}

#[test]
fn an_outline_face_draws_each_rendition_from_its_own_style() {
    let foreground = palette().foreground();
    for (input, expected) in [
        (&b"0"[..], square(0..8, 5..13)),
        (b"\x1b[1m0", square(0..4, 9..13)),
        (b"\x1b[3m0", square(4..8, 9..13)),
        (b"\x1b[1;3m0", square(0..4, 5..9)),
    ] {
        let terminal = terminal(1, 3, input);
        let (pixels, width) =
            draw_outline(&Snapshot::new(&terminal, false, false), &mut outline_face());
        let mut ink = first_cell_ink(&pixels, width, foreground);
        ink.sort_by_key(|&(x, y)| (y, x));
        assert_eq!(ink, expected, "{input:?}");
        // Everything else in the cell is its ground.
        let ground = set_pixels(&pixels, width, palette().background())
            .into_iter()
            .filter(|&(x, _)| x < face().width())
            .count();
        assert_eq!(ground, face().width() * face().height() - expected.len());
    }
}

/// Through an outline face too, a curly underline in a color of its own
/// is the wave on the surface's x, clear of the glyph rows above it.
#[test]
fn an_outline_face_draws_a_curly_underline_in_its_color() {
    let terminal = terminal(1, 3, b"\x1b[4:3;58;2;1;2;3m00");
    let (pixels, width) =
        draw_outline(&Snapshot::new(&terminal, false, false), &mut outline_face());
    let mut wave: Vec<(usize, usize)> = set_pixels(&pixels, width, [1, 2, 3])
        .into_iter()
        .filter(|&(x, _)| x < face().width() * 2)
        .collect();
    wave.sort_unstable();
    let height = face().height();
    let expected: Vec<(usize, usize)> = (0..face().width() * 2)
        .map(|x| {
            let phase = x % 4;
            let rise = if phase <= 2 { phase } else { 4 - phase };
            (x, height - 1 - rise)
        })
        .collect();
    assert_eq!(wave, expected);
}

#[test]
fn an_outline_glyph_keeps_the_cells_rules_and_inverse() {
    let (foreground, background) = (palette().foreground(), palette().background());
    // Bold's '0' is rows 9..13, so the strike at the middle row (8) and the
    // underline two rows above the bottom (14) each stand clear of it: the
    // bitmap face's rows, whichever face draws the cell.
    let terminal = terminal(1, 3, b"\x1b[1;4;9m0");
    let (pixels, width) =
        draw_outline(&Snapshot::new(&terminal, false, false), &mut outline_face());
    let mut expected = square(0..4, 9..13);
    expected.extend(square(0..8, 8..9));
    expected.extend(square(0..8, 14..15));
    expected.sort_by_key(|&(x, y)| (y, x));
    expected.dedup();
    let mut ink = first_cell_ink(&pixels, width, foreground);
    ink.sort_by_key(|&(x, y)| (y, x));
    assert_eq!(ink, expected);

    let terminal = terminal_inverse();
    let (pixels, width) =
        draw_outline(&Snapshot::new(&terminal, false, false), &mut outline_face());
    let mut glyph = first_cell_ink(&pixels, width, background);
    glyph.sort_by_key(|&(x, y)| (y, x));
    assert_eq!(glyph, square(0..8, 5..13));
    assert_eq!(
        first_cell_ink(&pixels, width, foreground).len(),
        face().width() * face().height() - 64
    );
}

fn terminal_inverse() -> Terminal {
    terminal(1, 3, b"\x1b[7m0")
}

#[test]
fn a_scalar_the_outline_face_lacks_is_the_bitmap_faces_own_cell() {
    // Every rendition the bitmap painter has, the cursor focused and not,
    // over scalars the outline face does not map.
    for focused in [false, true] {
        let terminal = terminal(
            2,
            6,
            b"q\x1b[1mW\x1b[3mz\x1b[4;9my\x1b[7mk\x1b[2mj\r\n\x1b[0m#",
        );
        let snapshot = Snapshot::new(&terminal, focused, false);
        let (bitmap, _, _) = draw_grid(&snapshot);
        let (outline, _) = draw_outline(&snapshot, &mut outline_face());
        assert_eq!(outline, bitmap, "focused {focused}");
    }
}

#[test]
fn the_focused_cursor_is_its_cell_through_the_outline_face_inverted() {
    let (foreground, background) = (palette().foreground(), palette().background());
    let terminal = terminal(1, 3, b"0\x1b[D");
    let (pixels, width) = draw_outline(&Snapshot::new(&terminal, true, false), &mut outline_face());
    let mut glyph = first_cell_ink(&pixels, width, background);
    glyph.sort_by_key(|&(x, y)| (y, x));
    assert_eq!(glyph, square(0..8, 5..13));
    assert_eq!(
        first_cell_ink(&pixels, width, foreground).len(),
        face().width() * face().height() - 64
    );
}

#[test]
fn a_blank_outline_glyph_is_the_cells_ground_and_rules() {
    // ' ' is blank in the outline face, so its cells take the outline
    // path: ground and rules only, as the bitmap face's space is, through
    // every rendition and the cursor.
    let mut outline = outline_face();
    for bold in [false, true] {
        for italic in [false, true] {
            let style = outline.style(bold, italic);
            assert_eq!(outline.glyph(style, ' '), crate::atlas::Slot::Blank);
        }
    }
    for focused in [false, true] {
        let terminal = terminal(2, 4, b" \x1b[4m \x1b[9m \x1b[7m \r\n\x1b[2;7m \x1b[0m ");
        let snapshot = Snapshot::new(&terminal, focused, false);
        let (bitmap, _, _) = draw_grid(&snapshot);
        let (painted, _) = draw_outline(&snapshot, &mut outline);
        assert_eq!(painted, bitmap, "focused {focused}");
    }
}

#[test]
fn an_outline_glyph_larger_than_its_cell_stays_inside_it() {
    // Two pixels past each side and past the top and bottom: the cell is
    // all ink and none of its four neighbours is touched.
    let mut outline = Face::fit(outline_style(-125, -300, 625, 1100), None, 8, 16).unwrap();
    let terminal = terminal(3, 4, b" \r\n 0 ");
    let (pixels, width) = draw_outline(&Snapshot::new(&terminal, false, false), &mut outline);
    let (cell_width, cell_height) = (face().width(), face().height());
    let cell = |row: usize, column: usize| {
        let mut colors = Vec::new();
        for y in row * cell_height..(row + 1) * cell_height {
            for x in column * cell_width..(column + 1) * cell_width {
                colors.push(rgb_at(&pixels, width, x, y));
            }
        }
        colors
    };
    assert!(cell(1, 1).iter().all(|&c| c == palette().foreground()));
    for (row, column) in [(0, 1), (1, 0), (1, 2), (2, 1)] {
        assert!(
            cell(row, column)
                .iter()
                .all(|&c| c == palette().background()),
            "({row}, {column})"
        );
    }
}

#[test]
fn a_partly_covered_pixel_blends_the_ground_toward_the_ink() {
    // 531 units tall is 8.5 pixels: the row above the whole ones is half
    // covered, strictly between the ground and the ink on every channel.
    let mut outline = Face::fit(outline_style(0, 0, 500, 531), None, 8, 16).unwrap();
    let terminal = terminal(1, 3, b"0");
    let (pixels, width) = draw_outline(&Snapshot::new(&terminal, false, false), &mut outline);
    let (ground, ink) = (palette().background(), palette().foreground());
    let edge = rgb_at(&pixels, width, 3, 4);
    for channel in 0..3 {
        assert!(
            ground[channel] < edge[channel] && edge[channel] < ink[channel],
            "{edge:?}"
        );
    }
    assert_eq!(rgb_at(&pixels, width, 3, 5), ink);
    assert_eq!(rgb_at(&pixels, width, 3, 3), ground);
}

/// The outline face at `size` pixels per em on its own cell: at 20 the
/// 500-unit advance is 10 px and the cell 10x22 (ascender 16, descender
/// 4, gap 2), at 12 it is 6x13 (10, 2, 1).
fn sized_outline(size: f32) -> Face {
    Face::sized(outline_style(0, 0, 500, 500), None, size).unwrap()
}

/// `snapshot` drawn through `outline` on a surface of exactly its grid in
/// the face's cell.
fn draw_sized(snapshot: &Snapshot, outline: &mut Face) -> (Vec<u8>, usize) {
    let (cell_width, cell_height) = cell_size(face(), Some(outline));
    let (width, height) = (
        snapshot.columns() * cell_width,
        snapshot.rows() * cell_height,
    );
    let mut pixels = vec![0; width * height * BYTES_PER_PIXEL];
    render_with(
        snapshot,
        palette(),
        face(),
        Some(outline),
        &mut pixels,
        width,
        height,
    )
    .unwrap();
    (pixels, width)
}

#[test]
fn a_face_at_its_own_size_lays_the_grid_on_its_cell() {
    let mut outline = sized_outline(20.0);
    assert_eq!(cell_size(face(), Some(&outline)), (10, 22));
    assert_eq!(cell_size(face(), None), (face().width(), face().height()));
    // Each '0' is a 10 px square from the pen up from the baseline (row
    // 16), one per 10-pixel column, on two rows of 22.
    let terminal = terminal(2, 3, b"\x1b[?25l00\r\n 0");
    let (pixels, width) = draw_sized(&Snapshot::new(&terminal, false, false), &mut outline);
    let mut expected = square(0..10, 6..16);
    expected.extend(square(10..20, 6..16));
    expected.extend(square(10..20, 28..38));
    expected.sort_by_key(|&(x, y)| (y, x));
    let mut ink = set_pixels(&pixels, width, palette().foreground());
    ink.sort_by_key(|&(x, y)| (y, x));
    assert_eq!(ink, expected);
}

#[test]
fn a_bitmap_glyph_is_centred_in_a_larger_cell_and_clipped_evenly_in_a_smaller() {
    // 'A' is not in the outline face, so each cell draws Unifont's glyph:
    // inset (1, 3) in the 10x22 cell and (-1, -1) in the 6x13 one, from
    // the glyph's own cell drawn plainly.
    let terminal = terminal(1, 1, b"\x1b[?25lA");
    let snapshot = Snapshot::new(&terminal, false, false);
    let (bitmap, bitmap_width, _) = draw_grid(&snapshot);
    let glyph = set_pixels(&bitmap, bitmap_width, palette().foreground());
    assert!(!glyph.is_empty());
    for (size, inset, cell) in [(20.0, (1, 3), (10, 22)), (12.0, (-1, -1), (6, 13))] {
        let (pixels, width) = draw_sized(&snapshot, &mut sized_outline(size));
        let mut expected: Vec<(usize, usize)> = glyph
            .iter()
            .filter_map(|&(x, y)| {
                let x = usize::try_from(x as i64 + inset.0).ok()?;
                let y = usize::try_from(y as i64 + inset.1).ok()?;
                (x < cell.0 && y < cell.1).then_some((x, y))
            })
            .collect();
        expected.sort_by_key(|&(x, y)| (y, x));
        let mut ink = set_pixels(&pixels, width, palette().foreground());
        ink.sort_by_key(|&(x, y)| (y, x));
        assert_eq!(ink, expected, "{size} px/em");
        let ground = set_pixels(&pixels, width, palette().background()).len();
        assert_eq!(ground + ink.len(), cell.0 * cell.1, "{size} px/em");
    }
}

#[test]
fn a_zoom_steps_the_size_keeps_the_styles_and_returns_to_its_start() {
    let cell = Sizing::Cell {
        width: face().width(),
        height: face().height(),
    };
    // Fitted to the 8x16 cell, the 500-unit advance makes it 16 px/em.
    let mut zoom = Zoom::new(outline_face(), cell);
    let fitted = zoom.face().cell();
    assert_eq!(zoom.face().size(), 16.0);
    assert!(!zoom.zoom(ZoomTo::Start), "already at the start");
    assert!(zoom.zoom(ZoomTo::In));
    assert_eq!(zoom.face().size(), 16.0 + ZOOM_STEP);
    // At 16.67 the face's own metrics: advance 8.3, ascender 13.3,
    // descender 3.3 and a gap a hair under 1.5.
    assert_eq!(cell_size(face(), Some(zoom.face())), (8, 17));
    assert_eq!(zoom.face().style(true, true), Style::BoldItalic);
    assert!(zoom.zoom(ZoomTo::Out));
    assert!(zoom.zoom(ZoomTo::Out));
    assert_eq!(zoom.face().size(), 16.0 - ZOOM_STEP);
    // Back at the start the face is fitted again, not sized near it.
    assert!(zoom.zoom(ZoomTo::Start));
    assert_eq!(zoom.face().cell(), fitted);
    assert_eq!(zoom.face().style(false, true), Style::Italic);
    // Fitted to an 8x14 cell the face is 14 px/em; its own cell half a
    // point smaller is 7x15, taller, so zooming out goes on to 6x14, and
    // back in passes the fitted 8x14 (shorter than 7x15) for 7x16.
    let mut short = Zoom::new(
        Face::fit(outline_style(0, 0, 500, 500), None, 8, 14).unwrap(),
        Sizing::Cell {
            width: 8,
            height: 14,
        },
    );
    let cells = |zoom: &Zoom| cell_size(face(), Some(zoom.face()));
    assert!(short.zoom(ZoomTo::Out));
    assert_eq!(
        (cells(&short), short.face().size()),
        ((6, 14), 14.0 - 2.0 * ZOOM_STEP)
    );
    assert!(short.zoom(ZoomTo::In));
    assert_eq!(cells(&short), (7, 15));
    assert!(short.zoom(ZoomTo::In));
    assert_eq!(
        (cells(&short), short.face().size()),
        ((7, 16), 14.0 + ZOOM_STEP)
    );
    // Out again passes the fitted start, wider than 7x16, for 7x15; the
    // reset chord is what returns to it.
    assert!(short.zoom(ZoomTo::Out));
    assert_eq!(cells(&short), (7, 15));
    assert!(short.zoom(ZoomTo::Start));
    assert_eq!(cells(&short), (8, 14));
    // Past the face's bounds a step leaves it as it was.
    let mut largest = Zoom::new(
        Face::sized(outline_style(0, 0, 500, 500), None, 256.0).unwrap(),
        Sizing::PixelsPerEm(256.0),
    );
    assert!(!largest.zoom(ZoomTo::In));
    assert_eq!(largest.face().size(), 256.0);
    assert!(largest.zoom(ZoomTo::Out));
    let mut smallest = Zoom::new(
        Face::sized(outline_style(0, 0, 500, 500), None, 6.0).unwrap(),
        Sizing::PixelsPerEm(6.0),
    );
    assert!(!smallest.zoom(ZoomTo::Out));
    assert_eq!(smallest.face().size(), 6.0);
}

#[test]
fn a_cells_rules_and_cursor_take_the_faces_cell() {
    // Underline two rows above the 22-row cell's bottom and strike at its
    // middle, across all 10 columns, under a blank the face draws.
    let mut outline = sized_outline(20.0);
    let ruled = terminal(1, 1, b"\x1b[?25l\x1b[4;9m ");
    let (pixels, width) = draw_sized(&Snapshot::new(&ruled, false, false), &mut outline);
    let mut ink = set_pixels(&pixels, width, palette().foreground());
    ink.sort_by_key(|&(x, y)| (y, x));
    let mut rules = square(0..10, 11..12);
    rules.extend(square(0..10, 20..21));
    rules.sort_by_key(|&(x, y)| (y, x));
    assert_eq!(ink, rules);
    // An unfocused cursor rings the whole 10x22 cell.
    let blank = terminal(1, 2, b" ");
    let snapshot = Snapshot::new(&blank, false, false).with_cursor(Cursor {
        row: 0,
        column: 1,
        visible: true,
    });
    let (pixels, width) = draw_sized(&snapshot, &mut outline);
    let ring = set_pixels(&pixels, width, palette().foreground());
    assert_eq!(ring.len(), 2 * 10 + 2 * 20);
    assert!(ring
        .iter()
        .all(|&(x, y)| (10..20).contains(&x) && (x == 10 || x == 19 || y == 0 || y == 21)));
}

// ------------------------------------------------- the painter's reference

// The painter as it was before it wrote a cell a row at a time: every
// pixel through `put_pixel`, its coverage looked up on its own, the whole
// surface cleared first. Kept as the oracle the faster painter must match
// byte for byte (`the_painter_matches_its_per_pixel_reference`).

fn reference_render_with(
    snapshot: &Snapshot,
    palette: &Palette,
    font: &Font,
    mut outline: Option<&mut Face>,
    pixels: &mut [u8],
    width: usize,
    height: usize,
) -> Result<(), String> {
    let expected = width
        .checked_mul(height)
        .and_then(|count| count.checked_mul(BYTES_PER_PIXEL))
        .ok_or_else(|| format!("surface {width}x{height} overflows a byte count"))?;
    if pixels.len() != expected {
        return Err(format!(
            "surface {width}x{height} needs {expected} bytes, not {}",
            pixels.len()
        ));
    }
    let (cell_width, cell_height) = cell_size(font, outline.as_deref());
    if cell_width == 0 || cell_height == 0 {
        return Err("font cells have no area".into());
    }

    reference_fill(pixels, palette.background());

    // Only the cells that can reach the surface are visited; `div_ceil`
    // keeps a partially visible last row or column.
    let rows = snapshot.rows().min(height.div_ceil(cell_height));
    let columns = snapshot.columns().min(width.div_ceil(cell_width));
    for row in 0..rows {
        let Some(origin_y) = row.checked_mul(cell_height) else {
            break;
        };
        for column in 0..columns {
            let Some(origin_x) = column.checked_mul(cell_width) else {
                break;
            };
            let cell = snapshot.cell(row, column);
            reference_paint_cell(
                pixels,
                width,
                height,
                font,
                outline.as_deref_mut(),
                palette,
                &cell,
                (origin_x, origin_y),
            );
            if snapshot.linked(row, column) {
                let ground = Ink::new(&cell.attributes, palette).background;
                paint_link_rule(
                    pixels,
                    (width, height),
                    ground,
                    (origin_x, origin_y),
                    (cell_width, cell_height),
                );
            }
        }
    }

    if let Some((row, column)) = snapshot.cursor() {
        reference_paint_cursor(
            pixels,
            width,
            height,
            font,
            outline,
            palette,
            snapshot,
            (row, column),
        );
    }

    if snapshot.bell() {
        invert_ring(pixels, width, height);
    }
    Ok(())
}

fn reference_fill(pixels: &mut [u8], color: [u8; 3]) {
    let [red, green, blue] = color;
    let packed = [blue, green, red, 0];
    for pixel in pixels.as_chunks_mut::<BYTES_PER_PIXEL>().0 {
        *pixel = packed;
    }
}

#[allow(clippy::too_many_arguments)]
fn reference_paint_cell(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    font: &Font,
    outline: Option<&mut Face>,
    palette: &Palette,
    cell: &Cell,
    (origin_x, origin_y): (usize, usize),
) {
    let attributes = &cell.attributes;
    let ink = Ink::new(attributes, palette);
    let (cell_width, cell_height) = cell_size(font, outline.as_deref());
    if let Some(face) = outline {
        let slot = face.glyph(face.style(attributes.bold, attributes.italic), cell.scalar);
        if slot != Slot::Missing {
            let (x, y) = (origin_x, origin_y);
            let coverage = |column: usize, row: usize| match slot {
                Slot::Placed(entry) => reference_covered(face, entry, column, row),
                _ => 0,
            };
            for row in 0..cell_height {
                let Some(y) = y.checked_add(row).filter(|&y| y < height) else {
                    return;
                };
                for column in 0..cell_width {
                    let Some(x) = x.checked_add(column).filter(|&x| x < width) else {
                        break;
                    };
                    let color = match rule(attributes, (cell_width, cell_height), x, column, row) {
                        Some(Rule::Strike) => ink.foreground,
                        Some(Rule::Underline) => ink.underline,
                        None => mix(ink.background, ink.foreground, coverage(column, row)),
                    };
                    put_pixel(pixels, width, height, x, y, color);
                }
            }
            return;
        }
    }
    let glyph = font.index(cell.scalar);
    // Centred: a larger cell frames the glyph and a smaller one clips it
    // about its middle, an odd difference trimming the right column or the
    // bottom row once more, and the bitmap face's own cell holds it
    // exactly.
    let inset = |cell: usize, glyph: usize| {
        let signed = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
        (signed(cell).saturating_sub(signed(glyph))) / 2
    };
    let (inset_x, inset_y) = (
        inset(cell_width, font.width()),
        inset(cell_height, font.height()),
    );
    let within = |at: usize, inset: i64, glyph: usize| {
        i64::try_from(at)
            .ok()
            .and_then(|at| usize::try_from(at.saturating_sub(inset)).ok())
            .filter(|&at| at < glyph)
    };
    for row in 0..cell_height {
        let Some(y) = origin_y.checked_add(row) else {
            return;
        };
        if y >= height {
            return;
        }
        let glyph_row = within(row, inset_y, font.height());
        let lean = match glyph_row {
            Some(glyph_row) if attributes.italic => shear(glyph_row, font.height()),
            _ => 0,
        };
        for column in 0..cell_width {
            let Some(x) = origin_x.checked_add(column) else {
                break;
            };
            if x >= width {
                break;
            }
            let inked = match (within(column, inset_x, font.width()), glyph_row) {
                (Some(glyph_column), Some(glyph_row)) => {
                    reference_lit(font, glyph, glyph_column, glyph_row, attributes.bold, lean)
                }
                _ => false,
            };
            let color = match rule(attributes, (cell_width, cell_height), x, column, row) {
                Some(Rule::Strike) => ink.foreground,
                Some(Rule::Underline) => ink.underline,
                None if inked => ink.foreground,
                None => ink.background,
            };
            put_pixel(pixels, width, height, x, y, color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reference_paint_cursor(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    font: &Font,
    outline: Option<&mut Face>,
    palette: &Palette,
    snapshot: &Snapshot,
    (row, column): (usize, usize),
) {
    let (cell_width, cell_height) = cell_size(font, outline.as_deref());
    let (Some(origin_x), Some(origin_y)) =
        (column.checked_mul(cell_width), row.checked_mul(cell_height))
    else {
        return;
    };
    let cell = snapshot.cell(row, column);
    if snapshot.focused() {
        // A focused cursor is the cell drawn with its ink exchanged, which
        // is inverse's presentation — so a cursor over an already-inverse
        // cell reads as the surrounding text, as on a real terminal.
        let mut attributes = cell.attributes;
        attributes.inverse = !attributes.inverse;
        let flipped = Cell {
            scalar: cell.scalar,
            attributes,
        };
        reference_paint_cell(
            pixels,
            width,
            height,
            font,
            outline,
            palette,
            &flipped,
            (origin_x, origin_y),
        );
        return;
    }
    // Unfocused it is a hollow box: present, but not claiming the keyboard.
    let ink = Ink::new(&cell.attributes, palette);
    for glyph_row in 0..cell_height {
        for glyph_column in 0..cell_width {
            let edge = glyph_row == 0
                || glyph_column == 0
                || glyph_row.saturating_add(1) == cell_height
                || glyph_column.saturating_add(1) == cell_width;
            if !edge {
                continue;
            }
            let (Some(x), Some(y)) = (
                origin_x.checked_add(glyph_column),
                origin_y.checked_add(glyph_row),
            ) else {
                continue;
            };
            put_pixel(pixels, width, height, x, y, ink.foreground);
        }
    }
}

/// The coverage `entry` puts at (`column`, `row`) of the cell: the glyph's
/// pixels from the atlas page, placed from the face's pen and baseline and
/// clipped to the cell, so a lean or an overhang never reaches the next.
fn reference_covered(face: &Face, entry: Entry, column: usize, row: usize) -> u8 {
    let cell = face.cell();
    let signed = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
    let x = signed(column)
        .saturating_sub(signed(cell.pen))
        .saturating_sub(i64::from(entry.left));
    let y = signed(row)
        .saturating_sub(signed(cell.baseline))
        .saturating_add(i64::from(entry.top));
    let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
        return 0;
    };
    if x >= entry.width || y >= entry.height {
        return 0;
    }
    entry
        .y
        .checked_add(y)
        .and_then(|page_row| page_row.checked_mul(PAGE_WIDTH))
        .and_then(|start| start.checked_add(entry.x))
        .and_then(|start| start.checked_add(x))
        .and_then(|at| face.atlas().page().get(at).copied())
        .unwrap_or(0)
}

/// What the differential corpus writes: text the outline faces have ('0',
/// ' '), text only the bitmap face has, wide and block scalars, and every
/// rendition the painter decides on per cell or per pixel.
const PIECES: [&[u8]; 28] = [
    b"0",
    b"0",
    b" ",
    b"A",
    b"g",
    "\u{e9}".as_bytes(),
    "\u{2588}".as_bytes(),
    "\u{2502}".as_bytes(),
    b"\r\n",
    b"\x1b[0m",
    b"\x1b[1m",
    b"\x1b[2m",
    b"\x1b[3m",
    b"\x1b[7m",
    b"\x1b[9m",
    b"\x1b[4m",
    b"\x1b[4:2m",
    b"\x1b[4:3m",
    b"\x1b[4:4m",
    b"\x1b[4:5m",
    b"\x1b[24m",
    b"\x1b[31m",
    b"\x1b[38;5;200m",
    b"\x1b[48;2;10;200;30m",
    b"\x1b[58;5;46m",
    b"\x1b[39;49m",
    b"\x1b[5;3H",
    b"\x1b[K",
];

/// The faces the corpus draws through: the bitmap face alone; the
/// rendition face fitted to the bitmap cell; a face whose square sits off
/// the pixel grid, so its edges are partial coverage; one whose square
/// overhangs the cell on every side; one overhanging only the cell's
/// left, its partial right edge inside it, so where an overhang starts
/// reading the entry shows; and one on a cell of its own larger than the
/// bitmap one, so a scalar it lacks is the bitmap glyph centred.
fn corpus_faces() -> Vec<Option<Face>> {
    let (width, height) = (face().width(), face().height());
    vec![
        None,
        Some(outline_face()),
        Some(Face::fit(outline_style(30, -70, 470, 830), None, width, height).unwrap()),
        Some(Face::fit(outline_style(-125, -300, 625, 1100), None, width, height).unwrap()),
        Some(Face::fit(outline_style(-90, -50, 330, 640), None, width, height).unwrap()),
        Some(Face::sized(outline_style(40, -90, 430, 700), None, 23.0).unwrap()),
    ]
}

#[test]
fn glyph_grid_matches_reference_including_cursor_and_margins() {
    let model = terminal(
        3,
        13,
        b"00 X\x1b[1;3m00\x1b[0;7m0 \x1b[0m\r\n\x1b[4;9m00\x1b[0m0",
    );
    let mut scratch = td_alloc::filled_vec(
        &td_alloc::Alloc::UNLIMITED,
        256 * 1024 + 1024 + 4 * 39 + 1,
        0xa5,
    )
    .unwrap();
    for mut outline in corpus_faces() {
        let (w, h) = cell_size(face(), outline.as_ref());
        let (width, height) = (13 * w + 1, 3 * h + 2);
        for focused in [false, true] {
            for column in [0, 4, 6, 7, 11] {
                let snapshot = Snapshot::new(&model, focused, false).with_cursor(Cursor {
                    row: 0,
                    column,
                    visible: true,
                });
                let mut expected =
                    td_alloc::filled_vec(&td_alloc::Alloc::UNLIMITED, width * height * 4, 0)
                        .unwrap();
                reference_render_with(
                    &snapshot,
                    palette(),
                    face(),
                    outline.as_mut(),
                    &mut expected,
                    width,
                    height,
                )
                .unwrap();
                let grid = glyph_grid(
                    &snapshot,
                    palette(),
                    face(),
                    outline.as_mut(),
                    &mut scratch,
                    (width, height),
                )
                .unwrap();
                assert_eq!(grid.cell, (w as u8, h as u8));
                let (atlas, rest) = grid.bytes.split_at(256 * 1024);
                let (colors, indices) = rest.split_at(1024);
                assert_eq!(indices.len(), 39 * 4);
                for (i, pixel) in expected.chunks_exact(4).enumerate() {
                    let (x, y) = (i % width, i / width);
                    let alpha = if x / w < 13 && y / h < 3 {
                        let id = indices[4 * (y / h * 13 + x / w)];
                        atlas[usize::from(id) * 1024 + (y % h) * 32 + x % w]
                    } else {
                        0
                    };
                    let offset = usize::from(alpha) * 4;
                    assert_eq!(pixel, &colors[offset..offset + 4], "({x},{y})");
                }
                assert_eq!(scratch.last(), Some(&0xa5));
            }
        }
    }
}

#[test]
fn grid_damage_tracks_mask_replacement_indices_and_margins() {
    let size = (25, 65);
    let indices = MASK_BYTES + TABLE_BYTES;
    let storage = td_alloc::Alloc::UNLIMITED;
    let mut old = td_alloc::filled_vec(&storage, indices + 3 * 4 * 4, 0u8).unwrap();
    old[indices + 4 * 3] = 42;
    old[indices + 4 * 11] = 42;
    let mut new = td_alloc::copy_vec(&storage, &old).unwrap();
    let previous = GlyphGrid {
        cell: (8, 16),
        bytes: &old,
    };
    let damage = |bytes: &[u8]| {
        GlyphGrid {
            cell: (8, 16),
            bytes,
        }
        .damage_since(&previous, size)
    };
    assert_eq!(damage(&new), Some(0..1));
    new[indices + 4 * 11] = 43;
    assert_eq!(damage(&new), Some(0..1)); // same mask in another slot
    new[indices + 4 * 11] = 42;
    new[MASK_SLOT] = 1;
    assert_eq!(damage(&new), Some(0..1)); // unused glyph
    new[42 * MASK_SLOT] = 1;
    assert_eq!(damage(&new), Some(16..64));
    new[42 * MASK_SLOT] = 0;
    new[indices + 4 * 7] = 1;
    assert_eq!(damage(&new), Some(32..48));
    new[MASK_BYTES] = 1;
    assert_eq!(damage(&new), None);
    assert_eq!(damage(&old[..indices]), None);
    let other = GlyphGrid {
        cell: (8, 15),
        bytes: &old,
    };
    assert_eq!(other.damage_since(&previous, size), None);
}

#[test]
fn glyph_grid_refuses_inexact_frames_and_short_storage() {
    let mut scratch =
        td_alloc::filled_vec(&td_alloc::Alloc::UNLIMITED, 256 * 1024 + 1024 + 8, 0).unwrap();
    let model = terminal(1, 2, b"AB");
    let snapshot = Snapshot::new(&model, true, false);
    let extent = surface(1, 2);
    let encode = |view: &Snapshot, buf: &mut [u8], size| {
        glyph_grid(view, palette(), face(), None, buf, size).is_some()
    };
    assert!(encode(&snapshot, &mut scratch, extent));
    assert!(!encode(&snapshot, &mut scratch, (extent.0 - 1, extent.1)));
    assert!(!encode(&snapshot, &mut scratch, (extent.0, extent.1 * 2)));
    assert!(!encode(
        &Snapshot::new(&model, true, true),
        &mut scratch,
        extent
    ));
    for code in [
        "\x1b[31m0",
        "\x1b[41m0",
        "\x1b[58;5;1m0",
        "\x1b[2m0",
        "\x1b[4:3m0",
        "\x1b[4:4m0",
    ] {
        let model = terminal(1, 2, code.as_bytes());
        assert!(
            !encode(&Snapshot::new(&model, true, false), &mut scratch, extent),
            "{code}"
        );
    }
    scratch.pop();
    assert!(!encode(&snapshot, &mut scratch, extent));
}

#[test]
fn glyph_grid_distinguishes_slot_collisions_and_refuses_a_257th_key() {
    let mut scratch =
        td_alloc::filled_vec(&td_alloc::Alloc::UNLIMITED, 256 * 1024 + 1024 + 4 * 257, 0).unwrap();
    for count in [256, 257] {
        let mut model = terminal(1, count, b"");
        for ch in ('\u{400}'..='\u{500}').take(count) {
            model.feed(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
        let view = Snapshot::new(&model, true, false);
        let grid = glyph_grid(
            &view,
            palette(),
            face(),
            None,
            &mut scratch,
            surface(1, count),
        );
        if count == 257 {
            assert!(grid.is_none());
        } else {
            let indices = &grid.unwrap().bytes[256 * 1024 + 1024..];
            let mut ids = [false; 256];
            for index in indices.chunks_exact(4) {
                ids[usize::from(index[0])] = true;
            }
            assert!(ids.into_iter().all(|seen| seen));
        }
    }
}

#[test]
fn the_painter_matches_its_per_pixel_reference() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for outline in corpus_faces() {
        let (cell_width, cell_height) = cell_size(face(), outline.as_ref());
        for case in 0..40 {
            let (rows, columns) = (1 + next() as usize % 6, 1 + next() as usize % 9);
            let mut input = Vec::new();
            for _ in 0..next() % 120 {
                input.extend_from_slice(PIECES[next() as usize % PIECES.len()]);
            }
            let terminal = terminal(rows, columns, &input);
            // The grid exactly, cut short in either axis mid-cell, and
            // with a margin right of and below it.
            let (grid_width, grid_height) = (columns * cell_width, rows * cell_height);
            let (width, height) = match case % 4 {
                0 => (grid_width, grid_height),
                1 => (
                    grid_width.saturating_sub(1 + next() as usize % cell_width),
                    grid_height,
                ),
                2 => (grid_width, 1 + next() as usize % grid_height),
                _ => (
                    grid_width + next() as usize % 13,
                    grid_height + next() as usize % 11,
                ),
            };
            let width = width.max(1);
            let selection = (case % 3 == 0).then(|| Selection {
                anchor: (0, next() as usize % columns),
                extent: (next() as usize % rows, next() as usize % columns),
            });
            let link = (case % 5 == 0).then(|| {
                Hover::Span(LinkSpan {
                    row: next() as usize % rows,
                    start: 0,
                    end: 1 + next() as usize % columns,
                })
            });
            let snapshot = Snapshot::new(&terminal, case % 2 == 0, case % 7 == 0)
                .with_selection(selection)
                .with_link(link);
            let mut expected = vec![0x5a; width * height * BYTES_PER_PIXEL];
            let mut actual = vec![0xa5; width * height * BYTES_PER_PIXEL];
            // Each painter starts from the face as it was, so each covers
            // the frame's glyphs into its atlas itself.
            reference_render_with(
                &snapshot,
                palette(),
                face(),
                outline.clone().as_mut(),
                &mut expected,
                width,
                height,
            )
            .unwrap();
            render_with(
                &snapshot,
                palette(),
                face(),
                outline.clone().as_mut(),
                &mut actual,
                width,
                height,
            )
            .unwrap();
            assert!(
                expected == actual,
                "case {case}: {columns}x{rows} grid, {width}x{height} surface, cell \
                 {cell_width}x{cell_height}, input {:?}",
                String::from_utf8_lossy(&input)
            );
        }
    }
}

fn reference_lit(
    font: &Font,
    glyph: usize,
    glyph_column: usize,
    glyph_row: usize,
    bold: bool,
    lean: usize,
) -> bool {
    let Some(source) = glyph_column.checked_sub(lean) else {
        return false;
    };
    if font.pixel(glyph, source, glyph_row) {
        return true;
    }
    bold && source
        .checked_sub(1)
        .is_some_and(|left| font.pixel(glyph, left, glyph_row))
}

#[test]
fn repaint_admits_cells_and_bands_before_writing_pixels() {
    use td_alloc::Alloc;
    let a = terminal(5, 4, b"\x1b[?25l");
    let b = terminal(5, 4, b"\x1b[?25la\r\n\r\nb\r\n\r\nc");
    let first = Snapshot::new(&a, true, false);
    let next = Snapshot::new(&b, true, false);
    let (w, h) = surface(5, 4);
    let mut drawn = Drawn::new();
    let mut frames = td_alloc::filled_vec(&Alloc::new(1), w * h * BYTES_PER_PIXEL, 0).unwrap();
    let pixels = frames.as_mut_slice();
    macro_rules! repaint {
        ($n:expr, $snapshot:expr) => {
            render_changed_in(
                &Alloc::new($n),
                $snapshot,
                palette(),
                face(),
                None,
                pixels,
                (w, h),
                true,
                &mut drawn,
            )
        };
    }
    assert_eq!(repaint!(0, &first), Err(String::new()));
    assert!(pixels.iter().all(|p| *p == 0));
    assert_eq!(repaint!(1, &first), Ok(None));
    assert!(repaint!(0, &first).unwrap().unwrap().is_empty());
    assert_eq!(repaint!(0, &next), Err(String::new()));
    assert!(pixels == draw(&first, w, h));
    assert_eq!(repaint!(0, &next), Ok(None));
    assert!(pixels == draw(&next, w, h));
    assert_eq!(repaint!(1, &first).unwrap().unwrap().len(), 3);
    assert!(pixels == draw(&first, w, h));
}

/// Drawn over the frame it last drew, `render_changed` leaves exactly the
/// frame `render_with` paints whole, and every pixel row that differs from
/// the last frame lies in the bands it answers: across text, wide
/// characters, OSC 8 links and either hover, a hidden or overridden
/// cursor, status lines, the alternate screen, scrollback, selections,
/// focus, the bell, frames the surface does not hold and resizes cut short
/// of or past the grid.
#[test]
fn a_frame_drawn_over_the_last_is_the_whole_frame() {
    let mut seed = 0x1234_5678_9abc_def1_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let extra: [&[u8]; 16] = [
        b"\x1b[?25l",
        b"\x1b[?25h",
        b"\x1b[?5h",
        b"\x1b[?5l",
        b"\x1b[?1049h",
        b"\x1b[?1049l",
        "\u{4e2d}".as_bytes(),
        "\u{1f600}".as_bytes(),
        b"\x1b]8;;http://a\x1b\\L\x1b]8;;\x1b\\",
        b"\x1b]8;;http://b\x1b\\MM\x1b]8;;\x1b\\",
        b"\x1b[1;1H",
        b"\x1b[3;6H",
        b"\x1b[5;7H",
        b"\x1b[2J",
        b"\x1b[L",
        b"\x1b[M",
    ];
    for outline in corpus_faces() {
        let (cell_width, cell_height) = cell_size(face(), outline.as_ref());
        let (rows, columns) = (5, 7);
        let mut terminal = Terminal::new(rows, columns).unwrap();
        let mut drawn = Drawn::new();
        let mut kept_outline = outline.clone();
        let mut whole_outline = outline.clone();
        let mut size = (columns * cell_width, rows * cell_height);
        let mut kept = vec![0x5a; size.0 * size.1 * BYTES_PER_PIXEL];
        let mut held = false;
        for step in 0..600 {
            for _ in 0..next() % 4 {
                if next() % 2 == 0 {
                    terminal.feed(PIECES[next() as usize % PIECES.len()]);
                } else {
                    terminal.feed(extra[next() as usize % extra.len()]);
                }
            }
            if next() % 6 == 0 {
                terminal.feed(b"\x1b[12;1H\r\n");
            }
            if next() % 40 == 0 {
                size = (
                    columns * cell_width + next() as usize % 25 - 12,
                    rows * cell_height + next() as usize % 25 - 12,
                );
                kept = vec![0x5a; size.0 * size.1 * BYTES_PER_PIXEL];
                held = false;
            }
            let (width, height) = size;
            let viewport = if next() % 3 == 0 {
                next() as usize % 4
            } else {
                0
            };
            let selection = (next() % 4 == 0).then(|| Selection {
                anchor: (next() as usize % rows, next() as usize % columns),
                extent: (next() as usize % rows, next() as usize % columns),
            });
            let ids: Vec<u32> = (0..rows)
                .flat_map(|r| (0..columns).map(move |c| (r, c)))
                .filter_map(|(r, c)| terminal.cell(r, c).map(|cell| cell.attributes.link))
                .filter(|id| *id != 0)
                .collect();
            let link = match next() % 4 {
                0 => Some(Hover::Span(LinkSpan {
                    row: next() as usize % rows,
                    start: next() as usize % columns,
                    end: 1 + next() as usize % columns,
                })),
                1 if !ids.is_empty() => Some(Hover::Link(ids[next() as usize % ids.len()])),
                _ => None,
            };
            let status_text = ["", "find: a", "xxxxxxxxxxxxxxxx"][next() as usize % 3];
            let status = (next() % 4 == 0).then_some(status_text);
            let edge = if next() % 2 == 0 {
                Edge::Top
            } else {
                Edge::Bottom
            };
            let mut snapshot = Snapshot::new(&terminal, next() % 3 != 0, next() % 29 == 0)
                .scrolled_back(viewport)
                .with_selection(selection)
                .with_link(link)
                .with_status(status, edge);
            if next() % 5 == 0 {
                snapshot = snapshot.with_cursor(Cursor {
                    row: next() as usize % (rows + 2),
                    column: next() as usize % (columns + 2),
                    visible: next() % 4 != 0,
                });
            }
            let use_held = held && next() % 50 != 0;
            let before = kept.clone();
            let bands = render_changed(
                &snapshot,
                palette(),
                face(),
                kept_outline.as_mut(),
                &mut kept,
                (width, height),
                use_held,
                &mut drawn,
            )
            .unwrap();
            let mut whole = vec![0xa5; width * height * BYTES_PER_PIXEL];
            render_with(
                &snapshot,
                palette(),
                face(),
                whole_outline.as_mut(),
                &mut whole,
                width,
                height,
            )
            .unwrap();
            assert!(kept == whole, "step {step}: {width}x{height}");
            if let Some(bands) = bands {
                let stride = width * BYTES_PER_PIXEL;
                for y in 0..height {
                    let row = y * stride..(y + 1) * stride;
                    if kept[row.clone()] != before[row] {
                        assert!(bands.iter().any(|b| b.contains(&y)), "step {step}: row {y}");
                    }
                }
                for b in &bands {
                    assert!(b.start < b.end && b.end <= height, "{bands:?}");
                }
            }
            held = true;
        }
    }
}

/// Another outline face, or the bitmap face alone, drawn over a frame with
/// the same `Drawn` is drawn whole, even where the cell and size match.
#[test]
fn a_frame_in_another_face_is_drawn_whole() {
    // A clone draws the same glyphs; new styles do not.
    let regular = outline_face();
    assert_eq!(regular.clone().id(), regular.id());
    let slanted = regular.clone().with_slant(None, None).unwrap();
    assert_ne!(slanted.id(), regular.id());
    let terminal = terminal(4, 6, b"ab\x1b[1mcd\x1b[m\r\nef\x1b[4mgh");
    let snapshot = Snapshot::new(&terminal, true, false);
    let faces = corpus_faces();
    for before in &faces {
        for after in &faces {
            let (cell_width, cell_height) = cell_size(face(), before.as_ref());
            let (width, height) = (6 * cell_width, 4 * cell_height);
            let mut drawn = Drawn::new();
            let mut pixels = vec![0; width * height * BYTES_PER_PIXEL];
            let mut outline = before.clone();
            render_changed(
                &snapshot,
                palette(),
                face(),
                outline.as_mut(),
                &mut pixels,
                (width, height),
                false,
                &mut drawn,
            )
            .unwrap();
            let mut outline = after.clone();
            let bands = render_changed(
                &snapshot,
                palette(),
                face(),
                outline.as_mut(),
                &mut pixels,
                (width, height),
                true,
                &mut drawn,
            )
            .unwrap();
            let mut whole = vec![0; width * height * BYTES_PER_PIXEL];
            let mut outline = after.clone();
            render_with(
                &snapshot,
                palette(),
                face(),
                outline.as_mut(),
                &mut whole,
                width,
                height,
            )
            .unwrap();
            assert!(pixels == whole);
            // The same face, or a clone of it, keeps drawing over the last.
            let same = before.as_ref().map(Face::id) == after.as_ref().map(Face::id);
            assert_eq!(bands.is_some(), same);
        }
    }
}

#[test]
fn shared_ramp_matches_the_scalar_blend_for_every_coverage() {
    for (paper, ink) in [
        (DEFAULT_BACKGROUND, DEFAULT_FOREGROUND),
        ([250; 3], [25, 39, 53]),
        ([255, 0, 1], [0, 255, 247]),
    ] {
        for x in [0, 255] {
            let table = raster::GlyphRamp::new(
                u32::from_le_bytes(packed(paper)),
                u32::from_le_bytes(packed(ink)),
                x,
            );
            for alpha in 0..=255 {
                let mut expected = packed(mix(paper, ink, alpha));
                expected[3] = x;
                assert_eq!(table.pixel(alpha), expected);
            }
        }
    }
}

#[test]
fn coverage_span_matches_per_column_clipping() {
    let line = [0, 11, 128, 255, 121, 1];
    let paper = [0; 4];
    for distance in [0, 1, 3, 6, 8, usize::MAX] {
        for offset in [Offset::Before(distance), Offset::Inside(distance)] {
            for n in 0..=8 {
                let mut cell = [[42; 4]; 8];
                offset.cover(&mut cell[..n], &line, paper, |a| [a; 4]);
                for (column, pixel) in cell.into_iter().enumerate() {
                    let source = match offset {
                        Offset::Before(x) => column.checked_add(x),
                        Offset::Inside(x) => column.checked_sub(x),
                    };
                    let value = source.and_then(|i| line.get(i)).copied().unwrap_or(0);
                    assert_eq!(pixel, if column < n { [value; 4] } else { [42; 4] });
                }
            }
        }
    }
}

#[test]
fn a_single_edit_paints_only_its_column() {
    let mut terminal = Terminal::new(1, 3).unwrap();
    terminal.feed(b"\x1b[?25labc");
    let (width, height) = cell_size(face(), None);
    let size = (3 * width, height);
    let mut drawn = Drawn::new();
    let mut pixels = [0; 3 * 8 * 16 * BYTES_PER_PIXEL];
    let mut paint = |terminal: &Terminal, pixels: &mut [u8], held| {
        render_changed(
            &Snapshot::new(terminal, true, false),
            palette(),
            face(),
            None,
            pixels,
            size,
            held,
            &mut drawn,
        )
        .unwrap()
    };
    paint(&terminal, &mut pixels, false);
    // Poison the retained image to observe writes even to identical cells.
    pixels.fill(0xa5);
    terminal.feed(b"\r\x1b[CX");
    let bands = paint(&terminal, &mut pixels, true).unwrap();
    assert_eq!(bands.len(), 1);
    assert_eq!(bands[0], 0..height);
    for row in pixels.chunks_exact(size.0 * BYTES_PER_PIXEL) {
        let span = width * BYTES_PER_PIXEL;
        assert!(row[..span].iter().all(|&byte| byte == 0xa5));
        assert!(row[span..2 * span].iter().any(|&byte| byte != 0xa5));
        assert!(row[2 * span..].iter().all(|&byte| byte == 0xa5));
    }
}
