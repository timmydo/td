//! Drawing the line being edited over as many terminal rows as it takes.
//!
//! The text goes out as one run and the TERMINAL wraps it, so that it knows
//! the rows as one line: a selection copies the command without line breaks
//! and a resize can join the rows again. The one place that needs help is a
//! row filled to its last column. Most terminals then hold the cursor on that
//! row until the next character (`xenl`), others move at once; a space and a
//! carriage return leave both at the start of the next row.
//!
//! What was drawn is remembered, so a key writes from the first character it
//! changed. Every movement is relative to rows this module drew and knows to
//! be on the screen still, which is why the height matters: a row that may
//! have scrolled off cannot be reached, and moving up further would draw over
//! somebody else's output.
//!
//! On a terminal that will not say how wide it is, or cannot move between
//! rows, the line stays on one row and scrolls sideways (`line_edit::visible`).

use crate::allocation::{self, Reservations};
use crate::line_edit::{columns, is_mark, visible, Piece, Pieces};
use core::fmt::{self, Write};
use td_std::prelude::*;

/// The width to assume when the terminal will not say.
pub const DEFAULT_WIDTH: u16 = 80;

const TAB: usize = 8;

/// What drawing needs to know of the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Terminal {
    /// `None` when the terminal will not say.
    pub width: Option<u16>,
    pub height: Option<u16>,
    /// It has no way to move between rows.
    pub dumb: bool,
    /// It gives every character one cell, wide ones and marks included.
    pub single: bool,
    /// It leaves the rows as they are when it is resized. Others may join and
    /// split them for the new width, and do not say so.
    pub keeps: bool,
}

impl Terminal {
    pub fn columns(&self) -> u16 {
        self.width
            .filter(|width| *width != 0)
            .unwrap_or(DEFAULT_WIDTH)
    }

    /// Its width and height, when the line may use several rows. With a single
    /// column that takes a terminal that waits at the last one (`xenl`).
    fn rows(&self) -> Option<(usize, usize)> {
        let width = self.width.filter(|width| *width != 0 && !self.dumb)?;
        let height = match self.height {
            None | Some(0) => usize::MAX,
            Some(height) => usize::from(height),
        };
        Some((usize::from(width), height))
    }
}

/// A cell, counted from the prompt's first. A column equal to the width is a
/// full row whose next one has nothing on it yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Spot {
    row: usize,
    col: usize,
}

impl Spot {
    /// Where the next character goes, and so the cursor before it.
    fn next(self, width: usize) -> Self {
        if self.col < width {
            return self;
        }
        Self {
            row: self.row.saturating_add(1),
            col: 0,
        }
    }
}

enum Drawn<'a> {
    Raw(&'a str),
    Char(char),
}

/// One thing the walk draws: a character's cells, or a sequence without any.
struct Placed<'a> {
    /// The character's place in the text, `None` for the prompt's.
    index: Option<usize>,
    spot: Spot,
    after: Spot,
    cells: usize,
    drawn: Drawn<'a>,
}

/// Lays the prompt and then the text out over rows.
struct Walk<'a> {
    width: usize,
    single: bool,
    prompt: Pieces<'a>,
    text: core::str::CharIndices<'a>,
    pen: Spot,
    /// What is left of a character drawn as several.
    rest: Option<(Option<usize>, char, usize)>,
}

impl<'a> Walk<'a> {
    fn new(prompt: &'a str, text: &'a str, width: usize, single: bool) -> Self {
        Self {
            width,
            single,
            prompt: Pieces::new(prompt),
            text: text.char_indices(),
            pen: Spot::default(),
            rest: None,
        }
    }

    fn put(&mut self, index: Option<usize>, c: char, cells: usize) -> Placed<'a> {
        // No row of a one-column terminal holds a wide character.
        let (c, cells) = if cells > self.width {
            (char::REPLACEMENT_CHARACTER, 1)
        } else {
            (c, cells)
        };
        let spot = if cells > 0 && self.pen.col.saturating_add(cells) > self.width {
            Spot {
                row: self.pen.row.saturating_add(1),
                col: 0,
            }
        } else {
            self.pen
        };
        self.pen = Spot {
            row: spot.row,
            col: spot.col.saturating_add(cells),
        };
        Placed {
            index,
            spot,
            after: self.pen,
            cells,
            drawn: Drawn::Char(c),
        }
    }

    fn character(&mut self, index: Option<usize>, c: char) -> Placed<'a> {
        match c {
            '\t' => {
                let blanks = TAB.saturating_sub(self.pen.next(self.width).col % TAB);
                self.rest = (blanks > 1).then_some((index, ' ', blanks.saturating_sub(1)));
                self.put(index, ' ', 1)
            }
            c if c.is_ascii_control() => {
                self.rest = Some((index, char::from((c as u8) ^ 0x40), 1));
                self.put(index, '^', 1)
            }
            // Some terminals obey these as they obey an escape sequence.
            c if c.is_control() => self.put(index, char::REPLACEMENT_CHARACTER, 1),
            c => self.put(index, c, if self.single { 1 } else { columns(c) }),
        }
    }

    /// The prompt is sent as it was written, but for a tab, whose width is the
    /// terminal's to choose, and controls: only the bell and the two that
    /// switch character sets are known to leave the cursor where it is.
    fn prompt_piece(&mut self, piece: Piece<'a>) -> Option<Placed<'a>> {
        let drawn = match piece {
            Piece::Escape(sequence) => Drawn::Raw(sequence),
            Piece::Char(c @ ('\u{7}' | '\u{e}' | '\u{f}')) => Drawn::Char(c),
            Piece::Char(c) if c != '\t' && c.is_ascii_control() => return None,
            Piece::Char(c) => return Some(self.character(None, c)),
        };
        Some(Placed {
            index: None,
            spot: self.pen,
            after: self.pen,
            cells: 0,
            drawn,
        })
    }
}

impl<'a> Iterator for Walk<'a> {
    type Item = Placed<'a>;

    fn next(&mut self) -> Option<Placed<'a>> {
        if let Some((index, c, count)) = self.rest.take() {
            self.rest = (count > 1).then_some((index, c, count.saturating_sub(1)));
            return Some(self.put(index, c, 1));
        }
        while let Some(piece) = self.prompt.next() {
            if let Some(placed) = self.prompt_piece(piece) {
                return Some(placed);
            }
        }
        let (index, c) = self.text.next()?;
        Some(self.character(Some(index), c))
    }
}

/// What is on the screen.
struct Shown {
    terminal: Terminal,
    prompt: String,
    text: String,
    place: Place,
    /// The last row is filled to its last column.
    full: bool,
    pos: usize,
}

#[derive(Clone, Copy)]
struct Place {
    cursor: Spot,
    /// The first cell not drawn: past the last character, or where the bottom
    /// of the screen cut a longer line.
    end: Spot,
    /// The first row known to be on the screen.
    top: usize,
    /// The rows above `top` are in the scrollback as they are in the line.
    whole: bool,
}

/// Nothing is drawn, and the cursor is where the prompt starts.
const START: Place = Place {
    cursor: Spot { row: 0, col: 0 },
    end: Spot { row: 0, col: 0 },
    top: 0,
    whole: true,
};

/// The frame a key is building, refused as a whole when memory is.
struct Out<'a> {
    admission: &'a dyn Reservations,
    frame: &'a mut String,
}

impl Write for Out<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        allocation::push_str_in(self.admission, self.frame, text).map_err(|_| fmt::Error)
    }
}

impl Out<'_> {
    /// The column is absolute, so a dropped byte cannot leave the cursor
    /// drifting further with every key.
    fn go(&mut self, from: Spot, to: Spot) -> fmt::Result {
        if let Some(up) = from.row.checked_sub(to.row).filter(|up| *up > 0) {
            write!(self, "\x1b[{up}A")?;
        }
        if let Some(down) = to.row.checked_sub(from.row).filter(|down| *down > 0) {
            write!(self, "\x1b[{down}B")?;
        }
        if from.col == to.col {
            return Ok(());
        }
        self.write_str("\r")?;
        match to.col {
            0 => Ok(()),
            col => write!(self, "\x1b[{col}C"),
        }
    }
}

/// Draws one line at a time and remembers what it drew.
#[derive(Default)]
pub struct Painter {
    shown: Option<Shown>,
    frame: String,
}

impl Painter {
    /// Hand over what has been drawn since the last time, in one piece.
    pub fn flush(&mut self, write: impl FnOnce(&str)) {
        if !self.frame.is_empty() {
            write(&self.frame);
            self.frame.clear();
        }
    }

    /// Text that is not the line's, at the cursor. False when there is no
    /// memory for it.
    #[must_use]
    pub fn say(&mut self, admission: &dyn Reservations, text: &str) -> bool {
        allocation::push_str_in(admission, &mut self.frame, text).is_ok()
    }

    /// Start a new row below output that ended without a line end, and stay
    /// on the empty one after any other. Where the cursor is, only an answer
    /// from the terminal would tell; a row's worth of blanks wraps from every
    /// column but the first, whose own row they only fill.
    ///
    /// The terminal takes the row for the rest of the output's line. A row
    /// inserted there parts them where that ends the line above, as td's does.
    /// A terminal that wraps at once (without `xenl`) leaves an empty row.
    pub fn fresh_row(&mut self, admission: &dyn Reservations, terminal: Terminal) {
        let Some((width, _)) = terminal.rows() else {
            return;
        };
        let kept = self.frame.len();
        let mut out = Out {
            admission,
            frame: &mut self.frame,
        };
        if write!(out, "{:width$}\r\x1b[L", "").is_err() {
            self.frame.truncate(kept);
        }
    }

    /// The line's rows are gone, or no longer the line's: the next one starts
    /// at the cursor.
    pub fn forget(&mut self) {
        self.shown = None;
    }

    /// Show `prompt` and `text` with the cursor before the byte at `pos`. The
    /// prompt's leading lines are drawn once, when the line starts.
    ///
    /// Refused memory leaves the last frame standing, and the next key
    /// draws what this one could not.
    pub fn paint(
        &mut self,
        admission: &dyn Reservations,
        terminal: Terminal,
        prompt: &str,
        text: &str,
        pos: usize,
    ) {
        let _ = self.draw(admission, terminal, prompt, text, pos, false);
    }

    /// Leave the whole line drawn and the cursor after it. With `done`, what
    /// comes next is a line end, which must not leave an empty row when the
    /// line filled its last one.
    pub fn finish(
        &mut self,
        admission: &dyn Reservations,
        terminal: Terminal,
        prompt: &str,
        text: &str,
        done: bool,
    ) {
        let _ = self.end(admission, terminal, prompt, text, done);
        self.shown = None;
    }

    fn end(
        &mut self,
        admission: &dyn Reservations,
        terminal: Terminal,
        prompt: &str,
        text: &str,
        done: bool,
    ) -> fmt::Result {
        self.draw(admission, terminal, prompt, text, text.len(), false)?;
        let Some((width, _)) = terminal.rows() else {
            return Ok(());
        };
        // Parts of a line taller than the screen were redrawn in place, so the
        // scrollback has it in pieces.
        if self.shown.as_ref().is_some_and(|shown| !shown.place.whole) {
            self.draw(admission, terminal, prompt, text, text.len(), true)?;
        }
        let Some(shown) = self.shown.as_ref().filter(|shown| done && shown.full) else {
            return Ok(());
        };
        let walk = || Walk::new(&shown.prompt, &shown.text, width, terminal.single);
        // On a screen of one row the full one is gone, and the empty one stays.
        let last = walk().filter(|placed| placed.cells > 0).last();
        let Some(last) = last.filter(|last| last.spot.row >= shown.place.top) else {
            return Ok(());
        };
        let kept = self.frame.len();
        let mut out = Out {
            admission,
            frame: &mut self.frame,
        };
        let settled = settle(&mut out, walk(), &last, width);
        if settled.is_err() {
            self.frame.truncate(kept);
        }
        settled
    }

    /// `again` draws all of it anew from the first row still on the screen.
    fn draw(
        &mut self,
        admission: &dyn Reservations,
        terminal: Terminal,
        prompt: &str,
        text: &str,
        pos: usize,
        again: bool,
    ) -> fmt::Result {
        let kept = self.frame.len();
        let old = self.shown.as_ref();
        let mut out = Out {
            admission,
            frame: &mut self.frame,
        };
        match paint(&mut out, old, terminal, prompt, text, pos, again) {
            Ok(shown) => {
                self.shown = Some(shown);
                Ok(())
            }
            Err(refused) => {
                self.frame.truncate(kept);
                Err(refused)
            }
        }
    }
}

/// End the line on its full last row, from the empty one below it.
///
/// That row was marked as going on, and the output below is not its rest. Only
/// an erase clears the mark. The last character is then drawn again, in the
/// prompt's colours if it is the prompt's, without wrapping: a terminal that
/// wraps at once would set the mark again.
fn settle(out: &mut Out<'_>, walk: Walk<'_>, last: &Placed<'_>, width: usize) -> fmt::Result {
    out.go(last.after.next(width), last.spot)?;
    out.write_str("\x1b7\x1b[K\x1b[?7l")?;
    let mut found = false;
    for placed in walk {
        found |= placed.cells > 0 && placed.spot >= last.spot;
        match placed.drawn {
            Drawn::Raw(sequence) if sequence.starts_with("\x1b[") && sequence.ends_with('m') => {
                out.write_str(sequence)?;
            }
            Drawn::Char(c) if found => out.write_char(c)?,
            _ => {}
        }
    }
    out.write_str("\x1b8\x1b[?7h")
}

/// What of a prompt is drawn again with the line. What stands before it, up to
/// the last line end or carriage return, is drawn once.
fn last_line(prompt: &str) -> &str {
    prompt.rsplit(['\n', '\r']).next().unwrap_or(prompt)
}

/// How far above the cursor the line certainly starts, now that the terminal
/// has changed size. Whether it kept the rows or joined them is not known of
/// most: the smaller answer can leave some of the old line standing above the
/// new one, where the larger could erase what was there before it.
fn rows_kept(old: &Shown, width: usize, height: usize) -> usize {
    let Some((was, _)) = old.terminal.rows() else {
        return 0;
    };
    let place = old.place;
    let above = place
        .cursor
        .row
        .saturating_sub(place.top)
        .min(height.saturating_sub(1));
    if was == width || old.terminal.keeps {
        return above;
    }
    // Blanks at the end of a line can be dropped when its rows are joined, so
    // they count only as far as something follows them.
    let mut cells = 0usize;
    let mut solid = 0usize;
    for placed in Walk::new(&old.prompt, &old.text, was, old.terminal.single)
        .skip_while(|placed| placed.spot.row < place.top)
        .take_while(|placed| placed.cells == 0 || placed.spot < place.cursor)
    {
        // One column has room for half of a wide character, and gives it a row.
        cells = cells.saturating_add(placed.cells.min(width));
        if placed.cells > 0 && !matches!(placed.drawn, Drawn::Char(' ')) {
            solid = cells;
        }
    }
    above.min(solid.saturating_sub(1) / width.max(1))
}

/// Where the text first differs from what is drawn. A mark is drawn with the
/// character it sits on, so a change to one starts there; `None` is a mark on
/// the prompt.
fn first_change(old: &str, new: &str) -> Option<usize> {
    let mut at = 0usize;
    let mut base = None;
    let mut news = new.chars().peekable();
    for (index, c) in old.char_indices() {
        at = index;
        if news.peek() != Some(&c) {
            break;
        }
        news.next();
        if !is_mark(c) {
            base = Some(index);
        }
        at = index.saturating_add(c.len_utf8());
    }
    let marked = |text: &str| {
        text.get(at..)
            .and_then(|t| t.chars().next())
            .is_some_and(is_mark)
    };
    if marked(old) || marked(new) {
        base
    } else {
        Some(at)
    }
}

/// Draw the difference between `old` and what is asked for.
fn paint(
    out: &mut Out<'_>,
    old: Option<&Shown>,
    terminal: Terminal,
    prompt: &str,
    text: &str,
    pos: usize,
    again: bool,
) -> Result<Shown, fmt::Error> {
    let line = last_line(prompt);
    let refused = |_| fmt::Error;
    let mut shown = Shown {
        terminal,
        prompt: allocation::string_in(out.admission, line).map_err(refused)?,
        text: allocation::string_in(out.admission, text).map_err(refused)?,
        place: START,
        full: false,
        pos,
    };
    if old.is_none() {
        out.write_str("\r")?;
        out.write_str(prompt.strip_suffix(line).unwrap_or_default())?;
    }
    // What of the old line can stay, and where the cursor is in it.
    let unchanged = old.filter(|old| old.terminal == terminal && !again);
    let Some((width, height)) = terminal.rows() else {
        if !unchanged.is_some_and(|old| (&*old.prompt, &*old.text, old.pos) == (line, text, pos)) {
            one_row(out, line, text, pos, terminal.columns())?;
        }
        return Ok(shown);
    };
    let place = match (unchanged, old) {
        (Some(old), _) => old.place,
        (None, None) => START,
        (None, Some(old)) => {
            let up = if again {
                old.place.cursor.row.saturating_sub(old.place.top)
            } else {
                rows_kept(old, width, height)
            };
            out.write_str("\r")?;
            out.go(Spot { row: up, col: 0 }, Spot::default())?;
            START
        }
    };
    let changed = unchanged
        .filter(|old| old.prompt == line)
        .and_then(|old| first_change(&old.text, text));

    // Where the cursor, the first change and the end go.
    let mut cursor = None;
    let mut change = None;
    let mut end = Spot::default();
    for placed in Walk::new(line, text, width, terminal.single) {
        if change.is_none() && placed.index >= changed {
            change = Some(end.next(width));
        }
        if cursor.is_none() && placed.index.is_some_and(|index| index >= pos) {
            cursor = Some(if placed.cells > 0 {
                placed.spot
            } else {
                end.next(width)
            });
        }
        end = placed.after;
    }
    let full = end.col == width;
    let end = end.next(width);
    let cursor = cursor.unwrap_or(end);
    let change = change.unwrap_or(end);
    let start = change.min(place.end);

    // Drawn to its end, the line scrolls the screen as far as it has to. When
    // the cursor's row or the change would not be on it, or the line has become
    // short enough to be seen whole, a screenful goes in place of the rows
    // already there instead.
    let top = place
        .top
        .max(end.row.saturating_add(1).saturating_sub(height));
    let mut from = place.cursor;
    let mut first = start;
    let mut stop = None;
    let mut erase = unchanged.is_none();
    shown.place = Place {
        cursor,
        end,
        top,
        whole: place.whole || place.top == 0,
    };
    let fits = place.top > 0 && end.row < height;
    if fits || start.row < place.top || cursor.row < top {
        let top = place
            .top
            .max(cursor.row.saturating_add(1).saturating_sub(height))
            .min(cursor.row)
            .min(end.row.saturating_add(1).saturating_sub(height));
        let last = end.row.min(top.saturating_add(height.saturating_sub(1)));
        // The bottom row's last cell stays empty when there is more below: a
        // terminal that wraps at once would scroll.
        stop = (last < end.row).then_some(Spot {
            row: last,
            col: width.saturating_sub(1),
        });
        if top == place.top && start.row >= top {
            shown.place.whole = place.whole || top == 0;
        } else {
            from.row = from.row.saturating_sub(place.top).saturating_add(top);
            first = Spot { row: top, col: 0 };
            erase = true;
            shown.place.whole = top == 0;
        }
        shown.place.top = top;
    }

    let mut at = first;
    let mut split = None;
    let mut moved = false;
    // Before drawing, so that a row above that wrapped into the old rows is
    // not joined to the new ones.
    if erase {
        out.go(from, first)?;
        out.write_str("\x1b[J")?;
        moved = true;
    }
    for placed in Walk::new(line, text, width, terminal.single) {
        // Of what has no width, the marks on the last character drawn are
        // there already.
        let there = if first == change {
            placed.index < changed
        } else {
            !moved && placed.cells == 0
        };
        if placed.spot < first || there {
            continue;
        }
        if stop.is_some_and(|stop| {
            placed.spot.row > stop.row
                || (placed.spot.row == stop.row
                    && placed.spot.col.saturating_add(placed.cells) > stop.col)
        }) {
            break;
        }
        if !moved {
            out.go(from, first)?;
            moved = true;
        }
        if placed.cells > 0 {
            if let Some(col) = split.take() {
                write!(out, "\r\x1b[{col}C")?;
            }
        }
        // A wide character the row has no room for: the terminal takes it to
        // the next one, over whatever stood here and there. The Linux console
        // splits it over both rows and is then a column behind.
        if placed.cells > 1 && placed.spot.row > at.row && at.col < width {
            out.write_str("\x1b[J")?;
            split = Some(placed.after.col).filter(|col| *col < width);
        }
        match placed.drawn {
            Drawn::Raw(sequence) => out.write_str(sequence)?,
            Drawn::Char(c) => out.write_char(c)?,
        }
        at = placed.after;
    }
    if let Some(col) = split {
        write!(out, "\r\x1b[{col}C")?;
    }
    // The bottom row has no room for the character that belongs there, and is
    // reached all the same.
    if stop.is_some_and(|stop| at.row < stop.row) && at.col < width {
        if !moved {
            out.go(from, first)?;
            moved = true;
        }
        for _ in at.col..width {
            out.write_str(" ")?;
        }
        at.col = width;
    }
    if at.col == width {
        out.write_str(" \r")?;
        at = at.next(width);
    }
    if !erase && at < place.end {
        if !moved {
            out.go(from, first)?;
            moved = true;
        }
        out.write_str("\x1b[J")?;
    }
    if stop.is_some() {
        shown.place.end = at;
    }
    shown.full = full && stop.is_none();
    out.go(if moved { at } else { from }, cursor)?;
    Ok(shown)
}

/// The line on one row, scrolled so that the cursor is on it.
fn one_row(out: &mut Out<'_>, prompt: &str, text: &str, pos: usize, width: u16) -> fmt::Result {
    out.write_str("\r")?;
    let col = visible(out, prompt, text, pos, width)?;
    out.write_str("\x1b[K\r")?;
    match col {
        0 => Ok(()),
        col => write!(out, "\x1b[{col}C"),
    }
}

#[cfg(test)]
#[path = "tests/line_draw_model.rs"]
pub mod model;
#[cfg(test)]
#[path = "tests/line_draw.rs"]
mod tests;
