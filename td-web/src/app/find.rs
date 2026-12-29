//! Find uses the status band without resizing the document.
use super::*;
use navigation::Hit;
use td_ui::chrome::Button;
use td_ui::raster::{text_run, GlyphStyle, INK};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Entry { last_x: i64 },
    Previous,
    Next,
    Close,
}

struct Bar {
    entry: TextEntry,
    count: Rect,
    wide: bool,
}

impl Bar {
    fn new(surface: Surface) -> Option<Self> {
        let row = Status::new(surface).rect();
        let scale = surface.scale.value();
        let width = surface.width / scale;
        let wide = width >= 432;
        let controls = match width {
            432.. => 204,
            148.. => 84,
            92.. => 28,
            _ => 0,
        };
        // A capped result can read "10000/10000+".
        let count = if width >= 260 { 14 * CELL_WIDTH } else { 0 };
        let entry = TextEntry::new(
            surface,
            Rect {
                width: (surface.width - (controls + count) * scale) as u32,
                ..row
            },
        )?;
        Some(Self {
            entry,
            count: Rect {
                x: i64::from(entry.rect().width),
                width: (count * scale) as u32,
                ..row
            },
            wide,
        })
    }

    fn buttons(&self, surface: Surface) -> impl Iterator<Item = (Button, Part, &'static str)> {
        let mut right = surface.width;
        let left = self.entry.rect().width as usize + self.count.width as usize;
        let wide = self.wide;
        [
            (Part::Close, "Close", "X", 64),
            (Part::Next, "Next", ">", 56),
            (Part::Previous, "Previous", "<", 84),
        ]
        .into_iter()
        .filter_map(move |(part, label, short, pixels)| {
            let width = if wide { pixels } else { 28 } * surface.scale.value();
            right = right.checked_sub(width)?;
            if right < left {
                return None;
            }
            let rect = Rect {
                x: right as i64,
                width: width as u32,
                ..Status::new(surface).rect()
            };
            Some((
                Button::new(surface, rect)?,
                part,
                if wide { label } else { short },
            ))
        })
    }
}

impl App {
    pub(super) fn find_hit(&self, x: i64, y: i64) -> Option<Hit> {
        if self.focus != Focus::Find || !self.status().rect().contains(x, y) {
            return None;
        }
        if self.message.is_some() {
            return Some(Hit::Disabled);
        }
        let bar = Bar::new(self.surface)?;
        if bar.entry.rect().contains(x, y) {
            return Some(Hit::Find(Part::Entry { last_x: x }));
        }
        Some(
            bar.buttons(self.surface)
                .find(|(b, _, _)| b.hit(x, y))
                .map_or(Hit::Disabled, |(_, part, _)| Hit::Find(part)),
        )
    }

    pub(super) fn find_enabled(&self, part: Part) -> bool {
        match part {
            Part::Previous | Part::Next => {
                !self.query.text().is_empty()
                    && self.current.laid().is_some()
                    && (self.needs_find() || !self.current.view.hits().is_empty())
            }
            Part::Entry { .. } | Part::Close => true,
        }
    }

    fn needs_find(&self) -> bool {
        self.current.find_refused || self.current.view.hits.is_none()
    }

    pub(super) fn query_changed(&mut self) {
        // The query belongs to the window, the hits to a layout.
        let tabs = self
            .tabs
            .parked_mut()
            .filter_map(|t| Some(&mut t.kept.as_mut()?.page));
        let original = self.reading.as_mut().map(|(page, _)| page);
        for page in tabs.chain(original) {
            page.view.hits = None;
            page.view.at = 0;
            page.find_refused = false;
        }
        self.refind();
    }

    pub(super) fn focus_find(&mut self) {
        if self.focus == Focus::Address {
            self.show_address();
        }
        self.focus = Focus::Find;
    }

    pub(super) fn open_find(&mut self) {
        self.focus_find();
        let _ = self.query.act(Action::SelectAll);
        if !self.query.text().is_empty() && self.needs_find() {
            self.refind();
        }
    }

    pub(super) fn step_find(&mut self, forward: bool) {
        if self.needs_find() {
            return self.open_find();
        }
        if self.focus != Focus::Find {
            self.open_find();
        }
        if self.query.text().is_empty() {
            return;
        }
        let pane = self.pane();
        if let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        {
            if let Ok(laid) = laid.try_clone() {
                let view = &mut self.current.view;
                let before = (view.x, view.y);
                step_hit(view, &laid, measure, &pane, forward);
                self.current.inner.match_found(view, measure, &pane, before);
            }
        }
        self.refresh_hover();
    }

    pub(super) fn find_action(&mut self, part: Part) {
        match part {
            Part::Entry { .. } => {}
            Part::Previous => self.step_find(false),
            Part::Next => self.step_find(true),
            Part::Close => self.focus = Focus::Page,
        }
    }

    pub(super) fn find_press(&mut self, x: i64, y: i64, extend: bool) -> bool {
        if self.focus != Focus::Find || !self.status().rect().contains(x, y) {
            return false;
        }
        self.gesture.cancel();
        self.navigation_press(x, y);
        if matches!(self.pressed, Some(Hit::Find(Part::Entry { .. }))) {
            if let Some(bar) = Bar::new(self.surface) {
                self.query.place(bar.entry, x, y, extend);
            }
        }
        true
    }

    pub(super) fn find_motion(&mut self, phase: PointerPhase, x: i64, y: i64) -> bool {
        let Some(Hit::Find(Part::Entry { last_x })) = self.pressed else {
            return false;
        };
        if phase == PointerPhase::Release {
            self.pressed = None;
            if last_x == x {
                return true;
            }
        } else {
            self.pressed = Some(Hit::Find(Part::Entry { last_x: x }));
        }
        if self.focus == Focus::Find && self.message.is_none() {
            if let Some(bar) = Bar::new(self.surface) {
                self.query.drag(bar.entry, x, y);
            }
        }
        true
    }

    pub(super) fn find_total(&self) -> Option<(usize, &'static str)> {
        if self.needs_find() {
            return None;
        }
        let count = self.current.view.hits().len();
        let limit = if count == td_page::search::MAX_HITS {
            "+"
        } else {
            ""
        };
        Some((count, limit))
    }

    fn match_count<'a>(&self, buf: &'a mut [u8; 16]) -> &'a str {
        if self.query.text().is_empty() {
            return "";
        }
        if self.current.laid().is_none() {
            return "No page";
        }
        let Some((count, limit)) = self.find_total() else {
            return "Enter to try";
        };
        if count == 0 {
            return "No matches";
        }
        let current = self.current.view.at.saturating_add(1);
        let mut dest = buf.as_mut_slice();
        if write!(dest, "{current}/{count}{limit}").is_err() {
            return "";
        }
        let left = dest.len();
        buf.get(..buf.len().saturating_sub(left))
            .and_then(|s| std::str::from_utf8(s).ok())
            .unwrap_or_default()
    }

    pub(super) fn paint_find(&mut self, canvas: &mut dyn Canvas) {
        let surface = self.surface;
        let Some(bar) = Bar::new(surface) else { return };
        let bounds = surface.bounds();
        let mut draw = |draw| canvas.draw(draw);
        self.query.reveal(bar.entry);
        bar.entry.emit(
            self.query.field("Find in page", true, true),
            bounds,
            &mut draw,
        );
        if bar.count.width > 0 {
            let mut buf = [0u8; 16];
            let label = self.match_count(&mut buf);
            let scale = self.scale();
            let inset =
                (i64::from(bar.count.width) - (label.len() * CELL_WIDTH) as i64 * scale) / 2;
            text_run(
                surface.scale,
                label.chars(),
                (bar.count.x + inset, bar.count.y + 4 * scale),
                bar.count,
                GlyphStyle::regular(INK, CHROME),
                bounds,
                &mut draw,
            );
        }
        let active = self.pressed.or_else(|| self.pointed());
        for (button, part, label) in bar.buttons(surface) {
            let enabled = self.find_enabled(part);
            button.emit(
                label,
                enabled && active == Some(Hit::Find(part)),
                enabled,
                bounds,
                &mut draw,
            );
        }
    }
}
