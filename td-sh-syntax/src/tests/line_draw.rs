#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::model::{Kind, Model, XTERM};
use super::*;
use crate::allocation::Alloc;
use crate::line_edit::{next_boundary, step_forward};

static ANY: Alloc = Alloc::UNLIMITED;
/// The last row above the prompt: one cell, so that it is on its own row at
/// any width.
const EDGE: &str = "#";

/// What a line looks like, from a terminal tall enough to be sent it whole.
struct Expected {
    model: Model,
    first: usize,
    last: usize,
    /// The row the next character would go on.
    end: usize,
    cursor: (usize, usize),
}

fn expected(kind: Kind, width: usize, prompt: &str, text: &str, pos: usize) -> Expected {
    let whole = Kind {
        // Where a full line above ends is not the editor's doing.
        xenl: kind.xenl,
        splits: false,
        ..kind
    };
    let mut model = Model::new(whole, width, 1);
    let line = last_line(prompt);
    model.feed(prompt.strip_suffix(line).unwrap());
    let first = model.cursor().0;
    model.kind.xenl = true;
    let narrow = |c: char| kind.single || columns(c) <= width;
    let fits = |c: char| {
        if narrow(c) && !('\u{80}'..'\u{a0}').contains(&c) {
            c
        } else {
            char::REPLACEMENT_CHARACTER
        }
    };
    let sent = |c: &char| !matches!(c, '\u{1}'..='\u{6}' | '\u{8}'..='\u{d}' | '\u{7f}');
    model.feed(&line.chars().filter(sent).map(fits).collect::<String>());
    let mut cursor = None;
    for (index, c) in text.char_indices() {
        let (row, col) = model.pen();
        let cells = if kind.single { 1 } else { columns(c) };
        if index == pos {
            let early = !c.is_control() && cells <= width && col + cells > width;
            cursor = Some(if early { (row + 1, 0) } else { (row, col) });
        }
        match c {
            '\t' => model.feed(&" ".repeat(8 - col % 8)),
            '\u{7f}' => model.feed("^?"),
            c if (c as u32) < 32 => model.feed(&format!("^{}", (c as u8 + 64) as char)),
            c if c.is_control() || cells > width => model.feed("\u{fffd}"),
            c => model.feed(&c.to_string()),
        }
    }
    let last = model.cursor().0;
    let end = model.pen().0;
    let cursor = cursor.unwrap_or(model.pen());
    Expected {
        model,
        first,
        last,
        end,
        cursor,
    }
}

/// A row without what the terminal cannot get right: the Linux console leaves
/// half of a wide character on either row, and a terminal that wraps at once
/// draws the marks of a row's last character on the next one.
fn plain(kind: Kind, row: String) -> String {
    let row: String = row
        .chars()
        .map(|c| match columns(c) {
            2 if kind.splits => "  ".to_string(),
            0 if !kind.single && !(kind.xenl && !kind.splits) => String::new(),
            _ => c.to_string(),
        })
        .collect();
    row.trim_end().to_string()
}

struct Rig {
    model: Model,
    painter: Painter,
    prompt: String,
    text: String,
    pos: usize,
    /// The line has had more rows than the screen.
    tall: bool,
    /// Rows of the lines before the last one of the prompt, from when it was
    /// first drawn.
    lead: Option<usize>,
    context: String,
}

impl Rig {
    fn new(kind: Kind, width: usize, height: usize, prompt: &str) -> Self {
        let mut model = Model::new(kind, width, height);
        model.feed("a\nb\nc\n");
        model.feed(EDGE);
        model.feed("\n");
        Self {
            model,
            painter: Painter::default(),
            prompt: prompt.into(),
            text: String::new(),
            pos: 0,
            tall: false,
            lead: None,
            context: format!("{kind:?} {width}x{height}"),
        }
    }

    fn frame(&mut self) -> String {
        let mut frame = String::new();
        self.painter.flush(|text| frame.push_str(text));
        self.model.feed(&frame);
        frame
    }

    fn edge(&self) -> usize {
        (0..self.model.screen().end)
            .rev()
            .find(|row| self.model.row_text(*row) == EDGE)
            .unwrap_or_else(|| panic!("the output above the prompt is gone\n{self}"))
    }

    fn expected(&self) -> Expected {
        expected(
            self.model.kind,
            self.model.width,
            &self.prompt,
            &self.text,
            self.pos,
        )
    }

    fn draw(&mut self) -> String {
        let terminal = self.model.terminal();
        self.painter
            .paint(&ANY, terminal, &self.prompt, &self.text, self.pos);
        self.frame()
    }

    /// Draw, and hold the whole screen against what it should be.
    fn show(&mut self) -> String {
        let frame = self.draw();
        assert_eq!(self.model.clamped, 0, "moved off the screen\n{self}");
        let lead = self.expected().first;
        let lead = *self.lead.get_or_insert(lead);
        self.check(self.edge() + 1 + lead, true);
        frame
    }

    /// The line stands from row `base` on, or as much of it as there is room
    /// for around the cursor.
    fn check(&mut self, base: usize, exact: bool) {
        let want = self.expected();
        let kind = self.model.kind;
        self.tall |= want.end - want.first >= self.model.height;
        let (row, col) = self.model.cursor();
        assert_eq!(col, want.cursor.1, "the cursor's column\n{self}");
        if exact && !self.tall {
            assert_eq!(
                row + want.first,
                base + want.cursor.0,
                "the cursor's row\n{self}"
            );
        }
        let screen = self.model.screen();
        for at in screen.clone() {
            // The line's row that belongs at this one.
            let Some(index) = (at + want.cursor.0).checked_sub(row) else {
                continue;
            };
            if index < want.first {
                continue;
            }
            if at < base {
                continue;
            }
            let cut = at + 1 == screen.end && index < want.end;
            let mut have = plain(kind, self.model.row_text(at));
            let mut good = plain(kind, want.model.row_text(index));
            if cut && have != good {
                // One cell short, and a wide character is two.
                let short: String = good.chars().take(have.chars().count()).collect();
                assert!(
                    display_width(kind, &good) + 1 >= self.model.width.saturating_sub(1),
                    "{self}"
                );
                have.truncate(have.trim_end().len());
                good = short.trim_end().into();
            }
            assert_eq!(have, good, "row {index} of the line\n{self}");
            let below = !self.model.row_text(at + 1).is_empty();
            if want.model.wrapped(index) && below && !cut {
                assert!(self.model.wrapped(at), "row {index} is not joined\n{self}");
            }
        }
    }

    /// Enter: all of the line is above the cursor, and one line to copy.
    fn accept(&mut self) {
        let base = self.edge() + 1 + self.lead.unwrap();
        let terminal = self.model.terminal();
        self.pos = self.text.len();
        self.draw();
        let want = self.expected();
        let kind = self.model.kind;
        self.painter
            .finish(&ANY, terminal, &self.prompt, &self.text, true);
        assert!(self.painter.say(&ANY, "\n"));
        let frame = self.frame();
        // The line cannot end on its full last row when that is off the screen.
        let gone = want.end > want.last && (frame == "\n" || frame.ends_with(" \r\n"));
        assert!(!gone || self.tall, "{self}");
        let empty = usize::from(gone);
        let out = self.model.cursor().0 - empty;
        if !self.tall {
            assert_eq!(out + want.first, base + want.last + 1, "{self}");
        }
        for index in want.first..=want.last {
            let at = out - 1 - (want.last - index);
            assert_eq!(
                plain(kind, self.model.row_text(at)),
                plain(kind, want.model.row_text(index)),
                "row {index} of the accepted line\n{self}"
            );
            assert_eq!(
                self.model.wrapped(at),
                index < want.last + empty,
                "row {index} joined to the next\n{self}"
            );
        }
        if !kind.splits && !self.tall {
            assert_eq!(
                plain(kind, self.model.copied(out - 1)),
                plain(kind, want.model.copied(want.last)),
                "{self}"
            );
        }
    }

    fn set(&mut self, text: &str, pos: usize) {
        self.text = text.into();
        self.pos = pos;
        self.show();
    }

    fn type_in(&mut self, text: &str) {
        for c in text.chars() {
            self.text.insert(self.pos, c);
            self.pos += c.len_utf8();
            self.show();
        }
    }
}

fn display_width(kind: Kind, text: &str) -> usize {
    text.chars()
        .map(|c| if kind.single { 1 } else { columns(c) })
        .sum()
}

impl core::fmt::Display for Rig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} now {}x{} prompt {:?} text {:?} pos {} cursor {:?} screen {:?}",
            self.context,
            self.model.width,
            self.model.height,
            self.prompt,
            self.text,
            self.pos,
            self.model.cursor(),
            self.model.screen()
        )?;
        for (at, row) in self.model.text().iter().enumerate() {
            writeln!(f, "{at:3}|{row}|{}", u8::from(self.model.wrapped(at)))?;
        }
        Ok(())
    }
}

/// A linear congruential generator, seeded fixed so that a failure repeats.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % limit
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len())]
    }

    fn text(&mut self, most: usize) -> String {
        let pieces = [
            "a",
            "b",
            "c",
            "word ",
            "-x ",
            "/usr/bin",
            "漢",
            "字 ",
            "é",
            "e\u{301}",
            "\t",
            "\u{1}",
            "\u{7f}",
            "\u{9b}",
            "💡",
            "  ",
            "o\u{308}\u{323}",
        ];
        let mut text = String::new();
        for _ in 0..self.below(most + 1) {
            text.push_str(self.pick(&pieces));
        }
        text
    }

    /// A place the cursor can be: not before a mark.
    fn place(&mut self, text: &str) -> usize {
        let mut at = 0;
        for _ in 0..self.below(text.chars().count() + 1) {
            at = step_forward(text, at);
        }
        at
    }
}

const PROMPTS: &[&str] = &[
    "",
    "$ ",
    "\x1b[32m$ \x1b[0m",
    "\x1b[32m$      \x1b[0m",
    "\x1b[1m$   \x1b(B\x1b[m",
    "日本> ",
    "\x1b]0;a title\u{7}host:~$ ",
    "two lines\n$ ",
    "a prompt that is rather long for this\nand its second line, long too> ",
];

/// There is no two-column Linux console, and one column that wraps at once
/// has no row to hold a blank.
fn exists(kind: Kind, width: usize) -> bool {
    !(kind.splits && width == 2) && !(width == 1 && !kind.xenl)
}

fn drive(seed: u64, rounds: usize, resizes: bool) {
    let mut random = Random(seed);
    for round in 0..rounds {
        for kind in Model::kinds() {
            let width = [1, 2, 3, 4, 5, 7, 10, 20, 37, 80][random.below(10)];
            let height = [1, 2, 3, 4, 6, 24][random.below(6)];
            if !exists(kind, width) {
                continue;
            }
            let mut rig = Rig::new(kind, width, height, random.pick(PROMPTS));
            rig.context.push_str(&format!(" round {round}"));
            let most = 2 + width * height.min(6) / 2;
            rig.show();
            for _ in 0..25 {
                let mut text = rig.text.clone();
                match random.below(10) {
                    0..=3 => {
                        let at = random.place(&text);
                        let at = if random.below(2) == 0 { text.len() } else { at };
                        let piece = random.text(3);
                        text.insert_str(at, &piece);
                        let mut pos = at + piece.len();
                        while text[pos..].chars().next().is_some_and(is_mark) {
                            pos = next_boundary(&text, pos);
                        }
                        rig.set(&text, pos);
                    }
                    4 | 5 => {
                        let (a, b) = (random.place(&text), random.place(&text));
                        text.replace_range(a.min(b)..a.max(b), "");
                        rig.set(&text, a.min(b));
                    }
                    6 | 7 => {
                        let pos = random.place(&text);
                        rig.set(&text, pos);
                    }
                    8 => {
                        let text = random.text(most);
                        rig.set(&text, text.len());
                    }
                    _ if resizes => {
                        let width = [2, 3, 4, 5, 7, 10, 20, 37, 80][random.below(9)];
                        let height = [1, 2, 3, 4, 6, 24][random.below(6)];
                        if exists(rig.model.kind, width) {
                            resized(&mut rig, width, height);
                        }
                    }
                    _ => {
                        rig.prompt = match random.below(2) {
                            0 => format!("(search)'{}': ", random.below(1000)),
                            _ => "$ ".into(),
                        };
                        rig.show();
                    }
                }
            }
            if !resizes {
                rig.accept();
            }
        }
    }
}

/// Draw at a new size. What stood above the line stands there still, and the
/// line is whole, whatever is left of the old one in between.
fn resized(rig: &mut Rig, width: usize, height: usize) {
    rig.model.resize(width, height);
    let edge = rig.edge();
    let above: Vec<String> = (0..=edge).map(|row| rig.model.row_text(row)).collect();
    rig.draw();
    let after: Vec<String> = (0..=edge).map(|row| rig.model.row_text(row)).collect();
    assert_eq!(above, after, "drew over the output above\n{rig}");
    // What is left of the old line counts as output from here on.
    let want = rig.expected();
    let row = rig.model.cursor().0;
    let tall = want.end - want.first >= height;
    let first = match tall {
        true => edge + 1,
        false => row + want.first - want.cursor.0,
    };
    assert!(first > edge, "{rig}");
    rig.check(first, false);
    rig.model.clamped = 0;
    // The new line starts below the old one's rest: begin again there.
    rig.painter
        .finish(&ANY, rig.model.terminal(), &rig.prompt, &rig.text, true);
    assert!(rig.painter.say(&ANY, "\n"));
    assert!(rig.painter.say(&ANY, EDGE));
    assert!(rig.painter.say(&ANY, "\n"));
    rig.frame();
    rig.tall = false;
    rig.lead = None;
    rig.show();
}

#[test]
fn whatever_is_edited_the_screen_is_the_line() {
    drive(0x2545_f491_4f6c_dd1d, 12, false);
}

#[test]
fn a_resize_never_draws_over_the_output_above() {
    drive(0x9e37_79b9_7f4a_7c15, 12, true);
}

/// After a resize the line is taken to start no further up than the terminal
/// kept it, whatever blanks, escapes and wide characters it holds.
#[test]
fn no_more_rows_are_counted_than_the_terminal_kept() {
    let prompts = [
        "",
        "$ ",
        "\x1b[32m$\t\x1b[0m",
        "\x1b[32m$      \x1b[0m",
        "\x1b[1m \x1b[32m   \x1b[0m   \u{7}",
        "\x1b(B\x1b[m$ \x1b(B\x1b[m",
        "\x1b(0qq\x1b(B  \u{e} \u{f}",
        "日本     \x1b[0m",
        "\x1b]0;a title\u{7}~/a/rather/long/place $    \x1b[0m",
    ];
    let texts = [
        "",
        "a",
        "    ",
        "ab      ",
        "echo   漢字  e\u{301}  x   ",
        "  \t\t",
    ];
    let mut above = 0;
    for kind in Model::kinds() {
        for (prompt, text) in prompts
            .iter()
            .flat_map(|prompt| texts.iter().map(move |text| (prompt, text)))
        {
            let widths = [1, 2, 3, 4, 5, 8, 12];
            for (was, now) in widths
                .iter()
                .flat_map(|was| widths.map(move |now| (*was, now)))
            {
                if !exists(kind, was) || !exists(kind, now) {
                    continue;
                }
                for pos in [0, text.len() / 2, text.len()] {
                    if !text.is_char_boundary(pos) || is_mark_at(text, pos) {
                        continue;
                    }
                    let mut rig = Rig::new(kind, was, 40, prompt);
                    (rig.text, rig.pos) = (text.to_string(), pos);
                    rig.draw();
                    rig.model.resize(now, 40);
                    let kept = rig.model.cursor().0 - rig.edge() - 1;
                    let count = rows_kept(rig.painter.shown.as_ref().unwrap(), now, 40);
                    assert!(count <= kept, "counted {count} of {kept}\n{rig}");
                    above += count;
                }
            }
        }
    }
    assert!(above > 0);
}

fn is_mark_at(text: &str, at: usize) -> bool {
    text[at..].chars().next().is_some_and(is_mark)
}

/// A terminal obeys some controls by moving, and there the prompt has none.
#[test]
fn a_control_in_the_prompt_does_not_move_the_line() {
    for (prompt, row) in [
        (
            "a\u{84}b\u{85}c\u{8d}d\u{9b}2J$ ",
            "a\u{fffd}b\u{fffd}c\u{fffd}d\u{fffd}2J$ x",
        ),
        ("a\u{1}\u{5}\u{7f}\u{b}b$ ", "ab$ x"),
        ("\u{7}\u{e}q\u{f}\x1b(0q\x1b(B\x1b[m$ ", "qq$ x"),
    ] {
        each_kind(20, 6, prompt, |rig| {
            rig.set("x", 1);
            assert_eq!(tail(rig, 1), [row]);
        });
    }
}

fn each_kind(width: usize, height: usize, prompt: &str, test: impl Fn(&mut Rig)) {
    for kind in Model::kinds() {
        let mut rig = Rig::new(kind, width, height, prompt);
        rig.show();
        test(&mut rig);
    }
}

fn tail(rig: &Rig, rows: usize) -> Vec<String> {
    let text = rig.model.text();
    text[text.len().saturating_sub(rows)..].to_vec()
}

#[test]
fn text_goes_on_in_the_next_row_and_so_does_the_cursor() {
    each_kind(10, 6, "$ ", |rig| {
        rig.type_in("12345678");
        // The row is full: the cursor is at the start of the next.
        assert_eq!(rig.model.cursor(), (rig.edge() + 2, 0));
        assert_eq!(tail(rig, 1), ["$ 12345678"]);
        rig.type_in("9");
        assert_eq!(tail(rig, 2), ["$ 12345678", "9"]);
        assert_eq!(rig.model.cursor(), (rig.edge() + 2, 1));
        // Taking the character back, and one more, takes the row away.
        rig.set("12345678", 8);
        rig.set("1234567", 7);
        assert_eq!(rig.model.cursor(), (rig.edge() + 1, 9));
        rig.accept();
    });
}

#[test]
fn a_full_last_row_leaves_no_blank_one() {
    each_kind(10, 6, "$ ", |rig| {
        rig.type_in("12345678");
        rig.accept();
        let base = rig.edge() + 1;
        assert_eq!(rig.model.cursor(), (base + 1, 0));
        assert!(!rig.model.wrapped(base), "{rig}");
    });
}

#[test]
fn a_shorter_line_leaves_nothing_of_a_longer_one() {
    each_kind(10, 6, "$ ", |rig| {
        let long = "one two three four five";
        rig.set(long, long.len());
        rig.set("ls", 2);
        assert_eq!(tail(rig, 1), ["$ ls"]);
        // From the middle row of it, too.
        rig.set(long, 10);
        rig.set("ls", 2);
        assert_eq!(tail(rig, 1), ["$ ls"]);
    });
}

#[test]
fn a_line_taller_than_the_screen_shows_the_cursors_part() {
    each_kind(10, 3, "$ ", |rig| {
        let long: String = ('a'..='z').chain('A'..='Z').collect();
        rig.type_in(&long);
        assert!(tail(rig, 1)[0].ends_with('Z'), "{rig}");
        rig.set(&long, 0);
        let screen = rig.model.screen();
        assert_eq!(rig.model.row_text(screen.start), "$ abcdefgh");
        assert_eq!(rig.model.cursor(), (screen.start, 2));
        for pos in (0..=long.len()).rev().chain(0..=long.len()) {
            rig.set(&long, pos);
        }
        // In the scrollback it is whole again.
        rig.accept();
    });
}

#[test]
fn a_wide_character_goes_to_the_next_row_whole() {
    each_kind(10, 6, "$ ", |rig| {
        rig.type_in("1234567漢字");
        if !rig.model.kind.single {
            let base = rig.edge() + 1;
            let first = plain(rig.model.kind, rig.model.row_text(base));
            assert_eq!(first, "$ 1234567", "{rig}");
            assert_eq!(rig.model.cursor(), (base + 1, 4), "{rig}");
        }
        rig.set("1234567漢字", 7);
        rig.set("123456漢字", 6);
        rig.accept();
    });
}

#[test]
fn a_tab_reaches_the_next_stop_and_controls_are_named() {
    each_kind(20, 6, "$ ", |rig| {
        rig.type_in("a\tb\u{1}\u{7f}");
        assert_eq!(tail(rig, 1), ["$ a     b^A^?"]);
    });
}

#[test]
fn the_first_lines_of_a_prompt_are_drawn_once() {
    each_kind(10, 6, "\x1b[1mfirst\n\x1b[0m> ", |rig| {
        rig.type_in("123456789abc");
        rig.set("x", 1);
        assert_eq!(tail(rig, 2), ["first", "> x"]);
    });
}

/// A key writes what it changed, however long the line is, and a change to
/// the front no more than the line.
#[test]
fn a_key_writes_what_it_changed() {
    each_kind(80, 24, "$ ", |rig| {
        let mut long = "word ".repeat(200);
        rig.set(&long, long.len());
        rig.text.push('x');
        rig.pos += 1;
        assert_eq!(rig.show(), "x");
        assert_eq!(rig.show(), "");
        rig.pos = 0;
        assert!(rig.show().len() < 16);
        rig.pos = rig.text.len();
        assert!(rig.show().len() < 16);
        long.insert(0, 'y');
        long.push('x');
        rig.text = long;
        rig.pos = 1;
        assert!(rig.show().len() < rig.text.len() + 32);
    });
}

/// Rows a terminal joins again on being widened, or splits on being narrowed,
/// are drawn over where that is certain.
#[test]
fn a_resize_draws_the_line_for_the_new_width() {
    for (kind, width, stale) in [
        // It kept the rows as they were.
        (XTERM, 40, 1),
        (XTERM, 20, 0),
        // It joined them, or split them further.
        (reflowing(), 40, 0),
        (reflowing(), 10, 1),
        // It is known to keep them.
        (td(), 40, 0),
        (td(), 10, 0),
    ] {
        let mut rig = Rig::new(kind, 20, 10, "$ ");
        let text = "one two three four five six";
        rig.set(text, text.len());
        rig.model.resize(width, 10);
        rig.draw();
        let want = rig.expected();
        let first = rig.model.cursor().0 - want.cursor.0;
        rig.check(first, false);
        assert_eq!(first - rig.edge() - 1, stale, "{rig}");
    }
}

fn td() -> Kind {
    Kind {
        single: true,
        ..XTERM
    }
}

fn reflowing() -> Kind {
    Kind {
        reflow: true,
        ..XTERM
    }
}

/// What follows the line does not land in it, on one row either.
#[test]
fn a_line_kept_on_one_row_is_finished_at_its_end() {
    let dumb = Terminal {
        width: Some(80),
        dumb: true,
        ..Terminal::default()
    };
    for terminal in [Terminal::default(), dumb] {
        let mut model = Model::new(XTERM, 80, 24);
        let mut painter = Painter::default();
        painter.paint(&ANY, terminal, "(search)'e': ", "echo", 1);
        painter.finish(&ANY, terminal, "$ ", "echo", false);
        assert!(painter.say(&ANY, "^C\n"));
        painter.flush(|frame| model.feed(frame));
        assert_eq!(model.row_text(0), "$ echo^C");
    }
}
#[test]
fn a_terminal_of_unknown_width_or_without_movement_keeps_one_row() {
    let long = "word ".repeat(40);
    for terminal in [
        Terminal::default(),
        Terminal {
            width: Some(0),
            ..Terminal::default()
        },
        Terminal {
            width: Some(80),
            height: Some(24),
            dumb: true,
            ..Terminal::default()
        },
    ] {
        let mut model = Model::new(XTERM, 80, 24);
        let mut painter = Painter::default();
        for end in [0, 40, long.len()] {
            painter.paint(&ANY, terminal, "$ ", &long[..end], end);
            painter.flush(|frame| model.feed(frame));
        }
        painter.finish(&ANY, terminal, "$ ", &long, true);
        painter.flush(|frame| model.feed(frame));
        assert_eq!(model.text().len(), 1, "{terminal:?} {:?}", model.cursor());
        assert_eq!(model.cursor().0, 0);
    }
}

/// Without room for the frame the row stays as it was, and is drawn later.
#[test]
fn a_refused_frame_writes_nothing_of_it() {
    let mut rig = Rig::new(XTERM, 10, 6, "$ ");
    rig.show();
    for limit in 0..3 {
        let few = Alloc::new(limit);
        let text = "x".repeat(300);
        rig.painter
            .paint(&few, rig.model.terminal(), "$ ", &text, 300);
        let mut wrote = String::new();
        rig.painter.flush(|frame| wrote.push_str(frame));
        assert_eq!(wrote, "", "{limit}");
    }
    rig.type_in("still here, and wrapped");
}

/// A prompt can fill the last row by itself.
#[test]
fn a_prompt_that_fills_its_row_ends_on_it() {
    for prompt in ["12345678> ", "\x1b[1mtwo rows, \x1b[32mand full> \x1b[0m"] {
        each_kind(10, 6, prompt, |rig| {
            rig.accept();
            let row = rig.model.cursor().0 - 1;
            assert!(rig.model.row_text(row).ends_with('>'), "{rig}");
        });
    }
    // Drawn again, its last character keeps its colour.
    let mut painter = Painter::default();
    let terminal = Model::new(XTERM, 3, 5).terminal();
    painter.finish(&ANY, terminal, "\x1b[32mab$\x1b[0m", "", true);
    painter.flush(|frame| {
        let (_, again) = frame.split_once("\x1b7").unwrap();
        assert_eq!(again, "\x1b[K\x1b[?7l\x1b[32m$\x1b[0m\x1b8\x1b[?7h");
    });
}

/// What a carriage return in a prompt goes back over is drawn once, as the
/// lines before the last are, and is not counted in the line's cells.
#[test]
fn a_prompt_that_overwrites_itself_does_not_move_the_line() {
    for kind in Model::kinds() {
        let mut rig = Rig::new(kind, 12, 10, "xxxxxxxxxx\r$ ");
        let text = "abcdefghijk";
        rig.draw();
        (rig.text, rig.pos) = (text.into(), text.len());
        rig.draw();
        assert_eq!(tail(&rig, 2), ["$ abcdefghij", "k"]);
        rig.model.resize(20, 10);
        rig.draw();
        let edge = rig.edge();
        let model = &rig.model;
        assert_eq!(model.row_text(model.cursor().0), format!("$ {text}"));
        assert!(model.cursor().0 > edge, "{rig}");
        // Ended on a full row, it is not drawn a second time.
        let mut rig = Rig::new(kind, 10, 10, "1234567890\r$ ");
        rig.draw();
        (rig.text, rig.pos) = ("abcdefgh".into(), 8);
        rig.draw();
        rig.painter
            .finish(&ANY, rig.model.terminal(), &rig.prompt, &rig.text, true);
        rig.frame();
        let drawn = rig.model.text().join("\n");
        assert_eq!(drawn.matches("$ abcdefgh").count(), 1, "{rig}");
    }
}

/// Ending a full row takes the row's last character away and puts it back:
/// without memory for all of that it does none of it.
#[test]
fn a_full_row_is_ended_whole_or_not_at_all() {
    let terminal = Model::new(XTERM, 10, 5).terminal();
    let mut ended = false;
    for limit in 0..64 {
        let mut painter = Painter::default();
        painter.paint(&ANY, terminal, "$ ", "12345678", 8);
        // The frame is handed over with its room: fill that.
        assert!(painter.say(&ANY, "."));
        while painter.frame.len() < painter.frame.capacity() {
            assert!(painter.say(&ANY, "."));
        }
        painter.finish(&Alloc::new(limit), terminal, "$ ", "12345678", true);
        painter.flush(|frame| {
            let after = frame.trim_start_matches(|c| c != '.').trim_matches('.');
            ended = !after.is_empty();
            assert!(!ended || after.ends_with("\x1b8\x1b[?7h"), "{after:?}");
        });
    }
    assert!(ended);
}

/// A prompt after `output`, on a screen of 10 columns.
fn after(kind: Kind, output: &str) -> Rig {
    let mut rig = Rig::new(kind, 10, 6, "$ ");
    rig.model.feed(output);
    rig.painter.fresh_row(&ANY, rig.model.terminal());
    rig.frame();
    rig.lead = Some(rig.model.cursor().0 - rig.edge() - 1);
    rig.show();
    rig
}

#[test]
fn a_prompt_leaves_output_without_a_line_end_whole() {
    for kind in Model::kinds() {
        for cells in 0..=25 {
            let output = "abcdefghijklmnopqrstuvwxy".get(..cells).unwrap();
            let mut rig = after(kind, output);
            let first = rig.edge() + 1;
            let prompt = rig.model.cursor().0;
            let shown: String = (first..prompt).map(|row| rig.model.row_text(row)).collect();
            assert_eq!(shown, output, "{cells} cells\n{rig}");
            // The rows of the output, and no empty one: that is left only by a
            // terminal that wraps at once, whose cursor was in the first column.
            let empty = usize::from(!kind.xenl && cells % 10 == 0);
            assert_eq!(prompt - first, cells.div_ceil(10) + empty, "{cells}\n{rig}");
            assert_eq!(rig.model.row_text(prompt), "$");
            // Neither is a longer line, or its end, drawn over it.
            rig.type_in("one two three");
            rig.set("ls", 2);
            // Copied, the line has the one above it where the terminal joins them.
            if kind.single {
                rig.accept();
            }
            assert_eq!(rig.model.row_text(prompt), "$ ls");
            let shown: String = (first..prompt).map(|row| rig.model.row_text(row)).collect();
            assert_eq!(shown, output, "{cells} cells\n{rig}");
        }
    }
}

/// The prompt is not the rest of the output's line, on a terminal that parts
/// them at an inserted row: it is not copied with it, nor joined to it by a
/// resize, after which the next key would erase the end of both.
#[test]
fn a_prompt_is_not_joined_to_the_output_above() {
    for kind in [
        td(),
        Kind {
            reflow: true,
            ..td()
        },
    ] {
        for cells in 1..=25 {
            let output = "abcdefghijklmnopqrstuvwxy".get(..cells).unwrap();
            for width in [4, 7, 13, 40] {
                let mut rig = after(kind, output);
                let above = rig.model.cursor().0 - 1;
                assert!(!rig.model.wrapped(above), "{rig}");
                assert_eq!(rig.model.copied(above), output);
                rig.model.resize(width, 6);
                rig.text.push('!');
                rig.pos = 1;
                rig.draw();
                let first = rig.edge() + 1;
                let prompt = rig.model.cursor().0;
                let shown: String = (first..prompt).map(|row| rig.model.row_text(row)).collect();
                // A narrower window cuts the rows of a terminal that keeps them.
                if kind.reflow || width > 10 {
                    assert_eq!(shown, output, "{cells} cells, {width} wide\n{rig}");
                }
                assert_eq!(rig.model.row_text(prompt), "$ !");
            }
        }
    }
}

#[test]
fn no_row_is_started_on_a_terminal_that_cannot_wrap_the_line() {
    let mut painter = Painter::default();
    let sized = Terminal {
        width: Some(10),
        height: Some(6),
        ..Terminal::default()
    };
    for terminal in [
        Terminal {
            width: None,
            ..sized
        },
        Terminal {
            dumb: true,
            ..sized
        },
    ] {
        painter.fresh_row(&ANY, terminal);
        painter.flush(|frame| panic!("{frame:?}"));
    }
}
