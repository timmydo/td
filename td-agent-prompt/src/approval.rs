//! A command the agent wants to run as the person, shown whole, on as many
//! pages as it needs. The host runs nothing itself: it only reports the key
//! the person pressed. It keeps the pages here and nobody else turns them.
use super::{paint::Heading, Draw, Key, CARD, CELL_WIDTH};
use core::fmt::Write;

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
const FIRST: &str = "Space more   N refuse   Backspace cancel   Esc end";
const MIDDLE: &str = "Space more   Left back   N refuse   Esc end";
const LAST: &str = "Y run   Left back   N refuse   Esc end";
const REREAD: &str = "Y run   Space more   N refuse   Backspace cancel   Esc end";
const READ: &str = "Y run   Space more   Left back   N refuse   Esc end";
const MORE: &str = "There is more. Space shows it.   N refuse   Esc end";
/// The rows around the command: the heading, the notes and the keys.
const AROUND: usize = NOTES.len() + 2;
/// The columns of the longest of those rows with pages, the heading's
/// number of them included.
const PAGED: usize = HEADING.len() + 24;

/// The card's widest: a command's row of 120 characters, as long as one
/// still reads easily, its mark and the edges.
const WIDEST: usize = 122 * CELL_WIDTH + 24;

fn columns(width: usize) -> usize {
    (width.saturating_sub(16).min(WIDEST).saturating_sub(24) / CELL_WIDTH).max(1)
}

/// How a request to run a command ended, as the host reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Refused = 0,
    Run = 1,
    /// The whole command cannot be shown, or is not plain text.
    Hidden = 2,
    /// No one is at the prompt, as for a background goal.
    Unattended = 3,
}

impl Verdict {
    pub fn byte(self) -> u8 {
        self as u8
    }

    pub fn parse(byte: u8) -> Option<Self> {
        [Self::Refused, Self::Run, Self::Hidden, Self::Unattended]
            .into_iter()
            .find(|v| v.byte() == byte)
    }
}

/// When a key was pressed, as the host knows it of the page that is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressed {
    /// Before the page appeared, or nobody can tell.
    Before,
    /// After it appeared.
    After,
    /// Long enough after it to be an answer to it.
    Settled,
}

/// What a key did to the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Nothing,
    /// Another page is to be shown, and has not appeared yet.
    Turned,
    Verdict(Verdict),
}

/// How the command's rows are shared out.
#[derive(Clone, Copy)]
struct Pages {
    /// The rows of the command on each.
    rows: usize,
    count: usize,
}

pub struct Approval {
    command: [u8; COMMAND],
    why: [u8; WHY],
    /// The display the pages are for.
    size: (usize, usize),
    page: usize,
    /// Whether the last page, and so each before it, appeared.
    read: bool,
    /// Whether `Y` came before that.
    early: bool,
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
            size: (0, 0),
            page: 0,
            read: false,
            early: false,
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

    /// The rows of the card that are not the command's.
    fn around(&self, width: usize) -> usize {
        AROUND + self.why().len().div_ceil(columns(width))
    }

    /// The pages of a display, none for one too small for a card.
    fn pages(&self, (width, height): (usize, usize)) -> Option<Pages> {
        let columns = columns(width);
        let room = (height.saturating_sub(47) / 19).checked_sub(self.around(width))?;
        let rows = self.rows(columns).count();
        if columns >= KEYS.len() && rows <= room {
            return Some(Pages { rows, count: 1 });
        }
        (columns >= PAGED && room > 0).then(|| Pages {
            rows: room,
            count: rows.div_ceil(room),
        })
    }

    /// How many pages a display takes, none for one too small for a card.
    pub fn count(&self, width: usize, height: usize) -> Option<usize> {
        self.pages((width, height)).map(|pages| pages.count)
    }

    /// Lays the pages out for a display, from the first one again when it is
    /// another. Whether it was, none for one too small for a card.
    pub fn lay_out(&mut self, width: usize, height: usize) -> Option<bool> {
        self.pages((width, height))?;
        let other = self.size != (width, height);
        if other {
            self.size = (width, height);
            self.page = 0;
            self.read = false;
            self.early = false;
        }
        Some(other)
    }

    /// What a key says about the command, none for a key that is the
    /// prompt's. A page is left only by a key pressed after it appeared, so
    /// the last one comes after every other was shown. Enter, which starts a
    /// voice turn, never runs a command.
    pub fn answer(&mut self, key: Key, pressed: Pressed) -> Option<Answer> {
        let count = self.pages(self.size).map_or(0, |pages| pages.count);
        let last = self.page + 1 == count;
        let appeared = pressed != Pressed::Before;
        match key {
            Key::Type(b'y' | b'Y') => {
                if !last && !self.read {
                    self.early = true;
                } else if pressed == Pressed::Settled {
                    return Some(Answer::Verdict(Verdict::Run));
                }
            }
            Key::Type(b'n' | b'N') => return Some(Answer::Verdict(Verdict::Refused)),
            Key::Type(b' ') | Key::Right if appeared && self.page + 1 < count => {
                self.page += 1;
                self.early = false;
                return Some(Answer::Turned);
            }
            Key::Left if appeared && self.page > 0 => {
                self.read |= last;
                self.page -= 1;
                self.early = false;
                return Some(Answer::Turned);
            }
            Key::Type(_) | Key::Submit | Key::Left | Key::Right => {}
            _ => return None,
        }
        Some(Answer::Nothing)
    }

    pub(crate) fn paint(&self, (width, height): (usize, usize), draw: &mut impl FnMut(Draw<'_>)) {
        // A display the pages are not laid out for shows none of them.
        let Some(pages) = self
            .pages(self.size)
            .filter(|_| self.size == (width, height))
        else {
            return;
        };
        let accent = [0xff, 0xc8, 0x70, 0];
        let white = [255, 255, 255, 0];
        let w = width.saturating_sub(16).min(WIDEST);
        let h = 27 + (self.around(width) + pages.rows) * 19;
        let (x, y) = (
            width.saturating_sub(w) / 2,
            height.saturating_sub(h.saturating_add(12)),
        );
        let card = (x, y, w, h);
        draw(Draw::Fill(card, CARD));
        draw(Draw::Border(card, accent));
        let mut line = |row: usize, left: usize, label: &str, ink| {
            draw(Draw::Text(
                (x + 12 + left * CELL_WIDTH, y + 10 + row * 19),
                label,
                (ink, CARD),
                card,
            ));
        };
        if pages.count == 1 {
            line(0, 0, HEADING, accent);
        } else {
            let mut heading = Heading::new();
            let _ = write!(
                heading,
                "{HEADING}   Page {} of {}",
                self.page + 1,
                pages.count
            );
            line(0, 0, heading.text(), accent);
        }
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
        let rows = self.rows(columns(width));
        for (row, (first, part)) in rows
            .skip(self.page * pages.rows)
            .take(pages.rows)
            .enumerate()
        {
            if first {
                line(at + row, 0, ">", accent);
            }
            line(at + row, 2, part, white);
        }
        let last = self.page + 1 == pages.count;
        let keys = match (self.page, last) {
            (0, true) => KEYS,
            _ if self.early => MORE,
            (_, true) => LAST,
            (0, _) if self.read => REREAD,
            _ if self.read => READ,
            (0, false) => FIRST,
            _ => MIDDLE,
        };
        line(at + pages.rows, 0, keys, accent);
    }
}
