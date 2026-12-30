//! Form controls as a page lays and paints them (td-web/DESIGN.md §10,
//! "Form controls"): an `input`, a `select` and a `textarea` are replaced
//! boxes (td-layout), each sized here from its attributes and the page's
//! font. Paint starts with the markup or a live snapshot and shows
//! the caller's edits over either.

use td_css::ComputedStyle;
use td_html::document::{Document, Namespace, NodeId};
use td_layout::block::IntrinsicSize;
use td_layout::inline::{FontMetrics, UNIT};
use td_math::f64 as math;

use crate::tree::Tree;

/// The widest `size`, `cols` and `rows` a control is laid at.
const MAX_CHARACTERS: u32 = 1000;
/// The most of a select's children and its groups' children looked at,
/// options or not, and of an option's children: work bounded however
/// many nodes a page puts there.
const MAX_SELECT_NODES: usize = 1024;
const MAX_OPTION_NODES: usize = 64;
/// The most scalars of a label measured or painted; a text field's
/// value has `MAX_FIELD`.
pub const MAX_LABEL: usize = 256;
/// The most scalars of an option's text read for its label, white space
/// that collapses to nothing among them.
const MAX_LABEL_SCAN: usize = 4 * MAX_LABEL;
/// A field's border and its padding across and down, in CSS px.
pub const BORDER: u32 = 1;
pub const FIELD_PADDING: (u32, u32) = (2, 1);
pub const BUTTON_PADDING: (u32, u32) = (6, 1);
/// A check box's or radio button's side, and a select's arrow's room.
pub const CHECK: u32 = 13;
pub const ARROW: u32 = 16;

/// Display state supplied by the owner of a live document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Public<'a> {
    Text(&'a str),
    Checkbox(bool),
}

/// What a control shows, from its markup or a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control<'a> {
    /// A one-line field: its value, else its placeholder, `size`
    /// characters wide; a password's value shown as bullets.
    Field {
        value: &'a str,
        placeholder: &'a str,
        size: u32,
        masked: bool,
    },
    /// A check box or radio button.
    Check { radio: bool, checked: bool },
    /// A button `input`: its label.
    Button { label: &'a str },
    /// A file input: `CHOOSE_FILE`, then the files the person chose
    /// (`State::file`), else `NO_FILE`.
    File,
    /// A drop-down list: the option it shows, if any.
    Select { chosen: Option<NodeId> },
    /// A text area: its text, else its placeholder, `cols` wide and
    /// `rows` high, its lines wrapped at its width unless `wrap=off`.
    Area {
        text: &'a str,
        placeholder: &'a str,
        cols: u32,
        rows: u32,
        wrap: bool,
    },
}

/// What a page's controls hold that their markup does not, as the person
/// changed them: a box checked or cleared, an option chosen, a field's
/// text typed and, focused, edited. A caller's;
/// none by default.
pub trait State: core::fmt::Debug {
    /// Whether check box or radio button `node` is checked, if changed.
    fn checked(&self, _tree: &Tree, _node: NodeId) -> Option<bool> {
        None
    }
    /// The option select `node` shows, if changed.
    fn chosen(&self, _document: &Document, _node: NodeId) -> Option<NodeId> {
        None
    }
    /// The text field `node` holds as the person typed it, if changed.
    fn typed(&self, _node: NodeId) -> Option<&str> {
        None
    }
    /// Validation applies maxlength and minlength only to user edits.
    /// A live value may also have come from a script.
    fn user_edit(&self, node: NodeId) -> bool {
        self.typed(node).is_some()
    }
    /// Text field `node`'s caret and selection, while it is edited.
    fn editing(&self, _node: NodeId) -> Option<Editing> {
        None
    }
    /// The `index`th file file input `node` holds as the person chose
    /// them, in the order chosen; none past the last, and none at all
    /// while none is chosen.
    fn file(&self, _node: NodeId, _index: usize) -> Option<ChosenFile<'_>> {
        None
    }
}

/// A file chosen for a file input: its name (no path), the type its
/// chooser gave it and its length. Its bytes stay where it was chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChosenFile<'a> {
    pub name: &'a str,
    pub media: &'a str,
    pub len: u64,
    /// Its input and its place there, by which its holder finds its bytes.
    pub at: (NodeId, usize),
}

/// The most files of one file input read, shown or sent.
pub const MAX_INPUT_FILES: usize = 1024;

/// A file input's choice as shown: how many files, and the first's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileChoice<'a> {
    pub count: usize,
    pub name: &'a str,
}

/// File input `node`'s choice as `state` holds it; none while none is
/// chosen. At most `MAX_INPUT_FILES` counted.
pub fn file_choice(state: &dyn State, node: NodeId) -> Option<FileChoice<'_>> {
    let first = state.file(node, 0)?;
    let count = 1
        + (1..MAX_INPUT_FILES)
            .take_while(|&index| state.file(node, index).is_some())
            .count();
    Some(FileChoice {
        count,
        name: first.name,
    })
}

/// A file input's button label, and what it shows with no file chosen.
pub const CHOOSE_FILE: &str = "Choose file";
pub const NO_FILE: &str = "No file chosen";
/// The room a file input keeps after its button for what it shows, in
/// the font's `0`s.
pub const FILE_ROOM: u32 = 20;

/// What a file input shows after its button, written into `digits` when
/// it is a count: the one file's name, `N files`, else `NO_FILE`.
pub fn file_shown<'a>(choice: Option<FileChoice<'a>>, digits: &'a mut [u8; 32]) -> &'a str {
    match choice {
        Some(FileChoice { count: 1, name }) => name,
        Some(FileChoice { count, .. }) if count > 1 => {
            let mut n = count;
            let mut at = digits.len();
            let suffix = b" files";
            at -= suffix.len();
            if let Some(tail) = digits.get_mut(at..) {
                tail.copy_from_slice(suffix);
            }
            while n > 0 && at > 0 {
                at -= 1;
                if let Some(d) = digits.get_mut(at) {
                    *d = b'0' + (n % 10) as u8;
                }
                n /= 10;
            }
            core::str::from_utf8(digits.get(at..).unwrap_or_default()).unwrap_or(NO_FILE)
        }
        _ => NO_FILE,
    }
}

/// A text field being edited: its caret and the selection's other end,
/// in scalar columns of its text, and whether a password's characters
/// are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Editing {
    pub caret: usize,
    pub anchor: Option<usize>,
    pub shown: bool,
}

/// The most bytes a text field's value holds as edited; the scalars a
/// field's measures walk.
pub const MAX_FIELD: usize = 4096;

/// The caret's width, in 1/64 CSS px: one CSS px.
pub const CARET: u32 = UNIT;

/// The most scalars of a field's value looked at for its text: what a
/// value of control characters costs a walk.
pub const MAX_FIELD_SCAN: usize = 4 * MAX_FIELD;

/// The most bytes a text area's text holds as edited; its measures walk
/// at most four times as many scalars.
pub const MAX_AREA: usize = 1 << 16;

/// `text`'s scalars a field keeps, at most `most` bytes of the first
/// `scan` scalars.
fn kept(text: &str, most: usize, scan: usize) -> impl Iterator<Item = char> + '_ {
    let mut bytes = 0usize;
    text.chars()
        .take(scan)
        .filter(|&c| field_keeps(c))
        .take_while(move |c| {
            bytes += c.len_utf8();
            bytes <= most
        })
}

/// A value's scalars as a text field holds them, the one rule paint, a
/// click and td-web's editor share: what one line and HTML's value
/// sanitization drop (control characters, line breaks among them, and
/// line and paragraph separators) passed by, at most `MAX_FIELD` bytes
/// kept of the first `MAX_FIELD_SCAN` scalars.
pub fn field_scalars(value: &str) -> impl Iterator<Item = char> + '_ {
    kept(value, MAX_FIELD, MAX_FIELD_SCAN)
}

/// Whether a text field keeps scalar `c`: not a control character nor a
/// line or paragraph separator.
pub fn field_keeps(c: char) -> bool {
    !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}')
}

/// The most scalars of a text area's text its editor's rule looks at.
pub const MAX_AREA_SCAN: usize = 4 * MAX_AREA;

/// A text area's scalars as its editor holds them, the rule its paint
/// while edited and a click share (`area_lines`): each line's as a field
/// keeps them, the line breaks (`\n`) between, at most `MAX_AREA` bytes
/// of the first `MAX_AREA_SCAN` scalars.
pub fn area_scalars(text: &str) -> impl Iterator<Item = char> + '_ {
    let mut bytes = 0usize;
    text.chars()
        .take(MAX_AREA_SCAN)
        .filter(|&c| c == '\n' || field_keeps(c))
        .take_while(move |c| {
            bytes += c.len_utf8();
            bytes <= MAX_AREA
        })
}

/// One line of a text control as it shows: its text, a password's as
/// bullets, its scalars those `kept` keeps to `most` bytes of its first
/// `scan`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shown<'a> {
    pub text: &'a str,
    pub masked: bool,
    pub most: usize,
    pub scan: usize,
}

impl<'a> Shown<'a> {
    /// A one-line field's value.
    pub fn field(text: &'a str, masked: bool) -> Self {
        Self {
            text,
            masked,
            most: MAX_FIELD,
            scan: MAX_FIELD_SCAN,
        }
    }

    /// A text area's line, between its line breaks, as its markup shows
    /// it unedited: each line bounded as the whole text is while edited.
    pub fn line(text: &'a str) -> Self {
        Self {
            text,
            masked: false,
            most: MAX_AREA,
            scan: MAX_AREA_SCAN,
        }
    }

    /// Its scalars, as shown: a masked one's as bullets.
    pub fn scalars(self) -> impl Iterator<Item = char> + 'a {
        let masked = self.masked;
        kept(self.text, self.most, self.scan).map(move |c| if masked { '•' } else { c })
    }

    /// The most scalars of its text a walk looks at.
    pub fn scan(self) -> usize {
        self.text.len().min(self.scan)
    }

    /// The width of its first `columns` scalars as shown, in 1/64 CSS
    /// px.
    pub fn advance(
        self,
        measure: &mut dyn FontMetrics,
        style: &ComputedStyle,
        columns: usize,
    ) -> u32 {
        self.scalars()
            .take(columns)
            .fold(0u32, |sum, c| sum.saturating_add(measure.advance(style, c)))
    }

    /// How far it is scrolled left, in 1/64 CSS px, its caret at `caret`
    /// and `room` across for it: none while the caret fits, else so far
    /// that it stands at the right edge.
    pub fn scroll(
        self,
        measure: &mut dyn FontMetrics,
        style: &ComputedStyle,
        caret: usize,
        room: u32,
    ) -> u32 {
        let at = self.advance(measure, style, caret);
        at.saturating_add(CARET).saturating_sub(room)
    }

    /// The column nearest `x` along it, in 1/64 CSS px from its first
    /// scalar's left edge: where a click puts the caret.
    pub fn column(self, measure: &mut dyn FontMetrics, style: &ComputedStyle, x: u32) -> usize {
        let mut left = 0u32;
        let mut column = 0;
        for c in self.scalars() {
            let advance = measure.advance(style, c);
            if x < left.saturating_add(advance / 2) {
                return column;
            }
            left = left.saturating_add(advance);
            column += 1;
        }
        column
    }

    /// Its first column whose right edge lies past `scroll`, with its
    /// left edge, in 1/64 CSS px: where drawing it scrolled starts.
    pub fn first(
        self,
        measure: &mut dyn FontMetrics,
        style: &ComputedStyle,
        scroll: u32,
    ) -> (usize, u32) {
        let mut left = 0u32;
        let mut column = 0;
        for c in self.scalars() {
            let right = left.saturating_add(measure.advance(style, c));
            if right > scroll {
                return (column, left);
            }
            left = right;
            column += 1;
        }
        (column, left)
    }
}

/// The room across a text control's box `width` CSS px wide leaves its
/// text, in 1/64 CSS px.
pub fn text_room(width: f64) -> u32 {
    let inset = f64::from(BORDER + FIELD_PADDING.0);
    ((width - 2.0 * inset).max(0.0) * f64::from(UNIT)) as u32
}

/// `x` CSS px from a text control's box's left, from its text's left, in
/// 1/64 CSS px.
fn along(x: f64) -> u32 {
    let inset = f64::from(BORDER + FIELD_PADDING.0);
    ((x - inset).max(0.0) * f64::from(UNIT)) as u32
}

/// The column a click puts a field's caret at: `x` CSS px from the left
/// of its box `width` CSS px wide, its text scrolled as paint scrolls it
/// for the caret at `caret`.
pub fn field_hit(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    masked: bool,
    caret: usize,
    (width, x): (f64, f64),
) -> usize {
    let shown = Shown::field(text, masked);
    let scroll = shown.scroll(measure, style, caret, text_room(width));
    shown.column(measure, style, along(x).saturating_add(scroll))
}

/// A text area's lines as its editor holds them (`area_scalars`), each
/// with the column of its text it starts at and its count of scalars:
/// the text's lines between line breaks, the bytes and scalars looked
/// at counted across them, so no line is past what the editor holds and
/// none after the one its bounds cut. A walk of them looks at most at
/// `MAX_AREA_SCAN` scalars of the text, what its caller charges.
pub(crate) fn area_lines(text: &str) -> AreaLines<'_> {
    AreaLines {
        lines: text.split('\n'),
        start: 0,
        bytes: MAX_AREA,
        scan: MAX_AREA_SCAN,
        done: false,
    }
}

/// `area_lines`' walk.
pub(crate) struct AreaLines<'a> {
    lines: core::str::Split<'a, char>,
    start: usize,
    /// The bytes and scalars `area_scalars` has left to keep and look at.
    bytes: usize,
    scan: usize,
    done: bool,
}

impl<'a> Iterator for AreaLines<'a> {
    type Item = (usize, Shown<'a>, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let text = self.lines.next()?;
        let shown = Shown {
            text,
            masked: false,
            most: self.bytes,
            scan: self.scan,
        };
        // What `shown.scalars()` keeps and looks at, and whether its
        // bounds cut it, in one walk.
        let (mut looked, mut bytes, mut count, mut cut) = (0, 0, 0, false);
        for c in text.chars() {
            if looked >= self.scan {
                cut = true;
                break;
            }
            looked += 1;
            if field_keeps(c) {
                if bytes + c.len_utf8() > self.bytes {
                    cut = true;
                    break;
                }
                bytes += c.len_utf8();
                count += 1;
            }
        }
        let at = self.start;
        // The break after it, a byte and a scalar, if the bounds keep it.
        self.scan -= looked;
        self.bytes -= bytes;
        if cut || self.scan == 0 || self.bytes == 0 {
            self.done = true;
        } else {
            self.scan -= 1;
            self.bytes -= 1;
            self.start = at + count + 1;
        }
        Some((at, shown, count))
    }
}

/// How many lines a text area's box `height` CSS px high shows whole,
/// lines `line` 1/64 CSS px apart, at least one; and how many it draws,
/// the last perhaps in part.
pub fn area_rows(height: f64, line: u32) -> (usize, usize) {
    let inset = f64::from(BORDER + FIELD_PADDING.1);
    let inner = (height - 2.0 * inset).max(0.0) * f64::from(UNIT);
    let line = f64::from(line.max(1));
    let whole = ((inner / line) as usize).max(1);
    (whole, (math::ceil(inner / line) as usize).max(whole))
}

/// How a text area edited with its caret at `caret` is scrolled, `rows`
/// whole rows and `room` 1/64 CSS px across in sight, its lines wrapped
/// at `room` when `wrap`: its first row shown and how far its rows are
/// scrolled left (none when wrapped; else its caret's line's scroll, as a
/// field's), so that the caret is in sight. A walk of its rows.
pub fn area_view(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    caret: usize,
    (rows, room): (usize, u32),
    wrap: bool,
) -> (usize, u32) {
    let mut walk = AreaRows::edited(text, wrap.then_some(room));
    let mut last = None;
    while let Some(row) = walk.next(measure, style) {
        last = Some((walk.index, row));
        if row.holds(caret) {
            break;
        }
    }
    let Some((index, row)) = last else {
        return (0, 0);
    };
    let first = index.saturating_sub(rows.saturating_sub(1));
    let scroll = if wrap {
        0
    } else {
        row.shown()
            .scroll(measure, style, caret.saturating_sub(row.start), room)
    };
    (first, scroll)
}

/// The column a click puts a text area's caret at: `(x, y)` CSS px from
/// its box's top left, the box `(width, height)`, its rows wrapped and
/// scrolled as paint draws them for the caret at `caret`; a click below
/// the rows drawn is on the last of them, and one past a wrapped row's
/// end before its last scalar, the next row's start being that row's.
pub fn area_hit(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    (text, caret, wrap): (&str, usize, bool),
    (width, height): (f64, f64),
    (x, y): (f64, f64),
) -> usize {
    let line = measure.line(style).height.max(1);
    let (rows, drawn) = area_rows(height, line);
    let room = text_room(width);
    let (first, scroll) = area_view(measure, style, text, caret, (rows, room), wrap);
    let inset = f64::from(BORDER + FIELD_PADDING.1);
    let down = ((y - inset).max(0.0) * f64::from(UNIT) / f64::from(line)) as usize;
    let wanted = first.saturating_add(down.min(drawn.saturating_sub(1)));
    let mut walk = AreaRows::edited(text, wrap.then_some(room));
    let mut at = None;
    while let Some(row) = walk.next(measure, style) {
        at = Some(row);
        if walk.index >= wanted {
            break;
        }
    }
    let Some(row) = at else {
        return 0;
    };
    let column = row
        .shown()
        .column(measure, style, along(x).saturating_add(scroll));
    row.start + row.clamp(column)
}

/// A caret's move by the rows a text area shows: to the row above or
/// below, keeping its place across, or to its row's start or end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AreaStep {
    Up,
    Down,
    Home,
    End,
}

/// Where `step` takes a text area's caret from `caret`, its lines
/// wrapped at `room` 1/64 CSS px: the row above or below at the caret's
/// place across, the text's start or end from its first or last row,
/// and its row's start or end (a wrapped row's end before its last
/// scalar, the next row's start being that row's).
pub fn area_step(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    (text, caret): (&str, usize),
    room: u32,
    step: AreaStep,
) -> usize {
    let mut walk = AreaRows::edited(text, Some(room));
    let (mut before, mut here, mut after) = (None, None, None);
    let mut end = 0;
    while let Some(row) = walk.next(measure, style) {
        end = row.start + row.count;
        if here.is_some() {
            after = Some(row);
            break;
        }
        if row.holds(caret) {
            here = Some(row);
        } else {
            before = Some(row);
        }
    }
    let Some(here) = here else {
        return caret;
    };
    let across = |measure: &mut dyn FontMetrics, row: Row<'_>| {
        let x = here
            .shown()
            .advance(measure, style, caret.saturating_sub(here.start));
        row.start + row.clamp(row.shown().column(measure, style, x))
    };
    match step {
        AreaStep::Home => here.start,
        AreaStep::End => here.start + here.clamp(here.count),
        AreaStep::Up => before.map_or(0, |row| across(measure, row)),
        AreaStep::Down => after.map_or(end, |row| across(measure, row)),
    }
}

/// One row a text area shows: a run of its line's text, at column
/// `start` of the area's text, `count` scalars, and whether it ends its
/// line (a wrapped row's end column is the next row's start).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Row<'a> {
    pub text: &'a str,
    pub start: usize,
    pub count: usize,
    pub last: bool,
}

impl<'a> Row<'a> {
    /// Its text as a line shows it: every scalar of it a field keeps.
    pub fn shown(self) -> Shown<'a> {
        Shown {
            text: self.text,
            masked: false,
            most: self.text.len(),
            scan: self.text.len(),
        }
    }

    /// Whether the caret at text column `caret` stands on it.
    pub fn holds(self, caret: usize) -> bool {
        let end = self.start + self.count;
        (self.start..end).contains(&caret) || self.last && caret == end
    }

    /// A column of it as the caret may stand on it: a wrapped row's end
    /// is the next row's start, so before its last scalar.
    pub fn clamp(self, column: usize) -> usize {
        if self.last || self.count == 0 {
            column.min(self.count)
        } else {
            column.min(self.count - 1)
        }
    }
}

/// The lines an `AreaRows` wraps: the editor's (`area_lines`), or an
/// unedited area's markup, each line bounded alone (`Shown::line`).
enum Lines<'a> {
    Edited(AreaLines<'a>),
    Markup(core::str::Split<'a, char>),
}

/// A line being wrapped: its text, its column in the area's text, and
/// where its next row starts, in bytes and columns, with the scalars
/// looked at and the bytes kept before it, so its bounds hold across
/// rows.
#[derive(Clone, Copy)]
struct Wrapping<'a> {
    shown: Shown<'a>,
    start: usize,
    byte: usize,
    column: usize,
    looked: usize,
    bytes: usize,
}

/// A walk of a text area's rows: each line, wrapped at `room` 1/64 CSS
/// px if any, after the last space that fits, or before the scalar that
/// does not if none does, a row holding one scalar at least and spaces
/// never starting one. A scalar is measured once, or twice when its
/// word is carried to the next row, a scalar's work its caller charges
/// for the row it ends in. Not an `Iterator`: its `next`
/// borrows the caller's measure for the step alone.
pub(crate) struct AreaRows<'a> {
    lines: Lines<'a>,
    room: Option<u32>,
    line: Option<Wrapping<'a>>,
    /// The column the next markup line starts at.
    next_start: usize,
    /// The row last given, from 0.
    pub index: usize,
    given: bool,
}

impl<'a> AreaRows<'a> {
    /// The rows of the lines an editor holds of `text` (`area_lines`).
    pub fn edited(text: &'a str, room: Option<u32>) -> Self {
        Self::of(Lines::Edited(area_lines(text)), room)
    }

    /// The rows of an unedited area's markup `text`.
    pub fn markup(text: &'a str, room: Option<u32>) -> Self {
        Self::of(Lines::Markup(text.split('\n')), room)
    }

    fn of(lines: Lines<'a>, room: Option<u32>) -> Self {
        Self {
            lines,
            room,
            line: None,
            next_start: 0,
            index: 0,
            given: false,
        }
    }

    pub fn next(
        &mut self,
        measure: &mut dyn FontMetrics,
        style: &ComputedStyle,
    ) -> Option<Row<'a>> {
        let mut line = match self.line.take() {
            Some(line) => line,
            None => {
                let (start, shown) = match &mut self.lines {
                    Lines::Edited(lines) => lines.next().map(|(start, shown, _)| (start, shown))?,
                    Lines::Markup(lines) => (self.next_start, Shown::line(lines.next()?)),
                };
                Wrapping {
                    shown,
                    start,
                    byte: 0,
                    column: 0,
                    looked: 0,
                    bytes: 0,
                }
            }
        };
        let (byte, column) = (line.byte, line.column);
        let last = wrap_row(measure, style, &mut line, self.room);
        if last {
            self.next_start = line.start + line.column + 1;
        } else {
            self.line = Some(line);
        }
        if self.given {
            self.index += 1;
        }
        self.given = true;
        Some(Row {
            text: line.shown.text.get(byte..line.byte).unwrap_or(""),
            start: line.start + column,
            count: line.column - column,
            last,
        })
    }
}

/// Walks `line`'s next row, `room` 1/64 CSS px wide if any, leaving
/// `line` where it ends (the next row's start): whether it ends the
/// line. The scalars it keeps are `line.shown.scalars()`'s.
fn wrap_row(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    line: &mut Wrapping<'_>,
    room: Option<u32>,
) -> bool {
    let (from, first) = (line.byte, line.column);
    let shown = line.shown;
    let mut x = 0u32;
    // The last place after a space, as `line` would be there.
    let mut space: Option<Wrapping<'_>> = None;
    for (offset, c) in shown.text.get(from..).unwrap_or("").char_indices() {
        if line.looked >= shown.scan {
            return true;
        }
        if field_keeps(c) {
            if line.bytes + c.len_utf8() > shown.most {
                return true;
            }
            // Unwrapped, a row is its line: nothing to measure.
            let advance = match room {
                Some(_) => measure.advance(style, c),
                None => 0,
            };
            if let Some(room) = room {
                if c != ' ' && line.column > first && x.saturating_add(advance) > room {
                    if let Some(after) = space.filter(|s| s.column > first) {
                        *line = after;
                    }
                    return false;
                }
            }
            line.bytes += c.len_utf8();
            line.column += 1;
            x = x.saturating_add(advance);
        }
        line.looked += 1;
        line.byte = from + offset + c.len_utf8();
        if c == ' ' {
            space = Some(*line);
        }
    }
    true
}

/// No control changed: each as its markup gives it.
#[derive(Debug)]
pub struct Unchanged;

impl State for Unchanged {}

impl Control<'_> {
    /// The control `node` as `state` holds it.
    pub fn with(self, tree: &Tree, node: NodeId, state: &dyn State) -> Self {
        match self {
            Control::Check { radio, checked } => Control::Check {
                radio,
                checked: state.checked(tree, node).unwrap_or(checked),
            },
            Control::Select { chosen } => Control::Select {
                chosen: state.chosen(tree.document(), node).or(chosen),
            },
            other => other,
        }
    }
}

/// The option of select `node` after `from` (`forward`) or before it,
/// passing by disabled ones, itself or by its group; from none, the
/// first or the last. None past either end: a select does not wrap.
pub fn step_option(
    document: &Document,
    node: NodeId,
    from: Option<NodeId>,
    forward: bool,
) -> Option<NodeId> {
    let enabled = |&(id, group): &(NodeId, bool)| !group && !has(document, id, "disabled");
    let mut previous = None;
    let mut passed = from.is_none();
    for (id, group) in options(document, node) {
        if Some(id) == from {
            if !forward {
                return previous;
            }
            passed = true;
            continue;
        }
        if !enabled(&(id, group)) {
            continue;
        }
        if forward && passed {
            return Some(id);
        }
        previous = Some(id);
    }
    // Backward from none: the last enabled one.
    (!forward && from.is_none()).then_some(previous).flatten()
}

/// Where a form's entries go: each a name's scalars and its value, the
/// sink refusing one to stop the rest.
pub type EntrySink<'a, E> =
    dyn FnMut(&mut dyn Iterator<Item = char>, Value<'_>) -> Result<(), E> + 'a;

/// An entry's value (HTML's entry list): text, or a file input's file,
/// none while none is chosen (HTML's empty `File` of no name, typed
/// `application/octet-stream`).
pub enum Value<'a> {
    Text(&'a mut dyn Iterator<Item = char>),
    File(Option<ChosenFile<'a>>),
}

/// What a form's entries held that a submission must say before it goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entries {
    /// A password field with a value is among them.
    pub password: bool,
    /// At least one chosen file contributes its name, even if empty.
    pub chosen: bool,
}

/// The controls form `form` owns (HTML §4.10.17.3), in tree order, each
/// with whether a `datalist` bars it from submission: an `input`,
/// `button`, `select` or `textarea` it holds with no `form` attribute,
/// a nested form's and any subtree not HTML passed by (nothing inside a
/// drawing is the page's, td-page/DESIGN.md "An inline drawing written
/// out"), and one
/// anywhere whose `form` attribute names it (`Tree::named`). A form the
/// tree does not rank (in a template's content) owns none. One walk of
/// its subtree and one of the tree's named controls.
pub fn owned(tree: &Tree, form: NodeId) -> Owned<'_> {
    let ranked = tree.rank(form) != crate::tree::NONE;
    Owned {
        tree,
        form,
        at: tree.next(form, false).filter(|_| ranked),
        last: tree.rank(tree.last_within(form)),
        datalist: None,
        named: if ranked { 0 } else { tree.named().len() },
        held: None,
    }
}

/// `owned`'s walk: its subtree's controls merged with the named ones by
/// their place in tree order.
pub struct Owned<'a> {
    tree: &'a Tree,
    form: NodeId,
    /// The subtree walk's next node, and the rank its subtree ends at.
    at: Option<NodeId>,
    last: u32,
    /// The rank the `datalist` the walk is in ends at.
    datalist: Option<u32>,
    /// The next of the tree's named controls to look at.
    named: usize,
    /// The subtree walk's next control, found and not yet given.
    held: Option<(NodeId, bool)>,
}

impl Owned<'_> {
    /// The subtree's next control that names no form.
    fn walk(&mut self) -> Option<(NodeId, bool)> {
        let tree = self.tree;
        let document = tree.document();
        while let Some(id) = self.at {
            let rank = tree.rank(id);
            if rank > self.last {
                self.at = None;
                break;
            }
            if self.datalist.is_some_and(|end| rank > end) {
                self.datalist = None;
            }
            let Some(element) = document.node(id).and_then(|n| n.element()) else {
                self.at = tree.next(id, false);
                continue;
            };
            let tag = element.name.as_str();
            if element.namespace != Namespace::Html || tag == "form" {
                self.at = tree.next(id, true);
                continue;
            }
            self.at = tree.next(id, false);
            if tag == "datalist" && self.datalist.is_none() {
                self.datalist = Some(tree.rank(tree.last_within(id)));
            }
            let control = matches!(tag, "input" | "button" | "select" | "textarea");
            if control && tree.named_owner(id).is_none() {
                return Some((id, self.datalist.is_some()));
            }
        }
        None
    }

    /// The next named control the form owns, not taken.
    fn named(&mut self) -> Option<crate::tree::Named> {
        let named = self.tree.named();
        while let Some(&n) = named.get(self.named) {
            if n.owner == Some(self.form) {
                return Some(n);
            }
            self.named += 1;
        }
        None
    }
}

impl Iterator for Owned<'_> {
    type Item = (NodeId, bool);

    fn next(&mut self) -> Option<(NodeId, bool)> {
        if self.held.is_none() {
            self.held = self.walk();
        }
        let named = self.named();
        match (self.held, named) {
            (Some((id, _)), Some(n)) if n.rank < self.tree.rank(id) => {
                self.named += 1;
                Some((n.node, n.barred))
            }
            (Some(held), _) => {
                self.held = None;
                Some(held)
            }
            (None, Some(n)) => {
                self.named += 1;
                Some((n.node, n.barred))
            }
            (None, None) => None,
        }
    }
}

/// Form `form`'s entry list (HTML §4.10.21.4, "constructing the entry
/// list"), each entry handed to `out` as a name and a value's scalars:
/// the submittable elements it owns (`owned`), in tree order, each as
/// the person left it (`state`) else as its markup gives it. Passed by:
/// a control in a `datalist`; a disabled control; one with no name, but
/// an image button; a button other than `submitter`; a check box or
/// radio not checked; an option disabled, itself or by its group. A
/// check box or radio sends its `value` or `on`; a select its chosen
/// option's `value` or text (the person's choice where they made one,
/// else a `multiple` one each option its markup selects); an image
/// button `x` and `y` of 0, prefixed by its name; a file input each file
/// the person chose (`State::file`), at most `MAX_INPUT_FILES`, else one
/// entry of no file; a hidden input named `_charset_` `UTF-8`; a text
/// area the text the person left it, else its markup's; any other input
/// its value as its editor holds it (`field_scalars`). Every name and
/// text value has its line breaks as CR LF, a file as chosen. A form the
/// tree does not rank sends nothing.
pub fn form_entries<E>(
    tree: &Tree,
    form: NodeId,
    submitter: Option<NodeId>,
    state: &dyn State,
    sink: &mut EntrySink<'_, E>,
) -> Result<Entries, E> {
    let document = tree.document();
    let mut entries = Entries::default();
    // Each entry's name and value with every line break as CR LF (HTML's
    // "create an entry").
    let mut out = |name: &mut dyn Iterator<Item = char>, value: Value<'_>| match value {
        Value::Text(value) => sink(&mut Crlf::new(name), Value::Text(&mut Crlf::new(value))),
        file @ Value::File(_) => sink(&mut Crlf::new(name), file),
    };
    for (id, barred) in owned(tree, form) {
        let Some(element) = document.node(id).and_then(|n| n.element()) else {
            continue;
        };
        let tag = element.name.as_str();
        if barred || disabled(tree, id) {
            continue;
        }
        let name = element.attribute("name").unwrap_or("");
        let kind = element.attribute("type").unwrap_or("");
        let is = |k: &str| kind.eq_ignore_ascii_case(k);
        let submits = submitter == Some(id);
        if tag == "input" && is("image") {
            // The point clicked is not kept: `x` and `y` of 0, as for a
            // button pressed by a key.
            if submits {
                for axis in ["x", "y"] {
                    let dot = if name.is_empty() { "" } else { "." };
                    let mut key = name.chars().chain(dot.chars()).chain(axis.chars());
                    out(&mut key, Value::Text(&mut "0".chars()))?;
                }
            }
            continue;
        }
        if name.is_empty() {
            continue;
        }
        let value = element.attribute("value");
        match tag {
            "button" => {
                if submits && self::submits(document, id) {
                    out(
                        &mut name.chars(),
                        Value::Text(&mut value.unwrap_or("").chars()),
                    )?;
                }
            }
            "select" => {
                // The person's choice, where they made one, as the select
                // shows it; else its markup's: each option a `multiple`
                // one selects, or the one a single one shows. An option
                // disabled, itself or by its group, is never sent.
                let person = state.chosen(document, id);
                if person.is_none() && element.attribute("multiple").is_some() {
                    for (option, group) in options(document, id) {
                        if has(document, option, "selected")
                            && !group
                            && !has(document, option, "disabled")
                        {
                            out(
                                &mut name.chars(),
                                Value::Text(&mut option_value(document, option)),
                            )?;
                        }
                    }
                } else {
                    let chosen = person.or_else(|| chosen(document, id));
                    if let Some(option) = chosen.filter(|&o| !option_disabled(document, o)) {
                        out(
                            &mut name.chars(),
                            Value::Text(&mut option_value(document, option)),
                        )?;
                    }
                }
            }
            "textarea" => {
                let markup = document
                    .children(id)
                    .find_map(|(_, child)| child.text())
                    .unwrap_or("");
                let text = state.typed(id).unwrap_or(markup);
                out(&mut name.chars(), Value::Text(&mut text.chars()))?;
            }
            _ if is("submit") || is("reset") || is("button") => {
                if submits && is("submit") {
                    out(
                        &mut name.chars(),
                        Value::Text(&mut value.unwrap_or("").chars()),
                    )?;
                }
            }
            _ if is("checkbox") || is("radio") => {
                let markup = element.attribute("checked").is_some();
                if state.checked(tree, id).unwrap_or(markup) {
                    out(
                        &mut name.chars(),
                        Value::Text(&mut value.unwrap_or("on").chars()),
                    )?;
                }
            }
            _ if is("file") => {
                let mut files = (0..MAX_INPUT_FILES).map_while(|index| state.file(id, index));
                match files.next() {
                    None => out(&mut name.chars(), Value::File(None))?,
                    Some(first) => {
                        entries.chosen = true;
                        for file in core::iter::once(first).chain(files) {
                            out(&mut name.chars(), Value::File(Some(file)))?;
                        }
                    }
                }
            }
            _ if is("hidden") => {
                if name.eq_ignore_ascii_case("_charset_") && value.is_none_or(str::is_empty) {
                    out(&mut name.chars(), Value::Text(&mut "UTF-8".chars()))?;
                } else {
                    out(
                        &mut name.chars(),
                        Value::Text(&mut value.unwrap_or("").chars()),
                    )?;
                }
            }
            _ => {
                let text = state.typed(id).unwrap_or(value.unwrap_or(""));
                if is("password") && field_scalars(text).next().is_some() {
                    entries.password = true;
                }
                out(&mut name.chars(), Value::Text(&mut field_scalars(text)))?;
            }
        }
    }
    Ok(entries)
}

/// Whether `node` is a submit button: an `input` of type `submit` or
/// `image`, or a `button` whose type is `submit` or none or unknown.
pub fn submits(document: &Document, node: NodeId) -> bool {
    press(document, node) == Some(Press::Submit)
}

/// How `Enter` in a field of form `form` submits it (HTML §4.10.21.2,
/// "implicit submission"): by its default button, the first submit
/// button it owns (`owned`) in tree order, which, disabled, submits
/// nothing; else by itself when it owns at most one field that blocks
/// implicit submission (a text, search, URL, telephone, email,
/// password, date, time or number input). None: `Enter` does nothing,
/// as in a form the tree does not rank.
pub fn implicit(tree: &Tree, form: NodeId) -> Option<Option<NodeId>> {
    let document = tree.document();
    if tree.rank(form) == crate::tree::NONE {
        return None;
    }
    let mut blocking = 0usize;
    for (id, _) in owned(tree, form) {
        if submits(document, id) {
            return (!disabled(tree, id)).then_some(Some(id));
        }
        let element = document.node(id).and_then(|n| n.element());
        let blocks = element.is_some_and(|e| {
            let kind = e.attribute("type").unwrap_or("");
            let is = |k: &str| kind.eq_ignore_ascii_case(k);
            e.name == "input"
                && ![
                    "hidden", "checkbox", "radio", "file", "range", "color", "reset", "button",
                ]
                .iter()
                .any(|k| is(k))
        });
        blocking += usize::from(blocks);
    }
    (blocking <= 1).then_some(None)
}

/// `scalars` with every line break as CR LF, as an entry's text is: for
/// a file's name, which an encoding sends as a pair's value.
pub fn crlf<'a>(scalars: &'a mut dyn Iterator<Item = char>) -> impl Iterator<Item = char> + 'a {
    Crlf::new(scalars)
}

/// Scalars with every line break, a lone CR, a lone LF or a CR LF, as
/// CR LF.
struct Crlf<'a> {
    inner: core::iter::Peekable<&'a mut dyn Iterator<Item = char>>,
    lf: bool,
}

impl<'a> Crlf<'a> {
    fn new(inner: &'a mut dyn Iterator<Item = char>) -> Self {
        Self {
            inner: inner.peekable(),
            lf: false,
        }
    }
}

impl Iterator for Crlf<'_> {
    type Item = char;
    fn next(&mut self) -> Option<char> {
        if core::mem::take(&mut self.lf) {
            return Some('\n');
        }
        let c = self.inner.next()?;
        match c {
            '\r' => {
                self.inner.next_if_eq(&'\n');
                self.lf = true;
                Some('\r')
            }
            '\n' => {
                self.lf = true;
                Some('\r')
            }
            other => Some(other),
        }
    }
}

/// Whether option `option` is disabled, itself or by its `optgroup`
/// (HTML §4.10.10).
fn option_disabled(document: &Document, option: NodeId) -> bool {
    has(document, option, "disabled")
        || document
            .node(option)
            .and_then(|n| n.parent())
            .is_some_and(|parent| {
                named(document, parent, "optgroup") && has(document, parent, "disabled")
            })
}

/// An option's submitted value: its `value` attribute, else its text.
pub(crate) fn option_value(document: &Document, option: NodeId) -> impl Iterator<Item = char> + '_ {
    let value = document
        .node(option)
        .and_then(|n| n.element())
        .and_then(|e| e.attribute("value"));
    let text = value
        .is_none()
        .then(|| option_text(document, option, MAX_FIELD_SCAN));
    value
        .into_iter()
        .flat_map(str::chars)
        .chain(text.into_iter().flatten())
}

/// The deepest a form owner is looked for above a control.
const MAX_OWNER_DEPTH: usize = 1024;

/// The form `node` belongs to (HTML §4.10.17.3): the one its `form`
/// attribute names, or none when that names no form (`Tree::named`);
/// else its nearest `form` ancestor, looked for at most
/// `MAX_OWNER_DEPTH` up; none outside any.
pub fn form_owner(tree: &Tree, node: NodeId) -> Option<NodeId> {
    if let Some(owner) = tree.named_owner(node) {
        return owner;
    }
    let document = tree.document();
    let mut at = document.node(node)?.parent();
    for _ in 0..MAX_OWNER_DEPTH {
        let id = at?;
        if named(document, id, "form") {
            return Some(id);
        }
        at = document.node(id)?.parent();
    }
    None
}

/// Whether `node` is an element `control` gives a control for, found
/// without reading its options or text.
pub fn is_control(document: &Document, node: NodeId) -> bool {
    document
        .node(node)
        .and_then(|n| n.element())
        .is_some_and(|e| {
            let hidden = || {
                e.attribute("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"))
            };
            e.namespace == Namespace::Html
                && match e.name.as_str() {
                    "input" => !hidden(),
                    "select" | "textarea" => true,
                    _ => false,
                }
        })
}

/// Whether `node` is an HTML `button` element: td-page's sheet lays it as
/// an inline-block, not replaced, but the focus ring holds it as it holds
/// a control.
pub fn is_button(document: &Document, node: NodeId) -> bool {
    named(document, node, "button")
}

/// Whether `node` is one the focus ring holds as a control: a control
/// `control` gives, or a `button` element.
pub fn ringed(document: &Document, node: NodeId) -> bool {
    is_control(document, node) || is_button(document, node)
}

/// What pressing a button does (HTML §4.10.6, §4.10.5.1.18–21).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    /// Submits its form by it: a submit or image `input`, or a `button`
    /// whose type is `submit`, none or unknown.
    Submit,
    /// Resets its form: a reset `input` or `button`.
    Reset,
    /// Nothing: a plain button `input` or a `button` of type `button`.
    Nothing,
}

/// What pressing `node` does, if it is a button: none for any other
/// element, a file chooser's among them.
pub fn press(document: &Document, node: NodeId) -> Option<Press> {
    let element = document
        .node(node)?
        .element()
        .filter(|e| e.namespace == Namespace::Html)?;
    let kind = element.attribute("type");
    let is = |k: &str| kind.is_some_and(|t| t.eq_ignore_ascii_case(k));
    match element.name.as_str() {
        "input" if is("submit") || is("image") => Some(Press::Submit),
        "input" if is("reset") => Some(Press::Reset),
        "input" if is("button") => Some(Press::Nothing),
        "button" if is("reset") => Some(Press::Reset),
        "button" if is("button") => Some(Press::Nothing),
        "button" => Some(Press::Submit),
        _ => None,
    }
}

/// Whether control `node` is disabled, so takes neither focus nor input
/// (HTML §4.10.18.5): its own `disabled`, or a disabled `fieldset` above
/// it unless it lies in that fieldset's first `legend` child, which the
/// tree found in its one walk (`Tree::fieldset_disabled`): no ancestor
/// or sibling is looked at here, so layout and paint may ask it of every
/// control.
pub fn disabled(tree: &Tree, node: NodeId) -> bool {
    has(tree.document(), node, "disabled") || tree.fieldset_disabled(node)
}

/// Whether radio buttons `a` and `b` are one group, so checking one
/// clears the other: the same non-empty `name`, as written, and the same
/// form, or none (HTML §4.10.5.1.16). A radio with no name is alone.
pub fn same_group(tree: &Tree, a: NodeId, b: NodeId) -> bool {
    let document = tree.document();
    match (radio_name(document, a), radio_name(document, b)) {
        (Some(x), Some(y)) => {
            x == y
                && document.shadow_scope(a) == document.shadow_scope(b)
                && form_owner(tree, a) == form_owner(tree, b)
        }
        _ => false,
    }
}

/// The `name` of HTML radio button `node`, if it has a non-empty one: a
/// radio with none is in no group.
pub fn radio_name(document: &Document, node: NodeId) -> Option<&str> {
    let element = document.node(node)?.element()?;
    let radio = element.namespace == Namespace::Html
        && element.name == "input"
        && element
            .attribute("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("radio"));
    element
        .attribute("name")
        .filter(|name| radio && !name.is_empty())
}

/// The control `node` is, if it is one td-layout lays as replaced.
pub fn control(document: &Document, node: NodeId) -> Option<Control<'_>> {
    let element = document.node(node)?.element()?;
    if element.namespace != Namespace::Html {
        return None;
    }
    let attribute = |name| element.attribute(name).unwrap_or("");
    match element.name.as_str() {
        "input" => {
            // An enumerated attribute, matched in any case and never
            // trimmed: ` hidden ` is no type, so a text field.
            let kind = attribute("type");
            let is = |name: &str| kind.eq_ignore_ascii_case(name);
            let button = |fallback| Control::Button {
                label: element.attribute("value").unwrap_or(fallback),
            };
            Some(if is("checkbox") || is("radio") {
                Control::Check {
                    radio: is("radio"),
                    checked: element.attribute("checked").is_some(),
                }
            } else if is("submit") {
                button("Submit")
            } else if is("reset") {
                button("Reset")
            } else if is("button") {
                button("")
            } else if is("image") {
                Control::Button {
                    label: element
                        .attribute("alt")
                        .or(element.attribute("value"))
                        .unwrap_or("Submit"),
                }
            } else if is("file") {
                Control::File
            } else if is("hidden") {
                return None;
            } else {
                Control::Field {
                    value: attribute("value"),
                    placeholder: attribute("placeholder"),
                    size: count(element.attribute("size"), 20),
                    masked: is("password"),
                }
            })
        }
        "select" => Some(Control::Select {
            chosen: chosen(document, node),
        }),
        "textarea" => Some(Control::Area {
            text: document
                .children(node)
                .find_map(|(_, child)| child.text())
                .unwrap_or(""),
            placeholder: attribute("placeholder"),
            cols: count(element.attribute("cols"), 20),
            rows: count(element.attribute("rows"), 2),
            // `soft`, the default, and `hard` wrap as shown; `off` does not.
            wrap: !element
                .attribute("wrap")
                .is_some_and(|w| w.eq_ignore_ascii_case("off")),
        }),
        _ => None,
    }
}

/// A positive integer attribute, within `MAX_CHARACTERS`, else `default`
/// (HTML's rules for parsing non-negative integers: leading white space
/// and a `+` skipped, digits up to anything else, zero refused here).
fn count(value: Option<&str>, default: u32) -> u32 {
    match value.and_then(non_negative) {
        None | Some(0) => default,
        Some(n) => u32::try_from(n).unwrap_or(u32::MAX).min(MAX_CHARACTERS),
    }
}

/// An attribute read by HTML's rules for parsing non-negative integers
/// (§2.3.4.1): ASCII white space and a `+` skipped, then digits up to
/// anything else; none without a digit, and past `usize` the most.
pub fn non_negative(value: &str) -> Option<usize> {
    let rest = value.trim_start_matches([' ', '\t', '\n', '\x0c', '\r']);
    // A `-` is the integer rules' sign: only a negative value fails, so
    // `-0` is zero.
    let (negative, digits) = match rest.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, rest.strip_prefix('+').unwrap_or(rest)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let d = digits.get(..end).filter(|d| !d.is_empty())?;
    let n = d.parse::<usize>().unwrap_or(usize::MAX);
    (!negative || n == 0).then_some(n)
}

/// Whether `id` is an HTML element named `name`.
fn named(document: &Document, id: NodeId, name: &str) -> bool {
    document
        .node(id)
        .and_then(|n| n.element())
        .is_some_and(|e| e.namespace == Namespace::Html && e.name == name)
}

/// Whether `id` has the attribute `name`.
pub(crate) fn has(document: &Document, id: NodeId, name: &str) -> bool {
    document
        .node(id)
        .and_then(|n| n.element())
        .is_some_and(|e| e.attribute(name).is_some())
}

/// Each option of select `node`, its own and its groups', in order, with
/// whether its group is disabled; at most `MAX_SELECT_NODES` nodes looked
/// at, options or not.
pub(crate) fn options(
    document: &Document,
    node: NodeId,
) -> impl Iterator<Item = (NodeId, bool)> + '_ {
    document
        .children(node)
        .flat_map(move |(id, _)| {
            let group = named(document, id, "optgroup");
            // A group is yielded too, so it counts against the bound,
            // then passed by as no option.
            let own = core::iter::once((id, false));
            let disabled = group && has(document, id, "disabled");
            let grouped = group
                .then(|| {
                    document
                        .children(id)
                        .map(move |(child, _)| (child, disabled))
                })
                .into_iter()
                .flatten();
            own.chain(grouped)
        })
        .take(MAX_SELECT_NODES)
        .filter(move |&(id, _)| named(document, id, "option"))
}

/// The option a select shows: the last marked `selected`, else the first
/// not disabled, itself or by its group (HTML §4.10.7's selectedness for
/// a drop-down box), else none.
pub(crate) fn chosen(document: &Document, node: NodeId) -> Option<NodeId> {
    let (mut selected, mut enabled) = (None, None);
    for (id, group) in options(document, node) {
        if has(document, id, "selected") {
            selected = Some(id);
        } else if enabled.is_none() && !group && !has(document, id, "disabled") {
            enabled = Some(id);
        }
    }
    selected.or(enabled)
}

/// An option's text: its text children, comments passed by, its ASCII
/// white space stripped and collapsed (HTML §4.10.10); at most `scan`
/// scalars read, a label's fewer than a submitted value's.
fn option_text(
    document: &Document,
    option: NodeId,
    scan: usize,
) -> impl Iterator<Item = char> + '_ {
    Collapsed::new(
        document
            .children(option)
            .take(MAX_OPTION_NODES)
            .filter_map(|(_, child)| child.text())
            .flat_map(str::chars)
            .take(scan),
    )
}

/// An option's label as scalars: its `label` attribute as written when
/// it is not empty, else its text (its text children, comments passed
/// by), its ASCII white space stripped and collapsed to single spaces
/// (HTML §4.10.10). At most `MAX_LABEL`.
pub fn label(document: &Document, option: NodeId) -> impl Iterator<Item = char> + '_ {
    let written = document
        .node(option)
        .and_then(|n| n.element())
        .and_then(|e| e.attribute("label"))
        .filter(|label| !label.is_empty());
    let text = written
        .is_none()
        .then(|| option_text(document, option, MAX_LABEL_SCAN));
    written
        .into_iter()
        .flat_map(str::chars)
        .chain(text.into_iter().flatten())
        .take(MAX_LABEL)
}

/// Scalars with ASCII white space stripped from both ends and each run of
/// it within made one space.
struct Collapsed<I> {
    inner: I,
    /// A space owed before the next scalar that is not one.
    owed: bool,
    /// Some scalar has been given: a leading run is not owed.
    begun: bool,
    /// A scalar read past a run, given after its space.
    next: Option<char>,
}

impl<I: Iterator<Item = char>> Collapsed<I> {
    fn new(inner: I) -> Self {
        Self {
            inner,
            owed: false,
            begun: false,
            next: None,
        }
    }
}

impl<I: Iterator<Item = char>> Iterator for Collapsed<I> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if let Some(c) = self.next.take() {
            return Some(c);
        }
        loop {
            let c = self.inner.next()?;
            if c.is_ascii_whitespace() {
                self.owed = self.begun;
                continue;
            }
            self.begun = true;
            if core::mem::take(&mut self.owed) {
                self.next = Some(c);
                return Some(' ');
            }
            return Some(c);
        }
    }
}

/// The width of `scalars` in `style`'s font, in 1/64 CSS px: the first
/// `MAX_LABEL` taken, then control characters passed by, as `paint`
/// draws them.
pub fn width(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    scalars: impl Iterator<Item = char>,
) -> u32 {
    scalars
        .take(MAX_LABEL)
        .filter(|c| !c.is_control())
        .fold(0u32, |sum, c| sum.saturating_add(measure.advance(style, c)))
}

/// CSS px in 1/64.
const fn units(px: u32) -> u32 {
    px * UNIT
}

/// The baseline of a one-line control's text below the top of its box,
/// in 1/64 CSS px, its line centred down its content: what td-layout
/// aligns it by.
pub fn baseline(padding: (u32, u32), line: u32, ascent: u32, height: u32) -> u32 {
    let inset = units(BORDER + padding.1);
    let room = height.saturating_sub(2 * inset);
    inset + room.saturating_sub(line) / 2 + ascent
}

/// A one-line control's own baseline at its intrinsic height, below its
/// box's top, in 1/64 CSS px, which td-layout aligns its line's by: a
/// field's, a button input's and a select's, the text's. A check box and
/// a text area have none, their bottom on the line's baseline.
pub fn own_baseline(
    control: &Control<'_>,
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
) -> Option<u32> {
    let padding = match control {
        Control::Field { .. } | Control::Select { .. } => FIELD_PADDING,
        Control::Button { .. } | Control::File => BUTTON_PADDING,
        Control::Check { .. } | Control::Area { .. } => return None,
    };
    Some(units(BORDER + padding.1).saturating_add(measure.line(style).baseline))
}

/// `control`'s intrinsic size, its border and padding within it, in
/// `style`'s font; a select's as wide as its widest option.
pub fn intrinsic(
    control: &Control<'_>,
    document: &Document,
    node: NodeId,
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
) -> IntrinsicSize {
    let line = measure.line(style).height;
    let digit = measure.advance(style, '0');
    let framed = |inner_width: u32, inner_height: u32, padding: (u32, u32)| IntrinsicSize {
        width: Some(inner_width.saturating_add(units(2 * (BORDER + padding.0)))),
        height: Some(inner_height.saturating_add(units(2 * (BORDER + padding.1)))),
        ratio: None,
    };
    match *control {
        Control::Field { size, .. } => framed(digit.saturating_mul(size), line, FIELD_PADDING),
        Control::Check { .. } => IntrinsicSize {
            width: Some(units(CHECK)),
            height: Some(units(CHECK)),
            ratio: None,
        },
        Control::Button { label } => {
            framed(width(measure, style, label.chars()), line, BUTTON_PADDING)
        }
        // Its button's label, a padding's gap either side of the rule
        // between, and `FILE_ROOM` `0`s for what it shows.
        Control::File => framed(
            width(measure, style, CHOOSE_FILE.chars())
                .saturating_add(units(2 * BUTTON_PADDING.0 + BORDER))
                .saturating_add(digit.saturating_mul(FILE_ROOM)),
            line,
            BUTTON_PADDING,
        ),
        Control::Select { .. } => {
            let widest = options(document, node)
                .map(|(option, _)| width(measure, style, label(document, option)))
                .max()
                .unwrap_or(0);
            framed(widest.saturating_add(units(ARROW)), line, FIELD_PADDING)
        }
        Control::Area { cols, rows, .. } => framed(
            digit.saturating_mul(cols),
            line.saturating_mul(rows),
            FIELD_PADDING,
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn first(html: &str, name: &str) -> (td_html::document::Document, NodeId) {
        let document = td_html::document::parse(html).unwrap();
        let node = document
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == name))
            .map(|(id, _)| id)
            .unwrap();
        (document, node)
    }

    fn tree_first(html: &str, name: &str) -> (Tree, NodeId) {
        let tree = tree_of(html);
        let node = tree
            .document()
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == name))
            .map(|(id, _)| id)
            .unwrap();
        (tree, node)
    }

    fn of(html: &str, name: &str) -> Option<String> {
        let (document, node) = first(html, name);
        control(&document, node).map(|c| format!("{c:?}"))
    }

    #[test]
    fn each_input_type_is_its_control() {
        let field = |value: &str, placeholder: &str, size, masked| {
            Some(format!(
                "{:?}",
                Control::Field {
                    value,
                    placeholder,
                    size,
                    masked
                }
            ))
        };
        assert_eq!(
            of("<input value=v placeholder=p>", "input"),
            field("v", "p", 20, false)
        );
        assert_eq!(
            of("<input type=PassWord size=8>", "input"),
            field("", "", 8, true)
        );
        assert_eq!(
            of("<input type=whatever size=0>", "input"),
            field("", "", 20, false)
        );
        assert_eq!(
            of("<input type=search size=' +5x'>", "input"),
            field("", "", 5, false)
        );
        assert_eq!(
            of("<input type=text size=99999>", "input"),
            field("", "", MAX_CHARACTERS, false)
        );
        assert_eq!(
            of("<input size=99999999999999>", "input"),
            field("", "", MAX_CHARACTERS, false)
        );
        assert_eq!(of("<input size=-3>", "input"), field("", "", 20, false));
        // Never trimmed: no type, so a field, not hidden.
        assert_eq!(
            of("<input type=' hidden ' value=v>", "input"),
            field("v", "", 20, false)
        );
        let check = |radio, checked| Some(format!("{:?}", Control::Check { radio, checked }));
        assert_eq!(
            of("<input type=checkbox checked>", "input"),
            check(false, true)
        );
        assert_eq!(of("<input type=radio>", "input"), check(true, false));
        let button = |label| Some(format!("{:?}", Control::Button { label }));
        assert_eq!(of("<input type=submit>", "input"), button("Submit"));
        assert_eq!(of("<input type=submit value=Go>", "input"), button("Go"));
        assert_eq!(of("<input type=reset>", "input"), button("Reset"));
        assert_eq!(of("<input type=button>", "input"), button(""));
        assert_eq!(
            of("<input type=image alt=Search>", "input"),
            button("Search")
        );
        assert_eq!(of("<input type=file>", "input"), Some("File".into()));
        assert_eq!(of("<input type=hidden value=x>", "input"), None);
        assert_eq!(of("<p>not one</p>", "p"), None);
    }

    /// The label of the option a select shows, if any.
    fn shown(html: &str) -> Option<String> {
        let (document, node) = first(html, "select");
        match control(&document, node) {
            Some(Control::Select { chosen }) => chosen.map(|id| label(&document, id).collect()),
            _ => None,
        }
    }

    #[test]
    fn a_select_shows_the_last_option_marked_selected_else_its_first_enabled() {
        assert_eq!(
            shown("<select><option> one <option>two</select>").as_deref(),
            Some("one")
        );
        assert_eq!(
            shown(
                "<select><optgroup label=g><option>a<option selected>b</optgroup>\
                 <option selected label=' C '>c</select>"
            )
            .as_deref(),
            Some(" C "),
            "a label as written"
        );
        assert_eq!(
            shown("<select><option label=''>text</select>").as_deref(),
            Some("text"),
            "an empty label is none"
        );
        assert_eq!(
            shown(
                "<select><option disabled>Choose<optgroup disabled><option>x</optgroup>\
                 <option>Alpha</select>"
            )
            .as_deref(),
            Some("Alpha")
        );
        assert_eq!(shown("<select><option disabled>only</select>"), None);
        assert_eq!(shown("<select></select>"), None);
    }

    #[test]
    fn an_options_text_is_its_text_children_collapsed_comments_passed_by() {
        assert_eq!(
            shown("<select><option>\n  United\n\t  States <!-- c -->of<!--x--> America\n</select>")
                .as_deref(),
            Some("United States of America")
        );
        assert_eq!(
            shown("<select><option> <!-- c -->One</select>").as_deref(),
            Some("One")
        );
    }

    #[test]
    fn a_selects_walk_is_bounded_however_many_nodes_it_holds() {
        let comments = "<!---->".repeat(MAX_SELECT_NODES);
        let html = format!("<select>{comments}<option>late</select>");
        assert_eq!(shown(&html), None, "past the bound: not looked at");
        let html = format!("<select><option>early{comments}</select>");
        assert_eq!(shown(&html).as_deref(), Some("early"));
        // Empty groups count against it as any node does.
        let groups = "<optgroup>".repeat(MAX_SELECT_NODES);
        let html = format!("<select>{groups}</optgroup><option>late</select>");
        assert_eq!(shown(&html), None, "past the bound: not looked at");
        // An option's white space read only to a bound.
        let spaces = " ".repeat(4 * MAX_LABEL_SCAN);
        let html = format!("<select><option>{spaces}late</select>");
        assert_eq!(shown(&html).as_deref(), Some(""));
    }

    #[test]
    fn stepping_a_select_passes_disabled_options_and_stops_at_its_ends() {
        let html = "<select><option>a<option disabled>b<optgroup disabled><option>c</optgroup>\
                    <option>d<option>e</select>";
        let (document, node) = first(html, "select");
        let named = |text: &str| {
            options(&document, node)
                .map(|(id, _)| id)
                .find(|&id| label(&document, id).eq(text.chars()))
        };
        let name = |id: Option<NodeId>| id.map(|id| label(&document, id).collect::<String>());
        let step = |from: Option<&str>, forward| {
            name(step_option(&document, node, from.and_then(named), forward))
        };
        assert_eq!(step(Some("a"), true).as_deref(), Some("d"));
        assert_eq!(step(Some("d"), true).as_deref(), Some("e"));
        assert_eq!(step(Some("e"), true), None, "no wrapping");
        assert_eq!(step(Some("d"), false).as_deref(), Some("a"));
        assert_eq!(step(Some("a"), false), None);
        assert_eq!(step(None, true).as_deref(), Some("a"));
        assert_eq!(step(None, false).as_deref(), Some("e"));
    }

    /// A caller's state over two controls.
    #[derive(Debug)]
    struct Changed(NodeId);
    impl State for Changed {
        fn checked(&self, _: &Tree, _: NodeId) -> Option<bool> {
            Some(false)
        }
        fn chosen(&self, _: &Document, _: NodeId) -> Option<NodeId> {
            Some(self.0)
        }
    }

    #[test]
    fn a_control_is_as_its_state_holds_it_else_as_its_markup_gives_it() {
        let (tree, node) = tree_first("<input type=checkbox checked>", "input");
        let document = tree.document();
        let check = control(document, node).unwrap();
        assert_eq!(
            check.with(&tree, node, &Changed(node)),
            Control::Check {
                radio: false,
                checked: false
            }
        );
        assert_eq!(check.with(&tree, node, &Unchanged), check);
        let (tree, node) = tree_first("<select><option>a<option>b</select>", "select");
        let document = tree.document();
        let select = control(document, node).unwrap();
        let b = step_option(document, node, None, false).unwrap();
        assert_eq!(
            select.with(&tree, node, &Changed(b)),
            Control::Select { chosen: Some(b) }
        );
        let field = control(document, node)
            .map(|_| Control::Button { label: "x" })
            .unwrap();
        assert_eq!(
            field.with(&tree, node, &Changed(b)),
            field,
            "nothing else changes"
        );
    }

    #[test]
    fn a_control_is_disabled_by_itself_or_a_disabled_fieldset_but_its_first_legend() {
        let html = "<input id=a disabled><input id=b>\
                    <fieldset disabled><legend><input id=c></legend>\
                    <legend><input id=d></legend><p><input id=e></fieldset>\
                    <fieldset disabled><p><legend><input id=f></legend></fieldset>\
                    <fieldset disabled><fieldset><legend><input id=g></legend></fieldset>\
                    </fieldset><fieldset><input id=h></fieldset>\
                    <fieldset disabled><p>x</p><legend><input id=i></legend></fieldset>\
                    <fieldset disabled><legend><fieldset disabled><legend><input id=j>\
                    </legend></fieldset></legend></fieldset>\
                    <fieldset disabled><fieldset disabled><legend><input id=k>\
                    </legend></fieldset></fieldset>";
        let page = td_alloc::Budget::new(1 << 20).unwrap();
        let tree = Tree::parse(html, crate::tree::Source::Markup, &page).unwrap();
        let document = tree.document();
        let id = |name: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
                .map(|(id, _)| id)
                .unwrap()
        };
        let off = |name: &str| disabled(&tree, id(name));
        assert!(off("a"));
        assert!(!off("b"));
        assert!(!off("c"), "in the first legend");
        assert!(off("d"), "in the second");
        assert!(off("e"));
        assert!(off("f"), "a legend not the fieldset's child");
        assert!(off("g"), "an inner fieldset's legend");
        assert!(!off("h"), "an enabled fieldset");
        assert!(!off("i"), "the first legend after other children");
        assert!(!off("j"), "each fieldset's first legend");
        assert!(
            off("k"),
            "an inner first legend, the outer fieldset still disabling"
        );
    }

    /// `is_control` is `control` found without reading a select's options.
    #[test]
    fn is_control_agrees_with_control() {
        let html = "<input><input type=hidden><input type=checkbox><select></select>\
                    <textarea></textarea><button>b</button><p>p<img alt=i>\
                    <svg><input></input><select></select></svg>";
        let document = td_html::document::parse(html).unwrap();
        let mut controls = 0;
        for (node, _) in document.nodes() {
            assert_eq!(
                is_control(&document, node),
                control(&document, node).is_some()
            );
            controls += usize::from(is_control(&document, node));
        }
        assert_eq!(controls, 4);
    }

    /// The ring holds the controls and `button` elements, an SVG one not;
    /// a button presses as its type says, a `button` element's unknown
    /// type a submit.
    #[test]
    fn a_button_is_ringed_and_presses_as_its_type_says() {
        let html = "<input id=i><button id=b>b</button><svg><button id=s></button></svg>\
                    <input type=SUBMIT id=is><input type=image id=im><input type=Reset id=ir>\
                    <input type=button id=ib><input type=file id=if>\
                    <button type=reset id=br></button><button type=BUTTON id=bb></button>\
                    <button type=whatever id=bw></button><p id=p>";
        let document = td_html::document::parse(html).unwrap();
        let id = |name: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
                .map(|(id, _)| id)
                .unwrap()
        };
        assert!(ringed(&document, id("i")) && ringed(&document, id("b")));
        assert!(!ringed(&document, id("s")) && !ringed(&document, id("p")));
        assert!(is_button(&document, id("b")) && !is_button(&document, id("is")));
        let of = |name| press(&document, id(name));
        assert_eq!(of("is"), Some(Press::Submit));
        assert_eq!(of("im"), Some(Press::Submit));
        assert_eq!(of("ir"), Some(Press::Reset));
        assert_eq!(of("ib"), Some(Press::Nothing));
        assert_eq!(of("if"), None);
        assert_eq!(of("i"), None);
        assert_eq!(of("b"), Some(Press::Submit));
        assert_eq!(of("br"), Some(Press::Reset));
        assert_eq!(of("bb"), Some(Press::Nothing));
        assert_eq!(of("bw"), Some(Press::Submit));
        assert_eq!(of("s"), None, "an SVG one");
    }

    #[test]
    fn radios_are_one_group_by_name_within_one_form() {
        let html = "<form id=one><input type=radio id=a name=n><input type=radio id=b name=n>\
                    <input type=radio id=c name=N><input type=radio id=d>\
                    <input type=checkbox id=e name=n><input type=radio id=j name=n form=no></form>\
                    <form><input type=radio id=f name=n></form>\
                    <input type=radio id=g name=n><input type=radio id=h name=n>\
                    <svg><input type=radio id=z name=n></input></svg><input type=radio id=i name=n form=one>";
        let tree = tree_of(html);
        let document = tree.document();
        let id = |name: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
                .map(|(id, _)| id)
                .unwrap()
        };
        let same = |a: &str, b: &str| same_group(&tree, id(a), id(b));
        assert!(same("a", "b"));
        assert!(!same("a", "c"), "names compared as written");
        assert!(!same("d", "d"), "no name: alone");
        assert!(!same("a", "e"), "a check box is in no group");
        assert!(!same("a", "f"), "another form");
        assert!(!same("a", "g"), "no form against a form");
        assert!(same("g", "h"), "both in no form");
        assert!(!same("g", "z"), "a foreign radio");
        assert_eq!(form_owner(&tree, id("g")), None);
        assert!(form_owner(&tree, id("a")).is_some());
        // A `form` attribute places a radio in the form it names, or in
        // none, wherever it lies.
        assert!(same("a", "i"), "outside, named into the form");
        assert!(same("g", "j"), "inside, naming no form");
        assert!(!same("a", "j"));
    }

    /// A `form` attribute names the first element in tree order with
    /// that ID, a form or not; an empty one, or one naming no element,
    /// names no form; a control in a template's content or a drawing has
    /// none read.
    #[test]
    fn a_form_attribute_names_the_first_element_of_its_id() {
        let tree = tree_of(
            "<form id=''></form><p id=dup>first</p><form id=dup></form><form id=f></form>\
             <input id=a form=f><input id=b form=dup><input id=c form=''>\
             <input id=d form=missing><form id=outer><input id=e form=f>\
             <select id=s form=f></select><textarea id=t form=f></textarea>\
             <button id=bt form=f></button><output id=o form=f></output></form>\
             <svg><foreignObject><input id=z form=f></foreignObject></svg>\
             <template><input id=tm form=f></template>\
             <input id=late form=f2><form id=f2></form>",
        );
        let id = |name: &str| node_by_id(&tree, name);
        let f = Some(id("f"));
        assert_eq!(tree.named_owner(id("a")), Some(f));
        assert_eq!(tree.named_owner(id("b")), Some(None), "the first is a p");
        assert_eq!(tree.named_owner(id("c")), Some(None));
        assert_eq!(tree.named_owner(id("d")), Some(None));
        for control in ["e", "s", "t", "bt"] {
            assert_eq!(form_owner(&tree, id(control)), f, "{control}");
        }
        assert_eq!(tree.named_owner(id("o")), None, "not a control read");
        assert_eq!(tree.named_owner(id("z")), None, "a drawing's");
        assert_eq!(tree.named_owner(id("late")), Some(Some(id("f2"))));
        let (tm, _) = tree
            .document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some("tm"))
            .unwrap();
        assert_eq!(tree.named_owner(tm), None, "a template's");
        assert_eq!(form_owner(&tree, id("b")), None);
        assert_eq!(tree.named().len(), 9);
    }

    #[test]
    fn a_textarea_keeps_its_text_placeholder_and_size() {
        let area = |text, placeholder, cols, rows, wrap| {
            Some(format!(
                "{:?}",
                Control::Area {
                    text,
                    placeholder,
                    cols,
                    rows,
                    wrap
                }
            ))
        };
        assert_eq!(
            of(
                "<textarea cols=30 rows=4>\nline one\nline two</textarea>",
                "textarea"
            ),
            area("line one\nline two", "", 30, 4, true)
        );
        assert_eq!(
            of("<textarea placeholder=Note></textarea>", "textarea"),
            area("", "Note", 20, 2, true)
        );
        // `off`, in any case, does not wrap; `hard` wraps as shown.
        for (wrap, wraps) in [("OFF", false), ("hard", true), ("soft", true)] {
            let markup = format!("<textarea wrap={wrap}>a</textarea>");
            assert_eq!(of(&markup, "textarea"), area("a", "", 20, 2, wraps));
        }
    }

    /// Every scalar 8 px, a line 16 px.
    struct Fixed;
    impl FontMetrics for Fixed {
        fn advance(&mut self, _: &ComputedStyle, _: char) -> u32 {
            units(8)
        }
        fn line(&mut self, _: &ComputedStyle) -> td_layout::inline::FontLine {
            td_layout::inline::FontLine {
                height: units(16),
                baseline: units(12),
            }
        }
    }

    #[derive(Clone, Copy)]
    struct P;
    impl td_css::selectors::Element for P {
        fn tag_name(&self) -> &str {
            "p"
        }
        fn attribute(&self, _: &str) -> Option<&str> {
            None
        }
        fn parent(&self) -> Option<Self> {
            None
        }
        fn previous_sibling(&self) -> Option<Self> {
            None
        }
        fn next_sibling(&self) -> Option<Self> {
            None
        }
        fn first_child(&self) -> Option<Self> {
            None
        }
        fn has_text(&self) -> bool {
            true
        }
        fn is_link(&self) -> bool {
            false
        }
    }

    /// With every scalar 8 px: the advance to a column, the scroll that
    /// keeps the caret's px in a field's room, the column nearest a point
    /// (the nearer edge of the scalar under it), the first column a
    /// scroll leaves in sight, and a click's column through a box's inset
    /// and its scroll; a control character none of them counts.
    #[test]
    fn a_fields_measures_agree_on_columns_scroll_and_clicks() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let m = &mut Fixed;
        let s = &style;
        assert_eq!(Shown::field("abcd", false).advance(m, s, 3), units(24));
        assert_eq!(
            Shown::field("a\nb", false).advance(m, s, 3),
            units(16),
            "a break none"
        );
        // Room for 40 px: the caret at column 4 (32 px + 1) fits, at 5 not.
        assert_eq!(
            Shown::field("abcdefgh", false).scroll(m, s, 4, units(40)),
            0
        );
        assert_eq!(
            Shown::field("abcdefgh", false).scroll(m, s, 5, units(40)),
            units(1)
        );
        assert_eq!(
            Shown::field("abcdefgh", false).scroll(m, s, 8, units(40)),
            units(25)
        );
        assert_eq!(Shown::field("abcd", false).column(m, s, units(3)), 0);
        assert_eq!(Shown::field("abcd", false).column(m, s, units(4)), 1);
        assert_eq!(Shown::field("abcd", false).column(m, s, units(20)), 3);
        assert_eq!(Shown::field("abcd", false).column(m, s, units(99)), 4);
        assert_eq!(
            Shown::field("abcdefgh", false).first(m, s, units(25)),
            (3, units(24))
        );
        assert_eq!(Shown::field("abcdefgh", false).first(m, s, 0), (0, 0));
        assert_eq!(
            Shown::field("ab", false).first(m, s, units(99)),
            (2, units(16))
        );
        // A box 60 px wide, its inset 3 px: room 54 px, the caret at 8 so
        // scrolled 11 px; a click 3 + 20 px in is 31 px along, column 4.
        let inset = f64::from(BORDER + FIELD_PADDING.0);
        assert_eq!(inset, 3.0);
        assert_eq!(
            field_hit(m, s, "abcdefgh", false, 8, (60.0, inset + 20.0)),
            4
        );
        assert_eq!(field_hit(m, s, "abcdefgh", false, 0, (60.0, 0.0)), 0);
    }

    /// A wrapped text area's rows: a line broken after the last space
    /// that fits, a word longer than the room before the scalar that
    /// does not fit, spaces never starting a row; the view scrolls by
    /// rows, none across; the caret steps up and down a row at its place
    /// across, to the text's ends past the first and last, and to its
    /// row's start and end (a wrapped row's before its last scalar); a
    /// click finds the row under it and a place past a wrapped row's end
    /// is before its last scalar.
    #[test]
    fn a_wrapped_text_areas_rows_agree_on_view_steps_and_clicks() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let m = &mut Fixed;
        let s = &style;
        let rows = |text, room| {
            let mut walk = AreaRows::edited(text, Some(room));
            let mut all = Vec::new();
            while let Some(row) = walk.next(&mut Fixed, s) {
                all.push((row.text.to_string(), row.start, row.count, row.last));
            }
            all
        };
        let row = |text: &str, start, count, last| (text.to_string(), start, count, last);
        // Five scalars of 8 px to a row.
        let text = "aaa bbb ccc";
        assert_eq!(
            rows(text, units(40)),
            [
                row("aaa ", 0, 4, false),
                row("bbb ", 4, 4, false),
                row("ccc", 8, 3, true)
            ]
        );
        assert_eq!(
            rows("abcdefghijkl", units(40)),
            [
                row("abcde", 0, 5, false),
                row("fghij", 5, 5, false),
                row("kl", 10, 2, true)
            ]
        );
        assert_eq!(
            rows("ab\ncdefghi", units(40)),
            [
                row("ab", 0, 2, true),
                row("cdefg", 3, 5, false),
                row("hi", 8, 2, true)
            ]
        );
        assert_eq!(
            rows("      x", units(40)),
            [row("      ", 0, 6, false), row("x", 6, 1, true)],
            "spaces hang past the room"
        );
        // Wrapped, the rows hold exactly what the editor holds, its
        // bounds carried across rows, dropped scalars none of them: each
        // row's scalars and its count agree, and joined, a break after
        // each line's last row, they are `area_scalars`.
        let long = format!("{}\n{}", "a b".repeat(14_000), "c d".repeat(14_000));
        let tabs = format!("{}\nhello", "\t".repeat(MAX_AREA_SCAN));
        let near = format!("{}\nb", "abc ".repeat(MAX_AREA / 4));
        for text in ["a\tb\r\n cd  e", "ab\n", "", &long, &tabs, &near] {
            let mut walk = AreaRows::edited(text, Some(units(40)));
            let mut joined = String::new();
            let mut at = 0;
            while let Some(row) = walk.next(&mut Fixed, s) {
                assert_eq!(row.start, at, "{:?}", text.get(..12));
                assert_eq!(row.shown().scalars().count(), row.count);
                joined.extend(row.shown().scalars());
                at += row.count;
                if row.last {
                    joined.push('\n');
                    at += 1;
                }
            }
            joined.pop();
            assert!(
                joined.chars().eq(area_scalars(text)),
                "{:?}",
                text.get(..12)
            );
        }
        // An unedited area's markup: its lines' starts counted as the
        // editor's would be.
        let mut walk = AreaRows::markup("ab\ncd ef", Some(units(16)));
        let mut starts = Vec::new();
        while let Some(row) = walk.next(&mut Fixed, s) {
            starts.push((row.start, row.count, row.last));
        }
        assert_eq!(starts, [(0, 2, true), (3, 3, false), (6, 2, true)]);
        // Unwrapped, a row is its line.
        let mut walk = AreaRows::edited(text, None);
        let whole = walk.next(&mut Fixed, s).unwrap();
        assert_eq!((whole.count, whole.last), (11, true));
        assert!(walk.next(&mut Fixed, s).is_none());
        // Two rows in sight: the caret's row last; a row's end is the
        // next row's start.
        assert_eq!(area_view(m, s, text, 10, (2, units(40)), true), (1, 0));
        assert_eq!(area_view(m, s, text, 4, (2, units(40)), true), (0, 0));
        assert_eq!(area_view(m, s, text, 8, (2, units(40)), true), (1, 0));
        let step = |caret, step| area_step(&mut Fixed, s, (text, caret), units(40), step);
        assert_eq!(step(9, AreaStep::Up), 5, "column 1 kept");
        assert_eq!(step(5, AreaStep::Down), 9);
        assert_eq!(step(9, AreaStep::Down), 11, "the last row: the end");
        assert_eq!(step(1, AreaStep::Up), 0, "the first row: the start");
        assert_eq!(step(6, AreaStep::Home), 4);
        assert_eq!(step(5, AreaStep::End), 7, "before the wrapped row's space");
        assert_eq!(step(8, AreaStep::End), 11, "the last row: its end");
        // A box 46 wide (40 px of room) and 36 high (two rows).
        let hit = |at| area_hit(&mut Fixed, s, (text, 0, true), (46.0, 36.0), at);
        assert_eq!(hit((3.0 + 9.0, 2.0 + 17.0)), 5, "the second row");
        assert_eq!(hit((99.0, 2.0)), 3, "past the first row's end");
    }

    /// A text area keeps its line breaks and a field's scalars between
    /// them; counts each line's columns from its first, a break one; shows
    /// as many lines as its box's inside holds, one at least; scrolls so
    /// its caret's line is its last in sight and its lines left by the
    /// caret's; and a click finds its line by the rows in sight (the last
    /// for one below them) and its column as a field's.
    #[test]
    fn a_text_areas_measures_agree_on_lines_scroll_and_clicks() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let m = &mut Fixed;
        let s = &style;
        let kept: String = area_scalars("a\r\nb\tc\u{2028}").collect();
        assert_eq!(kept, "a\nbc");
        let starts = |text| {
            area_lines(text)
                .map(|(start, _, count)| (start, count))
                .collect::<Vec<_>>()
        };
        assert_eq!(starts("ab\n\ncde"), [(0, 2), (3, 0), (4, 3)]);
        assert_eq!(starts("a\r\nb\tc"), [(0, 1), (2, 2)]);
        assert_eq!(starts("a\n"), [(0, 1), (2, 0)], "a trailing empty line");
        // Its lines are what the editor holds, bounded across them: past
        // `MAX_AREA` bytes, or `MAX_AREA_SCAN` scalars looked at, none.
        let long = format!("{}\n{}", "a".repeat(40_000), "b".repeat(40_000));
        assert_eq!(starts(&long), [(0, 40_000), (40_001, MAX_AREA - 40_001)]);
        let tabs = format!("{}\nhello", "\t".repeat(MAX_AREA_SCAN));
        assert_eq!(starts(&tabs), [(0, 0)]);
        // A break on the last byte, or the last scalar looked at: kept,
        // the line after it empty.
        let last_byte = format!("{}\nb", "a".repeat(MAX_AREA - 1));
        assert_eq!(starts(&last_byte), [(0, MAX_AREA - 1), (MAX_AREA, 0)]);
        let last_scan = format!("{}\nb", "\t".repeat(MAX_AREA_SCAN - 1));
        assert_eq!(starts(&last_scan), [(0, 0), (1, 0)]);
        for text in [
            "ab\n\ncde",
            "a\r\nb\tc",
            "a\n",
            &long,
            &tabs,
            &last_byte,
            &last_scan,
            "",
        ] {
            let mut joined = String::new();
            for (n, (_, shown, count)) in area_lines(text).enumerate() {
                if n > 0 {
                    joined.push('\n');
                }
                joined.extend(shown.scalars());
                assert_eq!(shown.scalars().count(), count);
            }
            assert!(
                joined.chars().eq(area_scalars(text)),
                "{:?}",
                text.get(..20)
            );
        }
        // Inside 36 - 2 * 2 = 32 px: two lines of 16, whole and drawn; 40
        // px, two whole and a third drawn in part.
        assert_eq!(area_rows(36.0, units(16)), (2, 2));
        assert_eq!(area_rows(35.0, units(16)), (1, 2));
        assert_eq!(area_rows(44.0, units(16)), (2, 3));
        assert_eq!(area_rows(1.0, units(16)), (1, 1), "one at least");
        let text = "l0\nl1\nl2\nl3";
        assert_eq!(area_view(m, s, text, 10, (2, units(54)), false), (2, 0));
        assert_eq!(area_view(m, s, text, 1, (2, units(54)), false), (0, 0));
        assert_eq!(area_view(m, s, text, 4, (2, units(54)), false), (0, 0));
        assert_eq!(area_view(m, s, text, 6, (2, units(54)), false), (1, 0));
        // The caret's line scrolled as a field's: 64 + 1 - 40 px.
        assert_eq!(
            area_view(m, s, "abcdefgh\nx", 8, (2, units(40)), false),
            (0, units(25))
        );
        assert_eq!(
            area_view(m, s, "abcdefgh\nx", 10, (2, units(40)), false),
            (0, 0)
        );
        // A box 60 by 36: two rows, lines 2 and 3 in sight for the caret
        // at 10; 9 px along is past `l`'s middle.
        let hit = |caret, at| area_hit(&mut Fixed, s, (text, caret, false), (60.0, 36.0), at);
        assert_eq!(hit(10, (3.0 + 9.0, 2.0 + 17.0)), 10, "line 3, column 1");
        assert_eq!(hit(10, (0.0, 0.0)), 6, "line 2's start");
        assert_eq!(hit(10, (99.0, 99.0)), 11, "below: the last row's");
        assert_eq!(hit(0, (99.0, 99.0)), 5, "below: line 1, not past it");
        assert_eq!(hit(0, (3.0 + 9.0, 2.0 + 17.0)), 4, "unscrolled: line 1");
        // A box 44 high draws a third row in part: a click on it is on
        // line 2, not the last whole row's.
        let hit = |at| area_hit(&mut Fixed, s, (text, 0, false), (60.0, 44.0), at);
        assert_eq!(hit((0.0, 2.0 + 36.0)), 6, "the row drawn in part");
        assert_eq!(hit((0.0, 99.0)), 6, "below it: that row's");
    }

    /// The person's changes to a form: a box cleared, a field typed, an
    /// option chosen.
    #[derive(Debug)]
    struct Person {
        cleared: Option<NodeId>,
        typed: Option<(NodeId, &'static str)>,
        chosen: Option<(NodeId, NodeId)>,
    }
    impl State for Person {
        fn checked(&self, _: &Tree, node: NodeId) -> Option<bool> {
            (self.cleared == Some(node)).then_some(false)
        }
        fn chosen(&self, _: &Document, node: NodeId) -> Option<NodeId> {
            self.chosen.filter(|&(at, _)| at == node).map(|(_, o)| o)
        }
        fn typed(&self, node: NodeId) -> Option<&str> {
            self.typed.filter(|&(at, _)| at == node).map(|(_, t)| t)
        }
    }

    fn tree_of(html: &str) -> Tree {
        let page = td_alloc::Budget::new(1 << 22).unwrap();
        Tree::parse(html, crate::tree::Source::Markup, &page).unwrap()
    }

    fn node_by_id(tree: &Tree, id: &str) -> NodeId {
        tree.document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
            .map(|(node, _)| node)
            .unwrap()
    }

    fn entries_of(
        tree: &Tree,
        form: &str,
        submitter: Option<&str>,
        state: &dyn State,
    ) -> (Vec<(String, String)>, Entries) {
        let mut list = Vec::new();
        let form = node_by_id(tree, form);
        let submitter = submitter.map(|id| node_by_id(tree, id));
        // A file as `file:` its name, type and length; no file as empty.
        let entries = form_entries(tree, form, submitter, state, &mut |name, value| {
            let value = match value {
                Value::Text(text) => text.collect(),
                Value::File(None) => String::new(),
                Value::File(Some(f)) => format!("file:{} {} {}", f.name, f.media, f.len),
            };
            list.push((name.collect(), value));
            Ok::<(), ()>(())
        })
        .unwrap();
        (list, entries)
    }

    #[test]
    fn a_snapshot_shows_public_inputs_and_keeps_the_markup_for_submission() {
        let markup = "<form id=f><input id=q name=q value=default type=SEARCH autocomplete=On>\
                <input id=c name=c type=Checkbox checked required><input id=t autocomplete=off required>\
                <input id=no><input id=wrong type=checkbox><input id=mismatch type=text>\
                <input type=password><input type=''><input type=bogus><input autocomplete=''>\
                <input type=text autocomplete=current-password><input type=file>\
                <input type=radio><input type=email><textarea></textarea></form>\
                <template><input></template><svg><foreignObject><input></foreignObject></svg>";
        let (document, q) = first(markup, "input");
        let id = |name| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
                .unwrap()
                .0
        };
        let (c, t, no, wrong, mismatch) = (id("c"), id("t"), id("no"), id("wrong"), id("mismatch"));
        let page = td_alloc::Budget::new(1 << 20).unwrap();
        let text = "é".repeat(MAX_FIELD);
        let mut seen = Vec::new();
        let tree = Tree::from_snapshot_with_controls(document, &page, |id| {
            seen.push(id);
            if id == c || id == mismatch {
                Some(Public::Checkbox(false))
            } else if id == t {
                Some(Public::Text(&text))
            } else if id == no {
                None
            } else {
                Some(Public::Text("e\nd\u{2028}it"))
            }
        })
        .unwrap();
        drop(text);
        assert_eq!(seen, [q, c, t, no, wrong, mismatch]);
        assert!(matches!(
            tree.control(q),
            Some(Control::Field { value: "edit", .. })
        ));
        assert!(matches!(
            tree.control(c),
            Some(Control::Check { checked: false, .. })
        ));
        assert!(matches!(tree.public(t), Some(Public::Text(s)) if s.len() == MAX_FIELD));
        let invalid =
            crate::validity::first_invalid(&tree, node_by_id(&tree, "f"), &Unchanged, &page)
                .unwrap();
        assert_eq!(invalid.map(|(id, _)| id), Some(t));
        for node in [no, wrong, mismatch] {
            assert_eq!(tree.public(node), None);
            assert_eq!(tree.control(node), control(tree.document(), node));
        }
        let (entries, _) = entries_of(&tree, "f", None, &Unchanged);
        assert_eq!(
            entries,
            [
                ("q".to_string(), "default".to_string()),
                ("c".to_string(), "on".to_string())
            ]
        );
    }

    /// A form's entry list as HTML builds it: in tree order, each control
    /// as the person left it else as its markup gives it; the passed-by
    /// ones passed by; buttons only the submitter; an image's `x` and
    /// `y`; a select's chosen value or text; a text area's CR LF; a
    /// nested form's and a datalist's controls not its own.
    #[test]
    fn a_forms_entries_are_its_controls_as_left_in_tree_order() {
        let tree = tree_of(
            "<form id=f><input name=q value='a\nb'><input name=n><input value=nameless>\
             <input type=checkbox name=c checked><input type=checkbox name=v value=yes checked id=cv>\
             <input type=checkbox name=off>\
             <input type=radio name=r value=1><input type=radio name=r value=2 checked>\
             <input type=password name=p id=p><input name=d disabled value=x>\
             <fieldset disabled><input name=fd value=y></fieldset>\
             <select name=s id=s><option>One<option value=2 id=two>Two<option disabled>Off</select>\
             <select name=m multiple><option selected>a<option selected disabled>b<option selected value=c>C</select>\
             <textarea name=t>x\ny</textarea><input type=hidden name=_charset_><input type=hidden name=h value=k>\
             <input type=hidden name=sig value='h1&#10;h2'><textarea name=t2>a&#13;&#10;b</textarea>\
             <select name=l><option label=Label>Text</select>\
             <select name=g><optgroup disabled><option selected value=off>Off</optgroup><option value=on>On</select>\
             <input type=file name=up><datalist><input name=dl value=z></datalist>\
             <input type=submit name=go value=Go id=go><input type=submit name=other value=No>\
             <input type=image name=map id=map><button name=b value=B id=b>B</button></form>\
             <input name=outside value=o>",
        );
        let none = Person {
            cleared: None,
            typed: None,
            chosen: None,
        };
        let (list, entries) = entries_of(&tree, "f", Some("go"), &none);
        let pairs: Vec<(&str, &str)> = list.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("q", "ab"),
                ("n", ""),
                ("c", "on"),
                ("v", "yes"),
                ("r", "2"),
                ("p", ""),
                ("s", "One"),
                ("m", "a"),
                ("m", "c"),
                ("t", "x\r\ny"),
                ("_charset_", "UTF-8"),
                ("h", "k"),
                ("sig", "h1\r\nh2"),
                ("t2", "a\r\nb"),
                ("l", "Text"),
                ("up", ""),
                ("go", "Go"),
            ]
        );
        assert!(!entries.password, "an empty password is none");
        // The person's: a box cleared, a password typed, an option chosen;
        // an image button and a button element as submitters.
        let person = Person {
            cleared: Some(node_by_id(&tree, "cv")),
            typed: Some((node_by_id(&tree, "p"), "pw")),
            chosen: Some((node_by_id(&tree, "s"), node_by_id(&tree, "two"))),
        };
        let (list, entries) = entries_of(&tree, "f", Some("map"), &person);
        let has = |name: &str, value: &str| list.iter().any(|(n, v)| n == name && v == value);
        assert!(!list.iter().any(|(n, _)| n == "v"), "cleared: {list:?}");
        assert!(has("p", "pw") && has("s", "2") && has("map.x", "0") && has("map.y", "0"));
        assert!(!list.iter().any(|(n, _)| n == "go"), "not the submitter");
        assert!(entries.password);
        let (list, _) = entries_of(&tree, "f", Some("b"), &none);
        assert_eq!(
            list.last().map(|(n, v)| (n.as_str(), v.as_str())),
            Some(("b", "B"))
        );
    }

    /// Files a caller holds for file input `node`: `count` of them.
    #[derive(Debug)]
    struct Files {
        node: NodeId,
        count: usize,
    }
    impl State for Files {
        fn file(&self, node: NodeId, index: usize) -> Option<ChosenFile<'_>> {
            const NAMES: &[&str] = &["a.txt", "b\nc.png"];
            (node == self.node && index < self.count).then(|| ChosenFile {
                name: NAMES.get(index).copied().unwrap_or("more"),
                media: "text/plain",
                len: 3,
                at: (node, index),
            })
        }
    }

    /// A file input sends each file chosen, in order, as chosen (a name's
    /// and the bytes' line breaks kept), else one entry of no file; at
    /// most `MAX_INPUT_FILES` of them; and is shown by its first file's
    /// name and its count.
    #[test]
    fn a_file_input_sends_each_file_chosen_else_none() {
        let tree = tree_of(
            "<form id=f><input type=file name=up id=up multiple>\
             <input type=file name=other></form>",
        );
        let node = node_by_id(&tree, "up");
        let two = Files { node, count: 2 };
        let (list, _) = entries_of(&tree, "f", None, &two);
        let pairs: Vec<(&str, &str)> = list.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("up", "file:a.txt text/plain 3"),
                ("up", "file:b\nc.png text/plain 3"),
                ("other", ""),
            ]
        );
        let all = Files {
            node,
            count: usize::MAX,
        };
        let (list, _) = entries_of(&tree, "f", None, &all);
        assert_eq!(list.len(), MAX_INPUT_FILES + 1);
        assert_eq!(
            file_choice(&two, node),
            Some(FileChoice {
                count: 2,
                name: "a.txt"
            })
        );
        assert_eq!(
            file_choice(&all, node).map(|c| c.count),
            Some(MAX_INPUT_FILES)
        );
        assert_eq!(file_choice(&Files { node, count: 0 }, node), None);
    }

    /// A `multiple` select the person stepped sends their choice, not its
    /// markup's; a form nested in another by the parser's table rules
    /// keeps its controls from the outer form's list.
    #[test]
    fn a_stepped_select_and_a_nested_forms_controls() {
        let tree = tree_of(
            "<form id=f><select name=m id=m multiple><option selected value=a>A\
             <option value=b id=b>B</select>\
             <table><tr><td></form><form id=inner><input name=nested value=1></form>\
             </td></tr></table><input name=after value=2>\
             <svg><foreignObject><input name=drawn value=3></foreignObject></svg></form>\
             <template><form id=t><input><input></form><input type=submit id=ts></template>",
        );
        assert_eq!(
            implicit(&tree, node_by_id(&tree, "t")),
            None,
            "a template's form"
        );
        let inner = node_by_id(&tree, "inner");
        let f = node_by_id(&tree, "f");
        let nested = form_owner(&tree, inner) == Some(f);
        let person = Person {
            cleared: None,
            typed: None,
            chosen: Some((node_by_id(&tree, "m"), node_by_id(&tree, "b"))),
        };
        let (list, _) = entries_of(&tree, "f", None, &person);
        assert!(list.iter().any(|(n, v)| n == "m" && v == "b"), "{list:?}");
        assert!(!list.iter().any(|(n, v)| n == "m" && v == "a"), "{list:?}");
        assert!(nested, "the parser nests the inner form");
        assert!(!list.iter().any(|(n, _)| n == "nested"), "{list:?}");
        assert!(
            list.iter().any(|(n, v)| n == "after" && v == "2"),
            "walked on: {list:?}"
        );
        assert!(
            !list.iter().any(|(n, _)| n == "drawn"),
            "a drawing's: {list:?}"
        );
    }

    /// `Enter` in a field: by the default button, the first submit button
    /// (a disabled one, nothing); else by the form, when one field at
    /// most blocks implicit submission.
    #[test]
    fn implicit_submission_is_by_the_default_button_or_one_field() {
        let tree = tree_of(
            "<form id=a><input><input type=checkbox></form>\
             <form id=b><input><input type=password></form>\
             <form id=c><input><input><button type=button>x</button><input type=submit id=s1><input type=submit></form>\
             <form id=d><input><input type=submit disabled></form>\
             <form id=e><input type=image id=img></form>",
        );
        let of = |id: &str| implicit(&tree, node_by_id(&tree, id));
        assert_eq!(of("a"), Some(None), "one field: the form");
        assert_eq!(of("b"), None, "two fields, no button: nothing");
        assert_eq!(
            of("c"),
            Some(Some(node_by_id(&tree, "s1"))),
            "the first submit button"
        );
        assert_eq!(of("d"), None, "a disabled default button: nothing");
        assert_eq!(of("e"), Some(Some(node_by_id(&tree, "img"))));
    }

    /// A form owns the controls it holds that name no form and those
    /// anywhere naming it, in tree order: they are its entries, its
    /// default button and its fields; one it holds naming another form,
    /// or none, is not its own; one in a `datalist` is owned but never
    /// sent.
    #[test]
    fn a_forms_controls_include_those_its_id_is_named_by() {
        let tree = tree_of(
            "<input name=before form=f value=1><input type=submit id=early form=f>\
             <form id=f><input name=in value=2><input name=away form=g value=x>\
             <input name=lost form=nothing value=y><input type=submit id=own></form>\
             <form id=g><input name=fromg form=f value=3></form>\
             <datalist><input name=listed form=f value=z id=listed></datalist>\
             <p><select name=after form=f><option>5</select>\
             <form id=h><input></form><input form=h><input form=h>",
        );
        let none = Person {
            cleared: None,
            typed: None,
            chosen: None,
        };
        let (list, _) = entries_of(&tree, "f", None, &none);
        let pairs: Vec<(&str, &str)> = list.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [("before", "1"), ("in", "2"), ("fromg", "3"), ("after", "5")]
        );
        let (list, _) = entries_of(&tree, "g", None, &none);
        assert_eq!(list, [("away".to_string(), "x".to_string())]);
        let f = node_by_id(&tree, "f");
        let mine: Vec<NodeId> = owned(&tree, f).map(|(id, _)| id).collect();
        assert_eq!(mine.len(), 7, "the listed one is the form's");
        assert!(owned(&tree, f).any(|(id, barred)| id == node_by_id(&tree, "listed") && barred));
        assert_eq!(
            implicit(&tree, f),
            Some(Some(node_by_id(&tree, "early"))),
            "the first submit button in tree order, outside it"
        );
        assert_eq!(
            implicit(&tree, node_by_id(&tree, "h")),
            None,
            "three fields, two of them outside"
        );
    }

    /// HTML's rules for non-negative integers, and a field's scalars: no
    /// control character, line or paragraph separator, at most
    /// `MAX_FIELD` bytes, and the raw scan bounded.
    #[test]
    fn integers_and_a_fields_scalars_are_read_as_html_reads_them() {
        for (text, want) in [
            ("3", Some(3)),
            ("3px", Some(3)),
            (" \t+4.5", Some(4)),
            ("-0", Some(0)),
            ("-1", None),
            ("x", None),
            ("", None),
            ("\u{a0}3", None),
            ("99999999999999999999999", Some(usize::MAX)),
        ] {
            assert_eq!(non_negative(text), want, "{text:?}");
        }
        let kept: String = field_scalars("a\nb\tc\u{2028}d\u{2029}e\u{7}f").collect();
        assert_eq!(kept, "abcdef");
        let wide = "é".repeat(MAX_FIELD);
        assert_eq!(
            field_scalars(&wide).count(),
            MAX_FIELD / 2,
            "bytes, not scalars"
        );
        let noise = format!("{}abc", "\u{1}".repeat(MAX_FIELD_SCAN));
        assert_eq!(field_scalars(&noise).count(), 0, "the scan bounded");
    }

    #[test]
    fn each_control_is_sized_from_its_attributes_and_the_font() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let size = |html: &str, name: &str| {
            let (document, node) = first(html, name);
            let control = control(&document, node).unwrap();
            let size = intrinsic(&control, &document, node, &mut Fixed, &style);
            (size.width.unwrap() / UNIT, size.height.unwrap() / UNIT)
        };
        // 10 digits of 8 px, 2 px padding and 1 px border each side; a
        // line of 16 px, 1 px padding and 1 px border each side.
        assert_eq!(size("<input size=10>", "input"), (86, 20));
        assert_eq!(size("<input type=checkbox>", "input"), (13, 13));
        assert_eq!(size("<input type=submit value=Go>", "input"), (30, 20));
        // A file input: its label's 11 scalars, a padding either side of
        // a 1 px rule, `FILE_ROOM` digits, and a button's padding.
        assert_eq!(size("<input type=file>", "input"), (88 + 13 + 160 + 14, 20));
        // Its widest option, `three`, and the arrow's 16 px.
        assert_eq!(
            size("<select><option>a<option>three</select>", "select"),
            (62, 20)
        );
        assert_eq!(
            size("<textarea cols=5 rows=3></textarea>", "textarea"),
            (46, 52)
        );
        // A label's first `MAX_LABEL` scalars, control characters among
        // them passed by.
        let long = format!("<input type=submit value='{}x'>", "\u{1}".repeat(MAX_LABEL));
        assert_eq!(size(&long, "input"), (14, 20));
    }

    #[test]
    fn a_one_line_controls_text_is_its_baseline_and_no_other_has_one() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let of = |html: &str, name: &str| {
            let (document, node) = first(html, name);
            let control = control(&document, node).unwrap();
            own_baseline(&control, &mut Fixed, &style).map(|at| at / UNIT)
        };
        // Its 1 px border and 1 px padding, and the font's 12 px ascent.
        assert_eq!(of("<input>", "input"), Some(14));
        assert_eq!(of("<input type=submit>", "input"), Some(14));
        assert_eq!(of("<input type=file>", "input"), Some(14));
        assert_eq!(of("<select><option>a</select>", "select"), Some(14));
        // Its bottom on the line's baseline, as a picture's.
        assert_eq!(of("<input type=checkbox>", "input"), None);
        assert_eq!(of("<input type=radio>", "input"), None);
        assert_eq!(of("<textarea></textarea>", "textarea"), None);
    }

    /// A file input shows the one file's name, how many when more, else
    /// that none is chosen.
    #[test]
    fn a_file_input_shows_a_name_a_count_or_none() {
        let mut digits = [0u8; 32];
        let choice = |count| {
            Some(FileChoice {
                count,
                name: "a.txt",
            })
        };
        assert_eq!(file_shown(None, &mut digits), NO_FILE);
        assert_eq!(file_shown(choice(0), &mut digits), NO_FILE);
        assert_eq!(file_shown(choice(1), &mut digits), "a.txt");
        assert_eq!(file_shown(choice(2), &mut digits), "2 files");
        assert_eq!(file_shown(choice(32), &mut digits), "32 files");
        assert_eq!(
            file_shown(choice(usize::MAX), &mut digits),
            "18446744073709551615 files"
        );
    }

    #[test]
    fn a_lines_baseline_is_centred_down_the_box() {
        // A 20 px box: 2 px inset, its 16 px line, a 12 px ascent.
        assert_eq!(
            baseline(FIELD_PADDING, units(16), units(12), units(20)),
            units(14)
        );
        // 20 px taller: the line 10 px lower.
        assert_eq!(
            baseline(FIELD_PADDING, units(16), units(12), units(40)),
            units(24)
        );
        // Shorter than its line: the line at the inset.
        assert_eq!(
            baseline(FIELD_PADDING, units(16), units(12), units(10)),
            units(14)
        );
    }
}
