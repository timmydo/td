//! Modal capture browser. Report rows never become live action targets.
use crate::profile::{self, Image, Report, Row, Target};
use std::fmt::Write;
use std::sync::Arc;
use std::thread::JoinHandle;
use td_taskmgr::{budget::Budget, format::Text};
use td_ui::{
    chrome,
    raster::{
        self, fill, Draw, GlyphStyle, Rect, Surface, ACCENT, CHROME, INK, PAPER, SELECTED, WARNING,
    },
};

const BUTTONS: &[&str] = &["Back (Esc)", "Processes", "Functions", "Reload (F5)"];
type Result = std::result::Result<Report, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Button(usize),
    Row(usize),
}
pub struct Panel {
    budget: Arc<Budget>,
    pending: Option<JoinHandle<Result>>,
    target: Option<Target>,
    result: Option<Result>,
    functions: bool,
    filter: Option<Image>,
    selected: usize,
    armed: Option<Hit>,
    discard: bool,
}
fn buttons(surface: Surface) -> chrome::Buttons<'static> {
    chrome::Buttons::new(surface, 0, BUTTONS)
}
fn body(surface: Surface) -> Rect {
    let top = buttons(surface).rect();
    Rect {
        y: i64::from(top.height),
        height: (surface.height as u32).saturating_sub(top.height),
        ..surface.bounds()
    }
}
fn list(surface: Surface) -> Option<chrome::List> {
    let area = body(surface);
    let row = 24 * surface.scale.value() as u32;
    chrome::List::new(
        surface,
        Rect {
            y: area.y + i64::from(3 * row),
            height: area.height.saturating_sub(5 * row),
            ..area
        },
    )
}
impl Panel {
    pub fn new(budget: Arc<Budget>) -> Self {
        Self {
            budget,
            pending: None,
            target: None,
            result: None,
            functions: false,
            filter: None,
            selected: 0,
            armed: None,
            discard: false,
        }
    }
    pub fn visible(&self) -> bool {
        self.target.is_some()
    }
    pub fn open(&mut self, target: Target) {
        self.target = Some(target);
        self.result = None;
        self.select_tab(false, None);
        if self.pending.is_none() {
            self.start(target)
        } else {
            self.discard = true;
        }
    }
    fn start(&mut self, target: Target) {
        self.discard = false;
        let budget = Arc::clone(&self.budget);
        match std::thread::Builder::new().spawn(move || profile::load(target, &budget)) {
            Ok(handle) => self.pending = Some(handle),
            Err(_) => self.result = Some(Err("Cannot start the capture reader.")),
        }
    }
    pub fn poll(&mut self) -> bool {
        if !self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            return false;
        }
        let Some(task) = self.pending.take() else {
            return false;
        };
        let result = JoinHandle::join(task).unwrap_or(Err("The capture reader stopped."));
        if let Some(target) = self.target {
            if self.discard {
                self.start(target)
            } else {
                self.result = Some(result)
            }
        }
        self.cancel();
        true
    }
    pub fn cancel(&mut self) {
        self.armed = None
    }
    fn select_tab(&mut self, functions: bool, filter: Option<Image>) {
        self.functions = functions;
        self.filter = filter;
        self.selected = 0;
        self.cancel()
    }
    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|report| {
                if self.functions {
                    &report.functions
                } else {
                    &report.processes
                }
            })
            .into_iter()
            .flatten()
            .filter(|r| self.filter.is_none_or(|i| i == r.image))
    }
    fn activate(&mut self, hit: Hit) {
        match hit {
            Hit::Button(0) if self.filter.is_some() => self.select_tab(false, None),
            Hit::Button(0) => {
                self.target = None;
                self.result = None;
                self.discard = true;
            }
            Hit::Button(1) => self.select_tab(false, None),
            Hit::Button(2) => self.select_tab(true, None),
            Hit::Button(3) if self.pending.is_none() => {
                if let Some(target) = self.target {
                    self.open(target)
                }
            }
            Hit::Row(index) => {
                let image = self.rows().nth(index).map(|r| r.image);
                if let Some(image) = image {
                    if !self.functions && image.known() {
                        self.select_tab(true, Some(image))
                    } else {
                        self.selected = index
                    }
                }
            }
            _ => {}
        }
    }
    fn first(&self, list: chrome::List) -> usize {
        list.reveal(self.rows().count(), self.selected, 0)
    }
    pub fn scroll(&mut self, delta: i64) {
        self.cancel();
        self.selected = self
            .selected
            .saturating_add_signed(delta.clamp(-32, 32) as isize)
            .min(self.rows().count().saturating_sub(1))
    }
    pub fn key(&mut self, surface: Surface, key: &str, repeat: bool) -> bool {
        self.cancel();
        let page = list(surface).map_or(1, |l| l.rows() as i64);
        let delta = match key {
            "Up" => -1,
            "Down" => 1,
            "PageUp" => -page,
            "PageDown" => page,
            "Home" => -32,
            "End" => 32,
            _ => {
                if !repeat {
                    match key {
                        "Escape" | "C-p" => self.activate(Hit::Button(0)),
                        "Return" | "Space" => self.activate(Hit::Row(self.selected)),
                        "Left" | "Right" | "Tab" | "S-Tab" => {
                            self.select_tab(!self.functions, None)
                        }
                        "F5" => self.activate(Hit::Button(3)),
                        _ => {}
                    }
                }
                return false;
            }
        };
        self.scroll(delta);
        true
    }
    pub fn pointer(&mut self, surface: Surface, point: (i64, i64), pressed: bool) {
        let (x, y) = point;
        let hit = buttons(surface).hit(x, y).map(Hit::Button).or_else(|| {
            let list = list(surface)?;
            let at = list.hit(x, y)? + self.first(list);
            (at < self.rows().count()).then_some(Hit::Row(at))
        });
        if pressed {
            self.armed = hit
        } else if let Some(hit) = self.armed.take().filter(|h| Some(*h) == hit) {
            self.activate(hit)
        }
    }
    pub fn emit(&self, surface: Surface, sink: &mut dyn FnMut(Draw)) {
        let bounds = surface.bounds();
        fill(bounds, PAPER, bounds, sink);
        buttons(surface).emit(
            [
                (false, true),
                (!self.functions, true),
                (self.functions, true),
                (false, self.pending.is_none()),
            ],
            bounds,
            sink,
        );
        let area = body(surface);
        let s = surface.scale.value() as u32;
        let row = 24 * s;
        let line = |index: u32| Rect {
            y: area.y + i64::from(index * row),
            height: row,
            ..area
        };
        let text = |rect: Rect, caption: &str, ink: u32, bg: u32, sink: &mut dyn FnMut(Draw)| {
            fill(rect, bg, bounds, sink);
            raster::text_run(
                surface.scale,
                caption.chars(),
                (rect.x + i64::from(8 * s), rect.y + i64::from(4 * s)),
                rect,
                GlyphStyle::medium(ink, bg),
                bounds,
                sink,
            );
        };
        let scope = match self.target {
            Some(Target {
                directory: Some(_), ..
            }) => "Saved capture",
            Some(Target { at: Some(_), .. }) => "Inspected second (approx.)",
            _ => "Latest available this boot",
        };
        let mut heading = Text::<256>::new("CPU PROFILER    ");
        let _ = heading.write_str(scope);
        if let Some(Ok(report)) = &self.result {
            let h = report.header;
            let _ = write!(
                heading,
                "    {} samples over {} ms    Unix start {}",
                h.samples,
                (h.end - h.start) / 1_000_000,
                h.wall
            );
        }
        text(line(0), heading.as_str(), PAPER, SELECTED, sink);
        let report = match &self.result {
            Some(Ok(r)) => r,
            Some(Err(reason)) => {
                text(line(2), reason, WARNING, PAPER, sink);
                text(
                    line(4),
                    "To open an authorized copy, run td-taskmgr --profile /path/to/capture.",
                    INK,
                    PAPER,
                    sink,
                );
                text(
                    line(5),
                    "The directory needs manifest.json and overview.jsonl.",
                    INK,
                    PAPER,
                    sink,
                );
                return;
            }
            None => {
                text(line(2), "Reading local capture...", INK, PAPER, sink);
                return;
            }
        };
        let Some(list) = list(surface) else {
            text(
                line(1),
                "Enlarge the window to see samples.",
                INK,
                PAPER,
                sink,
            );
            return;
        };
        let h = report.header;
        let mut quality = Text::<256>::default();
        let _ = write!(
            quality,
            "Lost {}   Corrupt {}   Truncated stacks {}   Unresolved {}   Omitted errors {}",
            h.lost, h.corrupt, h.truncated, h.unresolved, h.omitted
        );
        text(
            line(1),
            quality.as_str(),
            if h.lost > 0 || h.corrupt > 0 {
                WARNING
            } else {
                INK
            },
            PAPER,
            sink,
        );
        let mut caption = Text::<192>::new(" Share    Samples      PID   Exec     ");
        let _ = caption.write_str(if self.functions {
            "Top functions"
        } else {
            "Top processes"
        });
        if let Some(image) = self.filter {
            let _ = write!(
                caption,
                " for PID {} / exec {}",
                image.pid, image.generation
            );
        }
        let _ = caption.write_str("   (whole capture, top 32)");
        text(line(2), caption.as_str(), INK, CHROME, sink);
        let first = self.first(list);
        let total = self.rows().count();
        for (offset, item) in self.rows().skip(first).take(list.rows()).enumerate() {
            let Some(rect) = list.row(offset) else { break };
            let mut value = Text::<512>::default();
            let share = u128::from(item.samples) * 10000 / u128::from(h.samples.max(1));
            if h.samples == 0 {
                let _ = value.write_str("     -- ");
            } else {
                let _ = write!(value, "{:3}.{:02}% ", share / 100, share % 100);
            }
            let _ = write!(
                value,
                "{:>8} {:>8} {:>6}     {}",
                item.samples,
                item.image.pid,
                item.image.generation,
                item.label.as_str()
            );
            let selected = first + offset == self.selected;
            text(
                rect,
                value.as_str(),
                if selected { PAPER } else { INK },
                if selected { SELECTED } else { PAPER },
                sink,
            );
            let width = (u128::from(rect.width) * share / 10000) as u32;
            fill(
                Rect {
                    y: rect.y + i64::from(rect.height - 2 * s),
                    height: 2 * s,
                    width,
                    ..rect
                },
                if selected { PAPER } else { ACCENT },
                bounds,
                sink,
            )
        }
        if total == 0 {
            text(
                line(3),
                "No matching rows among the top 32. This does not imply zero CPU use.",
                WARNING,
                PAPER,
                sink,
            );
        }
        fill(list.scrollbar(total, first).thumb, SELECTED, bounds, sink);
        let mut detail = Text::<512>::default();
        if let Some(item) = self.rows().nth(self.selected) {
            if self.functions {
                let _ = write!(detail, "{}   {}", item.object.as_str(), item.label.as_str());
            } else if item.image.known() {
                let _ = write!(
                    detail,
                    "{}    Enter or click to isolate this image's top functions",
                    item.label.as_str()
                );
            } else {
                let _ = detail.write_str("Unknown start identity. Function filtering unavailable.");
            }
        }
        text(
            Rect {
                y: surface.height as i64 - i64::from(2 * row),
                ..line(0)
            },
            detail.as_str(),
            ACCENT,
            CHROME,
            sink,
        );
        chrome::Status::new(surface).emit(
            "Tab  Switch view     Up/Down  Select     F5  Reload     Esc  Back     C-q  Quit"
                .chars(),
            bounds,
            sink,
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn browser_navigation_is_local_to_the_capture() {
        let surface = Surface::new(800, 600, Default::default()).unwrap();
        let budget = Budget::new(crate::LIMIT).unwrap();
        let mut panel = Panel::new(Arc::clone(&budget));
        panel.target = Some(Target {
            directory: None,
            at: Some(101),
        });
        panel.result = Some(Ok(profile::tests::fixture(&budget)));
        let row = list(surface).unwrap().row(0).unwrap();
        let point = (row.x + 3, row.y + 5);
        panel.pointer(surface, point, true);
        panel.cancel();
        panel.pointer(surface, point, false);
        assert!(panel.filter.is_none());
        panel.pointer(surface, point, true);
        panel.pointer(surface, point, false);
        assert!(panel.functions);
        assert_eq!(panel.rows().count(), 1);
        let mut text = String::new();
        panel.emit(surface, &mut |d| {
            if let raster::Primitive::Glyph { scalar, .. } = d.primitive {
                text.push(scalar)
            }
        });
        assert!(text.contains("render"));
        assert!(text.contains("60.00%"));
        assert!(text.contains("Lost 1"));
        assert!(!text.contains("fork"));
        panel.key(surface, "Escape", false);
        assert!(!panel.functions);
        panel.key(surface, "Tab", false);
        assert_eq!(panel.rows().count(), 3);
        panel.key(surface, "End", false);
        assert_eq!(panel.selected, 2);
        panel.key(surface, "Escape", false);
        assert!(!panel.visible());
        assert!(panel.result.is_none());
    }
}
