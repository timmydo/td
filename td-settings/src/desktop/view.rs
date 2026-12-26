use super::{Desktop, Page, Target, APPS, FIELDS, PAGES, TOOLS};
use td_ui::chrome::{Button, TextEntry, ROW};
use td_ui::raster::{
    fill, text_run, Draw, GlyphStyle, Rect, Surface, ACCENT, BORDER, CHROME, INK, PAPER, SELECTED,
    WARNING,
};
use td_ui::CELL_WIDTH;

#[derive(Clone, Copy)]
pub(super) struct Layout(pub(super) Surface);
impl Layout {
    fn scale(self) -> usize {
        self.0.scale.value()
    }
    pub(super) fn width(self) -> usize {
        (self.0.width / (self.scale() * CELL_WIDTH))
            .saturating_sub(4)
            .min(80)
    }
    pub(super) fn fits(self) -> bool {
        self.width() >= 42 && self.0.height >= self.scale() * ROW * 13
    }
    pub(super) fn tall(self) -> bool {
        self.0.height >= self.scale() * ROW * 23
    }
    pub(super) fn rect(self, col: usize, row: usize, cols: usize) -> Rect {
        let unit = self.scale() * CELL_WIDTH;
        Rect {
            x: ((self.0.width - self.width() * unit) / 2 + col * unit) as i64,
            y: (row * ROW * self.scale()) as i64,
            width: (cols * unit) as u32,
            height: (ROW * self.scale()) as u32,
        }
    }
    pub(super) fn line(self, row: usize) -> Rect {
        self.rect(0, row, self.width())
    }
    fn tab(self, index: usize) -> Rect {
        let left = self.0.width * index / PAGES.len();
        Rect {
            x: left as i64,
            y: 0,
            width: (self.0.width * (index + 1) / PAGES.len() - left) as u32,
            height: (ROW * self.scale()) as u32,
        }
    }
    fn heading(self) -> usize {
        if self.tall() {
            2
        } else {
            1
        }
    }
    fn row(self, page: Page, index: usize) -> usize {
        match page {
            Page::System if self.tall() => 11 + index * 3,
            Page::System => 8 + index,
            Page::Appearance if self.tall() => 4 + index * 2,
            Page::Clock if self.tall() => 5 + index * 3,
            _ => 3 + index,
        }
    }

    fn card(self, page: Page, index: usize) -> Rect {
        let mut rect = self.line(self.row(page, index));
        if self.tall() && matches!(page, Page::System | Page::Clock) {
            rect.height *= 2;
        }
        rect
    }

    fn swatches(self, row: usize) -> impl Iterator<Item = (Rect, &'static td_ui::theme::Theme)> {
        let themes = td_ui::theme::THEMES;
        let fits = self.width() >= 36 + 6 * themes.len();
        themes
            .iter()
            .enumerate()
            .filter(move |_| fits)
            .map(move |(i, &choice)| (self.rect(26 + 6 * i, row, 5), choice))
    }

    pub(super) fn entry(self) -> Option<TextEntry> {
        self.fits()
            .then(|| TextEntry::new(self.0, self.line(if self.tall() { 7 } else { 4 })))
            .flatten()
    }

    fn button(self, target: Target) -> Option<Button> {
        let y = if self.tall() { 13 } else { 9 };
        let rect = match target {
            Target::Send => self.rect(0, y, 18),
            Target::Cancel => self.rect(20, y, 10),
            Target::Refresh => self.rect(self.width().saturating_sub(11), self.heading(), 11),
            _ => return None,
        };
        Button::new(self.0, rect)
    }

    pub(super) fn hit(self, page: Page, editing: bool, x: i64, y: i64) -> Option<Target> {
        if !self.0.bounds().contains(x, y) {
            return None;
        }
        for (i, (section, _)) in PAGES.iter().enumerate() {
            if self.tab(i).contains(x, y) {
                return Some(Target::Tab(*section));
            }
        }
        if matches!(page, Page::Forge | Page::Wifi | Page::Updates) || !self.fits() {
            return None;
        }
        let controls: &[Target] = if editing {
            &[Target::Send, Target::Cancel]
        } else {
            &[Target::Refresh]
        };
        for &target in controls {
            if self.button(target).is_some_and(|b| b.hit(x, y)) {
                return Some(target);
            }
        }
        if !editing {
            for i in 0..page.count() {
                if self.card(page, i).contains(x, y) {
                    if page == Page::Appearance {
                        let row = self.row(page, i);
                        if let Some(slot) = self.swatches(row).position(|(r, _)| r.contains(x, y)) {
                            return Some(Target::Swatch(i, slot));
                        }
                    }
                    return Some(Target::Row(i));
                }
            }
        }
        None
    }
}

pub(super) struct Paint<'a> {
    pub(super) layout: Layout,
    pub(super) damage: Rect,
    pub(super) sink: &'a mut dyn FnMut(Draw),
}
impl Paint<'_> {
    pub(super) fn text(&mut self, rect: Rect, value: &str, style: GlyphStyle) {
        text_run(
            self.layout.0.scale,
            value.chars(),
            (rect.x, rect.y + 4 * self.layout.scale() as i64),
            rect,
            style,
            self.damage,
            self.sink,
        );
    }
    pub(super) fn line(&mut self, y: usize, value: &str, fg: u32) {
        self.text(self.layout.line(y), value, GlyphStyle::medium(fg, PAPER));
    }
    fn pair(&mut self, y: usize, label: &str, value: Option<&str>) {
        let l = self.layout;
        self.text(l.rect(1, y, 15), label, GlyphStyle::medium(ACCENT, PAPER));
        self.text(
            l.rect(17, y, l.width() - 17),
            value.unwrap_or("Unavailable"),
            GlyphStyle::medium(INK, PAPER),
        );
    }
    pub(super) fn fill(&mut self, r: Rect, color: u32) {
        fill(r, color, self.damage, self.sink);
    }
}

impl Desktop {
    pub(super) fn tabs(&self, l: Layout, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let mut p = Paint {
            layout: l,
            damage,
            sink,
        };
        for (i, &(page, name)) in PAGES.iter().enumerate() {
            let mut r = l.tab(i);
            let active = page == self.page;
            let (fg, bg) = if active {
                (PAPER, SELECTED)
            } else {
                (INK, CHROME)
            };
            p.fill(r, bg);
            let x = (r.width as usize).saturating_sub(name.len() * l.scale() * CELL_WIDTH) / 2;
            r.x += x as i64;
            r.width -= x as u32;
            p.text(r, name, GlyphStyle::medium(fg, bg).bold());
        }
    }

    pub(super) fn content(&self, l: Layout, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let mut p = Paint {
            layout: l,
            damage,
            sink,
        };
        if !l.fits() {
            p.line(1, "Enlarge the window", WARNING);
            return;
        }
        let width = l.width();
        let heading = l.heading();
        let title = match self.page {
            Page::System => "This computer",
            Page::Appearance => "Application themes",
            Page::Clock => "Computer name and time",
            Page::Forge | Page::Wifi | Page::Updates => return,
        };
        let action = |target, label: &str, enabled, p: &mut Paint<'_>| {
            if let Some(b) = l.button(target) {
                b.emit(
                    label,
                    self.pressed == Some(target) || target == Target::Send,
                    enabled,
                    p.damage,
                    p.sink,
                );
            }
        };
        if let Some(edit) = &self.edit {
            let label = FIELDS.get(self.selected).map_or("", |(_, s)| *s);
            p.text(
                l.line(heading),
                label,
                GlyphStyle::medium(INK, PAPER).bold(),
            );
            p.pair(
                if l.tall() { 4 } else { 2 },
                "Current",
                self.state.current(edit.field),
            );
            let start = if l.tall() { 5 } else { 3 };
            p.line(start, edit.field.help(), ACCENT);
            if let Some(entry) = l.entry() {
                entry.emit(
                    edit.value
                        .field(edit.field.hint(), self.focused, self.focused),
                    damage,
                    p.sink,
                );
            }
            let y = if l.tall() { 10 } else { 6 };
            p.line(y, "Then press Ctrl+Alt+Escape and H.", INK);
            p.line(y + 1, "Check the exact value before approval.", INK);
            action(
                Target::Send,
                "Request review",
                self.focused && !edit.pasting,
                &mut p,
            );
            action(Target::Cancel, "Cancel", self.focused, &mut p);
            return;
        }
        p.text(
            l.rect(0, heading, width - 12),
            title,
            GlyphStyle::medium(INK, PAPER).bold(),
        );
        action(Target::Refresh, "Refresh", self.pending.is_none(), &mut p);
        let mut rule = l.line(heading + 1);
        rule.height = l.scale() as u32;
        p.fill(rule, BORDER);
        let state = &self.state;
        match self.page {
            Page::System => {
                let first = if l.tall() { 4 } else { 2 };
                for (i, (label, line)) in [
                    ("Name", &state.host),
                    ("System", &state.build),
                    ("Linux kernel", &state.kernel),
                    ("Network", &state.network),
                    ("Battery", &state.battery),
                ]
                .into_iter()
                .enumerate()
                {
                    p.pair(first + i, label, line.text());
                }
                p.line(l.row(self.page, 0) - 1, "Desktop controls", ACCENT);
            }
            Page::Appearance => {
                p.line(
                    heading + 1,
                    if l.swatches(0).next().is_some() {
                        "Pick a colour sample or select Next to cycle the theme."
                    } else {
                        "Select a row to cycle its saved theme."
                    },
                    ACCENT,
                );
            }
            Page::Clock => {
                p.line(heading + 1, "Changes need secure attention.", ACCENT);
                let y = if l.tall() { 17 } else { 8 };
                p.pair(y, "Last sync", state.last.text());
                if !l.tall() {
                    p.line(y + 1, "Two-source NTP is unauthenticated.", INK);
                }
                if !state.intake {
                    p.line(y + 2, "Change requests unavailable.", WARNING);
                } else if l.tall() {
                    p.line(y + 1, "Use Ctrl+Alt+Escape, then H to review.", INK);
                } else {
                    p.line(y + 2, "Name changes take effect on restart.", INK);
                }
            }
            Page::Forge | Page::Wifi | Page::Updates => return,
        }

        for i in 0..self.page.count() {
            let y = l.row(self.page, i);
            let active = self.focused && self.selected == i;
            let (fg, bg) = if active {
                (PAPER, SELECTED)
            } else {
                (INK, CHROME)
            };
            let style = GlyphStyle::medium(fg, bg);
            p.fill(l.card(self.page, i), bg);
            let (name, value, verb) = match self.page {
                Page::System => {
                    let Some((_, name, desc)) = TOOLS.get(i) else {
                        continue;
                    };
                    (
                        *name,
                        if width >= 62 && !l.tall() { *desc } else { "" },
                        "Open",
                    )
                }
                Page::Appearance => {
                    let Some((name, _)) = APPS.get(i) else {
                        continue;
                    };
                    let choice = state.themes.get(i).copied().flatten();
                    if let Some(current) = choice {
                        for (r, t) in l.swatches(y) {
                            let mut outer = r;
                            outer.height -= 2 * l.scale() as u32;
                            outer.y += l.scale() as i64;
                            p.fill(outer, if current.name == t.name { fg } else { BORDER });
                            let mut inner = outer;
                            let inset =
                                if current.name == t.name { 3 } else { 1 } * l.scale() as u32;
                            inner.x += i64::from(inset);
                            inner.y += i64::from(inset);
                            inner.width -= 2 * inset;
                            inner.height -= 2 * inset;
                            p.fill(inner, sample(t.map(PAPER)));
                            inner.width /= 2;
                            p.fill(inner, sample(t.map(SELECTED)));
                        }
                    }
                    (*name, choice.map_or("", |t| t.name), "Next")
                }
                Page::Clock => {
                    let Some(&(field, label)) = FIELDS.get(i) else {
                        continue;
                    };
                    (label, state.current(field).unwrap_or("Unavailable"), "Edit")
                }
                Page::Forge | Page::Wifi | Page::Updates => continue,
            };
            let control = if self.pending.is_some() {
                "…"
            } else if self.enabled(i) {
                verb
            } else if self.page == Page::Clock {
                "Locked"
            } else {
                "Offline"
            };
            let end = width - 9;
            p.text(l.rect(1, y, 15), name, style.bold());
            let cells = end - 17;
            if value.len() > cells {
                p.text(l.rect(17, y, cells - 1), value, style);
                p.text(l.rect(end - 1, y, 1), "…", style);
            } else {
                p.text(l.rect(17, y, cells), value, style);
            }
            p.text(l.rect(end + 1, y, 8), control, style.bold());
            if l.tall() {
                if self.page == Page::System {
                    if let Some((_, _, details)) = TOOLS.get(i) {
                        p.text(l.rect(1, y + 1, width - 2), details, style);
                    }
                } else if self.page == Page::Clock {
                    if let Some((field, _)) = FIELDS.get(i) {
                        p.text(l.rect(1, y + 1, width - 2), field.help(), style);
                    }
                }
            }
        }
    }
}

// Keep a sample of Sand outside the role keys the window recolours.
fn sample(color: u32) -> u32 {
    if td_ui::theme::KEYS.contains(&color) {
        color ^ 1
    } else {
        color
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::{Section, Settings};
    use td_ui::raster::{Composition, Primitive, Raster, Scale};
    use td_ui::window::{Clipboard, Handler, Input, NoClipboard, PointerPhase, Refusal};

    fn key(chord: &str) -> Input<'_> {
        Input::Key {
            chord,
            repeat: false,
        }
    }
    fn pointer(rect: Rect, phase: PointerPhase) -> Input<'static> {
        Input::Pointer {
            phase,
            x: rect.x + 2,
            y: rect.y + 6,
            extend: false,
            follow: false,
        }
    }

    fn frame(app: &mut Settings<Desktop>) -> String {
        let surface = app.surface;
        let font = td_ui::font::pinned().unwrap();
        let mut pixels = vec![0; surface.width * surface.height * 4];
        let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4).unwrap();
        app.paint(&mut raster, surface).unwrap();
        let mut text = String::new();
        app.emit(surface.bounds(), &mut |d| {
            if let Primitive::Glyph { scalar, .. } = d.primitive {
                text.push(scalar)
            }
        });
        app.frame_submitted(surface);
        text
    }

    #[test]
    fn pages_render_and_hit_including_compact_and_scaled() {
        for (w, h, scale) in [
            (368, 312, 1),
            (800, 23 * ROW - 1, 1),
            (800, 23 * ROW, 1),
            (800, 600, 1),
            (1600, 46 * ROW, 2),
            (1600, 1200, 2),
            (320, 260, 1),
        ] {
            let surface = Surface::new(w, h, Scale::new(scale).unwrap()).unwrap();
            let l = Layout(surface);
            let mut app = Settings {
                surface,
                page: Desktop::new(),
                dirty: true,
            };
            app.page.focused = true;
            app.page.state.themes.fill(Some(&td_ui::theme::SAND));
            app.page.state.tools.fill(true);
            if !l.fits() {
                assert!(frame(&mut app).contains("Enlarge"));
                continue;
            }
            for (i, &(page, title)) in PAGES.iter().enumerate() {
                if matches!(page, Page::Wifi | Page::Updates) {
                    app.page.page = page;
                } else {
                    app.page.switch(page, surface);
                }
                let text = frame(&mut app);
                let problems = td_ui::keys::check(&app.keys());
                assert!(problems.is_empty(), "{problems:?}");
                assert!(text.contains(title), "{text}");
                assert!(
                    text.contains(match page {
                        Page::System => "Task Manager",
                        Page::Appearance => "Coding Agent",
                        Page::Clock => "Automatic sync",
                        Page::Forge => "Forge Builder",
                        Page::Wifi => "Wi-Fi networks",
                        Page::Updates => "Install signed release",
                    }),
                    "{text}"
                );
                let tab = l.tab(i);
                assert_eq!(
                    l.hit(page, false, tab.x + 1, tab.y + 1),
                    Some(Target::Tab(page))
                );
                for index in 0..page.count() {
                    let r = l.card(page, index);
                    assert!(r.y + i64::from(r.height) <= (surface.height - ROW * l.scale()) as i64);
                    assert_eq!(
                        l.hit(page, false, r.x + 1, r.y + i64::from(r.height) - 1),
                        Some(Target::Row(index))
                    );
                }
            }
            for (slot, (r, t)) in l.swatches(l.row(Page::Appearance, 0)).enumerate() {
                assert_eq!(
                    l.hit(Page::Appearance, false, r.x + 1, r.y + 1),
                    Some(Target::Swatch(0, slot))
                );
                for color in [PAPER, SELECTED] {
                    assert!(!td_ui::theme::KEYS.contains(&sample(t.map(color))));
                }
            }
        }
    }

    #[test]
    fn closing_waits_for_the_desktop_write() {
        let mut page = Desktop::new();
        page.start("Saving", |_launch| "");
        let gate = page.handoff.as_ref().unwrap().0.try_clone().unwrap();
        drop(page);
        assert!(gate.get().is_some());
    }

    struct Text;
    impl Clipboard for Text {
        fn available(&self) -> bool {
            true
        }
        fn has_text(&self) -> bool {
            true
        }
        fn pasting(&self) -> bool {
            false
        }
        fn paste(&mut self) -> Result<(), Refusal> {
            Ok(())
        }
        fn copy(&mut self, _: std::sync::Arc<str>) -> Result<(), Refusal> {
            Err(Refusal::NoDevice)
        }
    }

    fn editing_name() -> Settings<Desktop> {
        let surface = Surface::new(800, 600, Scale::new(1).unwrap()).unwrap();
        let mut page = Desktop::new();
        page.focused = true;
        page.switch(Page::Clock, surface);
        page.begin(Layout(surface));
        page.input(key("a"), surface);
        page.submitted(surface);
        Settings {
            surface,
            page,
            dirty: false,
        }
    }

    fn review_enabled(app: &Settings<Desktop>) -> bool {
        let button = Layout(app.surface).button(Target::Send).unwrap().rect();
        let mut enabled = false;
        app.emit(button, &mut |draw| {
            enabled |= matches!(
                draw.primitive,
                Primitive::Fill {
                    color: SELECTED,
                    ..
                }
            );
        });
        enabled
    }

    #[test]
    fn failed_or_cancelled_paste_releases_the_entry_after_redraw() {
        let mut app = editing_name();
        for reason in [
            "paste failed: clipboard text is not UTF-8",
            "paste cancelled: the selection changed",
            "paste cancelled: frame storage full",
            "paste failed",
        ] {
            app.input(key("C-v"), &mut Text);
            frame(&mut app);
            app.notice("key list storage refused");
            assert!(!app.needs_redraw());
            assert!(!review_enabled(&app));
            app.notice(reason);
            assert!(app.needs_redraw());
            assert!(!app.page.edit.as_ref().unwrap().pasting);
            assert!(app.page.shown.is_none());
            assert_eq!(app.page.edit.as_ref().unwrap().value.text(), "a");
            assert!(frame(&mut app).contains("unchanged"));
            assert!(review_enabled(&app));
        }
        app.input(key("C-v"), &mut Text);
        app.input(Input::Paste("b"), &mut Text);
        assert_eq!(app.page.edit.as_ref().unwrap().value.text(), "ab");
    }

    #[test]
    fn refused_edits_leave_the_unchanged_value_available_for_review() {
        let mut app = editing_name();
        for input in ["value\n", &"x".repeat(64)] {
            app.input(key("C-v"), &mut Text);
            frame(&mut app);
            app.input(Input::Paste(input), &mut Text);
            assert_eq!(app.page.edit.as_ref().unwrap().value.text(), "a");
            assert!(app.page.shown.is_none());
            assert!(frame(&mut app).contains("single line"));
            assert!(review_enabled(&app));
        }
        app.input(key("C-v"), &mut Text);
        app.input(Input::Paste(&"x".repeat(63)), &mut Text);
        frame(&mut app);
        app.input(key("b"), &mut Text);
        assert!(app.page.shown.is_none());
        assert_eq!(app.page.edit.as_ref().unwrap().value.text().len(), 64);
        assert!(frame(&mut app).contains("single line"));
        assert!(review_enabled(&app));
    }

    #[test]
    fn pending_paste_blocks_review_and_failure_keeps_the_value_valid() {
        let mut app = editing_name();
        let surface = app.surface;
        app.input(key("C-v"), &mut NoClipboard);
        assert!(frame(&mut app).contains("Clipboard text unavailable"));
        assert!(review_enabled(&app));
        let page = &mut app.page;
        page.paste(&mut Text);
        assert!(page.shown.is_none());
        page.submitted(surface);
        page.input(key("C-Return"), surface);
        let send = Layout(surface).button(Target::Send).unwrap().rect();
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            page.input(pointer(send, phase), surface);
        }
        assert!(page.pending.is_none());
        assert!(page.edit.as_ref().unwrap().pasting);
        page.input(Input::Paste("b"), surface);
        assert_eq!(page.edit.as_ref().unwrap().value.text(), "ab");
        assert!(page.shown.is_none());
    }

    #[test]
    fn switch_blurs_the_builder_and_a_hidden_edit_cannot_send() {
        let surface = Surface::new(800, 600, Scale::new(1).unwrap()).unwrap();
        let l = Layout(surface);
        let mut app = Settings {
            surface,
            page: Desktop::new(),
            dirty: true,
        };
        app.page.focused = true;
        app.page.input(key("C-4"), surface);
        assert_eq!(app.page.wait_ms(0), 0);
        frame(&mut app);
        let tab = l.tab(2);
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.page.input(pointer(tab, phase), surface);
        }
        assert_eq!(app.page.page, Page::Clock);
        assert_eq!(app.page.wait_ms(0), u64::MAX);
        app.page.state.intake = true;
        app.page.selected = 2;
        app.page.state.clock("Automatic sync: on\n");
        app.page.input(key("Return"), surface);
        assert!(app.page.edit.is_none());
        frame(&mut app);
        app.page.input(key("Return"), surface);
        assert_eq!(app.page.edit.as_ref().unwrap().value.text(), "off");
        assert!(frame(&mut app).contains("Request review"));
        app.page.input(key("C-a"), surface);
        app.page.input(key("C-Return"), surface);
        assert!(app.page.pending.is_none());
        frame(&mut app);
        let send = l.button(Target::Send).unwrap().rect();
        app.page.input(pointer(send, PointerPhase::Press), surface);
        app.page.input(Input::Resize(surface), surface);
        frame(&mut app);
        app.page
            .input(pointer(send, PointerPhase::Release), surface);
        assert!(app.page.pending.is_none());
        app.page.input(key("C-2"), surface);
        assert!(app.page.edit.is_none());
        assert!(app.page.pending.is_none());
    }
}
