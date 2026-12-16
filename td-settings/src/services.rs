//! Optional services for the current desktop account.
use crate::worker::{Action, State, Summary};
use crate::Section;
use std::thread::{self, JoinHandle};
use td_ui::chrome::{Button, ROW};
use td_ui::raster::{
    fill, text_run, Draw, GlyphStyle, Rect, Surface, ACCENT, BORDER, CHROME, INK, PAPER, SELECTED,
    SUCCESS, WARNING,
};
use td_ui::window::{Input, PointerPhase};
use td_ui::CELL_WIDTH;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Control {
    Refresh,
    Change(Action),
}

type Outcome = Option<(Summary, bool)>;

pub(super) struct Services {
    update: fn(Option<Action>) -> Outcome,
    summary: Option<Summary>,
    failed_in: Option<State>,
    blurred: bool,
    next: Option<u64>,
    pressed: Option<Control>,
    shown: Option<Action>,
    pending: Option<JoinHandle<Outcome>>,
    queued: Option<Action>,
    changing: bool,
    offset: usize,
    rows: usize,
}

impl Services {
    pub(super) fn new(update: fn(Option<Action>) -> Outcome) -> Self {
        Self {
            update,
            summary: None,
            failed_in: None,
            blurred: true,
            next: None,
            pressed: None,
            shown: None,
            pending: None,
            queued: None,
            changing: false,
            offset: 0,
            rows: 0,
        }
    }

    fn available(&self) -> bool {
        !self.blurred && !self.changing && self.queued.is_none()
    }

    fn action(&self) -> Option<Action> {
        self.summary?.action().filter(|_| self.available())
    }

    fn failure_visible(&self) -> bool {
        self.summary.is_some() && self.failed_in.is_some()
    }

    fn receive(&mut self, result: Outcome, now: u64) {
        let next = result.map(|(s, _)| s);
        if self.changing {
            self.failed_in = result.and_then(|(s, ok)| (!ok).then_some(s.state));
        } else if self.failed_in != next.map(|s| s.state) {
            self.failed_in = None;
        }
        self.summary = next;
        self.changing = false;
        if self.shown != self.action() {
            self.shown = None;
            self.pressed = None;
        }
        self.next = next
            .filter(|s| s.state != State::Disabled)
            .map(|_| now.saturating_add(2000));
        self.scroll(0);
        // Input can race a periodic read. Replay only the displayed
        // operation and only if the fresh summary still offers it.
        if let Some(op) = self.queued.take().filter(|op| self.action() == Some(*op)) {
            self.start(Some(op));
        }
    }

    fn scroll(&mut self, by: isize) {
        let count = self.summary.map_or(0, Summary::count);
        self.offset = self
            .offset
            .saturating_add_signed(by)
            .min(count.saturating_sub(self.rows.max(1)));
    }

    fn start(&mut self, action: Option<Action>) {
        if !self.available() {
            return;
        }
        if action.is_some() {
            self.shown = None;
            self.pressed = None;
        }
        if self.pending.is_some() {
            self.queued = action;
            return;
        }
        self.next = None;
        self.changing = action.is_some();
        if self.changing {
            self.failed_in = None;
        }
        let update = self.update;
        self.pending = thread::Builder::new().spawn(move || update(action)).ok();
        if self.pending.is_none() {
            self.receive(None, 0);
        }
    }

    fn target(&self, layout: Layout, x: i64, y: i64) -> Option<Control> {
        if !self.available() {
            return None;
        }
        if layout.refresh().is_some_and(|b| b.hit(x, y)) {
            return Some(Control::Refresh);
        }
        self.shown
            .filter(|_| layout.toggle().is_some_and(|b| b.hit(x, y)))
            .map(Control::Change)
    }

    fn caption(&self) -> (&'static str, u32) {
        if self.changing || self.queued.is_some() {
            return ("Saving", SELECTED);
        }
        match self.summary {
            None if self.pending.is_some() || self.blurred => ("Checking", SELECTED),
            None => ("Unavailable", WARNING),
            Some(s) => match s.state {
                State::Enabled => ("Enabled", SELECTED),
                State::Running => ("Running", SUCCESS),
                State::Preparing => ("Preparing", SELECTED),
                State::Draining => ("Draining", WARNING),
                State::Disabled if s.count() != 0 => ("Interrupted", WARNING),
                State::Disabled if s.slots == 0 => ("Not set up", CHROME),
                State::Disabled => ("Disabled", CHROME),
            },
        }
    }

    fn detail(&self) -> (&'static str, &'static str) {
        match self.summary {
            None if self.pending.is_some() || self.blurred => ("Reading local settings…", ""),
            None => (
                "Could not read the local profile.",
                "Run td-forge worker status and refresh.",
            ),
            Some(s) => match s.state {
                State::Preparing => (
                    "Preparing tools and cache…",
                    "Keep the setup terminal open.",
                ),
                State::Draining => (
                    "Waiting for assigned jobs to finish.",
                    "No new slots will be offered.",
                ),
                State::Running => (
                    "Starts at boot. Works on battery.",
                    "Disabling lets assigned jobs finish.",
                ),
                State::Enabled => (
                    "Waiting for the local worker.",
                    "Starts at boot. Works on battery.",
                ),
                State::Disabled if s.count() != 0 => (
                    "Check interrupted jobs before enabling.",
                    "Run td-forge worker status.",
                ),
                State::Disabled if s.slots == 0 => (
                    "Run td-forge worker setup in a trusted",
                    "checkout. See the forge operator guide.",
                ),
                State::Disabled => (
                    "Enable to start now and at boot.",
                    "The builder also runs on battery.",
                ),
            },
        }
    }
}

impl Section for Services {
    const NAME: &'static str = "Optional services";
    const SHORTCUTS: &'static [(&'static str, &'static str)] = &[
        ("Return/Space", "enable or disable the configured builder"),
        ("F5", "refresh local status"),
        ("Up/Down", "scroll assignments"),
        ("Escape", "close Settings"),
    ];

    fn input(&mut self, input: Input<'_>, surface: Surface) {
        let layout = Layout(surface);
        let choice = match input {
            Input::Focus(focused) => {
                self.blurred = !focused;
                self.pressed = None;
                self.shown = None;
                self.queued = None;
                if focused && !self.changing {
                    self.next = Some(0);
                    self.summary = None;
                }
                None
            }
            Input::Resize(_) => {
                self.rows = layout.rows();
                self.scroll(0);
                self.shown = None;
                self.queued = None;
                self.pressed = None;
                None
            }
            Input::CancelPointer => {
                self.pressed = None;
                None
            }
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                ..
            } => {
                self.pressed = self.target(layout, x, y);
                None
            }
            Input::Pointer {
                phase: PointerPhase::Release,
                x,
                y,
                ..
            } => self
                .pressed
                .take()
                .filter(|&op| self.target(layout, x, y) == Some(op)),
            Input::Key {
                chord: "Return" | " ",
                repeat: false,
            } => self.shown.map(Control::Change),
            Input::Key {
                chord: "F5",
                repeat: false,
            } => Some(Control::Refresh),
            Input::Key { chord: "Down", .. } => {
                self.scroll(1);
                None
            }
            Input::Key { chord: "Up", .. } => {
                self.scroll(-1);
                None
            }
            Input::Wheel { rows, .. } => {
                self.scroll(rows);
                None
            }
            _ => None,
        };
        match choice {
            Some(Control::Refresh) => self.start(None),
            Some(Control::Change(op)) if Some(op) == self.action() => self.start(Some(op)),
            _ => {}
        }
    }

    fn poll(&mut self, now: u64) -> bool {
        if let Some(handle) = &self.pending {
            if !handle.is_finished() {
                return false;
            }
            let result = self
                .pending
                .take()
                .and_then(|t| JoinHandle::join(t).ok().flatten());
            self.receive(result, now);
            return true;
        }
        if self.wait_ms(now) == 0 {
            self.start(None);
            return self.summary.is_none();
        }
        false
    }

    fn wait_ms(&self, now: u64) -> u64 {
        if self.pending.is_some() {
            40
        } else if self.blurred {
            u64::MAX
        } else {
            self.next.map_or(u64::MAX, |when| when.saturating_sub(now))
        }
    }

    fn submitted(&mut self, surface: Surface) {
        let layout = Layout(surface);
        self.rows = layout.rows();
        self.shown = self.action().filter(|_| layout.toggle().is_some());
    }

    fn status(&self, columns: usize) -> &'static str {
        if columns < 58 || self.action().is_none() {
            "F5  Refresh    F1  Keys    Esc  Close"
        } else {
            "Return  Apply    F5  Refresh    F1  Keys    Esc  Close"
        }
    }

    fn emit(&self, surface: Surface, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let layout = Layout(surface);
        let Some(toggle) = layout.toggle() else {
            text_run(
                surface.scale,
                "Enlarge the window".chars(),
                (0, (ROW * surface.scale.value()) as i64),
                surface.bounds(),
                GlyphStyle::medium(INK, PAPER),
                damage,
                sink,
            );
            return;
        };
        let width = layout.width();
        let (badge, bg) = self.caption();
        fill(layout.rect(width - 15, 2, 15), bg, damage, sink);
        fill(layout.rect(0, 11, width), CHROME, damage, sink);
        let mut rule = layout.rect(0, 5, width);
        rule.height = surface.scale.value() as u32;
        fill(rule, BORDER, damage, sink);
        let mut line = |x, y, text: &str, style| {
            let clip = layout.rect(x, y, width - x);
            text_run(
                surface.scale,
                text.chars(),
                (clip.x, clip.y + 4 * surface.scale.value() as i64),
                clip,
                style,
                damage,
                sink,
            );
        };
        let body = GlyphStyle::medium(INK, PAPER);
        let accent = GlyphStyle::medium(ACCENT, PAPER);
        line(0, 2, "Forge Builder", body.bold());
        line(
            width - 15 + (15 - badge.len()) / 2,
            2,
            badge,
            GlyphStyle::medium(if bg == CHROME { INK } else { PAPER }, bg),
        );
        line(0, 3, "Run forge checks on this computer.", body);
        let (first, second) = self.detail();
        line(0, 6, first, body);
        line(0, 7, second, accent);
        if self.failure_visible() {
            line(
                0,
                8,
                "Change failed. Check worker status.",
                GlyphStyle::medium(WARNING, PAPER),
            );
        }
        let mut buf = [0; 80];
        if let Some(s) = self.summary {
            let count = s.count();
            if s.slots > 0 {
                let slots = if s.slots == 1 { "slot" } else { "slots" };
                if let Ok(text) = td_alloc::format_into(
                    &mut buf,
                    format_args!("{} {slots}    {} assigned", s.slots, count),
                ) {
                    line(0, 4, text, accent);
                }
            }
            let heading = GlyphStyle::medium(INK, CHROME);
            if count == 0 {
                line(1, 11, "No local assignments", heading);
            } else if layout.rows() == 0 {
                line(1, 11, "Enlarge to show assignments", heading);
            } else {
                let end = (self.offset + layout.rows()).min(count);
                if let Ok(text) = td_alloc::format_into(
                    &mut buf,
                    format_args!("Slot     Job ID       {end} of {count}"),
                ) {
                    line(1, 11, text, heading);
                }
                for (row, (index, id)) in s
                    .jobs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| Some((i, std::str::from_utf8(id.as_ref()?).ok()?)))
                    .skip(self.offset)
                    .take(layout.rows())
                    .enumerate()
                {
                    if let Ok(text) =
                        td_alloc::format_into(&mut buf, format_args!("{:>4}     {id}", index + 1))
                    {
                        line(1, 12 + row, text, body);
                    }
                }
            }
        }
        toggle.emit(
            match (
                self.changing || self.queued.is_some(),
                self.summary.and_then(|s| s.action()),
            ) {
                (true, _) => "Saving…",
                (_, Some(Action::Disable)) => "Disable builder",
                _ => "Enable builder",
            },
            self.action().is_some(),
            self.action().is_some(),
            damage,
            sink,
        );
        if let Some(refresh) = layout.refresh() {
            refresh.emit(
                "Refresh",
                self.pressed == Some(Control::Refresh),
                self.available(),
                damage,
                sink,
            );
        }
    }
}

#[derive(Clone, Copy)]
struct Layout(Surface);

impl Layout {
    fn width(self) -> usize {
        (self.0.width / (CELL_WIDTH * self.0.scale.value()))
            .saturating_sub(4)
            .min(76)
    }

    fn rows(self) -> usize {
        (self.0.height / (ROW * self.0.scale.value())).saturating_sub(13)
    }

    fn rect(self, col: usize, row: usize, cols: usize) -> Rect {
        let s = self.0.scale.value();
        let left = self.0.width.saturating_sub(self.width() * CELL_WIDTH * s) / 2;
        Rect {
            x: (left + col * CELL_WIDTH * s) as i64,
            y: (row * ROW * s) as i64,
            width: (cols * CELL_WIDTH * s) as u32,
            height: (ROW * s) as u32,
        }
    }

    fn toggle(self) -> Option<Button> {
        let fits = self.width() >= 42 && self.0.height >= 13 * ROW * self.0.scale.value();
        fits.then(|| Button::new(self.0, self.rect(0, 9, 20)))
            .flatten()
    }

    fn refresh(self) -> Option<Button> {
        self.toggle()?;
        Button::new(self.0, self.rect(22, 9, 14))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::Settings;
    use td_ui::raster::{Composition, Primitive, Raster, Scale};
    use td_ui::window::{Flow, Handler, NoClipboard};

    fn surface(w: usize, h: usize, scale: u8) -> Surface {
        Surface::new(w, h, Scale::new(scale).unwrap()).unwrap()
    }

    fn fixture(op: Option<Action>) -> Outcome {
        let (state, ok) = match op {
            None => ("disabled 2", true),
            Some(Action::Enable) => ("enabled 2", false),
            Some(Action::Disable) => ("draining 2", true),
        };
        Some((Summary::parse(state)?, ok))
    }

    fn finish(page: &mut Services) {
        let result = page.pending.take().unwrap().join().unwrap();
        page.receive(result, 0);
    }

    fn key(chord: &str) -> Input<'_> {
        Input::Key {
            chord,
            repeat: false,
        }
    }

    fn pointer(surface: Surface, phase: PointerPhase) -> Input<'static> {
        let rect = Layout(surface).toggle().unwrap().rect();
        Input::Pointer {
            phase,
            x: rect.x + 5,
            y: rect.y + 5,
            extend: false,
            follow: false,
        }
    }

    #[test]
    fn a_hidden_or_disabled_builder_has_no_timer() {
        let surface = surface(800, 600, 1);
        let mut page = Services::new(fixture);
        assert_eq!(page.wait_ms(0), u64::MAX);
        page.input(Input::Focus(true), surface);
        assert!(page.poll(0));
        assert_eq!(page.wait_ms(0), 40);
        finish(&mut page);
        assert_eq!(page.wait_ms(0), u64::MAX);
        page.input(key("Return"), surface);
        assert!(page.pending.is_none());
        page.submitted(surface);
        page.input(
            Input::Key {
                chord: "Return",
                repeat: true,
            },
            surface,
        );
        assert!(page.pending.is_none());
        page.input(key("Return"), surface);
        assert!(page.changing && page.shown.is_none());
        finish(&mut page);
        assert!(page.failure_visible());
        assert_eq!(page.action(), Some(Action::Disable));
        assert_eq!(page.wait_ms(0), 2000);
        page.submitted(surface);
        page.input(Input::Focus(false), surface);
        assert_eq!(page.wait_ms(3000), u64::MAX);
        page.input(Input::Focus(true), surface);
        assert_eq!(page.wait_ms(3000), 0);
        page.input(key(" "), surface);
        assert!(page.pending.is_none());
        page.input(key("F5"), surface);
        finish(&mut page);
        assert_eq!(page.action(), Some(Action::Enable));
        assert!(!page.failure_visible());
    }

    #[test]
    fn refocus_keeps_a_failure_only_for_the_same_readable_state() {
        let surface = surface(800, 600, 1);
        let mut page = Services::new(fixture);
        page.input(Input::Focus(true), surface);
        page.receive(fixture(None), 0);
        page.submitted(surface);
        page.input(key("Return"), surface);
        let layout = Layout(surface);
        let rect = layout.refresh().unwrap().rect();
        let can_press = |page: &Services| page.target(layout, rect.x, rect.y).is_some();
        assert!(!can_press(&page));
        page.input(Input::Focus(false), surface);
        finish(&mut page);
        assert!(!can_press(&page));
        page.input(Input::Focus(true), surface);
        assert!(!page.failure_visible());
        page.receive(Some((Summary::parse("enabled 2").unwrap(), true)), 0);
        assert!(can_press(&page) && page.failure_visible());
        page.input(Input::Focus(false), surface);
        page.input(Input::Focus(true), surface);
        page.receive(None, 0);
        assert!(page.failed_in.is_none());
    }

    #[test]
    fn refresh_cannot_reverse_a_click_or_switch_the_action_under_a_press() {
        let surface = surface(800, 600, 1);
        let mut page = Services::new(fixture);
        let click = |page: &mut Services| {
            page.input(pointer(surface, PointerPhase::Press), surface);
            page.input(pointer(surface, PointerPhase::Release), surface);
        };
        page.input(Input::Focus(true), surface);
        page.receive(fixture(None), 0);
        page.submitted(surface);
        page.input(pointer(surface, PointerPhase::Press), surface);
        page.receive(fixture(Some(Action::Enable)), 0);
        page.submitted(surface);
        page.input(pointer(surface, PointerPhase::Release), surface);
        assert!(page.pending.is_none());
        page.input(key("F5"), surface);
        click(&mut page);
        assert_eq!(page.queued, Some(Action::Disable));
        finish(&mut page);
        assert!(page.pending.is_none());
        page.submitted(surface);
        page.input(key("F5"), surface);
        click(&mut page);
        click(&mut page);
        finish(&mut page);
        assert!(page.changing);
        finish(&mut page);
        assert!(page.failure_visible());
        page.submitted(surface);
        click(&mut page);
        finish(&mut page);
        assert_eq!(page.caption().0, "Draining");
        assert!(page.action().is_none());
    }

    #[test]
    fn assignments_scroll_and_clamp() {
        let surface = surface(800, 700, 2);
        let mut page = Services::new(fixture);
        page.input(Input::Focus(true), surface);
        let mut full = Summary::parse(&format!("running 16\nslot 1 {}", "a".repeat(64))).unwrap();
        assert_eq!(full.jobs[0], Some(*b"aaaaaaaaaaaa"));
        full.jobs.fill(Some(*b"aaaaaaaaaaaa"));
        page.receive(Some((full, true)), 0);
        page.submitted(surface);
        page.input(key("Down"), surface);
        assert_eq!(page.offset, 1);
        page.input(
            Input::Wheel {
                rows: 16,
                columns: 0,
            },
            surface,
        );
        assert_eq!(page.offset + page.rows, 16);
        page.receive(fixture(None), 0);
        assert_eq!(page.offset, 0);
    }

    #[test]
    fn settings_at_typical_compact_hidpi_and_tiny_sizes() {
        let font = td_ui::font::pinned().unwrap();
        for (w, h, s, fits) in [
            (800, 600, 1, true),
            (368, 312, 1, true),
            (1600, 1200, 2, true),
            (320, 260, 1, false),
            (40, 30, 1, false),
        ] {
            let surface = surface(w, h, s);
            let mut app = Settings {
                surface,
                page: Services::new(fixture),
                dirty: true,
            };
            let mut pixels = vec![0; w * h * 4];
            let mut raster = Raster::new(&mut pixels, &font, surface, w * 4).unwrap();
            let problems = td_ui::keys::check(&app.keys());
            assert!(problems.is_empty(), "{problems:?}");
            app.input(Input::Focus(true), &mut NoClipboard);
            for (profile, badge) in [
                ("", "Unavailable"),
                ("disabled 0", "Not set up"),
                ("preparing 0", "Preparing"),
                ("running 2\nslot 2 unknown", "Running"),
                ("disabled 1", "Disabled"),
            ] {
                app.page
                    .receive(Summary::parse(profile).map(|s| (s, true)), 0);
                app.paint(&mut raster, surface).unwrap();
                app.frame_submitted(surface);
                let mut text = String::new();
                app.emit(surface.bounds(), &mut |draw| {
                    if let Primitive::Glyph { scalar, .. } = draw.primitive {
                        text.push(scalar);
                    }
                });
                if fits {
                    for caption in ["Optional services", "Forge Builder", badge, "Refresh"] {
                        assert!(text.contains(caption), "{w}x{h}: {text}");
                    }
                } else {
                    assert!(!text.contains("Enable builder"));
                }
                assert_eq!(
                    app.page.shown.is_some(),
                    fits && app.page.action().is_some()
                );
            }
            app.input(Input::Resize(surface), &mut NoClipboard);
            assert!(app.page.shown.is_none());
            assert_eq!(app.input(key("Escape"), &mut NoClipboard), Flow::Quit);
        }
    }
}
