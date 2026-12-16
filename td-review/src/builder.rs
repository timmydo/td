//! Local controls only. The supervisor owns profiles and job recovery.
use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};

use td_ui::chrome::{Button, Status, ROW};
use td_ui::raster::{
    fill, text_run, Composition, Draw, GlyphStyle, Raster, Rect, Scale, Surface, CHROME, INK,
    LINE_NUMBER, PAPER,
};
use td_ui::window::{Clipboard, Flow, Handler, Input, PointerPhase};
use td_ui::CELL_WIDTH;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Summary {
    state: &'static str,
    slots: usize,
    jobs: [Option<[u8; 12]>; 16],
}

impl Summary {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let (state, slots) = lines.next()?.split_once(' ')?;
        let state = ["disabled", "enabled", "running", "draining", "preparing"]
            .into_iter()
            .find(|&s| s == state)?;
        let slots = slots.parse().ok()?;
        let mut jobs = [None; 16];
        if slots > jobs.len() {
            return None;
        }
        for line in lines {
            let (slot, id) = line.strip_prefix("slot ")?.split_once(' ')?;
            let pos = slot.parse::<usize>().ok()?.checked_sub(1)?;
            let short = if id == "unknown" {
                *b"unknown     "
            } else if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                id.as_bytes().get(..12)?.try_into().ok()?
            } else {
                return None;
            };
            let item = jobs.get_mut(pos)?;
            if item.is_some() {
                return None;
            }
            *item = Some(short);
        }
        Some(Self { state, slots, jobs })
    }

    fn action(&self) -> Option<&'static str> {
        match self.state {
            "enabled" | "running" => Some("disable"),
            "disabled" if self.slots > 0 && self.jobs.iter().all(Option::is_none) => Some("enable"),
            _ => None,
        }
    }

    fn note(&self) -> &'static str {
        match self.state {
            "enabled" => "Waiting for the local worker service.",
            "running" => "Offers slots on battery. Disable to drain.",
            "preparing" => "Preparing trusted tools and cache.",
            "draining" => "Waiting for local jobs to finish.",
            _ if self.jobs.iter().any(Option::is_some) => {
                "Interrupted. Run td-forge worker status."
            }
            _ if self.slots == 0 => "Run td-forge worker setup in a terminal.",
            _ => "Enables work on battery and after reboot.",
        }
    }
}

fn worker(op: &str) -> Command {
    let mut command = Command::new("/bin/td-forge");
    command
        .args(["worker", op])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::null());
    command
}

fn update(action: Option<&str>) -> Option<(Summary, bool)> {
    let ok = action.is_none_or(|op| worker(op).status().is_ok_and(|s| s.success()));
    let mut child = worker("summary").stdout(Stdio::piped()).spawn().ok()?;
    let mut buf = [0; 2048];
    let mut rest = &mut buf[..];
    let read = io::copy(&mut child.stdout.take()?.take(2048), &mut rest);
    child.wait().ok()?.success().then_some(())?;
    let n = usize::try_from(read.ok()?)
        .ok()
        .filter(|n| *n < buf.len())?;
    let text = std::str::from_utf8(buf.get(..n)?).ok()?;
    Some((Summary::parse(text)?, ok))
}

struct Window {
    surface: Surface,
    summary: Option<Summary>,
    pressed: Option<&'static str>,
    pending: Option<JoinHandle<Option<(Summary, bool)>>>,
    next: u64,
    failed: bool,
    offset: usize,
    changing: bool,
    queued: Option<&'static str>,
    dirty: bool,
}

impl Window {
    fn rows(&self) -> usize {
        (self.surface.height / (ROW * self.surface.scale.value())).saturating_sub(9)
    }
    fn scroll(&mut self, by: isize) {
        let count = self.summary.map_or(0, |s| s.jobs.iter().flatten().count());
        self.offset = self
            .offset
            .saturating_add_signed(by)
            .min(count.saturating_sub(self.rows().max(1)));
    }
    fn button(&self) -> Option<Button> {
        let s = self.surface.scale.value();
        Button::new(
            self.surface,
            Rect {
                x: (2 * CELL_WIDTH * s) as i64,
                y: (5 * ROW * s) as i64,
                width: (20 * CELL_WIDTH * s) as u32,
                height: (ROW * s) as u32,
            },
        )
    }

    fn action(&self) -> Option<&'static str> {
        self.summary?
            .action()
            .filter(|_| !self.changing && self.queued.is_none())
    }

    fn refresh(&mut self, result: Option<(Summary, bool)>) {
        let next = result.map(|(s, _)| s);
        if self.changing {
            self.failed = result.is_some_and(|(_, ok)| !ok);
        } else if self.summary != next {
            self.failed = false;
        }
        self.changing = false;
        self.summary = next;
        if self.pressed != self.action() {
            self.pressed = None;
        }
        self.scroll(0);
    }
    fn start(&mut self, action: Option<&'static str>) {
        if self.pending.is_some() {
            return;
        }
        self.pending = thread::Builder::new().spawn(move || update(action)).ok();
        if self.pending.is_none() {
            self.summary = None;
            self.dirty = true;
        } else if action.is_some() {
            self.changing = true;
            self.dirty = true;
            self.failed = false;
        }
    }
}

impl Composition for Window {
    fn surface(&self) -> Surface {
        self.surface
    }
    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let scale = self.surface.scale;
        let s = scale.value();
        fill(self.surface.bounds(), PAPER, damage, sink);
        fill(
            Rect {
                height: (ROW * s) as u32,
                ..self.surface.bounds()
            },
            CHROME,
            damage,
            sink,
        );
        let mut line = |row: usize, text: &str, ink| {
            text_run(
                scale,
                text.chars(),
                ((2 * CELL_WIDTH * s) as i64, ((row * ROW + 4) * s) as i64),
                self.surface.bounds(),
                GlyphStyle::medium(ink, if row == 0 { CHROME } else { PAPER }),
                damage,
                sink,
            );
        };
        line(0, "BUILD WORKER    /    THIS MACHINE", INK);
        if let Some(summary) = &self.summary {
            let mut buf = [0; 96];
            let count = summary.jobs.iter().flatten().count();
            if let Ok(text) = td_alloc::format_into(
                &mut buf,
                format_args!(
                    "{}     {} slots     {} assignments",
                    summary.state, summary.slots, count
                ),
            ) {
                line(2, text, INK);
            }
            line(3, summary.note(), LINE_NUMBER);
            if self.failed {
                line(6, "Change refused. Run td-forge worker status.", INK);
            }
            if count > 0 && self.rows() == 0 {
                line(7, "Enlarge the window to see assignments.", LINE_NUMBER);
            } else if count > 0 {
                let end = (self.offset + self.rows()).min(count);
                if let Ok(label) = td_alloc::format_into(
                    &mut buf,
                    format_args!("SLOT     JOB ID     ({end} of {count})"),
                ) {
                    line(7, label, LINE_NUMBER);
                }
                for (i, (index, id)) in summary
                    .jobs
                    .iter()
                    .enumerate()
                    .filter_map(|(index, id)| {
                        Some((index, std::str::from_utf8(id.as_ref()?).ok()?))
                    })
                    .skip(self.offset)
                    .take(self.rows())
                    .enumerate()
                {
                    if let Ok(text) =
                        td_alloc::format_into(&mut buf, format_args!("{:>4}     {id}", index + 1))
                    {
                        line(8 + i, text, INK);
                    }
                }
            }
            if let Some(button) = self.button() {
                let caption = match (self.changing || self.queued.is_some(), summary.action()) {
                    (true, _) => "Updating...",
                    (_, Some("disable")) => "Disable worker",
                    _ => "Enable worker",
                };
                button.emit(
                    caption,
                    self.pressed.is_some(),
                    self.action().is_some(),
                    damage,
                    sink,
                );
            }
        } else {
            line(
                2,
                if self.pending.is_some() {
                    "Reading worker status..."
                } else {
                    "Worker status unavailable. Retrying..."
                },
                INK,
            );
        }
        Status::new(self.surface).emit(
            "Return  Apply     Up/Down  Jobs     Esc  Close".chars(),
            damage,
            sink,
        );
    }
}

impl Handler for Window {
    fn app_id(&self) -> &str {
        "td-build-worker"
    }
    fn title(&self) -> &str {
        "Build worker"
    }
    fn input(&mut self, input: Input<'_>, _: &mut dyn Clipboard) -> Flow {
        let activate = match input {
            Input::Wheel { rows, .. } => {
                self.scroll(rows);
                false
            }
            Input::Key { chord: "Down", .. } => {
                self.scroll(1);
                false
            }
            Input::Key { chord: "Up", .. } => {
                self.scroll(-1);
                false
            }
            Input::Close
            | Input::Key {
                chord: "Escape", ..
            } => return Flow::Quit,
            Input::Resize(surface) => {
                self.surface = surface;
                self.scroll(0);
                self.pressed = None;
                false
            }
            Input::Focus(_) | Input::CancelPointer => {
                self.pressed = None;
                false
            }
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                ..
            } => {
                self.pressed = self
                    .action()
                    .filter(|_| self.button().is_some_and(|b| b.hit(x, y)));
                false
            }
            Input::Pointer {
                phase: PointerPhase::Release,
                x,
                y,
                ..
            } => self.pressed.take() == self.action() && self.button().is_some_and(|b| b.hit(x, y)),
            Input::Key {
                chord: "Return" | " ",
                repeat: false,
            } => true,
            _ => return Flow::Continue,
        };
        if let Some(op) = self.action().filter(|_| activate) {
            self.pressed = None;
            if self.pending.is_some() {
                self.queued = Some(op);
            } else {
                self.start(Some(op));
            }
        }
        self.dirty = true;
        Flow::Continue
    }
    fn poll(&mut self, now: u64) -> Flow {
        if self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = self
                .pending
                .take()
                .and_then(|t| JoinHandle::join(t).ok().flatten());
            self.refresh(result);
            if let Some(op) = self.queued.take().filter(|&op| self.action() == Some(op)) {
                self.start(Some(op));
            }
            self.next = now.saturating_add(2000);
            self.dirty = true;
        }
        if now >= self.next && self.pending.is_none() {
            self.next = now.saturating_add(2000);
            self.start(None);
        }
        Flow::Continue
    }
    fn wait_ms(&self, now: u64) -> u64 {
        if self.pending.is_some() {
            40
        } else {
            self.next.saturating_sub(now)
        }
    }
    fn needs_redraw(&self) -> bool {
        self.dirty
    }
    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.surface = surface;
        raster.paint(self, surface.bounds()).map_err(|e| {
            let admission = td_alloc::Alloc::UNLIMITED;
            td_alloc::format_in(&admission, format_args!("{e}")).unwrap_or_default()
        })?;
        self.dirty = false;
        Ok(())
    }
}

pub fn run() -> io::Result<()> {
    let stream = crate::chooser::display_stream(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
    )?;
    let scale = Scale::new(1).map_err(|_| io::Error::other("invalid window geometry"))?;
    let surface = Surface::new(
        td_ui::window::DEFAULT_WIDTH,
        td_ui::window::DEFAULT_HEIGHT,
        scale,
    )
    .map_err(|_| io::Error::other("invalid window geometry"))?;
    let mut window = Window::new(surface);
    let face = td_ui::pinned_face::load_or_note(
        "td-review",
        std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
    );
    td_ui::window::run(&mut window, stream, std::env::temp_dir(), face).map_err(io::Error::other)
}

impl Window {
    fn new(surface: Surface) -> Self {
        Self {
            surface,
            summary: None,
            pressed: None,
            pending: None,
            next: 0,
            failed: false,
            offset: 0,
            changing: false,
            queued: None,
            dirty: true,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    #[test]
    fn refresh_and_scroll() {
        let mut w = Window::new(Surface::new(800, 600, Scale::new(2).unwrap()).unwrap());
        let disabled = Summary::parse("disabled 16").unwrap();
        let mut full = Summary::parse(&format!("running 16\nslot 1 {}", "a".repeat(64))).unwrap();
        assert_eq!(full.jobs[0], Some(*b"aaaaaaaaaaaa"));
        full.jobs.fill(Some(*b"aaaaaaaaaaaa"));
        w.changing = true;
        w.refresh(None);
        assert!(!w.failed);
        w.changing = true;
        w.refresh(Some((disabled, false)));
        assert!(w.failed);
        w.pressed = w.action();
        w.refresh(Some((full, true)));
        assert!(!w.failed && w.pressed.is_none());
        w.scroll(16);
        assert_eq!(w.offset + w.rows(), 16);
        w.refresh(Some((disabled, true)));
        assert_eq!(w.offset, 0);
    }
    #[test]
    fn draw_worker_at_multiple_scales() {
        let font = td_ui::font::pinned().unwrap();
        for (width, height, scale, visible) in [
            (800, 600, 1, true),
            (1600, 1200, 2, true),
            (40, 30, 1, false),
        ] {
            let surface = Surface::new(width, height, Scale::new(scale).unwrap()).unwrap();
            let mut window = Window::new(surface);
            let mut pixels = vec![0; surface.width * surface.height * 4];
            let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4).unwrap();
            for state in ["preparing 0", "running 2\nslot 1 unknown", "disabled 2"] {
                window.summary = Some(Summary::parse(state).unwrap());
                window.paint(&mut raster, surface).unwrap();
                assert_eq!(window.button().is_some(), visible);
            }
        }
    }
    #[test]
    fn actions_follow_the_profile_and_interrupted_work() {
        for (text, op) in [
            ("disabled 0", None),
            ("disabled 2", Some("enable")),
            ("enabled 2", Some("disable")),
            ("running 2\nslot 2 unknown", Some("disable")),
            ("draining 2", None),
            ("preparing 2", None),
            ("disabled 2\nslot 1 unknown", None),
        ] {
            assert_eq!(Summary::parse(text).and_then(|s| s.action()), op);
        }
        for bad in [
            "enabled 17",
            "running 2\nslot 0 unknown",
            "disabled 1\nslot 1 unknown\nslot 1 unknown",
            "running 1\nslot 1 invalid",
        ] {
            assert!(Summary::parse(bad).is_none());
        }
    }
}
