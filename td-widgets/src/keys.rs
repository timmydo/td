//! The key list a window shows over its frame on `CHORD`: the sections of
//! keys its program says it binds, then the window's own, in a bordered
//! panel with a title bar, scrolled by the reading keys and the wheel and
//! closed by `Escape`, `q`, `CHORD` again or a left press. A program says
//! what its keys are as `Section`s of `Row`s, the keys spelled as the
//! keymap spells its chords (`j/Down`, `C-x C-s`) and what they do;
//! `check` holds a program's rows to that spelling, and `lines` shows
//! each description as a sentence. Pure: the lines, a chord's effect on
//! the list's state and a draw stream, and the `Overlay` a window keeps
//! them in.

use crate::chrome::{Item, List, ROW};
use crate::theme;
pub use td_draw::cells::{MAX_KEYS_COLUMN, MIN_WRAP};
use td_draw::palette::{ACCENT, BORDER, CHROME, PAPER, SELECTED};
use td_draw::{fill, text_run, Draw, GlyphStyle, Rect, Surface};
use td_font::prose::CELL_WIDTH;
pub use td_keyboard::help::{Help, Step, CHORD};
use td_keyboard::shortcuts;
pub use td_keyboard::shortcuts::{row, spelled, Row, SPACE, WORDS};
use td_std::prelude::*;

/// The label of a bar's or a strip's button that opens the list.
pub const BUTTON: &str = "Help";
/// The label of the item that opens the list in a menu named `BUTTON`.
pub const ITEM: &str = "Keys";
/// The panel's widest extent in cells.
pub const MAX_COLUMNS: usize = 100;
/// The panel's margin from the surface's edges, in cells.
pub const MARGIN: usize = 2;
pub const TITLE: &str = "Keys";
/// How to close the list, at the title bar's right where it fits beside
/// `TITLE`.
pub const TITLE_HINT: &str = "F1, q, Escape or a click closes";
/// A titled block of rows: a view's keys, a mode's, the window's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Section {
    pub title: &'static str,
    pub rows: Vec<Row>,
}

impl Section {
    pub fn new(title: &'static str, rows: &[(&'static str, &'static str)]) -> Self {
        let admission = td_alloc::Alloc::UNLIMITED;
        Self::new_in(&admission, title, rows).unwrap_or_else(|_| Self {
            title,
            rows: Vec::new(),
        })
    }

    pub fn new_in(
        admission: &dyn td_alloc::Reservations,
        title: &'static str,
        rows: &[(&'static str, &'static str)],
    ) -> Result<Self, td_alloc::Error> {
        let mut owned = Vec::new();
        td_alloc::reserve_vec_exact(admission, &mut owned, rows.len())?;
        for pair in rows {
            td_alloc::push_in(admission, &mut owned, row(*pair))?;
        }
        Ok(Self { title, rows: owned })
    }
}

const WINDOW_ROWS: &[(&str, &str)] = &[
    (CHORD, "show or hide this list of keys"),
    (theme::CHORD, "next colour theme, kept for this program"),
];

/// The window's own keys, which every list ends with.
pub fn window() -> Section {
    Section::new("Window", WINDOW_ROWS)
}

/// One problem per cell of `sections` that breaks the list's spelling or
/// style, naming its section and row: a keys cell `spelled` refuses, a
/// row with keys and a blank description, a description whose first
/// word is one letter other than `a` (a key's name or a variable, which
/// `sentence` would capitalise), or a section title not starting with an
/// upper-case letter. A row with empty keys is prose, or with an empty
/// description a spacer, and is held only to that first word.
pub fn check(sections: &[Section]) -> Vec<String> {
    checked(sections, shortcuts::keymap_problem)
}

/// `check` without the spelling, for a program whose rows show the
/// spelling of its own menus (td-editor's key profiles): the
/// descriptions and titles as `check` holds them, and alternatives
/// joined by a `/` with no space beside it.
pub fn check_style(sections: &[Section]) -> Vec<String> {
    checked(sections, shortcuts::style_problem)
}

fn checked(
    sections: &[Section],
    keys_problem: impl Fn(&str) -> Option<&'static str>,
) -> Vec<String> {
    let mut out = Vec::new();
    for section in sections {
        shortcuts::check(section.title, &section.rows, &keys_problem, |problem| {
            out.push(format!("{problem}"));
        });
    }
    out
}

/// One line of the list: a section's title, or a row as text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    pub text: String,
    pub title: bool,
}

/// The list's lines for `sections` at `columns` cells wide: each
/// section's title, then its rows, indented, with the keys padded to the
/// widest of them all but at most `MAX_KEYS_COLUMN`, a blank line between
/// sections. Each description is shown as a `sentence`. A description
/// wider than what is left of `columns` wraps at its spaces onto lines
/// under it, a word wider than that at its width; the space left is at
/// least `MIN_WRAP`.
pub fn lines(sections: &[Section], columns: usize) -> Vec<Line> {
    let admission = td_alloc::Alloc::UNLIMITED;
    lines_in(&admission, sections, columns).unwrap_or_default()
}

fn collect_chars(
    admission: &dyn td_alloc::Reservations,
    chars: impl Iterator<Item = char>,
) -> Result<String, td_alloc::Error> {
    let mut out = String::new();
    for ch in chars {
        td_alloc::push_str_in(admission, &mut out, ch.encode_utf8(&mut [0; 4]))?;
    }
    Ok(out)
}

pub fn lines_in(
    admission: &dyn td_alloc::Reservations,
    sections: &[Section],
    columns: usize,
) -> Result<Vec<Line>, td_alloc::Error> {
    let keys = sections
        .iter()
        .flat_map(|section| &section.rows)
        .map(|row| row.keys);
    let layout = td_draw::cells::KeyLayout::new(keys, columns);
    let mut out = Vec::new();
    let plain = |text: String| Line { text, title: false };
    for section in sections {
        if !out.is_empty() {
            td_alloc::push_in(admission, &mut out, plain(String::new()))?;
        }
        td_alloc::push_in(
            admission,
            &mut out,
            Line {
                text: td_alloc::string_in(admission, section.title)?,
                title: true,
            },
        )?;
        for row in &section.rows {
            for line in layout.row(row.keys, row.what) {
                td_alloc::push_in(admission, &mut out, plain(collect_chars(admission, line)?))?;
            }
        }
    }
    Ok(out)
}

/// `what`, trimmed, as a sentence: a lower-case ASCII letter first is
/// upper-cased, and a `.` ends it unless it ends in `.`, `?`, `!` or `:`
/// already. A blank description stays blank.
pub fn sentence(what: &str) -> String {
    let admission = td_alloc::Alloc::UNLIMITED;
    collect_chars(&admission, td_draw::cells::sentence(what)).unwrap_or_default()
}

/// The panel over a surface: `MARGIN` cells in from its edges and at most
/// `MAX_COLUMNS` cells wide, centred, a one-pixel border at the scale
/// around a `ROW`-tall title bar and the list under it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Panel {
    pub frame: Rect,
    pub title: Rect,
    pub list: List,
}

impl Panel {
    /// `None` when the surface cannot hold the title bar and one row.
    pub fn new(surface: Surface) -> Option<Self> {
        let s = surface.scale.value();
        let margin = MARGIN.checked_mul(CELL_WIDTH)?.checked_mul(s)?;
        let width = surface
            .width
            .checked_sub(margin.checked_mul(2)?)?
            .min(MAX_COLUMNS.checked_mul(CELL_WIDTH)?.checked_mul(s)?);
        let height = surface.height.checked_sub(margin.checked_mul(2)?)?;
        let frame = Rect {
            x: i64::try_from((surface.width - width) / 2).ok()?,
            y: i64::try_from(margin).ok()?,
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
        };
        let border = u32::try_from(s).ok()?;
        let inner = Rect {
            x: frame.x + i64::from(border),
            y: frame.y + i64::from(border),
            width: frame.width.checked_sub(border.checked_mul(2)?)?,
            height: frame.height.checked_sub(border.checked_mul(2)?)?,
        };
        let title = Rect {
            height: u32::try_from(ROW.checked_mul(s)?).ok()?,
            ..inner
        };
        let list = List::new(
            surface,
            Rect {
                y: inner.y + i64::from(title.height),
                height: inner.height.checked_sub(title.height)?,
                ..inner
            },
        )?;
        (list.rows() > 0).then_some(Self { frame, title, list })
    }

    /// The lines shown at once.
    pub fn page(&self) -> usize {
        self.list.rows()
    }

    /// The cells a line has: the row's text starts after the list's inset
    /// and its two-cell prefix, and stops an inset short of the gutter.
    pub fn columns(&self, surface: Surface) -> usize {
        let cell = CELL_WIDTH.saturating_mul(surface.scale.value()).max(1);
        (self.list.body().width as usize / cell).saturating_sub(4)
    }

    /// Paints the panel showing `lines` from `help`'s first: the border,
    /// the title bar in the selection's colours with `TITLE` at its left
    /// and `TITLE_HINT` at its right, and the lines as the list's rows,
    /// each title in `ACCENT`.
    pub fn emit(
        &self,
        surface: Surface,
        help: &Help,
        lines: &[Line],
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let s = surface.scale.value() as i64;
        let cell = CELL_WIDTH as i64 * s;
        fill(self.frame, BORDER, damage, sink);
        fill(self.title, SELECTED, damage, sink);
        let style = GlyphStyle::medium(PAPER, SELECTED);
        let top = self.title.y + 4 * s;
        text_run(
            surface.scale,
            TITLE.chars(),
            (self.title.x + cell, top),
            self.title,
            style,
            damage,
            sink,
        );
        // Where it would meet the title it is left out.
        let hint = TITLE_HINT.chars().count() as i64 + 1;
        let room = i64::from(self.title.width) / cell.max(1);
        if room >= hint + TITLE.chars().count() as i64 + 2 {
            text_run(
                surface.scale,
                TITLE_HINT.chars(),
                (
                    self.title.x + i64::from(self.title.width) - hint * cell,
                    top,
                ),
                self.title,
                style,
                damage,
                sink,
            );
        }
        let first = help.first().min(lines.len());
        let shown = lines.get(first..).unwrap_or_default();
        // A title's row is left blank here and painted in the accent below.
        let items = shown.iter().map(|line| Item {
            label: if line.title { "" } else { &line.text },
            meta: "",
            enabled: true,
            marked: false,
        });
        // No row is selected: the list is read, not chosen from.
        self.list
            .emit(items, first, usize::MAX, lines.len(), damage, sink);
        let accent = GlyphStyle::medium(ACCENT, CHROME);
        // Chrome's row label sits one cell's inset and its two-cell
        // prefix in, four pixels down at the scale.
        for (index, line) in shown.iter().enumerate() {
            let Some(rect) = self.list.row(index) else {
                break;
            };
            if line.title {
                text_run(
                    surface.scale,
                    line.text.chars(),
                    (rect.x + 3 * cell, rect.y + 4 * s),
                    rect,
                    accent,
                    damage,
                    sink,
                );
            }
        }
    }
}

/// The key list as a window keeps it over its frame: the list's state,
/// the sections it was opened with, and their lines laid out at the
/// surface's width. A window routes its keyboard's chords, its wheel and
/// its resizes here while the list is open, and paints it last, as
/// td-ui/DESIGN.md's "Key list" says.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Overlay {
    help: Help,
    sections: Vec<Section>,
    lines: Vec<Line>,
}

impl Overlay {
    pub fn is_open(&self) -> bool {
        self.help.is_open()
    }

    pub fn help(&self) -> Help {
        self.help
    }

    /// The lines as laid out for the surface last given.
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// Opens from the top with `sections`, then `window`'s, laid out for
    /// `surface`.
    pub fn open(&mut self, sections: Vec<Section>, surface: Surface) {
        let admission = td_alloc::Alloc::UNLIMITED;
        let _ = self.open_in(&admission, sections, surface);
    }

    /// Publish sections, lines and scroll position only together.
    pub fn open_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        mut sections: Vec<Section>,
        surface: Surface,
    ) -> Result<(), td_alloc::Error> {
        let window = Section::new_in(admission, "Window", WINDOW_ROWS)?;
        td_alloc::push_in(admission, &mut sections, window)?;
        let lines = Self::layout_in(admission, &sections, surface)?;
        self.sections = sections;
        self.lines = lines;
        self.help.open();
        Ok(())
    }

    fn layout_in(
        admission: &dyn td_alloc::Reservations,
        sections: &[Section],
        surface: Surface,
    ) -> Result<Vec<Line>, td_alloc::Error> {
        let columns = Panel::new(surface).map_or(usize::MAX, |panel| panel.columns(surface));
        lines_in(admission, sections, columns)
    }

    /// Lays the open list out again for `surface`, as after a resize,
    /// its first line held to the new last page.
    pub fn lay_out(&mut self, surface: Surface) {
        let admission = td_alloc::Alloc::UNLIMITED;
        let _ = self.lay_out_in(&admission, surface);
    }

    pub fn lay_out_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        surface: Surface,
    ) -> Result<(), td_alloc::Error> {
        if self.is_open() {
            self.lines = Self::layout_in(admission, &self.sections, surface)?;
            self.help.clamp(self.lines.len(), page(surface));
        }
        Ok(())
    }

    /// Closes the list and drops its lines, as for a focus or mode the
    /// window ends it on.
    pub fn close(&mut self) {
        *self = Self::default();
    }

    /// A chord while the list is open (`Help::key`), over `surface`'s
    /// page; closing drops the lines. A closed list keeps nothing.
    pub fn key(&mut self, chord: &str, surface: Surface) -> Step {
        if !self.is_open() {
            return Step::Kept;
        }
        let step = self.help.key(chord, self.lines.len(), page(surface));
        if step == Step::Closed {
            self.close();
        }
        step
    }

    /// A left-button press while the list is open: it closes the list as
    /// `Escape` does, and the window lets neither it nor the release
    /// after it reach anything else. On a closed list it returns `Kept`
    /// and changes nothing, so there is nothing to repaint.
    pub fn press(&mut self) -> Step {
        if !self.is_open() {
            return Step::Kept;
        }
        self.close();
        Step::Closed
    }

    /// Wheel travel of `rows` lines over `surface`'s page, while open.
    pub fn wheel(&mut self, rows: isize, surface: Surface) {
        if self.is_open() {
            self.help.wheel(rows, self.lines.len(), page(surface));
        }
    }

    /// Paints the open list over `surface`, its first line held to the
    /// last page first; nothing when it is closed or the surface holds no
    /// panel, the list keeping its keys all the same.
    pub fn emit(&mut self, surface: Surface, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if !self.is_open() {
            return;
        }
        let Some(panel) = Panel::new(surface) else {
            return;
        };
        self.help.clamp(self.lines.len(), panel.page());
        panel.emit(surface, &self.help, &self.lines, damage, sink);
    }
}

/// The lines a panel over `surface` shows at once; one without a panel.
fn page(surface: Surface) -> usize {
    Panel::new(surface).map_or(1, |panel| panel.page())
}
