//! Enrollment and input refresh. Preparation requires a submitted review frame.
use super::{Event, Layout};
use crate::worker;
use td_ui::chrome::{Button, TextEntry};
use td_ui::entry_model::{Action, EntryModel, Refusal};
use td_ui::raster::{text_run, Draw, GlyphStyle, Rect, ACCENT, INK, PAPER, WARNING};
use td_ui::window::{Clipboard, Input, PointerPhase};

const LABEL: &[(&str, &str)] = &[
    ("Checkout", "/home/me/src/td"),
    ("Main source", "reader:td.git"),
    ("New cache", "/home/me/builds/first"),
    ("Builder SSH", "laptop"),
    ("Slots", "1 to 16"),
    ("Suite ID", "Paste 64 hex digits"),
    ("KVM kit", "Absolute path or type host"),
];

#[derive(Clone, Copy, PartialEq)]
enum ButtonId {
    Next,
    Back,
}

pub(super) struct Form {
    refresh: Option<worker::Refresh>,
    fields: [EntryModel; 7],
    focus: usize,
    review: Option<usize>,
    problem: Option<&'static str>,
    pressed: Option<ButtonId>,
    shown: bool,
    pasting: bool,
}

impl Form {
    pub(super) fn new(refresh: Option<worker::Refresh>) -> Result<Self, Refusal> {
        let mut host = EntryModel::new(255)?;
        let mut slots = EntryModel::new(2)?;
        let mut suite = EntryModel::new(64)?;
        let mut kit = EntryModel::new(1024)?;
        if let Some(old) = &refresh {
            let mut buf = [0; 2];
            host.set_text("Keep current transport")?;
            slots.set_text(
                td_alloc::format_into(&mut buf, format_args!("{}", old.slots))
                    .map_err(|_| Refusal::Limit)?,
            )?;
            suite.set_text(old.suite())?;
            kit.set_text("Keep current isolation")?;
        } else {
            slots.set_text("1")?;
        }
        Ok(Self {
            refresh,
            fields: [
                EntryModel::new(1024)?,
                EntryModel::new(1024)?,
                EntryModel::new(970)?,
                host,
                slots,
                suite,
                kit,
            ],
            focus: 0,
            review: None,
            problem: None,
            pressed: None,
            shown: false,
            pasting: false,
        })
    }

    pub(super) fn retry(&self, summary: worker::Summary) -> bool {
        self.refresh.map_or_else(
            || summary.unconfigured(),
            |old| summary.refresh == Some(old),
        )
    }

    fn fixed(refresh: bool, i: usize) -> bool {
        refresh && matches!(i, 3 | 4 | 6)
    }

    fn label(&self, i: usize, label: &'static str) -> &'static str {
        if i == 6 && self.refresh.is_some() {
            "Isolation"
        } else if i == 3 && self.refresh.is_some() {
            "Connection"
        } else {
            label
        }
    }

    fn values(&self) -> worker::Fields<'_> {
        self.fields.each_ref().map(EntryModel::text)
    }

    pub(super) fn reset(&mut self) {
        self.pressed = None;
        self.shown = false;
        self.pasting = false;
        self.review = None;
    }

    pub(super) fn failed(&mut self) {
        self.reset();
        self.problem = Some(if self.refresh.is_some() {
            "Refresh failed. Use a fresh cache path."
        } else {
            "Setup failed. Check kit, tree and reader."
        });
    }

    pub(super) fn back(&mut self) -> bool {
        let reviewing = self.review.is_some();
        self.reset();
        reviewing
    }

    pub(super) fn paste(&mut self, clipboard: &mut dyn Clipboard) {
        if self.review.is_none() && self.shown {
            self.pasting = clipboard.paste().is_ok();
            if !self.pasting {
                self.problem = Some("Clipboard text unavailable.");
            }
        }
    }

    pub(super) fn submitted(&mut self, layout: Layout) {
        self.shown = layout.toggle().is_some();
    }

    fn row(layout: Layout, i: usize) -> usize {
        1 + (i + 1) * if layout.rows() >= 7 { 2 } else { 1 }
    }

    fn entry(layout: Layout, i: usize) -> Option<TextEntry> {
        layout.toggle()?;
        TextEntry::new(
            layout.0,
            layout.rect(13, Self::row(layout, i), layout.width() - 13),
        )
    }

    fn button(&self, layout: Layout, id: ButtonId) -> Option<Button> {
        layout.toggle()?;
        let row = layout.rows() + 10;
        // A second click after a frame submission cannot grant trust.
        let (x, w) = match id {
            ButtonId::Back => (0, 8),
            ButtonId::Next if self.final_page(layout) => (layout.width() - 19, 19),
            ButtonId::Next => (9, 14),
        };
        Button::new(layout.0, layout.rect(x, row, w))
    }

    fn target(&self, layout: Layout, x: i64, y: i64) -> Option<ButtonId> {
        [ButtonId::Next, ButtonId::Back]
            .into_iter()
            .find(|&id| self.button(layout, id).is_some_and(|b| b.hit(x, y)))
    }

    // Review values have passed printable ASCII validation. Wrap all bytes,
    // including those beyond the visible part of a scrolled entry.
    fn lines(&self, layout: Layout) -> impl Iterator<Item = (&'static str, &str)> {
        let cols = layout.width().saturating_sub(13).max(1);
        LABEL
            .iter()
            .enumerate()
            .map(|(i, &(label, _))| self.label(i, label))
            .zip(self.values())
            .flat_map(move |(label, v)| {
                v.as_bytes()
                    .chunks(cols)
                    .enumerate()
                    .filter_map(move |(i, b)| {
                        Some((
                            if i == 0 { label } else { "" },
                            std::str::from_utf8(b).ok()?,
                        ))
                    })
            })
    }

    fn page_size(layout: Layout) -> usize {
        layout.rows() + 5
    }

    fn final_page(&self, layout: Layout) -> bool {
        self.review
            .is_some_and(|offset| offset + Self::page_size(layout) >= self.lines(layout).count())
    }

    fn next(&mut self, layout: Layout) -> Event {
        self.pasting = false;
        self.shown = false;
        self.pressed = None;
        self.problem = None;
        if let Some(offset) = self.review {
            if !self.final_page(layout) {
                self.review = Some(offset + Self::page_size(layout));
                return Event::None;
            }
            if let Ok(command) = worker::prepare(self.values(), self.refresh.as_ref()) {
                return Event::Run(command);
            }
        }
        match worker::validate(self.values(), self.refresh.as_ref()) {
            Ok(()) => self.review = Some(0),
            Err((index, problem)) => {
                self.focus = index;
                self.problem = Some(problem);
            }
        }
        Event::None
    }

    pub(super) fn input(&mut self, input: Input<'_>, layout: Layout) -> Event {
        if !self.shown {
            return Event::None;
        }
        let paste = matches!(input, Input::Paste(_)) && self.pasting;
        if matches!(
            input,
            Input::Paste(_)
                | Input::Key { .. }
                | Input::Pointer {
                    phase: PointerPhase::Press,
                    ..
                }
        ) {
            self.pasting = false;
        }
        match input {
            Input::CancelPointer => self.pressed = None,
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                extend,
                ..
            } => {
                self.pressed = self.target(layout, x, y);
                if self.review.is_none() {
                    let refresh = self.refresh.is_some();
                    for (i, field) in self.fields.iter_mut().enumerate() {
                        if Self::fixed(refresh, i) {
                            continue;
                        }
                        if let Some(entry) =
                            Self::entry(layout, i).filter(|e| e.rect().contains(x, y))
                        {
                            self.focus = i;
                            self.problem = None;
                            field.place(entry, x, y, extend);
                            field.reveal(entry);
                        }
                    }
                }
            }
            Input::Pointer {
                phase: PointerPhase::Release,
                x,
                y,
                ..
            } => {
                if let Some(id) = self
                    .pressed
                    .take()
                    .filter(|&id| self.target(layout, x, y) == Some(id))
                {
                    if id == ButtonId::Next {
                        return self.next(layout);
                    }
                    if !self.back() {
                        return Event::Cancel;
                    }
                }
            }
            Input::Key {
                chord: "Return",
                repeat: false,
            } if !self.final_page(layout) => return self.next(layout),
            Input::Key {
                chord: "C-Return",
                repeat: false,
            } if self.final_page(layout) => return self.next(layout),
            _ if self.review.is_some() => {}
            Input::Key {
                chord: "Tab" | "Down",
                ..
            } => {
                self.focus = (self.focus + 1) % self.fields.len();
                while Self::fixed(self.refresh.is_some(), self.focus) {
                    self.focus = (self.focus + 1) % self.fields.len();
                }
                self.problem = None;
            }
            Input::Key {
                chord: "S-Tab" | "Up",
                ..
            } => {
                self.focus = (self.focus + self.fields.len() - 1) % self.fields.len();
                while Self::fixed(self.refresh.is_some(), self.focus) {
                    self.focus = (self.focus + self.fields.len() - 1) % self.fields.len();
                }
                self.problem = None;
            }
            _ => {
                if let Some(field) = self.fields.get_mut(self.focus) {
                    let result = match input {
                        Input::Paste(value) if paste => field.paste(value),
                        Input::Key { chord, .. } => match Action::from_chord(chord) {
                            Some(a) => field.act(a),
                            None => return Event::None,
                        },
                        _ => return Event::None,
                    };
                    self.problem = result
                        .err()
                        .map(|_| "Entry too long or contains a line break.");
                }
            }
        }
        self.reveal(layout);
        Event::None
    }

    pub(super) fn reveal(&mut self, layout: Layout) {
        for (i, field) in self.fields.iter_mut().enumerate() {
            if let Some(entry) = Self::entry(layout, i) {
                field.reveal(entry);
            }
        }
    }

    pub(super) fn status(&self, layout: Layout) -> &'static str {
        if self.final_page(layout) {
            "Ctrl+Return  Trust and prepare    Esc  Edit"
        } else if self.review.is_some() {
            "Return  Next page    Esc  Edit"
        } else {
            "Tab  Next    Ctrl+V  Paste    Esc  Cancel"
        }
    }

    pub(super) fn emit(
        &self,
        layout: Layout,
        focused: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let width = layout.width();
        let line = |x, y, text: &str, style, sink: &mut dyn FnMut(Draw)| {
            let clip = layout.rect(x, y, width - x);
            text_run(
                layout.0.scale,
                text.chars(),
                (clip.x, clip.y + 4 * layout.0.scale.value() as i64),
                clip,
                style,
                damage,
                sink,
            );
        };
        let body = GlyphStyle::medium(INK, PAPER);
        let accent = GlyphStyle::medium(ACCENT, PAPER);
        let warning = GlyphStyle::medium(WARNING, PAPER);
        let buttons = layout.rows() + 10;
        let (next, back) = if let Some(offset) = self.review {
            line(
                0,
                1,
                if self.refresh.is_some() {
                    "Review replacement inputs"
                } else {
                    "Review builder setup"
                },
                body.bold(),
                sink,
            );
            for (row, (name, value)) in self
                .lines(layout)
                .skip(offset)
                .take(Self::page_size(layout))
                .enumerate()
            {
                line(0, 2 + row, name, accent, sink);
                line(13, 2 + row, value, body, sink);
            }
            line(
                0,
                buttons - 3,
                "Setup runs code with your permissions.",
                warning,
                sink,
            );
            line(
                0,
                buttons - 2,
                if self.refresh.is_none()
                    && self.fields.last().is_some_and(|kit| kit.text() == "host")
                {
                    "Host sandbox only. No disposable VM."
                } else if self.refresh.is_none() {
                    "Trust the checkout and KVM kit."
                } else {
                    "Trust only a clean, idle td checkout."
                },
                body,
                sink,
            );
            line(
                0,
                buttons - 1,
                "The builder stays disabled after setup.",
                body,
                sink,
            );
            (
                if self.final_page(layout) {
                    "Trust and prepare"
                } else {
                    "Next page"
                },
                "Edit",
            )
        } else {
            line(
                0,
                1,
                if self.refresh.is_some() {
                    "Refresh builder tools and cache"
                } else {
                    "Set up Forge Builder"
                },
                body.bold(),
                sink,
            );
            for (i, (&(label, hint), field)) in LABEL.iter().zip(self.fields.iter()).enumerate() {
                if let Some(entry) = Self::entry(layout, i) {
                    let active = i == self.focus && focused;
                    line(
                        0,
                        Self::row(layout, i),
                        self.label(i, label),
                        if active { accent.bold() } else { body },
                        sink,
                    );
                    if Self::fixed(self.refresh.is_some(), i) {
                        line(13, Self::row(layout, i), field.text(), body, sink);
                    } else {
                        entry.emit(field.field(hint, active, active), damage, sink);
                    }
                }
            }
            if let Some(error) = self.problem {
                line(0, buttons - 1, error, warning, sink);
            } else {
                line(
                    0,
                    buttons - 1,
                    if self.refresh.is_some() {
                        "The previous cache and reports stay."
                    } else {
                        "Use separate reader and builder aliases."
                    },
                    accent,
                    sink,
                );
            }
            (
                if self.refresh.is_some() {
                    "Review"
                } else {
                    "Review setup"
                },
                "Cancel",
            )
        };
        for (id, label) in [(ButtonId::Next, next), (ButtonId::Back, back)] {
            if let Some(b) = self.button(layout, id) {
                b.emit(
                    label,
                    focused && self.pressed == Some(id),
                    focused,
                    damage,
                    sink,
                );
            }
        }
    }
}
