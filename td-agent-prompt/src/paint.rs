//! Emit drawing operations without reading pixels or retaining a framebuffer.
use super::{columns, Card, CELL_WIDTH};
use core::fmt::{self, Write};

pub(crate) const CARD: [u8; 4] = [0x18, 0x20, 0x28, 0];
pub const WAVE_LENGTH: usize = 80;
type Rect = (usize, usize, usize, usize);
type Color = [u8; 4];

pub enum Draw<'a> {
    Fill(Rect, Color),
    Border(Rect, Color),
    Text((usize, usize), &'a str, (Color, Color), Rect),
}

pub struct Microphone<'a> {
    pub words: &'a [u8; crate::QUESTION],
    pub wave: &'a [u16; WAVE_LENGTH],
    pub received: bool,
    pub failed: bool,
    pub submitting: bool,
    pub held: bool,
    pub as_text: bool,
    pub remote: bool,
    pub transcribing: bool,
}

#[derive(Clone, Copy, Default)]
pub struct Progress {
    pub monitoring: bool,
    pub summarizing: bool,
    pub waiting: bool,
    pub observed: bool,
    pub collecting: bool,
    pub steps: usize,
    pub limit: usize,
}

pub struct View<'a> {
    pub task: Option<Progress>,
    pub viewer: Result<bool, ()>,
    pub recording: Option<Microphone<'a>>,
    pub local_mic: bool,
    pub hands_free: bool,
    pub speech_failed: bool,
    pub page: bool,
    pub changed: Option<bool>,
    pub target: Option<Rect>,
    pub opening: bool,
    pub choices: bool,
    pub approval: Option<&'a crate::Approval>,
}

pub(crate) struct Heading {
    bytes: [u8; 64],
    len: usize,
}
impl Heading {
    pub(crate) fn new() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }

    pub(crate) fn text(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|s| core::str::from_utf8(s).ok())
            .unwrap_or_default()
    }
}
impl Write for Heading {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.saturating_add(s.len());
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl<T> Card<T> {
    pub fn idle_heading(&self, remote: bool, page: bool) -> &'static str {
        if remote {
            "TD-AGENT   Remote desktop"
        } else if self.question == [0; crate::QUESTION] && !self.answer().is_empty() && !page {
            if self.success {
                "TD-AGENT   Answer"
            } else {
                "TD-AGENT   Status"
            }
        } else {
            "TD-AGENT"
        }
    }

    pub fn paint(
        &self,
        (width, height): (usize, usize),
        view: View<'_>,
        mut draw: impl FnMut(Draw<'_>),
    ) {
        if self.paused {
            let label = if view.task.is_some_and(|t| t.monitoring) {
                "TD-AGENT   Watching terminal   Resume to stop"
            } else if view.task.as_ref().is_some_and(|t| t.summarizing) {
                "TD-AGENT   Summarizing terminal"
            } else if self.handed_off {
                "TD-AGENT   Draft copied   Check terminal before pasting"
            } else if self.success {
                "TD-AGENT   Answer ready"
            } else if !self.answer().is_empty() {
                "TD-AGENT   Status available"
            } else {
                "TD-AGENT   Paused"
            };
            let w = (label.chars().count().saturating_mul(CELL_WIDTH) + 24).min(width);
            let x = width.saturating_sub(w + 10);
            let y = height.saturating_sub(40);
            let card = (x, y, w, 30);
            draw(Draw::Fill(card, CARD));
            draw(Draw::Border(card, [0x70, 0xc0, 0xf0, 0]));
            draw(Draw::Text(
                (x + 12, y + 7),
                label,
                ([0xb0, 0xd8, 0xf0, 0], CARD),
                card,
            ));
            return;
        }
        if let Some(approval) = view.approval {
            return approval.paint((width, height), &mut draw);
        }
        let w = width.saturating_sub(16).min(800);
        let columns = columns(width);
        let question = self.shown_question();
        let answer = self.answer();
        let words = view.recording.as_ref().map_or(&[][..], |r| {
            r.words.split(|b| *b == 0).next().unwrap_or_default()
        });
        // Keep the latest dictated words, the answer and the controls visible.
        let room = height.saturating_sub(81) / 19;
        let tail =
            |text: &'_ [u8], lines: usize| text.len().saturating_sub(lines.saturating_mul(columns));
        let lines = room.saturating_sub(answer.len().div_ceil(columns)).max(1);
        let question = question.get(tail(question, lines)..).unwrap_or_default();
        let words = words
            .get(tail(words, lines.saturating_sub(4).max(1))..)
            .unwrap_or_default();
        let rows = self.draft.as_ref().map_or_else(
            || {
                if view.recording.is_some() {
                    4 + words.len().div_ceil(columns) + answer.len().div_ceil(columns)
                } else {
                    question.len().div_ceil(columns).max(1) + answer.len().div_ceil(columns)
                }
            },
            |draft| draft.rows(columns),
        );
        let h = (65 + rows * 19).min(height.saturating_sub(16));
        let x = width.saturating_sub(w) / 2;
        let changed = view.changed;
        let target = view.target;
        let mut y = height.saturating_sub(h + 12);
        if let Some(target) = target {
            let (left, top, tw, th) = target;
            for i in 0..3 {
                draw(Draw::Border(
                    (
                        left.saturating_add(i),
                        top.saturating_add(i),
                        tw.saturating_sub(2 * i),
                        th.saturating_sub(2 * i),
                    ),
                    [0x50, 0xe0, 0xff, 0],
                ));
            }
            if top.saturating_add(th / 2) > height / 2 {
                y = 8;
            }
        }
        let card = (x, y, w, h);
        draw(Draw::Fill(card, CARD));
        let accent = [0xb0, 0xd8, 0xf0, 0];
        draw(Draw::Border(card, accent));
        let mut line = |row, label: &str, ink| {
            draw(Draw::Text(
                (
                    if row == 0 {
                        x + w.saturating_sub(label.chars().count().saturating_mul(CELL_WIDTH)) / 2
                    } else {
                        x + 12
                    },
                    y + 10 + row * 19,
                ),
                label,
                (ink, CARD),
                card,
            ))
        };
        if view.viewer.is_err() {
            line(0, "TD-AGENT   Viewer unavailable", accent);
            line(1, "Update both desktops to use Super+A.", accent);
            line(2, "Press Esc, then F7 to type a remote prompt.", accent);
            return;
        }
        if let Some(recording) = &view.recording {
            line(
                0,
                if view.hands_free && recording.remote {
                    "Remote desktop   Hands-free   Ctrl+H off"
                } else if view.hands_free {
                    "TD-AGENT   Hands-free   Ctrl+H off"
                } else if recording.remote {
                    "TD-AGENT   Remote desktop"
                } else {
                    "TD-AGENT"
                },
                accent,
            );
            line(
                1,
                if recording.transcribing {
                    "MIC OFF   Transcribing full recording..."
                } else if recording.submitting && recording.held {
                    "MIC OFF   Preparing request..."
                } else if recording.submitting {
                    "Stopping microphone..."
                } else if recording.held {
                    "MIC OFF   60s limit reached   Enter to send"
                } else if !recording.received {
                    "MIC ON   Waiting for sound..."
                } else if recording.wave.iter().any(|p| *p >= 32000) {
                    "MIC ON   Clipping   Lower input volume"
                } else if recording.wave.iter().all(|p| *p < 64) {
                    "MIC ON   Very quiet   Check microphone"
                } else {
                    "MIC ON   Listening   Up to 60s"
                },
                accent,
            );
            if !recording.submitting {
                line(
                    3,
                    if recording.as_text {
                        "Speech to text   Enter sends text   Ctrl+M switch"
                    } else {
                        "Direct audio   Enter sends audio   Ctrl+M switch"
                    },
                    [255, 255, 255, 0],
                );
            }
            line(
                4,
                if recording.submitting {
                    "Esc discard"
                } else if recording.failed {
                    "Captions unavailable   Type for text   Esc discard"
                } else if view.hands_free && view.speech_failed {
                    "Voice playback unavailable   Ctrl+H off"
                } else if view.hands_free {
                    "Pause to send   Speak to interrupt   Esc end"
                } else {
                    "Provider captions   /history   Ctrl+H hands-free"
                },
                accent,
            );
            for (row, chunk) in words.chunks(columns).enumerate() {
                line(
                    row + 5,
                    core::str::from_utf8(chunk).unwrap_or_default(),
                    accent,
                );
            }
            for (row, chunk) in answer.chunks(columns).enumerate() {
                line(
                    row + 5 + words.len().div_ceil(columns),
                    core::str::from_utf8(chunk).unwrap_or_default(),
                    [255, 255, 255, 0],
                );
            }
            let span = w.saturating_sub(24);
            let middle = y + 10 + 2 * 19 + 8;
            if middle + 8 < y + h && span >= WAVE_LENGTH {
                for (i, &level) in recording.wave.iter().enumerate() {
                    let half =
                        level.saturating_div(64).checked_ilog2().unwrap_or(0).min(7) as usize;
                    let color = if level >= 32000 {
                        [100, 140, 255, 0]
                    } else if level < 64 {
                        [120, 104, 90, 0]
                    } else {
                        [194, 214, 96, 0]
                    };
                    draw(Draw::Fill(
                        (
                            x + 12 + i * span / WAVE_LENGTH,
                            middle - half,
                            (span / WAVE_LENGTH).saturating_sub(2).max(1),
                            half * 2 + 1,
                        ),
                        color,
                    ));
                }
            }
            return;
        }
        if let Some(draft) = &self.draft {
            let heading = if !draft.fits(width, height) {
                "Enlarge window to review"
            } else if target.is_none() {
                "No terminal selected   Show td-term and press Tab"
            } else if self.copied == Some(false) {
                "Copy unavailable   Check draft and selected window"
            } else {
                "TERMINAL DRAFT   Check outlined window   Type to edit"
            };
            line(0, heading, accent);
            for (i, part) in draft.text().chunks(columns).enumerate() {
                line(
                    i + 1,
                    core::str::from_utf8(part).unwrap_or_default(),
                    [255, 255, 255, 0],
                );
            }
            line(
                rows + 1,
                "Tab next   Ctrl+C copy + focus   Ctrl+T back   Esc end",
                accent,
            );
            if draft.fits(width, height) {
                draw(Draw::Fill(
                    (
                        x + 12 + draft.cursor % columns * CELL_WIDTH,
                        y + 29 + draft.cursor / columns * 19,
                        2,
                        16,
                    ),
                    accent,
                ));
            }
            return;
        }
        let mut progress = Heading::new();
        if let Some(task) = view.task {
            let _ = write!(
                progress,
                "TD-AGENT   Step {} of {}   {}",
                task.steps.saturating_add(1),
                task.limit,
                if task.collecting {
                    "Waiting for td-agent..."
                } else if task.waiting {
                    "Waiting for the desktop..."
                } else if task.observed {
                    "Sharing requested screen"
                } else {
                    "Working..."
                }
            );
        }
        line(
            0usize,
            if view.opening {
                "TD-AGENT   Opening windows..."
            } else if view.task.is_some() {
                progress.text()
            } else {
                self.idle_heading(view.viewer == Ok(true), view.page)
            },
            accent,
        );
        line(
            rows + 1,
            match self.copied {
                Some(true) => "Answer copied   Ctrl+T review   Tab pause   Esc end",
                Some(false) => "Copy unavailable   Tab pause   Esc end",
                None if view.choices || view.opening || view.task.is_some() => {
                    "Backspace cancel   Tab cancel and pause   Esc end"
                }
                None if changed == Some(true) => "Window pixels changed   Tab pause   Esc end",
                None if changed == Some(false) => "No visual change detected   Tab pause   Esc end",
                None if self.question.last().is_some_and(|b| *b != 0) => {
                    "Question full   Enter send   Backspace edit"
                }
                None if self.question != [0; crate::QUESTION] => "Enter send   Tab pause   Esc end",
                None if view.page => "Tab pause   Esc end",
                None if view.local_mic && self.success => {
                    "Enter voice   Ctrl+T review   Ctrl+C copy   Esc end"
                }
                None if view.local_mic => "Enter voice   Tab pause   Esc end",
                None if self.success => "Ctrl+T review   Ctrl+C copy   Tab pause   Esc end",
                None => "Tab pause   Esc end",
            },
            [0x98, 0xa8, 0xb8, 0],
        );
        if question.is_empty() {
            line(
                1,
                if answer.is_empty() {
                    "Ask a question or type /history"
                } else if self.success {
                    "Previous answer"
                } else {
                    "Desktop prompt"
                },
                [0x98, 0xa8, 0xb8, 0],
            );
        }
        for (i, part) in question.chunks(columns).enumerate() {
            line(
                i + 1,
                core::str::from_utf8(part).unwrap_or_default(),
                [255, 255, 255, 0],
            );
        }
        for (i, part) in answer.chunks(columns).enumerate() {
            line(
                i + 1 + question.len().div_ceil(columns).max(1),
                core::str::from_utf8(part).unwrap_or_default(),
                accent,
            );
        }
    }
}
