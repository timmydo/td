//! Optional services for the current desktop account.
mod recovery;
mod setup;
use crate::worker::{Action, Link, State, Summary};
use crate::Section;
use std::process::Command;
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use td_alloc::{Budget, BudgetShared};
use td_ui::chrome::{Button, ROW};
use td_ui::raster::{
    fill, text_run, Draw, GlyphStyle, Rect, Surface, ACCENT, BORDER, CHROME, INK, PAPER, SELECTED,
    SUCCESS, WARNING,
};
use td_ui::window::{Clipboard, Input, PointerPhase};
use td_ui::CELL_WIDTH;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Control {
    Refresh,
    Maintain,
    Recover,
    Setup,
    Change(Action),
}

enum Event {
    None,
    Cancel,
    Run(Command),
}

type Outcome = Option<(Summary, bool)>;

// Closing the window may detach a running setup but must not race exec.
struct Launch(BudgetShared<OnceLock<()>>);
impl Drop for Launch {
    fn drop(&mut self) {
        let _ = self.0.set(());
    }
}

impl Drop for Services {
    fn drop(&mut self) {
        if let Some(start) = self.launch.take() {
            start.wait();
        }
    }
}

pub(super) struct Services {
    update: fn(Option<Action>) -> Outcome,
    summary: Option<Summary>,
    form: Option<setup::Form>,
    review: Option<recovery::Review>,
    prepare: fn(Command, Launch) -> bool,
    launch: Option<BudgetShared<OnceLock<()>>>,
    failed_in: Option<State>,
    blurred: bool,
    next: Option<u64>,
    pressed: Option<Control>,
    shown: Option<Control>,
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
            form: None,
            review: None,
            launch: None,
            prepare: |mut cmd, launch| {
                let child = cmd.spawn();
                drop(launch);
                child
                    .and_then(|mut c| c.wait())
                    .is_ok_and(|status| status.success())
            },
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
        !self.blurred
            && !self.changing
            && self.queued.is_none()
            && self.form.is_none()
            && self.review.is_none()
    }

    fn action(&self) -> Option<Action> {
        self.summary?.action().filter(|_| self.available())
    }

    fn primary(&self) -> Option<Control> {
        if !self.available() {
            return None;
        }
        let summary = self.summary?;
        if summary.unconfigured() {
            return self.pending.is_none().then_some(Control::Setup);
        }
        if summary.interrupted() {
            return self.pending.is_none().then_some(Control::Recover);
        }
        self.action().map(Control::Change)
    }

    fn maintenance(&self) -> Option<crate::worker::Refresh> {
        if self.pending.is_some()
            || self.shown != Some(Control::Change(Action::Enable))
            || self.primary() != self.shown
        {
            return None;
        }
        self.summary?.refresh
    }

    fn open_form(&mut self, layout: Layout, refresh: Option<crate::worker::Refresh>) {
        self.shown = None;
        self.pressed = None;
        self.next = None;
        self.failed_in = None;
        match setup::Form::new(refresh) {
            Ok(mut form) => {
                form.reveal(layout);
                self.form = Some(form);
            }
            Err(_) => self.failed_in = Some(State::Disabled),
        }
    }

    fn close_form(&mut self) {
        self.form = None;
        self.review = None;
        self.shown = None;
        self.pressed = None;
        self.summary = None;
        self.next = Some(0);
    }

    fn begin_command(&mut self, command: Command) {
        let start = Budget::new(4096)
            .and_then(|b| BudgetShared::new(&b, OnceLock::new()))
            .and_then(|gate| Ok((Launch(gate.try_clone()?), gate)));
        let Ok((launch, gate)) = start else {
            if let Some(form) = &mut self.form {
                form.failed();
            } else {
                self.failed_in = Some(State::Disabled);
            }
            return;
        };
        self.launch = Some(gate);
        let (prepare, update) = (self.prepare, self.update);
        self.changing = true;
        self.pending = thread::Builder::new()
            .spawn(move || {
                let ok = prepare(command, launch);
                update(None).map(|(summary, _)| (summary, ok))
            })
            .ok();
        if self.pending.is_none() {
            self.receive(None, 0);
        }
    }

    fn failure_visible(&self) -> bool {
        self.summary.is_some() && self.failed_in.is_some()
    }

    fn receive(&mut self, result: Outcome, now: u64) {
        self.launch = None;
        let next = result.map(|(s, _)| s);
        if let Some(form) = &mut self.form {
            if matches!(result,Some((s,false)) if form.retry(s)) {
                form.failed();
            } else {
                self.form = None;
            }
        }
        if self.changing {
            self.failed_in = result.and_then(|(s, ok)| (!ok).then_some(s.state));
        } else if self.failed_in != next.map(|s| s.state) {
            self.failed_in = None;
        }
        if self.summary.and_then(|s| s.refresh) != next.and_then(|s| s.refresh) {
            self.shown = None;
            self.pressed = None;
        }
        self.summary = next;
        self.changing = false;
        if self.shown != self.primary() {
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
        let count = self.summary.as_ref().map_or(0, Summary::count);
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
        if matches!(self.shown, Some(Control::Setup | Control::Recover)) {
            self.shown = None;
            self.pressed = None;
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
        if self.maintenance().is_some() && layout.maintain().is_some_and(|b| b.hit(x, y)) {
            return Some(Control::Maintain);
        }
        self.shown
            .filter(|_| layout.toggle().is_some_and(|b| b.hit(x, y)))
    }

    fn caption(&self) -> (&'static str, u32) {
        if self.form.is_some() {
            return ("Preparing", SELECTED);
        }
        if self.changing || self.queued.is_some() {
            return ("Saving", SELECTED);
        }
        match self.summary {
            None if self.pending.is_some() || self.blurred => ("Checking", SELECTED),
            None => ("Unavailable", WARNING),
            Some(s) => match s.state {
                State::Enabled => ("Enabled", SELECTED),
                State::Running => match s.health.map(|h| h.link) {
                    Some(Link::Busy) => ("Busy", SUCCESS),
                    Some(Link::Idle) => ("Idle", SUCCESS),
                    Some(Link::Connecting) => ("Connecting", SELECTED),
                    Some(Link::Stale) => ("Stale", WARNING),
                    Some(Link::Offline) => ("Offline", WARNING),
                    Some(Link::Unavailable) => ("Running", WARNING),
                    None => ("Running", SUCCESS),
                },
                State::Preparing => ("Preparing", SELECTED),
                State::Draining => ("Draining", WARNING),
                State::Disabled if s.count() != 0 => ("Interrupted", WARNING),
                State::Disabled if s.slots == 0 => ("Not set up", CHROME),
                State::Disabled => ("Disabled", CHROME),
            },
        }
    }

    fn detail(&self) -> (&'static str, &'static str) {
        if self.form.is_some() {
            return (
                "Building tools and warming the cache…",
                "Setup continues if you close Settings.",
            );
        }
        match self.summary {
            None if self.pending.is_some() || self.blurred => ("Reading local settings…", ""),
            None => (
                "Could not read the local profile.",
                "Run td-forge worker status and refresh.",
            ),
            Some(s) => match s.state {
                State::Preparing => (
                    "Preparing tools and cache…",
                    "Refresh to see when setup finishes.",
                ),
                State::Draining => (
                    "Waiting for assigned jobs to finish.",
                    "No new slots will be offered.",
                ),
                State::Running if s.health.is_some_and(|h| h.link == Link::Unavailable) => {
                    ("Diagnostics unavailable.", "Check local worker status.")
                }
                State::Running => (
                    "Starts at boot. Works on battery.",
                    "Disabling lets assigned jobs finish.",
                ),
                State::Enabled => (
                    "Waiting for the local worker.",
                    "Starts at boot. Works on battery.",
                ),
                State::Disabled if s.interrupted() => (
                    "Resolve interrupted work on the forge.",
                    "Review local markers one at a time.",
                ),
                State::Disabled if s.count() != 0 => (
                    "Check interrupted jobs before enabling.",
                    "Run td-forge worker status.",
                ),
                State::Disabled if s.slots == 0 => (
                    "Prepare from a trusted local td checkout.",
                    "Keep it idle until setup finishes.",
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
        ("Return/Space", "set up, enable or disable the builder"),
        ("Tab/S-Tab", "switch setup fields"),
        ("C-v", "paste into a setup field"),
        ("Return", "review setup or see the next page"),
        ("C-Return", "trust the reviewed checkout and prepare"),
        ("F5", "refresh local status"),
        ("F6", "refresh tools and cache while disabled"),
        ("Up/Down", "scroll assignments"),
        ("Return", "review an interrupted job or confirm checks"),
        ("C-Return", "acknowledge the reviewed local marker"),
        ("Escape", "edit setup, cancel or close Settings"),
    ];

    fn back(&mut self) -> bool {
        if self.changing {
            return false;
        }
        if let Some(review) = &mut self.review {
            if !review.back() {
                self.close_form();
            }
            return true;
        }
        if let Some(form) = &mut self.form {
            if !form.back() {
                self.close_form();
            }
            return true;
        }
        false
    }

    fn paste(&mut self, clipboard: &mut dyn Clipboard) {
        if !self.blurred && !self.changing {
            if let Some(form) = &mut self.form {
                form.paste(clipboard);
            }
        }
    }

    fn input(&mut self, input: Input<'_>, surface: Surface) {
        let layout = Layout(surface);
        if let Some(review) = &mut self.review {
            match input {
                Input::Focus(focused) => {
                    self.blurred = !focused;
                    review.reset();
                }
                Input::Resize(_) => review.reset(),
                _ if self.blurred => {}
                _ => match review.input(input, layout) {
                    Event::None => {}
                    Event::Cancel => self.close_form(),
                    Event::Run(command) => {
                        self.review = None;
                        self.begin_command(command);
                    }
                },
            }
            return;
        }
        if let Some(form) = &mut self.form {
            match input {
                Input::Focus(focused) => {
                    self.blurred = !focused;
                    form.reset();
                }
                Input::Resize(_) => {
                    form.reset();
                    form.reveal(layout);
                }
                _ if self.blurred || self.changing => {}
                _ => match form.input(input, layout) {
                    Event::None => {}
                    Event::Cancel => self.close_form(),
                    Event::Run(command) => self.begin_command(command),
                },
            }
            return;
        }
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
            } => self.shown,
            Input::Key {
                chord: "F5",
                repeat: false,
            } => Some(Control::Refresh),
            Input::Key {
                chord: "F6",
                repeat: false,
            } => Some(Control::Maintain),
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
            Some(Control::Setup) if self.primary() == Some(Control::Setup) => {
                self.open_form(layout, None)
            }
            Some(Control::Recover) if self.primary() == Some(Control::Recover) => {
                self.shown = None;
                self.pressed = None;
                self.next = None;
                self.review = self
                    .summary
                    .and_then(|s| recovery::Review::new(s, self.offset));
            }
            Some(Control::Maintain) => {
                if let Some(old) = self.maintenance() {
                    self.open_form(layout, Some(old));
                }
            }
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
        if let Some(review) = &mut self.review {
            if !self.blurred {
                review.submitted(layout);
            }
        }
        if let Some(form) = &mut self.form {
            if !self.blurred && !self.changing {
                form.submitted(layout);
            }
        }
        self.shown = self.primary().filter(|_| layout.toggle().is_some());
    }

    fn status(&self, surface: Surface, columns: usize) -> &'static str {
        if let Some(review) = &self.review {
            return review.status();
        }
        if let Some(form) = &self.form {
            if self.changing {
                return "Preparing builder    Esc  Close";
            }
            return form.status(Layout(surface));
        }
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
        if let Some(review) = &self.review {
            review.emit(layout, !self.blurred, damage, sink);
            return;
        }
        if let Some(form) = self.form.as_ref().filter(|_| !self.changing) {
            form.emit(layout, !self.blurred, damage, sink);
            return;
        }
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
        let stats = self
            .summary
            .filter(|s| matches!(s.state, State::Running | State::Draining) && self.form.is_none())
            .and_then(|s| s.health.map(|h| (s.slots, h)))
            .filter(|(_, h)| h.link != Link::Unavailable);
        if let Some((slots, h)) = stats {
            let mut buf = [0; 96];
            let mut info = |row, args: std::fmt::Arguments<'_>, style| {
                if let Ok(text) = td_alloc::format_into(&mut buf, args) {
                    line(0, row, text, style);
                }
            };
            match h.contact {
                Some(age) => info(3, format_args!("Last scheduler contact {age} ago"), body),
                None => info(3, format_args!("No scheduler contact yet"), body),
            }
            let unit = if slots == 1 { "slot" } else { "slots" };
            info(
                4,
                format_args!(
                    "{slots} {unit}   {} busy   {} idle   {} blocked",
                    h.active, h.idle, h.blocked
                ),
                accent,
            );
            info(
                6,
                format_args!("{} done, {} failed in {}", h.completed, h.failed, h.uptime),
                body,
            );
            if let Some((reason, age)) = h.issue {
                info(
                    7,
                    format_args!("Last issue was {reason}, {age} ago"),
                    GlyphStyle::medium(WARNING, PAPER),
                );
            } else if self.summary.is_some_and(|s| s.state == State::Draining) {
                line(0, 7, "Waiting for assigned jobs to finish.", accent);
            } else {
                info(
                    7,
                    format_args!("Disabling lets assigned jobs finish."),
                    accent,
                );
            }
        } else {
            line(0, 3, "Run forge checks on this computer.", body);
            let (first, second) = self.detail();
            line(0, 6, first, body);
            line(0, 7, second, accent);
        }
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
            if stats.is_none() && s.slots > 0 {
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
                for (row, (number, job)) in s
                    .assignments()
                    .skip(self.offset)
                    .take(layout.rows())
                    .enumerate()
                {
                    let id = job.text().unwrap_or_default();
                    let short = id.get(..12).unwrap_or(id);
                    if let Ok(text) =
                        td_alloc::format_into(&mut buf, format_args!("{number:>4}     {short}"))
                    {
                        line(1, 12 + row, text, body);
                    }
                }
            }
        }
        if let Some(s) = self.summary {
            if s.refresh.is_some() && self.form.is_none() {
                if let Some(button) = layout.maintain() {
                    button.emit(
                        "Refresh tools",
                        self.pressed == Some(Control::Maintain),
                        self.available() && self.pending.is_none(),
                        damage,
                        sink,
                    );
                }
            }
        }
        let offered = self.primary().is_some();
        toggle.emit(
            match self.summary {
                _ if self.form.is_some() => "Preparing…",
                _ if self.changing || self.queued.is_some() => "Saving…",
                Some(s) if s.unconfigured() => "Set up builder",
                Some(s) if s.interrupted() => "Review jobs",
                Some(s) if s.action() == Some(Action::Disable) => "Disable builder",
                _ => "Enable builder",
            },
            offered,
            offered,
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

    fn maintain(self) -> Option<Button> {
        self.toggle()?;
        Button::new(self.0, self.rect(24, 4, 18))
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
    fn running_builder_reports_health_and_keeps_disable_available() {
        for surface in [surface(368, 312, 1), surface(1600, 1200, 2)] {
            let mut app = Settings {
                surface,
                page: Services::new(fixture),
                dirty: true,
            };
            app.input(Input::Focus(true), &mut Selection);
            for (record, expected) in [
                (
                    "busy 4 1 1 0 12 2 90 check 32",
                    &[
                        "Busy",
                        "Last scheduler contact 4s ago",
                        "2 slots   1 busy   1 idle   0 blocked",
                        "12 done, 2 failed in 1m",
                        "Last issue was check, 32s ago",
                    ][..],
                ),
                (
                    "stale 75 0 0 0 1 0 85 none -",
                    &["Stale", "Last scheduler contact 1m ago"],
                ),
                (
                    "offline - 0 0 1 0 0 5 transport 4",
                    &[
                        "Offline",
                        "No scheduler contact yet",
                        "1 blocked",
                        "connection, 4s ago",
                    ],
                ),
                (
                    "unavailable - 0 0 0 0 0 0 none -",
                    &["Running", "Diagnostics unavailable"],
                ),
            ] {
                let s = Summary::diagnostics(&format!("running 2\nhealth {record}\n")).unwrap();
                app.page.receive(Some((s, true)), 0);
                let drawn = frame(&mut app);
                for field in expected {
                    assert!(drawn.contains(field), "{field} in {drawn}");
                }
                assert!(drawn.contains("Disable builder"));
            }
        }
    }

    #[test]
    fn draining_builder_keeps_live_job_diagnostics() {
        let mut app = Settings {
            surface: surface(368, 312, 1),
            page: Services::new(fixture),
            dirty: true,
        };
        app.input(Input::Focus(true), &mut Selection);
        let s = Summary::diagnostics(
            "draining 2\nslot 1 unknown\nhealth busy 20 1 0 0 5 1 90 check 44\n",
        )
        .unwrap();
        app.page.receive(Some((s, true)), 0);
        let drawn = frame(&mut app);
        for field in [
            "Draining",
            "Last scheduler contact 20s ago",
            "2 slots   1 busy   0 idle   0 blocked",
            "5 done, 1 failed in 1m",
            "Last issue was check, 44s ago",
        ] {
            assert!(drawn.contains(field), "{field} in {drawn}");
        }
        assert!(app.page.action().is_none());
    }

    #[test]
    fn malformed_worker_health_cannot_arm_an_action() {
        for record in [
            "idle - 0 2 0 0 0 0 none -",
            "idle 60 0 1 0 0 0 90 none -",
            "busy 16 1 1 0 0 0 90 none -",
            "busy 9 1 0 0 0 0 5 none -",
            "busy 0 1 2 0 0 0 6 none -",
            "busy 0 1 0 0 1 3 6 none -",
            "offline 2 0 0 0 0 0 6 arbitrary 0",
            "offline 0 0 0 0 0 0 6 none - extra",
        ] {
            assert!(
                Summary::diagnostics(&format!("running 2\nhealth {record}\n")).is_none(),
                "{record}"
            );
        }
        assert!(
            Summary::diagnostics("disabled 2\nhealth offline - 0 0 0 0 0 0 none -\n")
                .unwrap()
                .action()
                == Some(Action::Enable)
        );
    }

    #[test]
    fn review_one_interrupted_job_from_the_exact_submitted_snapshot() {
        for surface in [surface(368, 312, 1), surface(1600, 1200, 2)] {
            let mut app = Settings {
                surface,
                page: Services::new(fixture),
                dirty: true,
            };
            app.input(Input::Focus(true), &mut Selection);
            let job = format!("{}{}", "1".repeat(32), "2".repeat(32));
            let snap = Summary::settings(&format!(
                "disabled 2\nslot 1 unknown\nslot 16 {job}\nhealth offline - 0 0 0 0 0 0 none -\nreconcile {}\n",
                "b".repeat(64)
            )).unwrap();
            app.page.receive(Some((snap, true)), 0);
            app.input(key("Return"), &mut Selection);
            assert!(app.page.review.is_none());
            assert!(frame(&mut app).contains("Review jobs"));
            app.input(key("Return"), &mut Selection);
            let first = frame(&mut app);
            for field in [
                "Unknown job ID",
                "Check all assignments",
                "Recent assignments",
                "job-log",
                "Resolve open attempts",
                "I checked",
            ] {
                assert!(first.contains(field), "{field} in {first}");
            }
            app.input(key("C-Return"), &mut Selection);
            assert!(app.page.pending.is_none());
            app.input(key("Down"), &mut Selection);
            app.input(key("Return"), &mut Selection);
            let second = frame(&mut app);
            assert!(
                second.contains(&job) && second.contains("Slot 16") && second.contains("I checked"),
                "{second}"
            );
            app.input(key("Return"), &mut Selection);
            app.input(key("C-Return"), &mut Selection);
            assert!(app.page.pending.is_none());
            assert!(frame(&mut app).contains("Acknowledge"));
            app.input(Input::Focus(false), &mut Selection);
            app.input(Input::Focus(true), &mut Selection);
            app.input(key("C-Return"), &mut Selection);
            assert!(frame(&mut app).contains("I checked"));
            app.input(key("Return"), &mut Selection);
            assert!(frame(&mut app).contains("Acknowledge"));
            app.input(Input::Resize(surface), &mut Selection);
            app.input(key("C-Return"), &mut Selection);
            assert!(frame(&mut app).contains("I checked"));
            let click = |app: &mut Settings<Services>, x| {
                let rect = Layout(surface).rect(x, 10, 1);
                for phase in [PointerPhase::Press, PointerPhase::Release] {
                    app.input(
                        Input::Pointer {
                            phase,
                            x: rect.x + 4,
                            y: rect.y + 4,
                            extend: false,
                            follow: false,
                        },
                        &mut Selection,
                    );
                }
            };
            click(&mut app, 27);
            let confirmed = frame(&mut app);
            assert!(
                confirmed.contains(&job) && confirmed.contains("Clear only this local marker?"),
                "{confirmed}"
            );
            click(&mut app, 27);
            app.input(key("Return"), &mut Selection);
            assert!(app.page.pending.is_none());
            app.page.prepare = |cmd, _| {
                let job = format!("{}{}", "1".repeat(32), "2".repeat(32));
                assert_eq!(cmd.get_program(), "/bin/td-forge");
                assert!(cmd
                    .get_args()
                    .eq(["worker", "acknowledge", "16", &job, &"b".repeat(64)]));
                true
            };
            click(&mut app, 12);
            finish(&mut app.page);
            assert!(app.page.review.is_none());
            app.input(key("Return"), &mut Selection);
            assert!(app.page.pending.is_none());
            assert!(frame(&mut app).contains("Enable builder"));
        }
    }

    #[test]
    fn stale_local_acknowledgment_fails_without_enabling() {
        let surface = surface(800, 600, 1);
        let mut app = Settings {
            surface,
            page: Services::new(|_| {
                Some((
                    Summary::settings(&format!(
                "disabled 1\nslot 1 unknown\nhealth offline - 0 0 0 0 0 0 none -\nreconcile {}\n",
                "b".repeat(64)
            ))?,
                    true,
                ))
            }),
            dirty: true,
        };
        app.input(Input::Focus(true), &mut Selection);
        assert!(app.page.poll(0));
        finish(&mut app.page);
        assert!(frame(&mut app).contains("Review jobs"));
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Unknown job ID"));
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Acknowledge"));
        assert_eq!(app.input(key("Escape"), &mut Selection), Flow::Continue);
        assert!(frame(&mut app).contains("I checked"));
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Acknowledge"));
        app.page.prepare = |cmd, _| {
            assert!(cmd
                .get_args()
                .eq(["worker", "acknowledge", "1", "unknown", &"b".repeat(64)]));
            false
        };
        app.input(key("C-Return"), &mut Selection);
        finish(&mut app.page);
        let failed = frame(&mut app);
        assert!(
            failed.contains("Change failed") && failed.contains("Review jobs"),
            "{failed}"
        );
        assert!(app.page.action().is_none());
    }

    #[test]
    fn assignments_scroll_and_clamp() {
        let surface = surface(800, 700, 2);
        let mut page = Services::new(fixture);
        page.input(Input::Focus(true), surface);
        let mut full = Summary::parse(&format!("running 16\nslot 1 {}", "a".repeat(64))).unwrap();
        assert_eq!(full.jobs[0], Some(crate::worker::Job::Id([b'a'; 64])));
        full.jobs.fill(Some(crate::worker::Job::Id([b'a'; 64])));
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
                    fits && app.page.primary().is_some()
                );
            }
            app.input(Input::Resize(surface), &mut NoClipboard);
            assert!(app.page.shown.is_none());
            assert_eq!(app.input(key("Escape"), &mut NoClipboard), Flow::Quit);
        }
    }

    struct Selection;
    impl Clipboard for Selection {
        fn available(&self) -> bool {
            true
        }
        fn has_text(&self) -> bool {
            true
        }
        fn pasting(&self) -> bool {
            false
        }
        fn paste(&mut self) -> Result<(), td_ui::window::Refusal> {
            Ok(())
        }
        fn copy(&mut self, _: std::sync::Arc<str>) -> Result<(), td_ui::window::Refusal> {
            Err(td_ui::window::Refusal::NoDevice)
        }
    }

    fn frame(app: &mut Settings<Services>) -> String {
        let surface = app.surface;
        let font = td_ui::font::pinned().unwrap();
        let stride = surface.width * 4;
        let mut pixels = vec![0; surface.height * stride];
        let mut raster = Raster::new(&mut pixels, &font, surface, stride).unwrap();
        app.paint(&mut raster, surface).unwrap();
        let mut text = String::new();
        app.emit(app.surface.bounds(), &mut |d| {
            if let Primitive::Glyph { scalar, .. } = d.primitive {
                text.push(scalar);
            }
        });
        app.frame_submitted(app.surface);
        text
    }

    fn populated(surface: Surface) -> Settings<Services> {
        let mut app = Settings {
            surface,
            page: Services::new(fixture),
            dirty: true,
        };
        app.input(Input::Focus(true), &mut Selection);
        app.page
            .receive(Some((Summary::parse("disabled 0").unwrap(), true)), 0);
        assert!(frame(&mut app).contains("Set up builder"));
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.input(pointer(surface, phase), &mut Selection);
        }
        assert!(frame(&mut app).contains("Set up Forge Builder"));
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Enter a value"));
        app.input(key("C-v"), &mut Selection);
        app.input(key("Tab"), &mut Selection);
        app.input(Input::Paste("wrong"), &mut Selection);
        app.input(key("S-Tab"), &mut Selection);
        assert!(!frame(&mut app).contains("wrong"));
        for value in [
            "/home/me/src/td",
            "reader:td.git",
            "/home/me/builds/test",
            "my-builder",
            "2",
        ] {
            app.input(key("C-a"), &mut Selection);
            app.input(key("C-v"), &mut Selection);
            app.input(Input::Paste(value), &mut Selection);
            app.input(key("Tab"), &mut Selection);
        }
        app.input(key("C-v"), &mut Selection);
        app.input(Input::Paste(&"a".repeat(64)), &mut Selection);
        app.input(key("Tab"), &mut Selection);
        app.input(key("C-v"), &mut Selection);
        app.input(Input::Paste("host"), &mut Selection);
        app
    }

    #[test]
    fn kvm_setup_reviews_the_complete_kit_before_launch() {
        let mut app = populated(surface(368, 312, 1));
        let kit = "/home/me/trusted inputs/ready/kit for KVM";
        assert!(frame(&mut app).contains("KVM kit"));
        app.input(key("C-a"), &mut Selection);
        app.input(key("C-v"), &mut Selection);
        app.input(Input::Paste(kit), &mut Selection);
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Next page"));
        app.input(key("C-Return"), &mut Selection);
        assert!(app.page.pending.is_none());
        app.input(key("Return"), &mut Selection);
        let review = frame(&mut app);
        assert!(
            review.contains(kit) && review.contains("Trust and prepare"),
            "{review}"
        );
        app.page.prepare = |cmd, _| {
            assert!(cmd.get_args().eq([
                "worker",
                "setup-new",
                "2",
                &"a".repeat(64),
                "/home/me/src/td",
                "reader:td.git",
                "/home/me/builds/test",
                "--kvm",
                "/home/me/trusted inputs/ready/kit for KVM",
                "--connect",
                "/bin/ssh",
                "-T",
                "-oBatchMode=yes",
                "-oRemoteCommand=none",
                "my-builder",
                "ready"
            ]));
            true
        };
        app.input(key("C-Return"), &mut Selection);
        finish(&mut app.page);
        assert!(frame(&mut app).contains("Enable builder"));
    }

    #[test]
    fn refresh_preserves_transport_and_requires_a_submitted_review() {
        let surface = surface(368, 312, 1);
        let mut app = Settings {
            surface,
            page: Services::new(fixture),
            dirty: true,
        };
        app.input(Input::Focus(true), &mut Selection);
        let prior = |token: char| {
            Summary::settings(&format!(
                "disabled 16\nhealth offline - 0 0 0 0 0 0 none -\nrefresh {} {}\n",
                token.to_string().repeat(64),
                "b".repeat(64)
            ))
            .unwrap()
        };
        app.page.receive(Some((prior('a'), true)), 0);
        app.input(key("F6"), &mut Selection);
        assert!(app.page.form.is_none());
        assert!(frame(&mut app).contains("Refresh tools"));
        let button = Layout(surface).maintain().unwrap().rect();
        let click = |phase| Input::Pointer {
            phase,
            x: button.x + 5,
            y: button.y + 5,
            extend: false,
            follow: false,
        };
        app.input(click(PointerPhase::Press), &mut Selection);
        app.page.receive(Some((prior('c'), true)), 0);
        let _ = frame(&mut app);
        app.input(click(PointerPhase::Release), &mut Selection);
        assert!(app.page.form.is_none());
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.input(click(phase), &mut Selection);
        }
        let form = frame(&mut app);
        assert!(
            form.contains("Keep current transport")
                && form.contains("Slots16")
                && form.contains("Keep current isolation"),
            "{form}"
        );
        for value in ["/home/me/td", "reader:td.git", "/home/me/new"] {
            app.input(key("C-v"), &mut Selection);
            app.input(Input::Paste(value), &mut Selection);
            app.input(key("Tab"), &mut Selection);
        }
        // Navigate across the read-only isolation field in both directions.
        app.input(key("Tab"), &mut Selection);
        app.input(key("S-Tab"), &mut Selection);
        app.input(key("C-a"), &mut Selection);
        app.input(key("C-v"), &mut Selection);
        app.input(Input::Paste(&"d".repeat(64)), &mut Selection);
        app.input(key("Return"), &mut Selection);
        let first = frame(&mut app);
        assert!(
            first.contains("Next page")
                && first.contains("/home/me/new")
                && first.contains("Keep current transport"),
            "{first}"
        );
        app.input(key("Return"), &mut Selection);
        app.input(key("C-Return"), &mut Selection);
        assert!(app.page.pending.is_none());
        let last = frame(&mut app);
        assert!(
            last.contains(&"d".repeat(64)) && last.contains("Trust and prepare"),
            "{last}"
        );
        app.page.prepare = |cmd, _| {
            assert_eq!(cmd.get_program(), "/bin/td-forge");
            assert!(cmd.get_args().eq([
                "worker",
                "refresh",
                &"c".repeat(64),
                &"d".repeat(64),
                "/home/me/td",
                "reader:td.git",
                "/home/me/new"
            ]));
            true
        };
        app.input(key("C-Return"), &mut Selection);
        finish(&mut app.page);
        assert!(app.page.form.is_none() && app.page.action() == Some(Action::Enable));
        assert_eq!(app.page.wait_ms(0), u64::MAX);
    }

    #[test]
    fn double_click_after_review_submission_does_not_confirm() {
        for surface in [surface(800, 600, 1), surface(368, 312, 1)] {
            let mut app = populated(surface);
            app.page.prepare = |_, _| false;
            let layout = Layout(surface);
            let rect = layout.rect(9, layout.rows() + 10, 14);
            let click = |app: &mut Settings<Services>| {
                for phase in [PointerPhase::Press, PointerPhase::Release] {
                    app.input(
                        Input::Pointer {
                            phase,
                            x: rect.x + 5,
                            y: rect.y + 5,
                            extend: false,
                            follow: false,
                        },
                        &mut Selection,
                    );
                }
            };
            click(&mut app);
            if frame(&mut app).contains("Next page") {
                click(&mut app);
            }
            assert!(frame(&mut app).contains("Trust and prepare"));
            click(&mut app);
            assert!(app.page.pending.is_none());
            assert!(frame(&mut app).contains("Trust and prepare"));
        }
    }

    #[test]
    fn closing_settings_waits_for_the_launch_handoff() {
        let mut app = populated(surface(800, 600, 1));
        app.page.prepare = |_, start| {
            drop(start);
            true
        };
        app.input(key("Return"), &mut Selection);
        frame(&mut app);
        app.input(key("C-Return"), &mut Selection);
        let gate = app.page.launch.as_ref().unwrap().try_clone().unwrap();
        assert_eq!(app.input(Input::Close, &mut Selection), Flow::Quit);
        drop(app);
        assert!(gate.get().is_some());
    }

    #[test]
    fn resize_discards_the_review_and_prevents_hidden_confirmation() {
        let mut app = populated(surface(1600, 1200, 2));
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Trust and prepare"));
        app.input(Input::Resize(surface(300, 200, 1)), &mut Selection);
        assert!(frame(&mut app).contains("Enlarge the window"));
        app.input(key("C-Return"), &mut Selection);
        app.input(Input::Resize(surface(800, 600, 1)), &mut Selection);
        assert!(frame(&mut app).contains("Review setup"));
        assert!(app.page.pending.is_none());
    }

    #[test]
    fn local_setup_needs_an_explicit_reviewed_confirmation_and_never_enables() {
        let mut app = populated(surface(800, 600, 1));
        app.page.prepare = |cmd, _| {
            assert_eq!(cmd.get_program(), "/bin/td-forge");
            assert!(cmd.get_args().eq([
                "worker",
                "setup-new",
                "2",
                &"a".repeat(64),
                "/home/me/src/td",
                "reader:td.git",
                "/home/me/builds/test",
                "--connect",
                "/bin/ssh",
                "-T",
                "-oBatchMode=yes",
                "-oRemoteCommand=none",
                "my-builder",
                "ready"
            ]));
            true
        };
        app.input(key("Return"), &mut Selection);
        app.input(key("C-Return"), &mut Selection);
        assert!(app.page.pending.is_none());
        let shown = frame(&mut app);
        for label in [
            "reader:td.git",
            "Trust and prepare",
            "Setup runs code",
            "my-builder",
            "Host sandbox only",
            "The builder stays disabled",
        ] {
            assert!(shown.contains(label), "{label} in {shown}");
        }
        app.input(key("Return"), &mut Selection);
        app.input(
            Input::Key {
                chord: "C-Return",
                repeat: true,
            },
            &mut Selection,
        );
        assert!(app.page.pending.is_none());
        app.input(Input::Focus(false), &mut Selection);
        app.input(Input::Focus(true), &mut Selection);
        app.input(key("C-Return"), &mut Selection);
        assert!(frame(&mut app).contains("Review setup"));
        assert!(app.page.pending.is_none());
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Trust and prepare"));
        app.input(key("C-Return"), &mut Selection);
        assert!(frame(&mut app).contains("Preparing"));
        app.input(key("F5"), &mut Selection);
        app.input(key("Return"), &mut Selection);
        finish(&mut app.page);
        assert!(app.page.form.is_none() && !app.page.failure_visible());
        app.input(key("Return"), &mut Selection);
        assert!(app.page.pending.is_none());
        assert!(frame(&mut app).contains("Enable builder"));
    }

    #[test]
    fn compact_review_includes_the_whole_suite_and_failure_keeps_the_form() {
        let surface = surface(368, 312, 1);
        let mut app = populated(surface);
        app.page.prepare = |_, _| false;
        app.page.update = |_| Some((Summary::parse("disabled 0")?, true));
        app.input(key("Return"), &mut Selection);
        let first = frame(&mut app);
        assert!(
            first.contains("Next page") && !first.contains("Trust and prepare"),
            "{first}"
        );
        app.input(key("C-Return"), &mut Selection);
        assert!(app.page.pending.is_none());
        app.input(key("Return"), &mut Selection);
        let second = frame(&mut app);
        assert!(
            second.contains(&"a".repeat(64)) && second.contains("Trust and prepare"),
            "{second}"
        );
        let rect = Layout(surface).rect(23, 10, 19);
        let click = |phase| Input::Pointer {
            phase,
            x: rect.x + 5,
            y: rect.y + 5,
            extend: false,
            follow: false,
        };
        app.input(click(PointerPhase::Press), &mut Selection);
        app.input(Input::CancelPointer, &mut Selection);
        app.input(click(PointerPhase::Release), &mut Selection);
        assert!(app.page.pending.is_none());
        app.input(click(PointerPhase::Press), &mut Selection);
        app.input(click(PointerPhase::Release), &mut Selection);
        finish(&mut app.page);
        let failed = frame(&mut app);
        assert!(
            failed.contains("Setup failed") && failed.contains("my-builder"),
            "{failed}"
        );
        app.input(key("Return"), &mut Selection);
        assert!(frame(&mut app).contains("Next page"));
        assert_eq!(app.input(key("Escape"), &mut Selection), Flow::Continue);
        assert!(frame(&mut app).contains("Review setup"));
        assert_eq!(app.input(key("Escape"), &mut Selection), Flow::Continue);
        assert!(app.page.form.is_none());
        assert_eq!(app.page.wait_ms(1000), 0);
        assert_eq!(app.input(key("Escape"), &mut Selection), Flow::Quit);
    }
}
