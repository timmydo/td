//! Bounded desktop prompt. The host owns the seat and executes effects.
//! A target is an opaque handle that only the host can validate.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod approval;
mod apps;
mod caption;
mod desktop;
pub use approval::{Approval, Verdict, APPROVAL_SECONDS, RUN_SECONDS, WHY};
pub use apps::{App, AppLayout, AppRequest, AppStep};
pub use caption::{add_caption, peak, quiet_clip, Segments, BLOCK_BYTES};
pub use desktop::{
    action_text, native_offer, terminal_keys, terminal_view, Aim, Choices, DesktopAction, Step,
    Tile,
};
mod paint;
use paint::CARD;
mod watch;
pub use paint::{Draw, Microphone, Progress, View, WAVE_LENGTH};
pub use watch::{WatchTarget, WATCH_TARGETS};

pub const CELL_WIDTH: usize = 8;
/// One minute of speech at 200 words/minute leaves ten bytes per word.
pub const QUESTION: usize = 2048;
pub const TURN: usize = QUESTION + 512;
pub const RECORD: usize = 1 + 32 + TURN;
pub const VOICE_SECONDS: usize = 60;
pub const VOICE_BLOCKS: usize = VOICE_SECONDS * 5;
pub const PEAK_BYTES: usize = VOICE_BLOCKS * 16;
pub const VOICE: &str = "[Voice request]";
pub type History = [[u8; TURN]; 3];

/// Broker-local keys for the workspace layout, eight views and eight native surfaces.
pub type ActionTargets = [[u8; 32]; 1 + 8 + 8];

/// Reserved prompt commands never enter a provider request.
pub fn history_command(question: &[u8; QUESTION]) -> Option<&str> {
    let text = core::str::from_utf8(question.split(|b| *b == 0).next()?)
        .ok()?
        .trim();
    matches!(
        text.split_ascii_whitespace().next()?,
        "/history" | "/resume"
    )
    .then_some(text)
}

/// Used by both live turns and replay from the agent's conversation log.
pub fn remember(history: &mut History, question: &[u8], answer: &[u8]) {
    let question = if question.len() > QUESTION {
        VOICE.as_bytes()
    } else {
        question
    };
    if answer.is_empty() || answer.len() > 512 {
        return;
    }
    history.rotate_left(1);
    if let Some(turn) = history.last_mut() {
        turn.fill(0);
        let (q, a) = turn.split_at_mut(QUESTION);
        if let (Some(q), Some(a)) = (q.get_mut(..question.len()), a.get_mut(..answer.len())) {
            q.copy_from_slice(question);
            a.copy_from_slice(answer);
        }
    }
}

pub fn display(bytes: &mut [u8], answer: &[u8]) {
    bytes.fill(0);
    for (out, b) in bytes.iter_mut().zip(answer.iter().take_while(|b| **b != 0)) {
        *out = if b.is_ascii_graphic() { *b } else { b' ' };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Pause,
    Tab,
    Review,
    Left,
    Right,
    Delete,
    CopyAnswer,
    VoiceMode,
    HandsFree,
    Type(u8),
    Backspace,
    Submit,
    PointerPress,
}

#[derive(Default, Clone, Copy)]
pub struct Input {
    pub busy: bool,
    pub pending: bool,
    pub page: bool,
    pub local: bool,
    pub connected: bool,
    pub recording: bool,
    pub submitting: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    ToggleHandsFree,
    ToggleVoiceMode,
    Listen,
    SendVoice,
    Review,
    Copy,
    Pause,
    Edit(Key),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Discard,
    DiscardRecording,
    Interrupt,
    RestoreQuestion,
}

impl Stop {
    pub fn message(self) -> &'static [u8] {
        match self {
            Self::Discard | Self::RestoreQuestion => b"",
            Self::DiscardRecording => b"Recording discarded.",
            Self::Interrupt => b"Task interrupted. Check the desktop before continuing.",
        }
    }
}

/// Apply in order. Drop the old voice and turn resources before editing
/// or starting any new work.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub stop_voice: bool,
    pub stop: Option<Stop>,
    pub action: Action,
}

/// Edits stay out of the answer and the model's conversation.
pub struct Draft<T> {
    pub target: Option<T>,
    bytes: [u8; 512],
    cursor: usize,
}

impl<T> Draft<T> {
    pub fn text(&self) -> &[u8] {
        self.bytes.split(|b| *b == 0).next().unwrap_or_default()
    }

    pub fn edit(&mut self, action: Key) {
        let n = self.text().len();
        match action {
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(n),
            Key::Type(byte) if n < self.bytes.len() && (32..127).contains(&byte) => {
                if let Some(tail) = self.bytes.get_mut(self.cursor..=n) {
                    tail.rotate_right(1);
                    if let Some(first) = tail.first_mut() {
                        *first = byte;
                        self.cursor += 1;
                    }
                }
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.edit(Key::Delete);
            }
            Key::Delete if self.cursor < n => {
                if let Some(tail) = self.bytes.get_mut(self.cursor..n) {
                    tail.rotate_left(1);
                    if let Some(last) = tail.last_mut() {
                        *last = 0;
                    }
                }
            }
            _ => {}
        }
    }

    fn rows(&self, columns: usize) -> usize {
        (self.text().len() + 1).div_ceil(columns)
    }

    pub fn fits(&self, width: usize, height: usize) -> bool {
        // Keep the opposite half of the screen clear for the selected tile.
        columns(width) >= 60 && height / 2 >= 81 + 19 * self.rows(columns(width))
    }
}

fn columns(width: usize) -> usize {
    (width.saturating_sub(16).min(800).saturating_sub(24) / CELL_WIDTH).max(1)
}

pub struct Card<T> {
    pub question: [u8; QUESTION],
    answer: [u8; 512],
    submitted: [u8; QUESTION],
    spoken: [u8; QUESTION],
    pub history: History,
    pub session: Option<[u8; 32]>,
    pub paused: bool,
    pub success: bool,
    pub copied: Option<bool>,
    pub handed_off: bool,
    pub draft: Option<Draft<T>>,
}

impl<T> Default for Card<T> {
    fn default() -> Self {
        Self {
            question: [0; QUESTION],
            answer: [0; 512],
            submitted: [0; QUESTION],
            spoken: [0; QUESTION],
            history: [[0; TURN]; 3],
            session: None,
            paused: false,
            success: false,
            copied: None,
            handed_off: false,
            draft: None,
        }
    }
}

impl<T> Card<T> {
    pub fn voice_request(&mut self, transcript: Option<[u8; QUESTION]>) {
        self.spoken = transcript.unwrap_or([0; QUESTION]);
        display(&mut self.question, VOICE.as_bytes());
    }

    pub fn plan(&self, key: Key, input: Input) -> Plan {
        let empty = self.question == [0; QUESTION]
            && self.draft.is_none()
            && !input.pending
            && !input.page
            && !input.busy
            && input.connected;
        let stop_voice = matches!(
            key,
            Key::Pause | Key::Tab | Key::Type(_) | Key::Backspace | Key::PointerPress
        );
        let mut plan = Plan {
            stop_voice,
            stop: None,
            action: Action::None,
        };
        match key {
            Key::HandsFree => {
                if empty && input.local && !self.paused {
                    plan.action = Action::ToggleHandsFree;
                }
                return plan;
            }
            Key::VoiceMode => {
                if input.recording && !input.submitting {
                    plan.action = Action::ToggleVoiceMode;
                }
                return plan;
            }
            Key::Submit if empty && input.local && !input.recording => {
                plan.action = Action::Listen;
                return plan;
            }
            _ => {}
        }
        if input.recording {
            match key {
                Key::Submit => {
                    plan.action = Action::SendVoice;
                    return plan;
                }
                Key::Backspace | Key::PointerPress => {
                    plan.stop = Some(Stop::DiscardRecording);
                    return plan;
                }
                Key::Review if self.success && !input.submitting => {}
                Key::Tab | Key::Pause | Key::Type(_) => plan.stop = Some(Stop::Discard),
                _ => return plan,
            }
        } else if input.busy {
            match key {
                Key::Pause | Key::Tab => plan.stop = Some(Stop::Interrupt),
                Key::Backspace | Key::PointerPress => {
                    plan.stop = Some(Stop::RestoreQuestion);
                    return plan;
                }
                _ => return plan,
            }
        }
        plan.action = match key {
            Key::PointerPress => Action::None,
            Key::Review => Action::Review,
            Key::Tab if self.draft.is_some() => Action::Review,
            Key::Pause | Key::Tab => Action::Pause,
            Key::CopyAnswer => Action::Copy,
            _ if input.connected && !input.pending => Action::Edit(key),
            _ => Action::None,
        };
        plan
    }

    pub fn resume(&mut self) {
        self.paused = false;
        self.handed_off = false;
        self.copied = None;
    }

    pub fn pause(&mut self) {
        self.paused = true;
        self.handed_off = false;
        self.draft = None;
        self.copied = None;
    }

    pub fn review(&mut self, target: Option<T>) {
        self.copied = None;
        if let Some(draft) = &mut self.draft {
            draft.target = target;
        } else if self.success {
            self.draft = Some(Draft {
                target,
                bytes: self.answer,
                cursor: self.answer().len(),
            });
        }
    }

    pub fn edit(&mut self, action: Key) -> bool {
        self.copied = None;
        if let Some(draft) = &mut self.draft {
            draft.edit(action);
            return false;
        }
        let n = self.question.iter().take_while(|b| **b != 0).count();
        match action {
            Key::Type(byte) if (32..127).contains(&byte) => {
                if let Some(next) = self.question.get_mut(n) {
                    self.submitted.fill(0);
                    *next = byte;
                }
            }
            Key::Backspace => {
                if let Some(last) = n.checked_sub(1).and_then(|i| self.question.get_mut(i)) {
                    *last = 0;
                }
            }
            Key::Submit => return self.question.iter().any(|b| b.is_ascii_graphic()),
            _ => {}
        }
        false
    }

    pub fn answer(&self) -> &[u8] {
        self.answer.split(|b| *b == 0).next().unwrap_or_default()
    }

    pub fn preview(&mut self, answer: &[u8]) {
        display(&mut self.answer, answer);
    }

    pub fn shown_question(&self) -> &[u8] {
        let q = if self.question == [0; QUESTION] && !self.answer().is_empty() {
            &self.submitted
        } else {
            &self.question
        };
        q.split(|b| *b == 0).next().unwrap_or_default()
    }

    /// Adopt the proposed session only after publication. Only successful
    /// answers enter the model history.
    pub fn end_turn(
        &mut self,
        answer: &[u8],
        success: bool,
        audio: bool,
        proposal: Option<[u8; 32]>,
        publish: impl FnOnce(&[u8; RECORD]) -> bool,
    ) {
        self.preview(answer);
        let mut label = self.spoken;
        if label.first() == Some(&0) {
            let source = if audio {
                VOICE.as_bytes()
            } else {
                &self.question
            };
            if let Some(dest) = label.get_mut(..source.len()) {
                dest.copy_from_slice(source);
            }
        }
        let answered = !self.answer().is_empty();
        if let Some(id) = proposal.filter(|_| answered) {
            let id = self.session.unwrap_or(id);
            let mut record = [0; RECORD];
            let (flags, tail) = record.split_at_mut(1);
            flags.fill(u8::from(self.session.is_none()) | (u8::from(success) << 1));
            let (name, tail) = tail.split_at_mut(32);
            let (q, a) = tail.split_at_mut(QUESTION);
            name.copy_from_slice(&id);
            q.copy_from_slice(&label);
            a.copy_from_slice(&self.answer);
            if publish(&record) {
                self.session = Some(id);
            }
        }
        self.success = success && answered;
        if self.success {
            let question = if audio {
                label.split(|b| *b == 0).next().unwrap_or_default()
            } else {
                self.question.as_slice()
            };
            remember(&mut self.history, question, &self.answer);
        }
        self.spoken.fill(0);
        self.submitted = if !answered || audio {
            [0; QUESTION]
        } else {
            self.question
        };
        self.question.fill(0);
        self.draft = None;
        self.handed_off = false;
        self.copied = None;
    }
}
