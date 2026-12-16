//! Render a fresh attachment or changed rows only. Never replay child bytes.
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
    out.write_str("\x1b[?25l\x1b[0m")?;
    if full {
        out.write_str("\x1b[2J")?;
    }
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
            cell.attributes.prompt = false;
            changed |= *old != cell;
            *old = cell;
        }
        if !changed && !full {
            continue;
        }
        let width = previous
            .iter()
            .rposition(|cell| *cell != BLANK)
            .map_or(0, |last| last + 1);
        if full && width == 0 {
            continue;
        }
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
            out.write_char(if cell.scalar.is_control() {
                '\u{fffd}'
            } else {
                cell.scalar
            })?;
        }
        if attr != BLANK.attributes {
            out.write_str("\x1b[0m")?;
        }
    }
    modes(out, model, back == 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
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
