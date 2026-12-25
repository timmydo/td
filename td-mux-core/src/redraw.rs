//! Render a fresh attachment or changed rows only. Never replay child bytes.
use crate::MAX_COLUMNS;
use core::fmt::{self, Write};
use td_widgets::vt::{Attributes, Cell, Color, MouseTracking, Terminal, Underline};

pub const ENTER: &str = "\x1b[?1049h\x1b[?7l";
pub const LEAVE: &str = "\x1b[0m\x1b[?1;9;1000;1002;1003;1006;2004l\x1b[?7;25h\x1b[?1049l";
pub const BLANK: Cell = Cell {
    scalar: ' ',
    attributes: Attributes {
        bold: false,
        faint: false,
        italic: false,
        strike: false,
        inverse: false,
        underline: Underline::None,
        foreground: Color::Default,
        background: Color::Default,
        underline_color: Color::Default,
        link: 0,
        prompt: false,
    },
};

fn color(out: &mut impl Write, channel: u8, value: Color) -> fmt::Result {
    match value {
        Color::Default => Ok(()),
        Color::Indexed(index) => write!(out, ";{channel};5;{index}"),
        Color::Rgb(r, g, b) => write!(out, ";{channel};2;{r};{g};{b}"),
    }
}

fn style(out: &mut impl Write, a: Attributes) -> fmt::Result {
    out.write_str("\x1b[0")?;
    for (on, code) in [
        (a.bold, ";1"),
        (a.faint, ";2"),
        (a.italic, ";3"),
        (a.inverse, ";7"),
        (a.strike, ";9"),
    ] {
        if on {
            out.write_str(code)?;
        }
    }
    out.write_str(match a.underline {
        Underline::None => "",
        Underline::Single => ";4",
        Underline::Double => ";4:2",
        Underline::Curly => ";4:3",
        Underline::Dotted => ";4:4",
        Underline::Dashed => ";4:5",
    })?;
    color(out, 38, a.foreground)?;
    color(out, 48, a.background)?;
    color(out, 58, a.underline_color)?;
    out.write_char('m')
}

fn modes(out: &mut impl Write, model: &Terminal, live: bool) -> fmt::Result {
    let mouse = model.mouse();
    out.write_str(
        match if live {
            mouse.tracking
        } else {
            MouseTracking::Off
        } {
            MouseTracking::Off => "\x1b[?9;1000;1002;1003l",
            MouseTracking::Press => "\x1b[?9h",
            MouseTracking::Click => "\x1b[?1000h",
            MouseTracking::Drag => "\x1b[?1002h",
            MouseTracking::Motion => "\x1b[?1003h",
        },
    )?;
    for (mode, enabled) in [
        (1006, mouse.sgr),
        (1, model.mode("application-cursor") == Some(true)),
        (2004, model.mode("bracketed-paste") == Some(true)),
    ] {
        write!(
            out,
            "\x1b[?{mode}{}",
            if live && enabled { 'h' } else { 'l' }
        )?;
    }
    if !live {
        return Ok(());
    }
    let (row, col, _) = model.cursor();
    write!(out, "\x1b[{};{}H", row + 1, col + 1)?;
    if model.mode("cursor-visible") == Some(true) {
        out.write_str("\x1b[?25h")?;
    }
    Ok(())
}

/// Whether the row goes on at the next one.
fn goes_on(model: &Terminal, row: usize, back: usize) -> bool {
    match row.checked_sub(back) {
        None => model.history_wrapped(model.history_lines().saturating_sub(back) + row),
        Some(row) if back == 0 => model.wrapped(row),
        Some(row) => model.primary_wrapped(row),
    }
}

fn scalar(cell: Cell) -> char {
    if cell.scalar.is_control() {
        '\u{fffd}'
    } else {
        cell.scalar
    }
}

/// Whether every viewer gives the character one cell: Latin, Greek and
/// Cyrillic without the soft hyphen, general punctuation and box drawing.
fn narrow(c: char) -> bool {
    matches!(
        u32::from(c),
        0x20..0xad | 0xae..0x300 | 0x370..0x483 | 0x2010..0x2028 | 0x2500..0x25a0
    )
}

/// Have the viewer's terminal wrap from the last cell of one row to the first
/// of the next, so that it takes the two for one line and copies them as one.
/// Both are drawn already, and are left alone when the viewer might not give
/// each its one cell.
fn join(out: &mut impl Write, row: usize, column: usize, last: Cell, first: Cell) -> fmt::Result {
    if ![last, first].into_iter().map(scalar).all(narrow) {
        return Ok(());
    }
    write!(out, "\x1b[{row};{column}H\x1b[?7h")?;
    for cell in [last, first] {
        style(out, cell.attributes)?;
        out.write_char(scalar(cell))?;
    }
    out.write_str("\x1b[0m\x1b[?7l")
}

/// A failed write invalidates the shadow. The caller discards that attachment.
pub fn draw(
    out: &mut impl Write,
    model: &Terminal,
    shadow: &mut [Cell],
    full: bool,
    back: usize,
) -> fmt::Result {
    let rows = model.rows();
    let cols = model.columns();
    let history = model.history_lines();
    let back = back.min(history);
    // A viewer wider than the grid does not wrap at its edge.
    let joins = (2..usize::from(MAX_COLUMNS)).contains(&cols);
    out.write_str("\x1b[?25l\x1b[0m")?;
    if full {
        out.write_str("\x1b[2J")?;
    }
    // The last cell of the row above, when it goes on at this one.
    let mut above: Option<Cell> = None;
    let mut above_drawn = false;
    for row in 0..rows {
        let start = row * cols;
        let previous = shadow.get_mut(start..start + cols).ok_or(fmt::Error)?;
        let mut changed = false;
        for (col, old) in previous.iter_mut().enumerate() {
            let mut cell = if row < back {
                model.history_cell(history - back + row, col)
            } else if back == 0 {
                model.cell(row, col)
            } else {
                model.primary_cell(row - back, col)
            }
            .unwrap_or(BLANK);
            cell.attributes.link = 0;
            // No viewer is told of a prompt, so that the last cell's bit is free
            // to say in the shadow that the row goes on.
            cell.attributes.prompt = col + 1 == cols && joins && goes_on(model, row, back);
            changed |= *old != cell;
            *old = cell;
        }
        let drawn = changed || full;
        let width = previous
            .iter()
            .rposition(|cell| *cell != BLANK)
            .map_or(0, |last| last + 1);
        // A full redraw has cleared the screen.
        if changed && !full || width > 0 && drawn {
            write!(out, "\x1b[{};1H", row + 1)?;
            if !full {
                out.write_str("\x1b[K")?;
            }
            let mut attr = BLANK.attributes;
            for cell in previous.iter().take(width) {
                if cell.attributes != attr {
                    style(out, cell.attributes)?;
                    attr = cell.attributes;
                }
                out.write_char(scalar(*cell))?;
            }
            if attr != BLANK.attributes {
                out.write_str("\x1b[0m")?;
            }
        }
        if let (Some(last), Some(first)) = (above, previous.first()) {
            if drawn || above_drawn {
                join(out, row, cols, last, *first)?;
            }
        }
        above = previous
            .last()
            .copied()
            .filter(|cell| cell.attributes.prompt);
        above_drawn = drawn;
    }
    modes(out, model, back == 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    #[test]
    fn restores_latest_grid_cursor_modes_and_styles_without_osc() {
        let mut terminal = Terminal::new(3, 12).unwrap();
        terminal.feed(b"\x1b]52;c;YQ==\x07\x1b]2;hidden\x07\x1b[?1049h\x1b[?1;1002;1006;2004h\x1b[2;3H\x1b[38;2;3;5;7;48;5;19;4:2;1mAB");
        let mut output = String::new();
        let mut previous = [BLANK; 36];
        draw(&mut output, &terminal, &mut previous, true, 0).unwrap();
        assert!(!output.contains("\x1b]"));
        let mut outer = Terminal::new(3, 12).unwrap();
        outer.feed(ENTER.as_bytes());
        outer.feed(output.as_bytes());
        assert_eq!(outer.cursor(), terminal.cursor());
        assert_eq!(outer.cell(1, 2), terminal.cell(1, 2));
        assert_eq!(outer.mouse(), terminal.mouse());
        assert!(outer.mouse().sgr);
        assert_eq!(outer.mode("bracketed-paste"), Some(true));
        output.clear();
        draw(&mut output, &terminal, &mut previous, false, 0).unwrap();
        assert!(!output.contains("AB"));
        terminal.feed(b"\x1b[2K");
        output.clear();
        draw(&mut output, &terminal, &mut previous, false, 0).unwrap();
        outer.feed(output.as_bytes());
        assert_eq!(outer.cell(1, 2), terminal.cell(1, 2));
        outer.feed(LEAVE.as_bytes());
        assert_eq!(outer.mode("alternate-screen"), Some(false));
        assert_eq!(outer.mode("bracketed-paste"), Some(false));
        assert_eq!(outer.mode("autowrap"), Some(true));
        assert_eq!(outer.mouse().tracking, MouseTracking::Off);
    }

    /// The rows of a wrapped line are one line to the viewer's terminal too,
    /// however they came to be, and no others are.
    #[test]
    fn a_wrapped_line_is_one_in_the_viewer() {
        let mut model = Terminal::new(4, 6).unwrap();
        let mut outer = Terminal::new(4, 6).unwrap();
        outer.feed(ENTER.as_bytes());
        let mut shadow = [BLANK; 24];
        let mut full = true;
        let steps: &[(&[u8], usize)] = &[
            (b"$ echo", 0),
            (b" one two", 0),
            (b"\x1b[H\x1b[31mX", 0),
            (b"\x1b[2;1HY", 0),
            // The first row ends, with the same text in both.
            (b"\x1b[1;6H\x1b[Ko", 0),
            (b"\x1b[H\x1b[Jabcdef  \x1b[42mgh", 0),
            (b"\x1b[0m\r\nlast\r\nabcdefghijklm", 0),
            (b"", 1),
            (b"", 3),
            (b"", 0),
            (b"\x1b[?1049h\x1b[Hfull screen", 0),
        ];
        for (bytes, back) in steps {
            model.feed(bytes);
            let mut output = String::new();
            draw(&mut output, &model, &mut shadow, full, *back).unwrap();
            full = false;
            outer.feed(output.as_bytes());
            let mut any = false;
            for row in 0..4 {
                let wraps = goes_on(&model, row, *back) && row < 3;
                assert_eq!(outer.wrapped(row), wraps, "{bytes:?} {back} {row}");
                any |= wraps;
                for col in 0..6 {
                    let mut cell = shadow[row * 6 + col];
                    cell.attributes.prompt = false;
                    assert_eq!(outer.cell(row, col), Some(cell), "{bytes:?} {row} {col}");
                }
            }
            assert!(any || bytes.starts_with(b"$") || bytes.ends_with(b"Ko"));
            assert_eq!(outer.mode("autowrap"), Some(false));
            if *back == 0 {
                assert_eq!(outer.cursor().0, model.cursor().0);
            }
        }
        // Drawn afresh for a second viewer, the same.
        let mut again = Terminal::new(4, 6).unwrap();
        again.feed(ENTER.as_bytes());
        let mut output = String::new();
        draw(&mut output, &model, &mut [BLANK; 24], true, 0).unwrap();
        again.feed(output.as_bytes());
        for row in 0..4 {
            assert_eq!(again.wrapped(row), outer.wrapped(row));
            assert_eq!(again.row_text(row), outer.row_text(row));
        }
    }

    /// The model has them in one cell each, and a viewer may not.
    #[test]
    fn a_character_a_viewer_may_draw_wide_or_as_a_mark_is_not_joined() {
        for (text, joined) in [
            ("abcdefgh", true),
            ("abcde\u{e9}\u{44f}h", true),
            ("abcde\u{6f22}gh", false),
            ("abcdef\u{6f22}h", false),
            ("abcde\u{301}gh", false),
            ("abcdef\u{301}h", false),
            // A soft hyphen is drawn by some and not by others.
            ("abcde\u{ad}gh", false),
        ] {
            let mut model = Terminal::new(2, 6).unwrap();
            model.feed(text.as_bytes());
            assert!(model.wrapped(0));
            let mut output = String::new();
            draw(&mut output, &model, &mut [BLANK; 12], true, 0).unwrap();
            assert_eq!(output.contains("\x1b[?7h"), joined, "{text}");
        }
    }

    /// A long command as td-sh edits it, in a terminal here and seen in the
    /// viewer's: whole after each key, and one line to copy.
    #[test]
    fn a_long_command_is_edited_as_one_line_in_the_viewer() {
        use td_alloc::Alloc;
        use td_sh_syntax::line_draw::{Painter, Terminal as Shape};
        const WIDTH: usize = 12;
        let any = Alloc::UNLIMITED;
        let shape = Shape {
            width: Some(WIDTH as u16),
            height: Some(6),
            single: true,
            keeps: true,
            ..Shape::default()
        };
        let mut model = Terminal::new(6, WIDTH).unwrap();
        let mut outer = Terminal::new(6, WIDTH).unwrap();
        outer.feed(ENTER.as_bytes());
        let mut shadow = [BLANK; 6 * WIDTH];
        let mut painter = Painter::default();
        let mut full = true;
        let long = "echo one two three four five six";
        let typed = (0..=long.len()).map(|end| (&long[..end], end));
        let keys = typed.chain([
            (long, 3),
            ("echo two three four five six", 5),
            ("ls", 2),
            (long, long.len()),
        ]);
        let mut show = |bytes: &str, whole: &str, cursor: (usize, usize)| {
            model.feed(bytes.as_bytes());
            let mut output = String::new();
            draw(&mut output, &model, &mut shadow, full, 0).unwrap();
            full = false;
            outer.feed(output.as_bytes());
            // A full row goes on at the empty one the cursor is on.
            let rows = whole.len() / WIDTH + 1;
            let mut text = String::new();
            for row in 0..6 {
                text.push_str(&outer.row_text(row).unwrap());
                assert_eq!(outer.wrapped(row), row + 1 < rows, "{whole:?} {row}");
            }
            assert_eq!(text.trim_end(), whole.trim_end());
            let (row, col, _) = outer.cursor();
            assert_eq!((row, col), cursor, "{whole:?}");
        };
        for (text, pos) in keys {
            painter.paint(&any, shape, "$ ", text, pos);
            let mut frame = String::new();
            painter.flush(|bytes| frame.push_str(bytes));
            let at = pos + 2;
            show(&frame, &format!("$ {text}"), (at / WIDTH, at % WIDTH));
        }
        painter.finish(&any, shape, "$ ", long, true);
        assert!(painter.say(&any, "\r\n"));
        let mut frame = String::new();
        painter.flush(|bytes| frame.push_str(bytes));
        show(&frame, &format!("$ {long}"), (3, 0));
    }
    #[test]
    fn active_modes_stay_on_across_metadata_only_updates() {
        let mut model = Terminal::new(2, 8).unwrap();
        model.feed(b"\x1b[?1;1002;1006;2004hX");
        let mut output = String::new();
        let mut shadow = [BLANK; 16];
        draw(&mut output, &model, &mut shadow, true, 0).unwrap();
        model.feed(b"\r\x1b]8;;https://example.test/\x07\x1b]133;A\x07X");
        output.clear();
        draw(&mut output, &model, &mut shadow, false, 0).unwrap();
        for unwanted in [
            "X",
            "\x1b[?1l",
            "\x1b[?1002l",
            "\x1b[?2004l",
            "\x1b[?1006l",
            "\x1b]",
            "example",
        ] {
            assert!(!output.contains(unwanted), "{output:?}");
        }
    }

    #[test]
    fn redraw_can_page_back_without_leaking_history_to_live_view() {
        let mut t = Terminal::new(2, 8).unwrap();
        t.feed(b"one\r\ntwo\r\nthree");
        let mut output = String::new();
        let mut previous = [BLANK; 16];
        draw(&mut output, &t, &mut previous, true, usize::MAX).unwrap();
        assert!(output.contains("one") && output.contains("two") && !output.contains("three"));
        output.clear();
        draw(&mut output, &t, &mut previous, false, 0).unwrap();
        assert!(!output.contains("one") && output.contains("two") && output.contains("three"));
        assert!(draw(&mut output, &t, &mut [], true, 0).is_err());
    }
}
