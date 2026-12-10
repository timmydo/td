//! The open-with card (DESIGN.md, "Open with"): the person's choice of a
//! handler for a document the portal was asked to open. The portal asks
//! for it (`td_portal_manager_v1.choose_handler`); the compositor draws it,
//! and only a press on a row or the row's number key, input the compositor
//! itself delivered, picks one, which the runtime then starts as a
//! launcher card's press would (td-authd's `0d`).

use crate::text::{Text, CELL_HEIGHT, CELL_WIDTH};
use crate::ui;
use std::time::{Duration, Instant};

/// The applications a card may offer, in the order it offers them: the
/// handlers the portal can hand a document to. A name outside these is
/// never a row, whatever the portal asks. At most eight, one bit each of
/// a `Handlers` set.
pub(crate) const HANDLERS: &[&str] = &["pdf", "firefox"];
/// The most names one request may carry.
pub(crate) const MAX_NAMES: usize = 4;
/// The file name's bound, the portal's handoff bound.
pub(crate) const MAX_FILE: usize = 128;
/// How long the card must go without input before it takes any, so keys
/// the person was already typing elsewhere cannot pick.
pub(crate) const SETTLE: Duration = Duration::from_millis(500);
/// How long a card stays up unanswered before it closes as cancelled.
pub(crate) const LIFE: Duration = Duration::from_secs(60);
/// The gap after a picked card before another is shown, doubling with
/// each card in a row closed without a pick.
pub(crate) const GAP: Duration = Duration::from_secs(2);
/// What the card calls a caller the launcher table does not name.
const UNNAMED_CALLER: &str = "A PROGRAM";

const CARD_WIDTH: usize = 460;
const CARD_PADDING: usize = 24;
const TEXT_LEFT: usize = 20;
const TITLE_TOP: usize = 18;
const ASKED_TOP: usize = 40;
const FIRST_ROW_TOP: usize = 76;
const ROW_STEP: usize = 30;
const ROW_RISE: usize = 7;
const ROW_INSET: usize = 10;
const BOTTOM_PADDING: usize = 14;
const LABEL_LEFT: usize = 60;
const CARD: [u8; 4] = [0x28, 0x20, 0x18, 0];
const ROW: [u8; 4] = [0x40, 0x34, 0x28, 0];
const KEY_ESC: u16 = 1;
const KEY_1: u16 = 2;
const KEYS: &[&str] = &["1", "2", "3", "4", "5", "6", "7", "8"];

/// A set of `HANDLERS`, one bit each by position.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Handlers(u8);

impl Handlers {
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn len(self) -> usize {
        usize::try_from(self.0.count_ones()).unwrap_or(0)
    }

    pub fn iter(self) -> impl Iterator<Item = &'static str> {
        HANDLERS
            .iter()
            .enumerate()
            .filter(move |(at, _)| self.0 & bit(*at) != 0)
            .map(|(_, name)| *name)
    }

    /// The set's `index`th handler, in `HANDLERS` order.
    pub fn nth(self, index: usize) -> Option<&'static str> {
        self.iter().nth(index)
    }

    /// The handlers of this set `keep` admits.
    pub fn filter(self, keep: impl Fn(&str) -> bool) -> Self {
        HANDLERS
            .iter()
            .enumerate()
            .filter(|(at, name)| self.0 & bit(*at) != 0 && keep(name))
            .fold(Self(0), |set, (at, _)| Self(set.0 | bit(at)))
    }
}

fn bit(at: usize) -> u8 {
    u32::try_from(at)
        .ok()
        .and_then(|at| 1u8.checked_shl(at))
        .unwrap_or(0)
}

/// A key's or a press's answer: the row picked, by its position, or the
/// card cancelled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Answer {
    Pick(usize),
    Cancel,
}

/// The handlers a request names, space-separated: one to `MAX_NAMES`
/// application names, each once. A name that is no handler is admitted
/// and offers nothing; None for text outside these rules.
pub(crate) fn handlers(text: &str) -> Option<Handlers> {
    let mut count = 0usize;
    for (at, name) in text.split(' ').enumerate() {
        let repeated = text.split(' ').take(at).any(|before| before == name);
        if repeated || !crate::authority::consent::application_name(name) {
            return None;
        }
        count = count.saturating_add(1);
    }
    if !(1..=MAX_NAMES).contains(&count) {
        return None;
    }
    Some(Handlers(u8::MAX).filter(|handler| text.split(' ').any(|name| name == handler)))
}

/// Whether `file` is a name the card may show: the handoff's alphabet,
/// one to `MAX_FILE` bytes, and not a directory's own name.
pub(crate) fn file_name(file: &str) -> bool {
    (1..=MAX_FILE).contains(&file.len())
        && file != "."
        && file != ".."
        && file
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
}

/// The card while it is up. Everything it shows is its own text: the rows
/// and the caller by the launcher table's labels, which the scene looks up
/// as it paints, and a file name `file_name` admitted.
#[derive(Clone, Debug)]
pub(crate) struct Card {
    file: String,
    /// The caller's application name, or empty.
    caller: String,
    rows: Handlers,
    shown: Instant,
    /// The start of the quiet the card waits for before it takes input:
    /// when it mapped, or the last key or press before it settled.
    quiet: Instant,
}

impl Card {
    pub fn new(file: String, caller: String, rows: Handlers, shown: Instant) -> Self {
        Self {
            file,
            caller,
            rows,
            shown,
            quiet: shown,
        }
    }

    /// The handler on row `index`.
    pub fn row(&self, index: usize) -> Option<&'static str> {
        self.rows.nth(index)
    }

    pub fn shown(&self) -> Instant {
        self.shown
    }

    /// The handlers it offers, in row order.
    pub fn rows(&self) -> Handlers {
        self.rows
    }

    /// Whether a key or press at `now` would be taken: `SETTLE` has passed
    /// since the last input. Asked, it starts no wait.
    pub fn takes_input(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.quiet) >= SETTLE
    }

    /// Whether `SETTLE` has passed with no input; an input before then
    /// starts the wait again, so typing that began elsewhere picks nothing.
    fn settled(&mut self, now: Instant) -> bool {
        let settled = self.takes_input(now);
        if !settled {
            self.quiet = now;
        }
        settled
    }

    /// An input that answers nothing, a press of another button: before
    /// the card settles it starts the wait again, as a key would.
    pub fn touch(&mut self, now: Instant) {
        self.settled(now);
    }

    /// A key press: a row's number picks it, Escape cancels, and every other
    /// key, like any key before the card settles, does nothing.
    pub fn key(&mut self, code: u16, now: Instant) -> Option<Answer> {
        if !self.settled(now) {
            return None;
        }
        if code == KEY_ESC {
            return Some(Answer::Cancel);
        }
        let index = usize::from(code.checked_sub(KEY_1)?);
        (index < self.rows.len()).then_some(Answer::Pick(index))
    }

    /// A press at `x`, `y`: a row picks it, Cancel's row or anywhere off the
    /// card cancels, and the card's own text does nothing.
    pub fn press_at(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        now: Instant,
    ) -> Option<Answer> {
        if !self.settled(now) {
            return None;
        }
        let card = self.card(width, height);
        if !contains(card, x, y) {
            return Some(Answer::Cancel);
        }
        let rows = self.rows.len();
        let row = (0..=rows).find(|row| contains(Self::row_area(card, *row), x, y))?;
        Some(if row < rows {
            Answer::Pick(row)
        } else {
            Answer::Cancel
        })
    }

    fn card(&self, width: usize, height: usize) -> (usize, usize, usize, usize) {
        let card_width = CARD_WIDTH.min(width.saturating_sub(CARD_PADDING.saturating_mul(2)));
        let card_height = FIRST_ROW_TOP
            .saturating_add(self.rows.len().saturating_add(1).saturating_mul(ROW_STEP))
            .saturating_add(BOTTOM_PADDING)
            .min(height.saturating_sub(CARD_PADDING.saturating_mul(2)));
        let left = width.saturating_sub(card_width) / 2;
        let top = height.saturating_sub(card_height) / 2;
        (left, top, card_width, card_height)
    }

    /// A row's text line, below the card's top.
    fn row_line(row: usize) -> usize {
        FIRST_ROW_TOP.saturating_add(row.saturating_mul(ROW_STEP))
    }

    /// A row's press area, Cancel's being the one past the last handler;
    /// clipped to the card, so a row it cut off cannot be pressed.
    fn row_area(card: (usize, usize, usize, usize), row: usize) -> (usize, usize, usize, usize) {
        ui::intersect(
            (
                card.0.saturating_add(ROW_INSET),
                card.1
                    .saturating_add(Self::row_line(row))
                    .saturating_sub(ROW_RISE),
                card.2.saturating_sub(ROW_INSET.saturating_mul(2)),
                CELL_HEIGHT.saturating_add(ROW_RISE.saturating_mul(2)),
            ),
            card,
        )
    }

    /// Paints the card. `label` is the launcher table's label for an
    /// application name, and `caller` takes this card's caller to it.
    /// Nothing here allocates: each line is a fixed word and then the
    /// text it names, drawn after it.
    pub fn paint<'a>(
        &self,
        frame: &mut [u8],
        (width, height, stride): (usize, usize, usize),
        text: &Text,
        label: impl Fn(&str) -> Option<&'a str>,
    ) {
        let card = self.card(width, height);
        let (left, top, _, _) = card;
        ui::fill(frame, width, height, stride, card, CARD);
        ui::border(frame, width, height, stride, card, [0xf0, 0xc0, 0x70, 0]);
        let white = ([0xff, 0xff, 0xff, 0], CARD);
        let dim = ([0xb0, 0xc8, 0xd8, 0], CARD);
        let draw = |frame: &mut [u8], (x, y): (usize, usize), line: &str, colours| {
            let position = (left.saturating_add(x), top.saturating_add(y));
            text.draw(frame, width, height, stride, position, line, colours, card);
        };
        let after = |word: &str| {
            TEXT_LEFT.saturating_add(word.len().saturating_add(1).saturating_mul(CELL_WIDTH))
        };
        draw(frame, (TEXT_LEFT, TITLE_TOP), "OPEN", white);
        // A name longer than the line is cut in its middle, keeping its
        // end, where its extension is; the file name is ASCII.
        let cells = card
            .2
            .saturating_sub(after("OPEN").saturating_add(TEXT_LEFT))
            / CELL_WIDTH;
        let file = after("OPEN");
        let (first, last) = elided(&self.file, cells);
        draw(frame, (file, TITLE_TOP), first, white);
        if let Some(last) = last {
            let gap = file.saturating_add(first.len().saturating_mul(CELL_WIDTH));
            draw(frame, (gap, TITLE_TOP), "...", white);
            let end = gap.saturating_add(3 * CELL_WIDTH);
            draw(frame, (end, TITLE_TOP), last, white);
        }
        draw(frame, (TEXT_LEFT, ASKED_TOP), "ASKED BY", dim);
        let caller = label(&self.caller).unwrap_or(UNNAMED_CALLER);
        draw(frame, (after("ASKED BY"), ASKED_TOP), caller, dim);
        for (index, name) in self.rows.iter().enumerate() {
            ui::fill(
                frame,
                width,
                height,
                stride,
                Self::row_area(card, index),
                ROW,
            );
            let line = Self::row_line(index);
            let key = KEYS.get(index).copied().unwrap_or("?");
            draw(frame, (TEXT_LEFT, line), key, ([0xff, 0xe0, 0xa0, 0], ROW));
            let shown = label(name).unwrap_or(name);
            draw(
                frame,
                (LABEL_LEFT, line),
                shown,
                ([0xff, 0xff, 0xff, 0], ROW),
            );
        }
        let line = Self::row_line(self.rows.len());
        draw(frame, (TEXT_LEFT, line), "ESC", dim);
        draw(frame, (LABEL_LEFT, line), "CANCEL", dim);
    }
}

/// `file` fitted to `cells`: whole, or its start and its end, for "..."
/// between them, the end the longer, since the extension is there. The
/// file name is ASCII, so a byte is a cell.
fn elided(file: &str, cells: usize) -> (&str, Option<&str>) {
    if file.len() <= cells {
        return (file, None);
    }
    let kept = cells.saturating_sub(3);
    let tail = kept.saturating_mul(2) / 3;
    let head = kept.saturating_sub(tail);
    let start = file.len().saturating_sub(tail);
    (file.get(..head).unwrap_or(""), file.get(start..))
}

fn contains(rect: (usize, usize, usize, usize), x: usize, y: usize) -> bool {
    let (left, top, width, height) = rect;
    x >= left && x < left.saturating_add(width) && y >= top && y < top.saturating_add(height)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(rows: &str, shown: Instant) -> Card {
        let rows = handlers(rows).unwrap();
        Card::new("a.pdf".into(), "mail".into(), rows, shown)
    }

    fn names(set: Handlers) -> Vec<&'static str> {
        set.iter().collect()
    }

    #[test]
    fn a_request_names_one_to_four_distinct_applications() {
        assert_eq!(names(handlers("pdf firefox").unwrap()), ["pdf", "firefox"]);
        // Offered in the compositor's order, whatever the request's.
        assert_eq!(names(handlers("firefox pdf").unwrap()), ["pdf", "firefox"]);
        assert_eq!(names(handlers("firefox").unwrap()), ["firefox"]);
        // A name that is no handler offers nothing.
        assert!(handlers("mail news").unwrap().is_empty());
        assert_eq!(names(handlers("mail pdf").unwrap()), ["pdf"]);
        for refused in ["", "pdf pdf", "a b c d e", "pdf  firefox", "Pdf/x", " pdf"] {
            assert_eq!(handlers(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn a_file_name_is_the_handoffs_alphabet_and_bound() {
        assert!(file_name("Report-2026_v1.0+final.pdf"));
        assert!(!file_name(""));
        assert!(!file_name(".."));
        assert!(!file_name("a b.pdf"));
        assert!(!file_name("a/b.pdf"));
        assert!(!file_name("\u{202e}fdp.exe"));
        assert!(file_name(&"a".repeat(MAX_FILE)));
        assert!(!file_name(&"a".repeat(MAX_FILE + 1)));
    }

    /// What the control report says agrees with what a key does at the
    /// same instant, at the settling boundary and after a key that restarts
    /// the wait; asking moves nothing.
    #[test]
    fn takes_input_says_exactly_when_a_key_would_pick() {
        let shown = Instant::now();
        let mut shown_card = card("pdf firefox", shown);
        let before = shown + SETTLE - Duration::from_millis(1);
        assert!(!shown_card.takes_input(before));
        assert!(!shown_card.takes_input(before), "asking started a wait");
        // A key just before the boundary is swallowed and restarts the wait,
        // which the report then shows.
        assert_eq!(shown_card.key(KEY_1, before), None);
        assert!(!shown_card.takes_input(shown + SETTLE));
        let after = before + SETTLE;
        assert!(shown_card.takes_input(after));
        assert_eq!(shown_card.key(KEY_1, after), Some(Answer::Pick(0)));
        // Unprompted, the boundary itself takes the key.
        let mut fresh = card("pdf firefox", shown);
        assert!(fresh.takes_input(shown + SETTLE));
        assert_eq!(fresh.key(KEY_1, shown + SETTLE), Some(Answer::Pick(0)));
    }

    #[test]
    fn nothing_picks_before_the_card_settles() {
        let shown = Instant::now();
        let mut card = card("pdf firefox", shown);
        assert_eq!(card.key(KEY_1, shown), None);
        assert_eq!(card.key(KEY_ESC, shown), None);
        assert_eq!(card.press_at(0, 0, 1280, 800, shown), None);
        let settled = shown + SETTLE;
        assert_eq!(card.key(KEY_1, settled), Some(Answer::Pick(0)));
        assert_eq!(card.key(KEY_1 + 1, settled), Some(Answer::Pick(1)));
        assert_eq!(card.key(KEY_1 + 2, settled), None, "no third row");
        assert_eq!(card.key(KEY_ESC, settled), Some(Answer::Cancel));
        assert_eq!(card.row(1), Some("firefox"));
        assert_eq!(card.row(2), None);
    }

    /// Input before the card settles starts its wait again: someone
    /// typing digits into another window as it maps picks nothing until
    /// they stop for half a second.
    #[test]
    fn typing_under_way_keeps_the_card_from_settling() {
        let shown = Instant::now();
        let mut card = card("pdf firefox", shown);
        let step = Duration::from_millis(300);
        let mut now = shown;
        for _ in 0..10 {
            now += step;
            assert_eq!(card.key(KEY_1, now), None);
        }
        now += step;
        assert_eq!(card.press_at(0, 0, 1280, 800, now), None);
        now += step;
        card.touch(now);
        now += step;
        assert_eq!(card.key(KEY_1, now), None, "only 300 ms quiet");
        let quiet = now + SETTLE;
        assert_eq!(card.key(KEY_1, quiet), Some(Answer::Pick(0)));
    }

    #[test]
    fn only_a_number_or_escape_answers() {
        let shown = Instant::now();
        let mut card = card("pdf firefox", shown);
        let settled = shown + SETTLE;
        // Enter (28), the arrows and letters pick nothing: no selection
        // carries over from what the person was typing.
        for code in [28, 96, 103, 108, 30, 57, 0] {
            assert_eq!(card.key(code, settled), None, "{code}");
        }
    }

    #[test]
    fn a_press_picks_its_row_and_off_the_card_cancels() {
        let shown = Instant::now();
        let mut card = card("pdf firefox", shown);
        let settled = shown + SETTLE;
        let (width, height) = (1280, 800);
        let frame = card.card(width, height);
        for row in 0..2 {
            let (x, y, w, h) = Card::row_area(frame, row);
            let answer = card.press_at(x + w / 2, y + h / 2, width, height, settled);
            assert_eq!(answer, Some(Answer::Pick(row)));
        }
        let (x, y, w, h) = Card::row_area(frame, 2);
        let cancel = card.press_at(x + w / 2, y + h / 2, width, height, settled);
        assert_eq!(cancel, Some(Answer::Cancel));
        assert_eq!(
            card.press_at(0, 0, width, height, settled),
            Some(Answer::Cancel)
        );
        // The card's title asks nothing.
        let title = card.press_at(frame.0 + 30, frame.1 + 20, width, height, settled);
        assert_eq!(title, None);
    }

    /// A name too long for its line keeps its end: the card shows the
    /// extension a person reads the type by.
    #[test]
    fn a_long_name_is_cut_in_its_middle() {
        assert_eq!(elided("a.pdf", 10), ("a.pdf", None));
        assert_eq!(elided("abcdefghij.pdf", 10), ("abc", Some(".pdf")));
        let long = format!("{}.pdf", "a".repeat(124));
        let (first, last) = elided(&long, 47);
        assert_eq!(first.len() + 3 + last.unwrap().len(), 47);
        assert!(last.unwrap().ends_with(".pdf"));
    }

    #[test]
    fn the_card_paints_within_a_small_output() {
        let card = card("pdf firefox", Instant::now());
        let (width, height) = (200, 120);
        let mut frame = vec![0u8; width * height * 4];
        card.paint(
            &mut frame,
            (width, height, width * 4),
            &Text::default(),
            |_| None,
        );
        assert!(frame.iter().any(|byte| *byte != 0));
    }
}
