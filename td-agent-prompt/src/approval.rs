//! A command the agent wants to run as the person, shown whole. The host
//! runs nothing itself: it only reports the key the person pressed.
use super::{columns, Draw, Key, CARD};

/// How long the person has to answer.
pub const APPROVAL_SECONDS: u64 = 90;
/// The bytes of a command, more than a display 2160 pixels high shows.
pub const COMMAND: usize = 20480;
/// The bytes of why the person is asked.
pub const WHY: usize = 512;

const HEADING: &str = "TD-AGENT   Run this command as you?";
const NOTES: &[&str] = &[
    "It can use your files, keys and accounts.",
    "Its output goes to your model provider.",
];
const KEYS: &str = "Y run   N refuse   Backspace cancel   Esc end";
/// The rows around the command: the heading, the notes and the keys.
const AROUND: usize = NOTES.len() + 2;

/// How a request to run a command ended, as the host reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Refused = 0,
    Run = 1,
    Unanswered = 2,
    /// The whole command does not fit the display, or is not plain text.
    Hidden = 3,
    /// No one is at the prompt, as for a background goal.
    Unattended = 4,
}

impl Verdict {
    pub fn byte(self) -> u8 {
        self as u8
    }

    pub fn parse(byte: u8) -> Option<Self> {
        [
            Self::Refused,
            Self::Run,
            Self::Unanswered,
            Self::Hidden,
            Self::Unattended,
        ]
        .into_iter()
        .find(|v| v.byte() == byte)
    }
}

pub struct Approval {
    command: [u8; COMMAND],
    why: [u8; WHY],
}

impl Approval {
    /// A zero-padded field of printable ASCII and newlines. Anything else
    /// could look like something it is not.
    pub fn new(field: &[u8], why: &[u8]) -> Option<Self> {
        let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
        let (text, padding) = field.split_at_checked(end)?;
        if padding.iter().any(|b| *b != 0)
            || !text.iter().any(u8::is_ascii_graphic)
            || !text.iter().all(|b| *b == b'\n' || (32..127).contains(b))
        {
            return None;
        }
        let mut command = [0; COMMAND];
        command.get_mut(..end)?.copy_from_slice(text);
        let mut shown = [0; WHY];
        super::display(&mut shown, why);
        Some(Self {
            command,
            why: shown,
        })
    }

    fn text(&self) -> &str {
        let text = self.command.split(|b| *b == 0).next().unwrap_or_default();
        core::str::from_utf8(text).unwrap_or_default()
    }

    /// The command's rows, each with whether it starts a line.
    fn rows(&self, columns: usize) -> impl Iterator<Item = (bool, &str)> {
        let width = columns.saturating_sub(2).max(1);
        self.text().split('\n').flat_map(move |line| {
            (0..line.len().div_ceil(width).max(1)).map(move |row| {
                let start = row * width;
                let end = (start + width).min(line.len());
                (row == 0, line.get(start..end).unwrap_or_default())
            })
        })
    }

    /// Why the person is asked. The classifier writes part of it.
    fn why(&self) -> &[u8] {
        self.why.split(|b| *b == 0).next().unwrap_or_default()
    }

    fn height(&self, width: usize) -> usize {
        let why = self.why().len().div_ceil(columns(width));
        27 + (AROUND + why + self.rows(columns(width)).count()) * 19
    }

    /// Whether every row shows. The person allows only what they can read.
    pub fn fits(&self, width: usize, height: usize) -> bool {
        columns(width) >= KEYS.len() && height >= self.height(width) + 20
    }

    /// What a key says about the command. `Some(None)` leaves it waiting
    /// and `None` leaves the key to the prompt. Enter, which starts a
    /// voice turn, never runs one.
    pub fn answer(&self, key: Key) -> Option<Option<Verdict>> {
        match key {
            Key::Type(b'y' | b'Y') => Some(Some(Verdict::Run)),
            Key::Type(b'n' | b'N') => Some(Some(Verdict::Refused)),
            Key::Type(_) | Key::Submit => Some(None),
            _ => None,
        }
    }

    pub(crate) fn paint(&self, (width, height): (usize, usize), draw: &mut impl FnMut(Draw<'_>)) {
        let accent = [0xff, 0xc8, 0x70, 0];
        let white = [255, 255, 255, 0];
        let w = width.saturating_sub(16).min(800);
        let h = self.height(width).min(height.saturating_sub(16));
        let (x, y) = (
            width.saturating_sub(w) / 2,
            height.saturating_sub(h.saturating_add(12)),
        );
        let card = (x, y, w, h);
        draw(Draw::Fill(card, CARD));
        draw(Draw::Border(card, accent));
        let mut line = |row: usize, left: usize, label: &str, ink| {
            draw(Draw::Text(
                (x + 12 + left * super::CELL_WIDTH, y + 10 + row * 19),
                label,
                (ink, CARD),
                card,
            ));
        };
        line(0, 0, HEADING, accent);
        let mut at = 1;
        for note in NOTES {
            line(at, 0, note, accent);
            at += 1;
        }
        for part in self.why().chunks(columns(width)) {
            let part = core::str::from_utf8(part).unwrap_or_default();
            line(at, 0, part, [0x98, 0xa8, 0xb8, 0]);
            at += 1;
        }
        for (first, part) in self.rows(columns(width)) {
            if first {
                line(at, 0, ">", accent);
            }
            line(at, 2, part, white);
            at += 1;
        }
        line(at, 0, KEYS, accent);
    }
}
