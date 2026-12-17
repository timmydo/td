//! Local acknowledgment only. The operator reconciles the forge log.
use super::{Event, Layout};
use crate::worker::{Job, Summary};
use td_ui::chrome::Button;
use td_ui::raster::{text_run, Draw, GlyphStyle, Rect, ACCENT, INK, PAPER, WARNING};
use td_ui::window::{Input, PointerPhase};

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Back,
    Next,
    Checked,
    Acknowledge,
}

pub(super) struct Review {
    snapshot: Summary,
    index: usize,
    confirming: bool,
    shown: bool,
    pressed: Option<Control>,
}

impl Review {
    pub(super) fn new(snapshot: Summary, index: usize) -> Option<Self> {
        if !snapshot.interrupted() || index >= snapshot.count() {
            return None;
        }
        Some(Self {
            snapshot,
            index,
            confirming: false,
            shown: false,
            pressed: None,
        })
    }

    pub(super) fn reset(&mut self) {
        self.confirming = false;
        self.shown = false;
        self.pressed = None;
    }

    pub(super) fn back(&mut self) -> bool {
        let was_confirming = self.confirming;
        self.reset();
        was_confirming
    }

    pub(super) fn submitted(&mut self, layout: Layout) {
        self.shown = layout.toggle().is_some();
    }

    fn button(&self, layout: Layout, control: Control) -> Option<Button> {
        layout.toggle()?;
        // Keep confirmation off both the check and the dashboard targets.
        let (x, w) = match control {
            Control::Back => (0, 8),
            Control::Next if !self.confirming && self.snapshot.count() > 1 => (9, 11),
            Control::Checked if !self.confirming => (24, 18),
            Control::Acknowledge if self.confirming => (9, 15),
            _ => return None,
        };
        Button::new(layout.0, layout.rect(x, 10, w))
    }

    fn target(&self, layout: Layout, x: i64, y: i64) -> Option<Control> {
        [
            Control::Back,
            Control::Next,
            Control::Checked,
            Control::Acknowledge,
        ]
        .into_iter()
        .find(|&id| self.button(layout, id).is_some_and(|b| b.hit(x, y)))
    }

    pub(super) fn input(&mut self, input: Input<'_>, layout: Layout) -> Event {
        if !self.shown {
            return Event::None;
        }
        let action = match input {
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
                .filter(|&id| self.target(layout, x, y) == Some(id)),
            Input::Key {
                chord: "Return",
                repeat: false,
            } if !self.confirming => Some(Control::Checked),
            Input::Key {
                chord: "C-Return",
                repeat: false,
            } if self.confirming => Some(Control::Acknowledge),
            Input::Key {
                chord: "Down",
                repeat: false,
            } if !self.confirming && self.snapshot.count() > 1 => Some(Control::Next),
            Input::Key {
                chord: "Up",
                repeat: false,
            } if !self.confirming && self.snapshot.count() > 1 => {
                self.reset();
                self.index = self
                    .index
                    .checked_sub(1)
                    .unwrap_or(self.snapshot.count() - 1);
                None
            }
            _ => None,
        };
        if let Some(action) = action {
            self.shown = false;
            self.pressed = None;
            match action {
                Control::Back => {
                    if !self.back() {
                        return Event::Cancel;
                    }
                }
                Control::Next => {
                    self.index += 1;
                    if self.index == self.snapshot.count() {
                        self.index = 0;
                    }
                }
                Control::Checked => self.confirming = true,
                Control::Acknowledge => {
                    return self
                        .snapshot
                        .acknowledge(self.index)
                        .map_or(Event::Cancel, Event::Run)
                }
            }
        }
        Event::None
    }

    pub(super) fn status(&self) -> &'static str {
        if self.confirming {
            "Ctrl+Return  Acknowledge    Esc  Back"
        } else {
            "Up/Down  Job    Return  Checked    Esc  Back"
        }
    }

    pub(super) fn emit(
        &self,
        layout: Layout,
        focused: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some((slot, job)) = self.snapshot.assignments().nth(self.index) else {
            return;
        };
        let mut line = |row, text: &str, style| {
            let clip = layout.rect(0, row, layout.width());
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
        line(1, "Interrupted assignment", body.bold());
        let mut buf = [0; 64];
        if let Ok(title) = td_alloc::format_into(
            &mut buf,
            format_args!(
                "Slot {slot}    Job {} of {}",
                self.index + 1,
                self.snapshot.count()
            ),
        ) {
            line(2, title, accent);
        }
        if matches!(job, Job::Unknown) {
            line(3, "Unknown job ID", warning.bold());
            line(4, "Check all assignments to this machine.", body);
        } else if let Some(id) = job.text() {
            if let Some((a, b)) = id.split_at_checked(32) {
                line(3, a, body);
                line(4, b, body);
            }
        }
        if self.confirming {
            line(5, "You checked the forge job log.", body);
            line(6, "You resolved any open attempts.", body);
            line(7, "Clear only this local marker?", warning.bold());
            line(8, "No forge verdict or report changes.", body);
            line(9, "The builder stays disabled.", accent);
        } else {
            line(5, "Review > Builders > Recent assignments", accent);
            line(6, "Verify job history and reports.", body);
            line(7, "Use job-log for older attempts.", body);
            line(8, "Resolve open attempts on the forge.", body);
            line(9, "If unsure, keep this marker.", warning);
        }
        for (id, label) in [
            (Control::Back, "Back"),
            (Control::Next, "Next job"),
            (Control::Checked, "I checked"),
            (Control::Acknowledge, "Acknowledge"),
        ] {
            if let Some(button) = self.button(layout, id) {
                button.emit(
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
