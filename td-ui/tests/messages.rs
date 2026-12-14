#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The message list's oracles: wrapping, collapsing, scrolling and paging,
//! selection across messages, Shift extension, word selection, chrome kept
//! out of every copy, whole-message and tool-result copies through the
//! window's clipboard, the bounds, the geometry and draw-stream and pixel
//! checks at scales one through four.

#[path = "../../td-font/tests/fonts/mod.rs"]
mod fonts;

use std::sync::Arc;

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

use td_ui::atlas::Style as FontStyle;
use td_ui::chrome::{ROW, SELECTED_ROW};
use td_ui::messages::{
    Controller, Error, Event, Key, Message, Outcome, Point, Shown, Side, Target, Tip, Tone,
    COPY_ICON, COPY_LABEL, COPY_TIP, EXCERPT_ROWS, GAP, ICON_CELLS, MAX_LABEL_BYTES, MAX_LINES,
    MAX_PICTURE_BYTES, MAX_PICTURE_ROWS, MAX_SECTIONS, MAX_TEXT_BYTES, MAX_TOTAL_BYTES,
    MIN_COLUMNS, MORE,
};
use td_ui::picture::{Fitted, Picture};
use td_ui::prose::{Faces, Metrics, Size};
use td_ui::raster::{
    Composition, Draw, GlyphStyle, Primitive, Raster, Rect, Scale, Surface, TextFamily, ACCENT,
    BORDER, BUBBLE, CHROME, INACTIVE_SELECTION, INK, LINE_NUMBER, PAPER, SELECTED,
};
use td_ui::rich::{
    Error as RichError, Look, Rich, MAX_BYTES as RICH_MAX_BYTES, MAX_RECORDS as RICH_MAX_RECORDS,
};
use td_ui::window::{Clipboard, Refusal};
use td_ui::{CELL_HEIGHT, CELL_WIDTH};

/// The window's clipboard as a test sees it: every copy recorded, or
/// refused as asked.
#[derive(Default)]
struct Board {
    copies: Vec<String>,
    refuse: Option<Refusal>,
}

impl Clipboard for Board {
    fn available(&self) -> bool {
        true
    }
    fn has_text(&self) -> bool {
        false
    }
    fn pasting(&self) -> bool {
        false
    }
    fn copy(&mut self, text: Arc<str>) -> Result<(), Refusal> {
        if let Some(refusal) = self.refuse {
            return Err(refusal);
        }
        self.copies.push(text.to_string());
        Ok(())
    }
    fn paste(&mut self) -> Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
}

fn surface(scale: u8) -> Surface {
    let s = usize::from(scale);
    Surface::new(640 * s, 400 * s, Scale::new(scale).unwrap()).unwrap()
}

/// A rectangle of `columns` text columns (a cell each side and the
/// scrollbar gutter beside them) and `height` font pixels.
fn rect(scale: u8, columns: u32, height: u32) -> Rect {
    let s = u32::from(scale);
    Rect {
        x: 16 * i64::from(s),
        y: 24 * i64::from(s),
        width: ((columns + 2) * CELL_WIDTH as u32 + 16) * s,
        height: height * s,
    }
}

fn list(scale: u8, columns: u32, height: u32) -> Controller {
    Controller::new(surface(scale), rect(scale, columns, height)).unwrap()
}

fn text(header: &str, body: &str) -> Message {
    Message::new(header).unwrap().text(body).unwrap()
}

/// The shown rows, spelled `H0` (header), `T0.1+`/`T0.1-` (an open or
/// collapsed title), `M0.1` (an excerpt's more row), `G0` (the gap) and
/// the text of a text row.
fn rows(list: &Controller) -> Vec<String> {
    list.shown()
        .map(|(_, shown)| match shown {
            Shown::Header { message } => format!("H{message}"),
            Shown::Title {
                message,
                section,
                collapsed,
            } => format!("T{message}.{section}{}", if collapsed { '-' } else { '+' }),
            Shown::Text { text, .. } => text.to_string(),
            Shown::Image {
                message,
                section,
                row,
                rows,
            } => format!("I{message}.{section}:{row}/{rows}"),
            Shown::More { message, section } => format!("M{message}.{section}"),
            Shown::Gap { message } => format!("G{message}"),
        })
        .collect()
}

/// The rectangle of the `nth` shown text row.
fn text_row(list: &Controller, nth: usize) -> Rect {
    list.shown()
        .filter(|(_, shown)| matches!(shown, Shown::Text { .. }))
        .nth(nth)
        .unwrap()
        .0
}

/// A point inside column `column` of a shown row, just right of its edge.
fn at(row: Rect, column: usize, scale: u8) -> (i64, i64) {
    let s = i64::from(scale);
    (
        row.x + (1 + column as i64) * CELL_WIDTH as i64 * s + s,
        row.y + 2 * s,
    )
}

fn press(
    list: &mut Controller,
    board: &mut Board,
    (x, y): (i64, i64),
    extend: bool,
    at_ms: u64,
) -> Outcome {
    list.event(
        Event::Press {
            x,
            y,
            extend,
            at_ms,
        },
        board,
    )
}

fn release(list: &mut Controller, board: &mut Board, (x, y): (i64, i64), at_ms: u64) -> Outcome {
    list.event(Event::Release { x, y, at_ms }, board)
}

fn key(list: &mut Controller, board: &mut Board, key: Key) -> Outcome {
    list.event(Event::Key { key, repeat: false }, board)
}

#[test]
fn bodies_wrap_to_the_width_at_every_scale() {
    for scale in 1..=4 {
        let mut list = list(scale, 20, 300);
        list.push(text(
            "user",
            "the quick brown fox jumps over the lazy dog\nabcdefghijklmnopqrstuvwxyz",
        ))
        .unwrap();
        assert_eq!(
            rows(&list),
            [
                "H0",
                "the quick brown fox ",
                "jumps over the lazy ",
                "dog",
                "abcdefghijklmnopqrst",
                "uvwxyz",
                "G0"
            ],
            "scale {scale}"
        );
        // Header, text and gap heights, scaled, stacked from the top.
        let rects: Vec<Rect> = list.shown().map(|(rect, _)| rect).collect();
        let s = u32::from(scale);
        assert_eq!(rects[0].y, list.rect().y);
        assert_eq!(rects[0].height, ROW as u32 * s);
        assert_eq!(rects[1].height, CELL_HEIGHT as u32 * s);
        assert_eq!(rects[6].height, GAP as u32 * s);
        for pair in rects.windows(2) {
            assert_eq!(pair[0].y + i64::from(pair[0].height), pair[1].y);
        }
    }
}

#[test]
fn rows_tile_the_text_and_keep_a_word_whole() {
    let mut list = list(1, 20, 300);
    list.push(text("a", "aaaaaaaaaaaaaaaaaaaa bbb")).unwrap();
    list.push(text("b", "")).unwrap();
    list.push(text("c", "x\n")).unwrap();
    list.push(text("d", "one two\tthree")).unwrap();
    assert_eq!(
        rows(&list),
        [
            "H0",
            // The space past the last column stays on its row, unshown.
            "aaaaaaaaaaaaaaaaaaaa ",
            "bbb",
            "G0",
            "H1",
            "",
            "G1",
            "H2",
            "x",
            "",
            "G2",
            "H3",
            "one two\tthree",
            "G3"
        ]
    );
}

#[test]
fn messages_and_titled_sections_collapse_to_one_row() {
    let mut board = Board::default();
    let mut list = list(1, 30, 300);
    list.push(
        Message::new("assistant")
            .unwrap()
            .section("reasoning", "think hard", true)
            .unwrap()
            .text("the answer")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rows(&list), ["H0", "T0.0-", "the answer", "G0"]);
    // Hidden text is not selected.
    key(&mut list, &mut board, Key::SelectAll);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("the answer"));
    // A press on the title row opens it.
    let title = list.shown().nth(1).unwrap().0;
    assert_eq!(
        press(&mut list, &mut board, (title.x + 40, title.y + 2), false, 0),
        Outcome::Changed
    );
    assert_eq!(
        rows(&list),
        ["H0", "T0.0+", "think hard", "the answer", "G0"]
    );
    key(&mut list, &mut board, Key::SelectAll);
    assert_eq!(
        list.selected_text().unwrap().as_deref(),
        Some("think hard\n\nthe answer")
    );
    // The header's mark collapses the message to its header row.
    let header = list.shown().next().unwrap().0;
    assert_eq!(
        press(
            &mut list,
            &mut board,
            (header.x + 10, header.y + 5),
            false,
            0
        ),
        Outcome::Changed
    );
    assert_eq!(rows(&list), ["H0", "G0"]);
    assert!(list.message(0).unwrap().is_collapsed());
    assert_eq!(list.focused_message(), Some(0));
    // Toggle opens the focused message again; an untitled section has no
    // title to collapse.
    assert_eq!(key(&mut list, &mut board, Key::Toggle), Outcome::Changed);
    assert_eq!(
        rows(&list),
        ["H0", "T0.0+", "think hard", "the answer", "G0"]
    );
    assert_eq!(
        list.set_section_collapsed(0, 1, true),
        Err(Error::NoSection)
    );
    assert_eq!(list.set_section_collapsed(0, 0, true), Ok(true));
    assert_eq!(list.set_section_collapsed(0, 0, true), Ok(false));
    assert_eq!(rows(&list), ["H0", "T0.0-", "the answer", "G0"]);
    // A repeated Toggle does nothing.
    assert_eq!(
        list.event(
            Event::Key {
                key: Key::Toggle,
                repeat: true
            },
            &mut board
        ),
        Outcome::Consumed
    );
}

/// Thirty one-line messages: each a header, a text row and a gap, 56 font
/// pixels, four and a bit to a 240-pixel view.
fn long(scale: u8) -> Controller {
    let mut list = list(scale, 30, 240);
    for n in 0..30 {
        list.push(text("user", &format!("line {n}"))).unwrap();
    }
    list
}

fn first(list: &Controller) -> String {
    rows(list).into_iter().next().unwrap()
}

#[test]
fn the_list_scrolls_pages_and_follows_its_end() {
    for scale in 1..=4 {
        let mut board = Board::default();
        let mut list = long(scale);
        // Following, the last message ends the view.
        assert!(list.following());
        assert_eq!(rows(&list).last().unwrap(), "G29");
        assert_eq!(rows(&list).len(), 13);
        assert_eq!(key(&mut list, &mut board, Key::End), Outcome::Consumed);
        assert_eq!(key(&mut list, &mut board, Key::Home), Outcome::Changed);
        assert!(!list.following());
        assert_eq!(first(&list), "H0");
        assert_eq!(key(&mut list, &mut board, Key::Up), Outcome::Consumed);
        assert_eq!(key(&mut list, &mut board, Key::Down), Outcome::Changed);
        assert_eq!(first(&list), "line 0");
        // A page moves to the first row the view did not hold whole.
        key(&mut list, &mut board, Key::PageDown);
        assert_eq!(first(&list), "G4");
        key(&mut list, &mut board, Key::PageUp);
        assert_eq!(first(&list), "line 0");
        list.event(Event::Wheel { rows: 4 }, &mut board);
        assert_eq!(first(&list), "G1");
        list.event(Event::Wheel { rows: -2 }, &mut board);
        assert_eq!(first(&list), "H1");
        // A message arriving while scrolled back leaves the view alone.
        list.push(text("user", "line 30")).unwrap();
        assert_eq!(first(&list), "H1");
        assert!(!list.following());
        // Back at the end, the view follows what arrives.
        assert_eq!(key(&mut list, &mut board, Key::End), Outcome::Changed);
        assert!(list.following());
        list.push(text("user", "line 31")).unwrap();
        assert_eq!(rows(&list).last().unwrap(), "G31");
        list.append(31, 0, "\nand more").unwrap();
        assert_eq!(rows(&list).last().unwrap(), "G31");
        assert_eq!(rows(&list)[rows(&list).len() - 2], "and more");
    }
}

#[test]
fn a_resize_keeps_the_first_shown_row() {
    let mut board = Board::default();
    let mut list = long(1);
    key(&mut list, &mut board, Key::Home);
    for _ in 0..7 {
        key(&mut list, &mut board, Key::Down);
    }
    assert_eq!(first(&list), "line 2");
    list.resize(surface(2), rect(2, 24, 200)).unwrap();
    assert_eq!(first(&list), "line 2");
    list.resize(surface(1), rect(1, 40, 240)).unwrap();
    assert_eq!(first(&list), "line 2");
    // Dropping older messages keeps the row in view under its new index.
    list.remove_first(1);
    assert_eq!(first(&list), "line 2");
    assert_eq!(list.len(), 29);
    list.remove_first(5);
    assert_eq!(first(&list), "H0");
    assert_eq!(rows(&list)[1], "line 6");
}

#[test]
fn a_drag_past_the_view_scrolls_it_a_row_a_motion() {
    let mut board = Board::default();
    let mut list = long(1);
    key(&mut list, &mut board, Key::Home);
    let start = at(text_row(&list, 0), 0, 1);
    press(&mut list, &mut board, start, false, 0);
    let below = list.rect().y + i64::from(list.rect().height) + 5;
    for _ in 0..4 {
        assert_eq!(
            list.event(Event::Move { x: 0, y: below }, &mut board),
            Outcome::Changed
        );
    }
    assert_eq!(first(&list), "line 1");
    // The head at the first shown row's start, the second message's...
    list.event(
        Event::Move {
            x: 0,
            y: list.rect().y,
        },
        &mut board,
    );
    // ...is its header's point too, so a scroll up to the header moves
    // the view and not the head, and still asks for a repaint.
    let head = list.selection().unwrap().1;
    let above = list.rect().y - 5;
    assert_eq!(
        list.event(Event::Move { x: 0, y: above }, &mut board),
        Outcome::Changed
    );
    assert_eq!(first(&list), "H1");
    assert_eq!(list.selection().unwrap().1, head);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("line 0"));
    list.event(Event::Move { x: 0, y: above }, &mut board);
    assert_eq!(first(&list), "G0");
    list.event(Event::Cancel, &mut board);
    assert_eq!(
        list.event(Event::Move { x: 0, y: below }, &mut board),
        Outcome::Ignored
    );
}

#[test]
fn moving_between_messages_focuses_and_reveals_them() {
    let mut board = Board::default();
    let mut list = long(1);
    key(&mut list, &mut board, Key::Home);
    assert_eq!(
        key(&mut list, &mut board, Key::NextMessage),
        Outcome::Changed
    );
    assert_eq!(list.focused_message(), Some(0));
    for _ in 0..6 {
        key(&mut list, &mut board, Key::NextMessage);
    }
    assert_eq!(list.focused_message(), Some(6));
    assert!(rows(&list).contains(&"H6".to_string()));
    key(&mut list, &mut board, Key::Home);
    key(&mut list, &mut board, Key::PreviousMessage);
    assert_eq!(list.focused_message(), Some(5));
    assert_eq!(first(&list), "H5");
    // Toggle folds the focused message and shows its header too.
    key(&mut list, &mut board, Key::End);
    assert!(!rows(&list).contains(&"H5".to_string()));
    assert_eq!(key(&mut list, &mut board, Key::Toggle), Outcome::Changed);
    assert!(list.message(5).unwrap().is_collapsed());
    assert_eq!(first(&list), "H5");
}

/// A user message and an assistant message with a status and a verdict.
fn pair(scale: u8) -> Controller {
    let mut list = list(scale, 50, 300);
    list.push(text("user", "alpha beta")).unwrap();
    list.push(
        Message::new("assistant")
            .unwrap()
            .text("gamma delta")
            .unwrap()
            .status("done", Tone::Neutral)
            .unwrap()
            .verdict("allowed", Tone::Good)
            .unwrap(),
    )
    .unwrap();
    list
}

#[test]
fn a_drag_selects_across_messages_without_their_chrome() {
    for scale in 1..=4 {
        let mut board = Board::default();
        let mut list = pair(scale);
        let from = at(text_row(&list, 0), 6, scale);
        let to = at(text_row(&list, 1), 6, scale);
        assert_eq!(
            press(&mut list, &mut board, from, false, 0),
            Outcome::Changed
        );
        // The drag passes over the second message's header.
        let header = list.shown().nth(3).unwrap().0;
        list.event(
            Event::Move {
                x: from.0,
                y: header.y + 3,
            },
            &mut board,
        );
        assert_eq!(
            list.selected_text().unwrap().as_deref(),
            Some("beta"),
            "a header is its message's start"
        );
        list.event(Event::Move { x: to.0, y: to.1 }, &mut board);
        assert_eq!(release(&mut list, &mut board, to, 10), Outcome::Consumed);
        assert_eq!(
            list.selection(),
            Some((
                Point {
                    message: 0,
                    section: 0,
                    byte: 6
                },
                Point {
                    message: 1,
                    section: 0,
                    byte: 6
                }
            ))
        );
        assert_eq!(key(&mut list, &mut board, Key::Copy), Outcome::Copied);
        assert_eq!(board.copies, ["beta\n\ngamma "]);
        // A drag past the view's foot runs to the text's end.
        press(&mut list, &mut board, from, false, 2000);
        list.event(Event::Move { x: 0, y: i64::MAX }, &mut board);
        assert_eq!(
            list.selected_text().unwrap().as_deref(),
            Some("beta\n\ngamma delta")
        );
    }
}

#[test]
fn shift_extends_the_selection_from_its_anchor() {
    let mut board = Board::default();
    let mut list = pair(1);
    let start = at(text_row(&list, 0), 0, 1);
    press(&mut list, &mut board, start, false, 0);
    release(&mut list, &mut board, start, 5);
    let end = at(text_row(&list, 1), 5, 1);
    assert_eq!(
        press(&mut list, &mut board, end, true, 2000),
        Outcome::Changed
    );
    release(&mut list, &mut board, end, 2010);
    assert_eq!(
        list.selected_text().unwrap().as_deref(),
        Some("alpha beta\n\ngamma")
    );
    // Shift again moves the head, not the anchor.
    let back = at(text_row(&list, 0), 6, 1);
    press(&mut list, &mut board, back, true, 4000);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("alpha "));
}

#[test]
fn a_double_click_selects_a_word() {
    let mut board = Board::default();
    let mut list = pair(2);
    let beta = at(text_row(&list, 0), 7, 2);
    press(&mut list, &mut board, beta, false, 1000);
    release(&mut list, &mut board, beta, 1050);
    assert_eq!(
        press(&mut list, &mut board, (beta.0 + 3, beta.1), false, 1300),
        Outcome::Changed
    );
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("beta"));
    // Its drag does not undo the word, and the third press is a first.
    list.event(Event::Move { x: 0, y: 0 }, &mut board);
    release(&mut list, &mut board, beta, 1350);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("beta"));
    press(&mut list, &mut board, beta, false, 1400);
    assert_eq!(list.selected_text().unwrap(), None);
    release(&mut list, &mut board, beta, 1410);
    // Too slow, or too far, is two single clicks.
    press(&mut list, &mut board, beta, false, 2000);
    assert_eq!(list.selected_text().unwrap(), None);
    release(&mut list, &mut board, beta, 2010);
    press(&mut list, &mut board, (beta.0 + 40, beta.1), false, 2100);
    assert_eq!(list.selected_text().unwrap(), None);
    // A word wrapped across rows is selected whole.
    let mut list = crate::list(1, 20, 300);
    list.push(text("user", "see abcdefghijklmnopqrstuvwxyz now"))
        .unwrap();
    let second = at(text_row(&list, 1), 2, 1);
    press(&mut list, &mut board, second, false, 0);
    release(&mut list, &mut board, second, 10);
    press(&mut list, &mut board, second, false, 20);
    assert_eq!(
        list.selected_text().unwrap().as_deref(),
        Some("abcdefghijklmnopqrstuvwxyz")
    );
}

/// A tool block: its arguments, a twenty-line excerpt of its result and
/// the whole result as its copy source, after a reasoned reply.
fn transcript() -> Controller {
    let mut list = list(1, 40, 360);
    list.push(
        Message::new("assistant")
            .unwrap()
            .section("reasoning", "first, look", false)
            .unwrap()
            .text("Reading the file.")
            .unwrap(),
    )
    .unwrap();
    let excerpt: Vec<String> = (0..20).map(|n| format!("row {n}")).collect();
    let whole = format!("{}\nrow 20\nrow 21", excerpt.join("\n"));
    list.push(
        Message::new("tool read_file")
            .unwrap()
            .section("arguments", "{\"path\":\"a.txt\"}", false)
            .unwrap()
            .excerpt("result", &excerpt.join("\n"))
            .unwrap()
            .status("succeeded", Tone::Good)
            .unwrap()
            .verdict("allowed", Tone::Good)
            .unwrap()
            .source(Arc::from(whole))
            .unwrap(),
    )
    .unwrap();
    list
}

#[test]
fn an_excerpt_shows_its_bound_and_chrome_is_never_selected() {
    let mut board = Board::default();
    let mut list = transcript();
    let shown = rows(&list);
    assert_eq!(
        shown,
        [
            "H0",
            "T0.0+",
            "first, look",
            "Reading the file.",
            "G0",
            "H1",
            "T1.0+",
            "{\"path\":\"a.txt\"}",
            "T1.1+",
            "row 0",
            "row 1",
            "row 2",
            "row 3",
            "row 4",
            "row 5",
            "row 6",
            "row 7",
            "M1.1",
            "G1"
        ]
    );
    assert_eq!(EXCERPT_ROWS, 8);
    key(&mut list, &mut board, Key::SelectAll);
    assert_eq!(key(&mut list, &mut board, Key::Copy), Outcome::Copied);
    let copied = board.copies.pop().unwrap();
    assert_eq!(
        copied,
        "first, look\n\nReading the file.\n\n{\"path\":\"a.txt\"}\n\nrow 0\nrow 1\nrow 2\nrow 3\nrow 4\nrow 5\nrow 6\nrow 7"
    );
    for chrome in [
        "assistant",
        "reasoning",
        "tool read_file",
        "arguments",
        "result",
        "succeeded",
        "allowed",
        COPY_LABEL,
        MORE,
        "\u{2713}",
    ] {
        assert!(!copied.contains(chrome), "{chrome} in the copy");
    }
    // A press on a header or a title starts no selection to drag.
    let header = list.shown().nth(5).unwrap().0;
    press(
        &mut list,
        &mut board,
        (header.x + 60, header.y + 4),
        false,
        0,
    );
    assert_eq!(
        list.event(Event::Move { x: 0, y: i64::MAX }, &mut board),
        Outcome::Ignored
    );
    // A drag from the excerpt's last row over its more row and the gap
    // ends at the shown text.
    let last = at(text_row(&list, 10), 4, 1);
    press(&mut list, &mut board, last, false, 3000);
    list.event(Event::Move { x: 0, y: i64::MAX }, &mut board);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("7"));
}

/// A message may carry one action button of its owner's, a cell before
/// its copy button: a press on it is reported for the owner to act on and
/// copies nothing, the copy button still copies, and a message without
/// one has none. A caption is short and one line.
#[test]
fn an_action_button_sits_before_copy_and_is_reported() {
    for scale in 1..=4 {
        let mut board = Board::default();
        let mut list = list(scale, 40, 200);
        list.push(text("assistant", "a reply").action("Debug").unwrap())
            .unwrap();
        list.push(text("user", "a question")).unwrap();
        let action = list.action_button(0).unwrap();
        let copy = list.copy_button(0).unwrap();
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        assert_eq!(action.x + i64::from(action.width) + cell, copy.x);
        assert_eq!((action.y, action.height), (copy.y, copy.height));
        assert_eq!(
            action.width,
            (("Debug".len() + 2) * CELL_WIDTH * usize::from(scale)) as u32
        );
        assert_eq!(
            press(
                &mut list,
                &mut board,
                (action.x + 2, action.y + 2),
                false,
                0
            ),
            Outcome::Action(0)
        );
        assert!(board.copies.is_empty());
        assert_eq!(list.focused_message(), Some(0));
        assert_eq!(
            press(&mut list, &mut board, (copy.x + 2, copy.y + 2), false, 1000),
            Outcome::Copied
        );
        assert!(list.action_button(1).is_none());
        assert!(list.copy_button(1).is_some());
        // Set on a message already shown, and taken away.
        list.set_action(1, Some("Debug")).unwrap();
        let later = list.action_button(1).unwrap();
        assert_eq!(
            press(
                &mut list,
                &mut board,
                (later.x + 2, later.y + 2),
                false,
                2000
            ),
            Outcome::Action(1)
        );
        list.set_action(1, None).unwrap();
        assert!(list.action_button(1).is_none());
        assert!(matches!(
            list.set_action(9, Some("Debug")),
            Err(Error::NoMessage)
        ));
    }
    // At the narrowest layout, a caption that would reach the fold mark
    // is neither drawn nor pressed: a press there folds the message.
    for scale in 1..=4 {
        let mut board = Board::default();
        let mut list = list(scale, MIN_COLUMNS as u32, 200);
        assert!(list.has_layout());
        list.push(text("assistant", "first").action("twelve chars").unwrap())
            .unwrap();
        list.push(text("assistant", "a reply").action("Debug").unwrap())
            .unwrap();
        assert!(list.action_button(0).is_none(), "{scale}");
        let debug = list.action_button(1).unwrap();
        let header = list
            .shown()
            .find(|(_, shown)| matches!(shown, Shown::Header { message: 0 }))
            .unwrap()
            .0;
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        assert!(debug.x >= header.x + 3 * cell, "{scale}");
        let mark = (header.x + cell + 1, header.y + 2);
        assert_eq!(
            press(&mut list, &mut board, mark, false, 0),
            Outcome::Changed
        );
        assert!(!rows(&list).iter().any(|row| row == "first"), "{scale}");
    }
    assert!(matches!(
        Message::new("m").unwrap().action("a caption too long"),
        Err(Error::Limit)
    ));
    assert!(matches!(
        Message::new("m").unwrap().action(""),
        Err(Error::Empty)
    ));
    assert!(matches!(
        Message::new("m").unwrap().action("a\nb"),
        Err(Error::Control)
    ));
}

#[test]
fn every_message_copies_whole_from_its_header_or_its_key() {
    for scale in 1..=4 {
        let mut board = Board::default();
        let mut list = transcript();
        list.resize(surface(scale), {
            let mut r = rect(scale, 40, 380);
            r.y = 8 * i64::from(scale);
            r
        })
        .unwrap();
        // The header's button copies the message's source text: every
        // section whole, at the press.
        let button = list.copy_button(0).unwrap();
        assert_eq!(
            press(
                &mut list,
                &mut board,
                (button.x + 2, button.y + 2),
                false,
                0
            ),
            Outcome::Copied
        );
        assert_eq!(board.copies, ["first, look\n\nReading the file."]);
        assert_eq!(list.focused_message(), Some(0));
        // The release after it is nothing.
        assert_eq!(
            release(&mut list, &mut board, (button.x + 2, button.y + 2), 5),
            Outcome::Ignored
        );
        // The tool block copies its whole result, not the excerpt.
        key(&mut list, &mut board, Key::NextMessage);
        assert_eq!(
            key(&mut list, &mut board, Key::CopyMessage),
            Outcome::Copied
        );
        let whole = board.copies.pop().unwrap();
        assert!(whole.ends_with("row 19\nrow 20\nrow 21"));
        assert_eq!(whole.lines().count(), 22);
        assert_eq!(&*list.message_text(1).unwrap(), whole);
        // A collapsed message copies whole as well.
        list.set_collapsed(0, true).unwrap();
        assert_eq!(
            &*list.message_text(0).unwrap(),
            "first, look\n\nReading the file."
        );
    }
}

#[test]
fn copies_are_refused_or_empty_as_the_clipboard_and_selection_say() {
    let mut board = Board::default();
    let mut list = pair(1);
    assert_eq!(
        key(&mut list, &mut board, Key::Copy),
        Outcome::NothingToCopy
    );
    assert_eq!(
        key(&mut list, &mut board, Key::CopyMessage),
        Outcome::NothingToCopy
    );
    let start = at(text_row(&list, 0), 0, 1);
    press(&mut list, &mut board, start, false, 0);
    release(&mut list, &mut board, start, 5);
    assert_eq!(
        key(&mut list, &mut board, Key::Copy),
        Outcome::NothingToCopy
    );
    key(&mut list, &mut board, Key::SelectAll);
    board.refuse = Some(Refusal::NoSerial);
    assert_eq!(
        key(&mut list, &mut board, Key::Copy),
        Outcome::Refused(Refusal::NoSerial)
    );
    board.refuse = None;
    // A repeat never copies.
    assert_eq!(
        list.event(
            Event::Key {
                key: Key::Copy,
                repeat: true
            },
            &mut board
        ),
        Outcome::Consumed
    );
    assert!(board.copies.is_empty());
    assert_eq!(Key::from_chord("C-c"), Some(Key::Copy));
    assert_eq!(Key::from_chord("C-S-c"), Some(Key::CopyMessage));
    assert_eq!(Key::from_chord("C-a"), Some(Key::SelectAll));
    assert_eq!(Key::from_chord("PageDown"), Some(Key::PageDown));
    assert_eq!(Key::from_chord("x"), None);
}

#[test]
fn streaming_text_keeps_the_selection() {
    let mut board = Board::default();
    let mut list = pair(1);
    key(&mut list, &mut board, Key::SelectAll);
    list.append(1, 0, " epsilon").unwrap();
    assert_eq!(
        list.selected_text().unwrap().as_deref(),
        Some("alpha beta\n\ngamma delta")
    );
    assert_eq!(rows(&list)[4], "gamma delta epsilon");
    list.set_status(1, Some(("failed", Tone::Bad))).unwrap();
    list.set_verdict(1, None).unwrap();
    // Replacing a message the selection reaches clears it.
    list.replace(1, text("assistant", "new")).unwrap();
    assert_eq!(list.selection(), None);
    assert_eq!(list.append(2, 0, "x"), Err(Error::NoMessage));
    assert_eq!(list.append(1, 1, "x"), Err(Error::NoSection));
}

#[test]
fn messages_and_the_list_are_bounded() {
    assert_eq!(Message::new("").unwrap_err(), Error::Empty);
    assert_eq!(Message::new("a\tb").unwrap_err(), Error::Control);
    assert_eq!(
        Message::new(&"a".repeat(MAX_LABEL_BYTES + 1)).unwrap_err(),
        Error::Limit
    );
    assert!(Message::new(&"a".repeat(MAX_LABEL_BYTES)).is_ok());
    let big = "a".repeat(MAX_TEXT_BYTES);
    assert!(Message::new("m").unwrap().text(&big).is_ok());
    assert_eq!(
        Message::new("m")
            .unwrap()
            .text(&format!("{big}a"))
            .unwrap_err(),
        Error::Limit
    );
    assert_eq!(
        Message::new("m")
            .unwrap()
            .source(Arc::from(format!("{big}a")))
            .unwrap_err(),
        Error::Limit
    );
    let mut message = Message::new("m").unwrap();
    for _ in 0..MAX_SECTIONS {
        message = message.text("x").unwrap();
    }
    assert_eq!(message.text("x").unwrap_err(), Error::Limit);
    assert_eq!(
        Message::new("m")
            .unwrap()
            .status("", Tone::Good)
            .unwrap_err(),
        Error::Empty
    );
    assert_eq!(
        Message::new("m")
            .unwrap()
            .section("t\n", "x", false)
            .unwrap_err(),
        Error::Control
    );
    // The whole list's text is bounded, and freed when messages go.
    let mut list = list(1, 60, 300);
    let full = MAX_TOTAL_BYTES / MAX_TEXT_BYTES;
    for _ in 0..full - 1 {
        list.push(Message::new("m").unwrap().text(&big).unwrap())
            .unwrap();
    }
    assert_eq!(
        list.push(Message::new("m").unwrap().text(&big).unwrap()),
        Err(Error::Limit)
    );
    assert_eq!(list.len(), full - 1);
    list.push(text("m", "small")).unwrap();
    assert_eq!(list.append(0, 0, "a"), Err(Error::Limit));
    let before = list.storage_bytes();
    list.remove_first(1);
    assert_eq!(list.storage_bytes(), before - MAX_TEXT_BYTES - 1);
    list.append(0, 0, "").unwrap();
}

#[test]
fn a_rectangle_too_small_lays_nothing_out_until_one_holds_it() {
    let mut board = Board::default();
    let tiny = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    let mut list = Controller::new(surface(1), tiny).unwrap();
    list.push(text("user", "hello")).unwrap();
    assert!(!list.has_layout());
    assert_eq!(list.shown().count(), 0);
    let mut draws = 0;
    list.emit(surface(1).bounds(), &mut |_| draws += 1);
    assert_eq!(draws, 0);
    assert_eq!(
        press(&mut list, &mut board, (5, 5), false, 0),
        Outcome::Ignored
    );
    list.resize(surface(1), rect(1, 30, 200)).unwrap();
    assert!(list.has_layout());
    assert_eq!(rows(&list), ["H0", "hello", "G0"]);
    let outside = Rect {
        x: 600,
        ..rect(1, 30, 200)
    };
    assert_eq!(list.resize(surface(1), outside), Err(Error::InvalidRect));
    assert!(!list.has_layout());
    assert_eq!(
        Controller::new(surface(1), outside).unwrap_err(),
        Error::InvalidRect
    );
}

struct Scene<'a> {
    surface: Surface,
    list: &'a Controller,
}

impl Composition for Scene<'_> {
    fn surface(&self) -> Surface {
        self.surface
    }
    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        self.list.emit(damage, sink)
    }
    fn picture(&self, id: u64, with: &mut dyn FnMut(&Fitted)) {
        self.list.picture(&UNLIMITED, id, with)
    }
}

#[test]
fn the_draw_stream_stays_inside_and_names_the_chrome() {
    for scale in 1..=4 {
        let surface = surface(scale);
        let list = pair(scale);
        let mut draws = Vec::new();
        list.emit(surface.bounds(), &mut |draw| draws.push(draw));
        let bounds = list.rect();
        let glyphs: String = draws
            .iter()
            .filter_map(|draw| match draw.primitive {
                Primitive::Glyph { scalar, .. } => Some(scalar),
                _ => None,
            })
            .collect();
        for draw in &draws {
            assert_eq!(draw.clip.intersection(bounds), Some(draw.clip));
        }
        for expected in [
            "user",
            "assistant",
            "done",
            "\u{2713} allowed",
            "alpha beta",
            "Copy",
        ] {
            assert!(glyphs.contains(expected), "{expected} at scale {scale}");
        }
        // The body's first glyph sits a cell into its row, in ink on paper.
        let row = text_row(&list, 0);
        let s = i64::from(scale);
        assert!(draws.iter().any(|draw| draw.primitive
            == Primitive::Glyph {
                x: row.x + CELL_WIDTH as i64 * s,
                y: row.y,
                scalar: 'a',
                style: td_ui::raster::GlyphStyle::medium(INK, PAPER),
            }));
        // Damage off the list paints nothing.
        let mut none = 0;
        list.emit(
            Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            &mut |_| none += 1,
        );
        assert_eq!(none, 0);
    }
}

fn pixel(buffer: &[u8], surface: Surface, x: i64, y: i64) -> u32 {
    let at = (y as usize * surface.width + x as usize) * 4;
    u32::from_le_bytes(buffer[at..at + 4].try_into().unwrap()) & 0xffffff
}

#[test]
fn pixels_land_inside_the_list_and_partial_repaints_match() {
    let font = td_ui::font::pinned().unwrap();
    for scale in 1..=4 {
        let s = i64::from(scale);
        let surface = surface(scale);
        let mut board = Board::default();
        let mut list = pair(scale);
        // Select "beta" in the focused list and focus the second message.
        let from = at(text_row(&list, 0), 6, scale);
        let to = at(text_row(&list, 0), 10, scale);
        press(&mut list, &mut board, from, false, 0);
        release(&mut list, &mut board, to, 5);
        list.event(Event::Focus(true), &mut board);
        key(&mut list, &mut board, Key::NextMessage);
        let paint = |list: &Controller, damage: Rect| {
            let mut buffer = vec![0x7a; surface.width * surface.height * 4];
            let scene = Scene { surface, list };
            Raster::new(&mut buffer, &font, surface, surface.width * 4)
                .unwrap()
                .paint(&scene, damage)
                .unwrap();
            buffer
        };
        let whole = paint(&list, surface.bounds());
        let bounds = list.rect();
        for y in 0..surface.height as i64 {
            for x in 0..surface.width as i64 {
                if !bounds.contains(x, y) {
                    assert_eq!(pixel(&whole, surface, x, y), 0x7a7a7a);
                }
            }
        }
        let shown: Vec<(Rect, Shown)> = list.shown().collect();
        let (first_header, second_header) = (shown[0].0, shown[3].0);
        // Each header has a rule on top, then its ground: chrome, or the
        // focused message's highlight.
        assert_eq!(
            pixel(&whole, surface, first_header.x + 2, first_header.y),
            BORDER
        );
        assert_eq!(
            pixel(&whole, surface, first_header.x + 2, first_header.y + 2 * s),
            CHROME
        );
        assert_eq!(
            pixel(
                &whole,
                surface,
                second_header.x + 2,
                second_header.y + 2 * s
            ),
            SELECTED_ROW & 0xffffff
        );
        // The copy button's bezel.
        let button = list.copy_button(0).unwrap();
        assert_eq!(pixel(&whole, surface, button.x, button.y), BORDER);
        // The selected cells' ground, under a focused list, and paper
        // beside them.
        let row = text_row(&list, 0);
        let cell = CELL_WIDTH as i64 * s;
        assert_eq!(pixel(&whole, surface, row.x + 7 * cell, row.y), SELECTED);
        assert_eq!(pixel(&whole, surface, row.x + 12 * cell, row.y), PAPER);
        // Unfocused, the selection greys.
        list.event(Event::Focus(false), &mut board);
        let unfocused = paint(&list, surface.bounds());
        assert_eq!(
            pixel(&unfocused, surface, row.x + 7 * cell, row.y),
            INACTIVE_SELECTION
        );
        // A partial repaint equals the whole inside its damage and leaves
        // everything else.
        let damage = Rect {
            x: row.x + 3 * s,
            y: first_header.y + 5 * s,
            width: 90 * scale as u32,
            height: 40 * scale as u32,
        };
        let partial = paint(&list, damage);
        for y in 0..surface.height as i64 {
            for x in 0..surface.width as i64 {
                let expected = if damage.contains(x, y) {
                    pixel(&unfocused, surface, x, y)
                } else {
                    0x7a7a7a
                };
                assert_eq!(pixel(&partial, surface, x, y), expected, "({x}, {y})");
            }
        }
    }
}

/// Each shown text row's start, length and rectangle in a one-section
/// message's text: rows tile it, a newline after a row belonging to none.
fn starts(list: &Controller, text: &str) -> Vec<(usize, usize, Rect)> {
    let mut at = 0;
    list.shown()
        .filter_map(|(rect, shown)| match shown {
            Shown::Text { text: row, .. } => Some((rect, row.len())),
            _ => None,
        })
        .map(|(rect, len)| {
            let start = at;
            at += len;
            if text.as_bytes().get(at) == Some(&b'\n') {
                at += 1;
            }
            (start, len, rect)
        })
        .collect()
}

#[test]
fn a_selection_copies_exactly_the_source_between_its_ends() {
    let text = "\nalpha\n\nbeta gamma delta epsilon\n";
    let mut board = Board::default();
    let mut list = list(1, 16, 300);
    list.push(text_message(text)).unwrap();
    assert_eq!(
        rows(&list),
        [
            "H0",
            "",
            "alpha",
            "",
            "beta gamma delta ",
            "epsilon",
            "",
            "G0"
        ]
    );
    let shown = starts(&list, text);
    // Every press and drag between two places of the shown rows, the
    // empty rows and the ends of rows among them; a row's unshown space
    // past the sixteenth column is no place a press reaches.
    let mut at_ms = 0;
    for &(start, len, rect) in &shown {
        for column in 0..=len.min(16) {
            for &(to_start, to_len, to_rect) in &shown {
                for to_column in 0..=to_len.min(16) {
                    at_ms += 1000;
                    press(&mut list, &mut board, at(rect, column, 1), false, at_ms);
                    let (x, y) = at(to_rect, to_column, 1);
                    list.event(Event::Move { x, y }, &mut board);
                    release(&mut list, &mut board, (x, y), at_ms + 1);
                    let (a, b) = (start + column, to_start + to_column);
                    let expected = &text[a.min(b)..a.max(b)];
                    assert_eq!(
                        list.selected_text().unwrap().as_deref(),
                        (!expected.is_empty()).then_some(expected),
                        "{a}..{b}"
                    );
                }
            }
        }
    }
    key(&mut list, &mut board, Key::SelectAll);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some(text));
    // Across messages: from the first's last row end nothing of it, from
    // within its last line that line's rest, its newline and a blank line.
    list.push(text_message("b")).unwrap();
    let last = shown.last().unwrap().2;
    let b = text_row(&list, shown.len());
    press(&mut list, &mut board, at(last, 0, 1), false, at_ms + 5000);
    list.event(
        Event::Move {
            x: at(b, 1, 1).0,
            y: b.y + 2,
        },
        &mut board,
    );
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("b"));
    let epsilon = shown[4].2;
    press(
        &mut list,
        &mut board,
        at(epsilon, 7, 1),
        false,
        at_ms + 10000,
    );
    list.event(
        Event::Move {
            x: at(b, 1, 1).0,
            y: b.y + 2,
        },
        &mut board,
    );
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("\n\n\nb"));
}

#[test]
fn an_empty_section_inside_a_selection_keeps_its_place() {
    let mut board = Board::default();
    let mut list = list(1, 30, 300);
    list.push(
        Message::new("user")
            .unwrap()
            .text("a")
            .unwrap()
            .text("")
            .unwrap()
            .text("b")
            .unwrap(),
    )
    .unwrap();
    key(&mut list, &mut board, Key::SelectAll);
    // The same text the whole-message copy gives.
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("a\n\n\n\nb"));
    assert_eq!(&*list.message_text(0).unwrap(), "a\n\n\n\nb");
    // A selection ending at the empty section takes nothing of it.
    let a = at(text_row(&list, 0), 0, 1);
    let empty = at(text_row(&list, 1), 0, 1);
    press(&mut list, &mut board, a, false, 0);
    list.event(
        Event::Move {
            x: empty.0,
            y: empty.1,
        },
        &mut board,
    );
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("a"));
}

fn text_message(body: &str) -> Message {
    text("user", body)
}

#[test]
fn a_space_past_the_last_column_ends_the_text_without_an_empty_row() {
    let mut list = list(1, 20, 300);
    list.push(text_message("aaaaaaaaaaaaaaaaaaaa ")).unwrap();
    list.push(text_message("aaaaaaaaaaaaaaaaaaaa \n")).unwrap();
    assert_eq!(
        rows(&list),
        [
            "H0",
            "aaaaaaaaaaaaaaaaaaaa ",
            "G0",
            "H1",
            "aaaaaaaaaaaaaaaaaaaa ",
            "",
            "G1"
        ]
    );
}

#[test]
fn a_tab_draws_as_a_space_and_another_control_as_the_replacement() {
    let mut list = list(1, 20, 300);
    list.push(text_message("a\u{1b}b\tc")).unwrap();
    let row = text_row(&list, 0);
    let mut glyphs = Vec::new();
    list.emit(row, &mut |draw| {
        if let Primitive::Glyph { scalar, .. } = draw.primitive {
            glyphs.push(scalar);
        }
    });
    assert_eq!(glyphs, ['a', '\u{fffd}', 'b', ' ', 'c']);
}

#[test]
fn the_first_shown_row_survives_a_rectangle_too_small_for_any() {
    let mut board = Board::default();
    let mut list = long(1);
    key(&mut list, &mut board, Key::Home);
    for _ in 0..7 {
        key(&mut list, &mut board, Key::Down);
    }
    let tiny = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    list.resize(surface(1), tiny).unwrap();
    assert!(!list.has_layout());
    list.push(text_message("late")).unwrap();
    list.resize(surface(1), rect(1, 30, 240)).unwrap();
    assert_eq!(first(&list), "line 2");
    assert!(!list.following());
}

#[test]
fn a_view_one_header_tall_shows_the_header_and_not_its_gap_alone() {
    let mut list = list(1, 30, ROW as u32);
    list.push(text_message("x").collapsed(true)).unwrap();
    assert_eq!(rows(&list), ["H0"]);
    assert!(list.following());
    list.push(text_message("y").collapsed(true)).unwrap();
    assert_eq!(rows(&list), ["H1"]);
}

#[test]
fn a_trim_is_never_refused_and_lays_out_what_fits() {
    let tiny = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    let mut list = Controller::new(surface(1), tiny).unwrap();
    let lines = "\n".repeat(400_000);
    for _ in 0..3 {
        list.push(text_message(&lines)).unwrap();
    }
    assert_eq!(list.resize(surface(1), rect(1, 30, 200)), Err(Error::Limit));
    assert!(!list.has_layout());
    list.remove_first(1);
    assert_eq!(list.len(), 2);
    assert!(list.has_layout());
    // A list that lays out stays laid out through a trim.
    list.remove_first(1);
    assert_eq!(list.len(), 1);
    assert!(list.has_layout());
}

#[test]
fn layout_rows_are_bounded_and_a_refused_edit_leaves_the_list() {
    let mut list = list(1, 30, 200);
    assert_eq!(
        list.push(text_message(&"\n".repeat(MAX_LINES))),
        Err(Error::Limit)
    );
    assert!(list.is_empty());
    assert_eq!(list.storage_bytes(), 0);
    list.push(text_message(&"\n".repeat(MAX_LINES - 10)))
        .unwrap();
    let bytes = list.storage_bytes();
    assert_eq!(list.append(0, 0, &"\n".repeat(20)), Err(Error::Limit));
    assert_eq!(
        list.message(0).unwrap().section_text(0).unwrap().len(),
        MAX_LINES - 10
    );
    assert_eq!(list.storage_bytes(), bytes);
    list.append(0, 0, "\n\n\n").unwrap();
    assert_eq!(list.storage_bytes(), bytes + 3);
}

#[test]
fn copies_past_the_clipboard_ceiling_are_refused_as_too_long() {
    let mut board = Board::default();
    let mut list = list(1, 30, 200);
    let big = "a".repeat(MAX_TEXT_BYTES);
    list.push(
        Message::new("assistant")
            .unwrap()
            .text(&big)
            .unwrap()
            .text(&big)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list.message_text(0), Err(Error::Limit));
    key(&mut list, &mut board, Key::NextMessage);
    assert_eq!(
        key(&mut list, &mut board, Key::CopyMessage),
        Outcome::Refused(Refusal::TooLong)
    );
    key(&mut list, &mut board, Key::SelectAll);
    assert_eq!(
        key(&mut list, &mut board, Key::Copy),
        Outcome::Refused(Refusal::TooLong)
    );
    assert!(board.copies.is_empty());
}

#[test]
fn a_double_click_past_a_row_or_into_hidden_text_takes_no_more() {
    let mut board = Board::default();
    let mut list = list(1, 20, 360);
    list.push(text_message("aaaa bbbbbbbbbbbbbbbbbbbb"))
        .unwrap();
    assert_eq!(rows(&list)[1..3], ["aaaa ", "bbbbbbbbbbbbbbbbbbbb"]);
    let past = at(text_row(&list, 0), 12, 1);
    press(&mut list, &mut board, past, false, 0);
    release(&mut list, &mut board, past, 10);
    press(&mut list, &mut board, past, false, 20);
    assert_eq!(list.selected_text().unwrap(), None);
    release(&mut list, &mut board, past, 30);
    // An excerpt's last shown row holds the start of a word it hides the
    // rest of; the word stops at the shown text.
    let hidden = format!("{}{}", "x\n".repeat(EXCERPT_ROWS - 1), "w".repeat(24));
    list.push(
        Message::new("tool")
            .unwrap()
            .excerpt("result", &hidden)
            .unwrap(),
    )
    .unwrap();
    let last = text_row(&list, 2 + EXCERPT_ROWS - 1);
    let word = at(last, 2, 1);
    press(&mut list, &mut board, word, false, 1000);
    release(&mut list, &mut board, word, 1010);
    press(&mut list, &mut board, word, false, 1020);
    assert_eq!(
        list.selected_text().unwrap().as_deref(),
        Some("w".repeat(20).as_str())
    );
    // The word's end is the shown text's end, not the hidden word's.
    let shown_end = 2 * (EXCERPT_ROWS - 1) + 20;
    assert_eq!(
        list.selection(),
        Some((
            Point {
                message: 1,
                section: 0,
                byte: 2 * (EXCERPT_ROWS - 1)
            },
            Point {
                message: 1,
                section: 0,
                byte: shown_end
            }
        ))
    );
}

#[test]
fn a_fold_at_the_end_keeps_the_pressed_row_shown() {
    let mut board = Board::default();
    let mut list = list(1, 30, 120);
    let reasoning: Vec<String> = (0..40).map(|n| format!("r{n}")).collect();
    list.push(text_message("question")).unwrap();
    list.push(
        Message::new("assistant")
            .unwrap()
            .section("reasoning", &reasoning.join("\n"), true)
            .unwrap()
            .text("answer")
            .unwrap(),
    )
    .unwrap();
    assert!(list.following());
    let title = |list: &Controller| {
        list.shown()
            .find(|(_, shown)| matches!(shown, Shown::Title { .. }))
            .map(|(rect, _)| rect)
    };
    let shut = title(&list).unwrap();
    assert_eq!(
        press(&mut list, &mut board, (shut.x + 40, shut.y + 2), false, 0),
        Outcome::Changed
    );
    assert_eq!(title(&list).unwrap().y, shut.y);
    assert!(rows(&list).contains(&"r0".to_string()));
    assert!(!list.following());
}

#[test]
fn streamed_text_lays_out_as_the_whole_text_would() {
    let mut board = Board::default();
    let reply = "lorem ipsum dolor sit amet, consectetur\nadipiscing elit, sed do eiusmod tempor incididunt ut labore\n\net dolore magna aliqua   ut enim";
    let result: String = (0..14)
        .map(|n| format!("out {n} \u{e9}t\u{e9}\n"))
        .collect();
    // A reply, a tool's excerpt, and reasoning streamed into the first of
    // two sections, so the re-wrap passes a later titled section to find
    // its row.
    let build = |reply: &str, result: &str, reasoning: &str| {
        let mut list = crate::list(1, 18, 360);
        list.push(text_message(reply)).unwrap();
        list.push(
            Message::new("tool")
                .unwrap()
                .excerpt("result", result)
                .unwrap(),
        )
        .unwrap();
        list.push(
            Message::new("assistant")
                .unwrap()
                .section("reasoning", reasoning, false)
                .unwrap()
                .section("then", "so it is", false)
                .unwrap(),
        )
        .unwrap();
        list
    };
    let mut list = build("", "", "");
    let chunks = |text: &str| -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars.chunks(3).map(|c| c.iter().collect()).collect()
    };
    let (a, b) = (chunks(reply), chunks(&result));
    let mut shown = (String::new(), String::new(), String::new());
    for step in 0..a.len().max(b.len()) {
        if let Some(chunk) = a.get(step) {
            list.append(0, 0, chunk).unwrap();
            shown.0.push_str(chunk);
            list.append(2, 0, chunk).unwrap();
            shown.2.push_str(chunk);
        }
        if let Some(chunk) = b.get(step) {
            list.append(1, 0, chunk).unwrap();
            shown.1.push_str(chunk);
        }
        let mut whole = build(&shown.0, &shown.1, &shown.2);
        assert_eq!(rows(&list), rows(&whole), "end, step {step}");
        key(&mut list, &mut board, Key::Home);
        key(&mut whole, &mut board, Key::Home);
        assert_eq!(rows(&list), rows(&whole), "start, step {step}");
        key(&mut list, &mut board, Key::End);
    }
}

#[test]
fn a_trim_moves_the_selection_and_focus_with_their_messages() {
    let mut board = Board::default();
    let mut list = pair(1);
    list.push(text("user", "zeta eta")).unwrap();
    let from = at(text_row(&list, 1), 6, 1);
    let to = at(text_row(&list, 2), 4, 1);
    press(&mut list, &mut board, from, false, 0);
    list.event(Event::Move { x: to.0, y: to.1 }, &mut board);
    release(&mut list, &mut board, to, 5);
    assert_eq!(list.focused_message(), Some(1));
    let before = list.selected_text().unwrap();
    assert_eq!(before.as_deref(), Some("delta\n\nzeta"));
    list.remove_first(1);
    assert_eq!(list.focused_message(), Some(0));
    assert_eq!(list.selected_text().unwrap(), before);
    assert_eq!(list.selection().unwrap().0.message, 0);
    list.remove_first(1);
    assert_eq!(list.focused_message(), None);
    assert_eq!(list.selection(), None);
}

#[test]
fn the_scrollbar_thumb_tracks_the_view() {
    let mut board = Board::default();
    let thumb = |list: &Controller| {
        let rect = list.rect();
        let gutter = rect.x + i64::from(rect.width) - 16;
        let mut found = None;
        list.emit(rect, &mut |draw| {
            if let Primitive::Fill { rect: fill, color } = draw.primitive {
                if fill.x == gutter {
                    found = Some((fill, color));
                }
            }
        });
        found.unwrap()
    };
    let mut list = long(1);
    let rect = list.rect();
    let (end, color) = thumb(&list);
    assert_eq!(color, LINE_NUMBER);
    assert_eq!(
        end.y + i64::from(end.height),
        rect.y + i64::from(rect.height)
    );
    key(&mut list, &mut board, Key::Home);
    let (start, _) = thumb(&list);
    assert_eq!(start.y, rect.y);
    assert_eq!(start.height, end.height);
    let still = pair(1);
    let (whole, color) = thumb(&still);
    assert_eq!(color, BORDER);
    assert_eq!(whole.height, still.rect().height);
}

/// At any height and scale the thumb at the end is the end: grabbed it
/// stays, and dragged up and back down the list follows again, rows
/// that came meanwhile included.
#[test]
fn the_scrollbars_end_is_the_last_page_at_any_height() {
    let mut board = Board::default();
    for scale in 1..=3u8 {
        for height in [230, 239, 250, 260] {
            let mut list = list(scale, 30, height);
            for n in 0..30 {
                list.push(text("user", &format!("line {n}"))).unwrap();
            }
            let rect = list.rect();
            let s = i64::from(scale);
            let x = rect.x + i64::from(rect.width) - 10 * s;
            let foot = rect.y + i64::from(rect.height) - 1;
            assert!(list.following());
            let at = format!("scale {scale}, height {height}");
            assert_eq!(
                press(&mut list, &mut board, (x, foot), false, 0),
                Outcome::Consumed,
                "{at}"
            );
            assert!(list.following(), "{at}");
            list.event(Event::Move { x, y: rect.y }, &mut board);
            assert!(!list.following(), "{at}");
            assert_eq!(first(&list), "H0", "{at}");
            // Rows that come while it is held are reached.
            for n in 30..35 {
                list.push(text("user", &format!("line {n}"))).unwrap();
            }
            list.event(Event::Move { x, y: foot + 100 }, &mut board);
            assert!(list.following(), "{at}");
            assert_eq!(rows(&list).last().unwrap(), "G34", "{at}");
            release(&mut list, &mut board, (x, foot), 1);
        }
    }
}

/// An owner focuses a message itself, its header revealed as
/// `PreviousMessage` reveals one; one past the list is refused.
#[test]
fn focus_on_focuses_and_reveals_a_message() {
    let mut list = long(1);
    assert!(list.following());
    assert!(list.focus_on(0));
    assert_eq!(list.focused_message(), Some(0));
    assert_eq!(first(&list), "H0");
    assert!(!list.focus_on(0), "nothing changed");
    assert!(!list.focus_on(30));
    assert_eq!(list.focused_message(), Some(0));
    assert!(list.focus_on(29));
    assert!(rows(&list).contains(&"H29".to_string()));
}

/// A thumb drawn at the track's start while the view is a little past
/// the top still reaches the top when its edge is dragged there.
#[test]
fn the_scrollbars_start_is_the_top_however_many_rows() {
    let mut board = Board::default();
    let mut list = list(1, 30, 100);
    for n in 0..400 {
        list.push(text("user", &format!("line {n}"))).unwrap();
    }
    let rect = list.rect();
    let x = rect.x + i64::from(rect.width) - 10;
    let foot = rect.y + i64::from(rect.height) - 1;
    press(&mut list, &mut board, (x, foot), false, 0);
    // Grabbed at its foot: the edge is the thumb's height above.
    let thumb = {
        let gutter = rect.x + i64::from(rect.width) - 16;
        let mut found = None;
        list.emit(rect, &mut |draw| {
            if let Primitive::Fill { rect: fill, .. } = draw.primitive {
                if fill.x == gutter {
                    found = Some(fill);
                }
            }
        });
        found.unwrap()
    };
    let grab = foot - thumb.y;
    list.event(
        Event::Move {
            x,
            y: rect.y + grab + 1,
        },
        &mut board,
    );
    assert_ne!(first(&list), "H0");
    list.event(
        Event::Move {
            x,
            y: rect.y + grab,
        },
        &mut board,
    );
    assert_eq!(first(&list), "H0");
}

/// The thumb drags: grabbed where pressed, it scrolls the view to where
/// it is moved, and back to the end follows the list again; a press on
/// the track jumps the thumb's middle there; a cancel or a release ends
/// the drag, and a bar with nothing to scroll does nothing.
#[test]
fn the_scrollbar_thumb_drags_and_the_track_jumps() {
    let mut board = Board::default();
    let thumb = |list: &Controller| {
        let rect = list.rect();
        let gutter = rect.x + i64::from(rect.width) - 16;
        let mut found = None;
        list.emit(rect, &mut |draw| {
            if let Primitive::Fill { rect: fill, .. } = draw.primitive {
                if fill.x == gutter {
                    found = Some(fill);
                }
            }
        });
        found.unwrap()
    };
    let mut list = long(1);
    let rect = list.rect();
    let x = rect.x + i64::from(rect.width) - 10;
    let end = thumb(&list);
    let middle = end.y + i64::from(end.height) / 2;
    assert!(list.following());
    // Grabbed and not moved: nothing changes.
    assert_eq!(
        press(&mut list, &mut board, (x, middle), false, 0),
        Outcome::Consumed
    );
    assert!(list.following());
    // Up to the top: the first row shows.
    let up = list.event(Event::Move { x, y: rect.y }, &mut board);
    assert_eq!(up, Outcome::Changed);
    assert_eq!(thumb(&list).y, rect.y);
    assert!(!list.following());
    assert_eq!(first(&list), "H0");
    // Back down: the end, followed again.
    list.event(
        Event::Move {
            x,
            y: rect.y + i64::from(rect.height),
        },
        &mut board,
    );
    assert!(list.following());
    assert_eq!(
        release(
            &mut list,
            &mut board,
            (x, rect.y + i64::from(rect.height)),
            1
        ),
        Outcome::Consumed
    );
    // Released: a motion is no drag.
    assert_eq!(
        list.event(Event::Move { x, y: rect.y }, &mut board),
        Outcome::Ignored
    );
    assert!(list.following());
    // A press on the track above the thumb jumps it there.
    assert_eq!(
        press(&mut list, &mut board, (x, rect.y + 1), false, 10),
        Outcome::Changed
    );
    assert_eq!(thumb(&list).y, rect.y);
    // A cancel ends the drag where it is.
    assert_eq!(list.event(Event::Cancel, &mut board), Outcome::Consumed);
    assert_eq!(
        list.event(
            Event::Move {
                x,
                y: rect.y + i64::from(rect.height)
            },
            &mut board
        ),
        Outcome::Ignored
    );
    assert_eq!(thumb(&list).y, rect.y);
    // Nothing to scroll: the gutter takes the press and does nothing.
    let mut still = pair(1);
    let still_x = still.rect().x + i64::from(still.rect().width) - 10;
    let still_y = still.rect().y + 5;
    assert_eq!(
        press(&mut still, &mut board, (still_x, still_y), false, 0),
        Outcome::Consumed
    );
    assert_eq!(
        still.event(Event::Move { x: still_x, y: 0 }, &mut board),
        Outcome::Ignored
    );
}

/// Where the face draws icons, the copy button and an action with an icon
/// are flat icon buttons `ICON_CELLS` wide, a cell apart, pressed as
/// before; an action with no icon keeps its caption. The pointer over one
/// lights it and names it for its tooltip, `COPY_TIP` or the action's tip,
/// or its caption without one; over anything else, nothing.
#[test]
fn icon_buttons_are_lit_and_named_under_the_pointer() {
    for scale in 1..=4 {
        let mut board = Board::default();
        let mut list = list(scale, 40, 200);
        list.push(text("assistant", "a reply").action("Debug").unwrap())
            .unwrap();
        list.push(text("user", "a question").action("Retry").unwrap())
            .unwrap();
        list.set_action_icon(0, Some(('\u{f188}', "Debug the exchange")))
            .unwrap();
        assert!(list.set_icons(true));
        assert!(!list.set_icons(true), "no change");
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        let copy = list.copy_button(0).unwrap();
        let action = list.action_button(0).unwrap();
        assert_eq!(i64::from(copy.width), ICON_CELLS as i64 * cell);
        assert_eq!((action.width, action.y), (copy.width, copy.y));
        assert_eq!(action.x + i64::from(action.width) + cell, copy.x);
        let retry = list.action_button(1).unwrap();
        assert_eq!(i64::from(retry.width), ("Retry".len() as i64 + 2) * cell);
        // Lit and named under the pointer.
        assert!(list.tip().is_none());
        assert!(list.hover(Some((copy.x + 2, copy.y + 2))));
        assert_eq!(
            list.tip(),
            Some(Tip {
                message: 0,
                target: Target::Copy,
                rect: copy,
                text: COPY_TIP,
            })
        );
        assert!(!list.hover(Some((copy.x + 3, copy.y + 2))), "the same one");
        assert!(list.hover(Some((action.x + 2, action.y + 2))));
        assert_eq!(
            list.tip().map(|tip| (tip.message, tip.target, tip.text)),
            Some((0, Target::Action, "Debug the exchange"))
        );
        assert!(list.hover(Some((retry.x + 2, retry.y + 2))));
        assert_eq!(list.tip().map(|tip| tip.text), Some("Retry"));
        let body = text_row(&list, 0);
        assert!(list.hover(Some((body.x + 2, body.y + 2))));
        assert!(list.tip().is_none());
        // Drawn: the icons, the lit one on its own ground.
        list.hover(Some((copy.x + 2, copy.y + 2)));
        let mut draws = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| draws.push(draw));
        let icons: Vec<(i64, char)> = draws
            .iter()
            .filter_map(|draw| match draw.primitive {
                Primitive::Glyph { x, scalar, .. }
                    if scalar == COPY_ICON || scalar == '\u{f188}' =>
                {
                    Some((x, scalar))
                }
                _ => None,
            })
            .collect();
        assert!(icons.contains(&(copy.x + cell / 2, COPY_ICON)), "{scale}");
        assert!(
            icons.contains(&(action.x + cell / 2, '\u{f188}')),
            "{scale}"
        );
        let lit = |rect: Rect| {
            draws.iter().any(|draw| {
                draw.primitive
                    == Primitive::Fill {
                        rect,
                        color: BORDER,
                    }
            })
        };
        assert!(lit(copy) && !lit(action), "{scale}");
        let text: String = draws
            .iter()
            .filter_map(|draw| match draw.primitive {
                Primitive::Glyph { scalar, .. } => Some(scalar),
                _ => None,
            })
            .collect();
        assert!(
            !text.contains(COPY_LABEL) && !text.contains("Debug"),
            "{text}"
        );
        assert!(
            text.contains("Retry"),
            "an action with no icon keeps its caption"
        );
        // Pressed as before.
        assert_eq!(
            press(
                &mut list,
                &mut board,
                (action.x + 2, action.y + 2),
                false,
                0
            ),
            Outcome::Action(0)
        );
        assert_eq!(
            press(&mut list, &mut board, (copy.x + 2, copy.y + 2), false, 1000),
            Outcome::Copied
        );
        // Icons off, the captions again; an icon is no control.
        assert!(list.set_icons(false));
        assert_eq!(
            list.copy_button(0).map(|copy| i64::from(copy.width)),
            Some((COPY_LABEL.len() as i64 + 2) * cell)
        );
        assert!(matches!(
            list.set_action_icon(0, Some(('\n', "tip"))),
            Err(Error::Control)
        ));
        assert!(matches!(
            list.set_action_icon(9, Some(('x', "tip"))),
            Err(Error::NoMessage)
        ));
        // Its tip counted in the list's bytes, a refusal leaving the
        // icon as it was, and taking the action off takes its icon too.
        list.set_icons(true);
        let with = list.storage_bytes();
        list.set_action_icon(0, None).unwrap();
        assert_eq!(list.storage_bytes(), with - "Debug the exchange".len());
        list.set_action_icon(0, Some(('\u{f188}', "tip"))).unwrap();
        assert_eq!(list.storage_bytes(), with - "Debug the exchange".len() + 3);
        assert!(list.set_action_icon(0, Some(('\n', "longer tip"))).is_err());
        assert_eq!(list.storage_bytes(), with - "Debug the exchange".len() + 3);
        let action = list.action_button(0).unwrap();
        assert_eq!(action.width, copy.width, "the icon kept");
        list.set_action(0, None).unwrap();
        assert_eq!(
            list.storage_bytes(),
            with - "Debug the exchange".len() - "Debug".len()
        );
        list.set_action(0, Some("Debug")).unwrap();
        assert_eq!(
            list.action_button(0).map(|action| i64::from(action.width)),
            Some(("Debug".len() as i64 + 2) * cell),
            "no icon left behind"
        );
        // Leaving, it answers the change.
        list.hover(Some((copy.x + 2, copy.y + 2)));
        assert!(list.hover(None));
        assert!(list.tip().is_none());
    }
    // A header cut off at the view's foot has no button below the view:
    // the pointer there lights and names nothing.
    for scale in 1..=4 {
        let s = i64::from(scale);
        // A message is 56 pixels: its header, its row and the gap.
        let mut list = list(scale, 40, 57);
        for _ in 0..6 {
            list.push(text("assistant", "a reply").action("Debug").unwrap())
                .unwrap();
        }
        list.set_icons(true);
        key(&mut list, &mut Board::default(), Key::Home);
        let header = list
            .shown()
            .filter(|(_, shown)| matches!(shown, Shown::Header { .. }))
            .map(|(rect, _)| rect)
            .last()
            .unwrap();
        let foot = list.rect().y + i64::from(list.rect().height);
        assert!(header.y + i64::from(header.height) > foot, "{scale}");
        let copy = Rect {
            y: header.y + 4 * s,
            ..header
        };
        // On the button's own rows, below the foot, at every scale.
        let below = (
            copy.x + i64::from(copy.width) - 3 * CELL_WIDTH as i64 * s,
            copy.y.max(foot) + 1,
        );
        assert!(below.1 < header.y + i64::from(header.height) - 4 * s);
        assert!(!list.hover(Some(below)), "{scale}");
        assert!(list.tip().is_none(), "{scale}");
        let mut draws = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| draws.push(draw));
        assert!(!draws.iter().any(|draw| matches!(
            draw.primitive,
            Primitive::Fill { color: BORDER, rect } if rect.width == (ICON_CELLS * CELL_WIDTH) as u32 * scale as u32
        )), "{scale}");
    }
}

/// Message `message`'s header row and its first text row as shown.
fn bubble(list: &Controller, message: usize) -> (Rect, Option<Rect>) {
    let header = list
        .shown()
        .find(|(_, shown)| matches!(shown, Shown::Header { message: m } if *m == message))
        .unwrap()
        .0;
    let text = list
        .shown()
        .find(|(_, shown)| matches!(shown, Shown::Text { message: m, .. } if *m == message))
        .map(|(rect, _)| rect);
    (header, text)
}

/// The view a list draws its rows across: its rectangle less the
/// scrollbar's gutter.
fn view(list: &Controller, scale: u8) -> Rect {
    Rect {
        width: list.rect().width - 16 * u32::from(scale),
        ..list.rect()
    }
}

fn drawn(list: &Controller, scale: u8) -> Vec<Draw> {
    let mut draws = Vec::new();
    list.emit(surface(scale).bounds(), &mut |draw| draws.push(draw));
    draws
}

/// Whether the last fill over the pixel at (x, y) is `color`.
fn covered(draws: &[Draw], color: u32, (x, y): (i64, i64)) -> bool {
    draws.iter().rev().find_map(|draw| match draw.primitive {
        Primitive::Fill { rect, color } if rect.contains(x, y) && draw.clip.contains(x, y) => {
            Some(color)
        }
        _ => None,
    }) == Some(color)
}

/// A bubble sits eight pixels in from its side, as wide as its widest row
/// or what its header shows needs, a cell each side, up to the list's text
/// columns less a fifth; a full message stays across the list. A bubble's text is
/// laid a cell in from its own edge, and a press, a double click and its
/// buttons and fold mark act within it; a press beside it folds nothing.
#[test]
fn bubbles_sit_on_their_side_as_wide_as_they_need() {
    for scale in 1..=4 {
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        let mut board = Board::default();
        let mut list = list(scale, 60, 300);
        let view = view(&list, scale);
        let margin = 8 * i64::from(scale);
        let right = view.x + i64::from(view.width) - margin;
        list.push(text("you", "a question").side(Side::Right))
            .unwrap();
        list.push(text("assistant", &"x".repeat(100)).side(Side::Left))
            .unwrap();
        list.push(text("note", "across")).unwrap();
        // "you" and a Copy button: 3 + 3 + 1 + 1 + 6 + 1 cells, less the
        // two at its sides, past "a question"'s ten.
        let (header, body) = bubble(&list, 0);
        let body = body.unwrap();
        assert_eq!(i64::from(header.width), 15 * cell, "{scale}");
        assert_eq!(header.x + i64::from(header.width), right);
        assert_eq!((body.x, body.width), (header.x, header.width));
        // The long one wraps to 48 columns, a fifth of 60 left free.
        let (header, body) = bubble(&list, 1);
        assert_eq!(
            (header.x, i64::from(header.width)),
            (view.x + margin, 50 * cell)
        );
        assert_eq!(
            rows(&list)
                .iter()
                .filter(|row| row.starts_with('x'))
                .count(),
            3
        );
        assert_eq!(body.unwrap().width, header.width);
        let (header, _) = bubble(&list, 2);
        assert_eq!((header.x, header.width), (view.x, view.width));
        // Its text a cell in from its own edge.
        let (header, body) = bubble(&list, 0);
        let body = body.unwrap();
        let draws = drawn(&list, scale);
        assert!(draws.iter().any(|draw| matches!(
            draw.primitive,
            Primitive::Glyph { x, y, scalar: 'a', style }
                if x == body.x + cell && y == body.y && style == GlyphStyle::medium(INK, BUBBLE)
        )));
        // Its buttons inside it; a double click selects a word of it.
        let copy = list.copy_button(0).unwrap();
        assert_eq!(copy.x + i64::from(copy.width) + cell, right);
        assert!(copy.x > header.x);
        let word = at(body, 4, scale);
        press(&mut list, &mut board, word, false, 0);
        release(&mut list, &mut board, word, 10);
        press(&mut list, &mut board, word, false, 100);
        release(&mut list, &mut board, word, 110);
        assert_eq!(list.selected_text().unwrap().as_deref(), Some("question"));
        // Beside it, its header row folds nothing; its own fold mark does.
        press(
            &mut list,
            &mut board,
            (view.x + cell + 1, header.y + 2),
            false,
            2000,
        );
        assert!(!list.message(0).unwrap().is_collapsed(), "{scale}");
        press(
            &mut list,
            &mut board,
            (header.x + cell + 1, header.y + 2),
            false,
            4000,
        );
        assert!(list.message(0).unwrap().is_collapsed(), "{scale}");
        assert_eq!(
            press(&mut list, &mut board, (copy.x + 2, copy.y + 2), false, 6000),
            Outcome::Copied
        );
        // A titled section's row: beside it, nothing folds; on it, it does.
        let titled = list
            .push(
                Message::new("you")
                    .unwrap()
                    .section("notes", "kept", false)
                    .unwrap()
                    .side(Side::Right),
            )
            .unwrap();
        let title = list
            .shown()
            .find(|(_, shown)| matches!(shown, Shown::Title { message, .. } if *message == titled))
            .unwrap()
            .0;
        assert!(title.x > view.x + cell);
        press(
            &mut list,
            &mut board,
            (view.x + cell + 1, title.y + 2),
            false,
            8000,
        );
        assert!(rows(&list).contains(&format!("T{titled}.0+")), "{scale}");
        press(
            &mut list,
            &mut board,
            (title.x + cell + 1, title.y + 2),
            false,
            10_000,
        );
        assert!(rows(&list).contains(&format!("T{titled}.0-")), "{scale}");
    }
}

/// A plain message and a divider lie across the list on the paper: no
/// band and no rule over their headers, whose fold mark and label are in
/// quiet ink, the time after the label; their text is the page's ink. A
/// divider's header runs a rule from a cell past what it shows (its
/// label, status and time) to a cell before its verdict, or before its
/// buttons without one, and none when it shows up to that limit.
/// Focused, either header is the selected row's, and a divider draws no
/// rule over it.
#[test]
fn plain_messages_and_dividers_lie_across_on_the_paper() {
    for scale in 1..=4 {
        let s = i64::from(scale);
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        let mut list = list(scale, 60, 360);
        let view = view(&list, scale);
        list.push(
            text("bot", "gg")
                .side(Side::Plain)
                .time("14:05", "today")
                .unwrap(),
        )
        .unwrap();
        list.push(text("zz", "ww").side(Side::Divider)).unwrap();
        list.push(
            text("kk", "vv")
                .side(Side::Divider)
                .status("failed", Tone::Bad)
                .unwrap()
                .time("09:17", "today")
                .unwrap()
                .verdict("held", Tone::Neutral)
                .unwrap(),
        )
        .unwrap();
        list.push(text(&"x".repeat(60), "uu").side(Side::Divider))
            .unwrap();
        let draws = drawn(&list, scale);
        for message in 0..4 {
            let (header, body) = bubble(&list, message);
            assert_eq!((header.x, header.width), (view.x, view.width));
            assert_eq!(body.unwrap().x, view.x, "{scale}");
            assert!(covered(&draws, PAPER, (header.x + 2 * s, header.y + 2 * s)));
            assert!(!covered(&draws, BORDER, (header.x + 2 * s, header.y)));
            assert!(!covered(
                &draws,
                CHROME,
                (header.x + 2 * s, header.y + 2 * s)
            ));
        }
        let glyph = |scalar: char, ink: u32| {
            draws.iter().any(|draw| {
                matches!(draw.primitive,
                    Primitive::Glyph { scalar: c, style, .. }
                        if c == scalar && style == GlyphStyle::medium(ink, PAPER))
            })
        };
        let only = |scalar: char, ink: u32, not: u32| glyph(scalar, ink) && !glyph(scalar, not);
        // The fold marks, the labels and the times quiet; every text the
        // page's ink, a divider's too.
        assert!(only('\u{25be}', LINE_NUMBER, INK), "{scale}");
        for label in ['b', 't', 'z', 'k', 'x'] {
            assert!(only(label, LINE_NUMBER, INK), "{label} {scale}");
        }
        assert!(glyph('4', LINE_NUMBER) && glyph('7', LINE_NUMBER));
        for body in ['g', 'w', 'v', 'u'] {
            assert!(only(body, INK, LINE_NUMBER), "{body} {scale}");
        }
        let rule = |list: &Controller, message: usize| {
            let (header, _) = bubble(list, message);
            (header, header.y + i64::from(header.height) / 2)
        };
        // A bare divider: from a cell past its label to a cell before
        // the cell before its copy button, at the middle, a pixel high.
        let (header, middle) = rule(&list, 1);
        let from = header.x + (3 + 2 + 1) * cell;
        let to = list.copy_button(1).unwrap().x - 2 * cell;
        assert!(covered(&draws, BORDER, (from, middle)), "{scale}");
        assert!(!covered(&draws, BORDER, (from - 1, middle)), "{scale}");
        assert!(covered(&draws, BORDER, (to - 1, middle)), "{scale}");
        assert!(!covered(&draws, BORDER, (to, middle)), "{scale}");
        assert!(!covered(&draws, BORDER, (from, middle + s)), "{scale}");
        // With a status, a time and a verdict: from a cell past the time
        // (after the label, two cells, the status and two more) to a cell
        // before the verdict's mark.
        let (header, middle) = rule(&list, 2);
        let from = header.x + (3 + 2 + 2 + 6 + 2 + 5 + 1) * cell;
        let to = list.copy_button(2).unwrap().x - cell - (4 + 2) * cell - cell;
        assert!(covered(&draws, BORDER, (from, middle)), "{scale}");
        assert!(!covered(&draws, BORDER, (from - 1, middle)), "{scale}");
        assert!(covered(&draws, BORDER, (to - 1, middle)), "{scale}");
        assert!(!covered(&draws, BORDER, (to, middle)), "{scale}");
        // A label up to the limit leaves no room for a rule.
        let (header, middle) = rule(&list, 3);
        let copy = list.copy_button(3).unwrap();
        for x in (header.x..copy.x).step_by(cell as usize) {
            assert!(!covered(&draws, BORDER, (x, middle)), "{x} {scale}");
        }
        // A plain message has no rule.
        let (header, middle) = rule(&list, 0);
        assert!(!covered(&draws, BORDER, (header.x + 30 * cell, middle)));
        // Focused, a header on the paper is the selected row's, and a
        // divider's rule gives way to it.
        for message in 0..3 {
            assert!(list.focus_on(message));
            let draws = drawn(&list, scale);
            let (header, middle) = rule(&list, message);
            assert!(covered(
                &draws,
                SELECTED_ROW,
                (header.x + 2 * s, header.y + 2 * s)
            ));
            assert!(
                !covered(&draws, BORDER, (header.x + 30 * cell, middle)),
                "{message} {scale}"
            );
        }
    }
}

/// A bubble's text wraps to its own columns; streamed text widens it, and
/// a resize lays it out again at its new columns.
#[test]
fn a_bubble_widens_as_its_text_streams_in() {
    for scale in 1..=4 {
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        let mut list = list(scale, 60, 300);
        let index = list.push(text("assistant", "hi").side(Side::Left)).unwrap();
        // "assistant" and Copy: 3 + 9 + 1 + 1 + 6 + 1, less two.
        assert_eq!(i64::from(bubble(&list, index).0.width), 21 * cell);
        list.append(index, 0, &" there".repeat(5)).unwrap();
        assert_eq!(i64::from(bubble(&list, index).0.width), 34 * cell);
        list.append(index, 0, &"y".repeat(80)).unwrap();
        assert_eq!(i64::from(bubble(&list, index).0.width), 50 * cell);
        list.resize(surface(scale), rect(scale, 40, 300)).unwrap();
        // 40 columns leave 32 to wrap to.
        assert_eq!(i64::from(bubble(&list, index).0.width), 34 * cell);
        // A long status widens it past them, up to the whole view, so it is
        // not cut; its text still wraps at 32, and its time, with no room
        // beside it, is not shown.
        let status = "in 12k (cached 11k, written 0) out 30";
        list.set_status(index, Some((status, Tone::Neutral)))
            .unwrap();
        list.set_time(index, Some(("14:05", "today"))).unwrap();
        // 3 + 9 + 2 + 37 + 1 + 1 + 6 + 1 cells.
        assert_eq!(i64::from(bubble(&list, index).0.width), 42 * cell);
        let (header, body) = bubble(&list, index);
        assert_eq!(body.unwrap().width, header.width);
        assert!(rows(&list).iter().all(|row| row.chars().count() <= 32));
        assert!(!list.hover(Some((header.x + i64::from(header.width) - 2, header.y + 6))));
        // As wide as the view, it has no room for its margin: flush.
        assert_eq!(header.x, view(&list, scale).x);
        assert!(!drawn(&list, scale)
            .iter()
            .any(|draw| matches!(draw.primitive, Primitive::Glyph { scalar: ':', .. })));
    }
}

/// A bubble is its side's ground, the person's own `BUBBLE` and the
/// others' `CHROME`, its top corners stepped round on its header and its
/// bottom ones on its foot, taken from the gap below; a focused bubble's
/// header is the selected row's, and its foot too when the header is its
/// only row; a full message
/// is a header band under a rule over paper as before.
#[test]
fn a_bubble_is_its_sides_ground_with_stepped_corners() {
    for scale in 1..=4 {
        let s = i64::from(scale);
        let mut list = list(scale, 60, 300);
        list.push(text("you", "one\ntwo").side(Side::Right))
            .unwrap();
        list.push(text("assistant", "three").side(Side::Left))
            .unwrap();
        list.push(
            Message::new("folded")
                .unwrap()
                .side(Side::Left)
                .collapsed(true),
        )
        .unwrap();
        let draws = drawn(&list, scale);
        let radius = 8 * s;
        for (message, ground) in [(0, BUBBLE), (1, CHROME), (2, CHROME)] {
            let (header, _) = bubble(&list, message);
            let last = list
                .shown()
                .filter(|(_, shown)| match shown {
                    Shown::Header { message: m } | Shown::Text { message: m, .. } => *m == message,
                    _ => false,
                })
                .last()
                .unwrap()
                .0;
            let (left, right) = (header.x, header.x + i64::from(header.width) - 1);
            // Its foot, eight pixels of the gap below, ends it.
            let bottom = last.y + i64::from(last.height) + 8 * s - 1;
            for corner in [
                (left, header.y),
                (right, header.y),
                (left, bottom),
                (right, bottom),
            ] {
                assert!(
                    !covered(&draws, ground, corner),
                    "{message} {corner:?} {scale}"
                );
            }
            for inside in [
                (left + radius, header.y),
                (left, header.y + radius),
                (right - radius, bottom),
                (right, bottom - radius),
                (left + 4 * s, header.y + 4 * s),
            ] {
                assert!(
                    covered(&draws, ground, inside),
                    "{message} {inside:?} {scale}"
                );
            }
        }
        // Focused, a bubble's header is the selected row's.
        assert!(list.focus_on(0));
        let draws = drawn(&list, scale);
        let (header, body) = bubble(&list, 0);
        assert!(covered(
            &draws,
            SELECTED_ROW,
            (header.x + 4 * s, header.y + 4 * s)
        ));
        assert!(covered(
            &draws,
            BUBBLE,
            (header.x + 2 * s, body.unwrap().y + 2 * s)
        ));
        // No rule over a bubble.
        assert!(!covered(&draws, BORDER, (header.x + 8 * s, header.y)));
        // A folded one, focused: its foot is its header's ground.
        assert!(list.focus_on(2));
        let draws = drawn(&list, scale);
        let (header, _) = bubble(&list, 2);
        let foot = header.y + i64::from(header.height) + 2 * s;
        assert!(
            covered(&draws, SELECTED_ROW, (header.x + 6 * s, foot)),
            "{scale}"
        );
    }
}

/// A time shows beside a bubble's header, after it on the left side and
/// before it on the right, when its far side has room for it and a cell
/// each side, or in a full header after its label and status; the pointer
/// on it names its tip. A time is at most `MAX_TIME_CHARS` and counted.
#[test]
fn a_time_sits_beside_a_bubble_or_in_a_full_header() {
    for scale in 1..=4 {
        let s = i64::from(scale);
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        let mut list = list(scale, 60, 300);
        let timed =
            |message: Message, time: &str| message.time(time, "2026-10-11 14:05:09").unwrap();
        list.push(timed(text("you", "hi").side(Side::Right), "14:05"))
            .unwrap();
        list.push(timed(text("assistant", "hello").side(Side::Left), "14:06"))
            .unwrap();
        list.push(timed(
            text("tool", "ran").status("done", Tone::Good).unwrap(),
            "14:07",
        ))
        .unwrap();
        let draws = drawn(&list, scale);
        let first = |x: i64, y: i64, scalar: char| {
            draws.iter().any(|draw| {
                draw.primitive
                    == Primitive::Glyph {
                        x,
                        y,
                        scalar,
                        style: GlyphStyle::medium(
                            LINE_NUMBER,
                            if scalar == '1' && x > 0 {
                                PAPER
                            } else {
                                CHROME
                            },
                        ),
                    }
            })
        };
        let (mine, _) = bubble(&list, 0);
        let (theirs, _) = bubble(&list, 1);
        let (full, _) = bubble(&list, 2);
        let mine_at = (mine.x - cell - 5 * cell, mine.y + 4 * s);
        let theirs_at = (theirs.x + i64::from(theirs.width) + cell, theirs.y + 4 * s);
        assert!(first(mine_at.0, mine_at.1, '1'), "{scale}");
        assert!(first(theirs_at.0, theirs_at.1, '1'), "{scale}");
        // "tool", two cells, "done", two cells.
        let full_at = (full.x + (3 + 4 + 2 + 4 + 2) * cell, full.y + 4 * s);
        let glyph = draws.iter().position(|draw| {
            matches!(
                draw.primitive,
                Primitive::Glyph { x, y, scalar: '1', style }
                    if (x, y) == full_at && style == GlyphStyle::medium(LINE_NUMBER, CHROME)
            )
        });
        let glyph = glyph.unwrap_or_else(|| panic!("the full header's time at {scale}"));
        // Seen: no fill after it covers it.
        let inside = (full_at.0 + s, full_at.1 + s);
        assert!(!draws[glyph..].iter().any(|draw| matches!(
            draw.primitive,
            Primitive::Fill { rect, .. } if rect.contains(inside.0, inside.1) && draw.clip.contains(inside.0, inside.1)
        )), "{scale}");
        for (message, (x, y)) in [(0, mine_at), (1, theirs_at), (2, full_at)] {
            assert!(list.hover(Some((x + 2, y + 2))), "{message} {scale}");
            let tip = list.tip().unwrap();
            assert_eq!(
                (tip.message, tip.target, tip.text),
                (message, Target::Time, "2026-10-11 14:05:09")
            );
            assert_eq!((tip.rect.x, i64::from(tip.rect.width)), (x, 5 * cell));
        }
        // At the narrowest, a bubble's far side has no room for it.
        let mut narrow = crate::list(scale, MIN_COLUMNS as u32, 300);
        narrow
            .push(timed(text("you", "hi").side(Side::Right), "14:05"))
            .unwrap();
        let (mine, _) = bubble(&narrow, 0);
        assert!(!narrow.hover(Some((mine.x - 3 * cell, mine.y + 6 * s))));
        assert!(!drawn(&narrow, scale)
            .iter()
            .any(|draw| matches!(draw.primitive, Primitive::Glyph { scalar: '4', .. })));
    }
    assert!(matches!(
        Message::new("m").unwrap().time("Thursday 14:05", "tip"),
        Err(Error::Limit)
    ));
    assert!(matches!(
        Message::new("m").unwrap().time("14:05", ""),
        Err(Error::Empty)
    ));
    let mut list = list(1, 60, 300);
    let before = list.storage_bytes();
    list.push(Message::new("m").unwrap().time("14:05", "tip").unwrap())
        .unwrap();
    assert_eq!(list.storage_bytes(), before + 1 + 5 + 3);
    // Set on one shown, refused as built, taken off.
    list.set_time(0, Some(("09:30", "longer tip"))).unwrap();
    assert_eq!(list.storage_bytes(), before + 1 + 5 + 10);
    assert!(matches!(
        list.set_time(0, Some(("Thursday 14:05", "tip"))),
        Err(Error::Limit)
    ));
    assert!(matches!(
        list.set_time(0, Some(("09:30", "a\nb"))),
        Err(Error::Control)
    ));
    assert!(matches!(
        list.set_time(9, Some(("09:30", "tip"))),
        Err(Error::NoMessage)
    ));
    assert_eq!(list.storage_bytes(), before + 1 + 5 + 10);
    list.set_time(0, None).unwrap();
    assert_eq!(list.storage_bytes(), before + 1);
}

/// Styled text over "- one two three four\n> a quote": a bulleted block
/// and a quoted one, each wrapped behind its prefix.
fn styled() -> Rich {
    let source = "- one two three four\n> a quote";
    let mut rich = Rich::new(source).unwrap();
    rich.block("\u{2022} ", "  ", false).unwrap();
    rich.text(2..20, Look::PLAIN, None).unwrap();
    rich.block("\u{2502} ", "\u{2502} ", false).unwrap();
    rich.text(23..30, Look::QUIET, None).unwrap();
    rich
}

#[test]
fn styled_blocks_wrap_behind_their_prefixes() {
    for scale in 1..=4 {
        let mut list = list(scale, 18, 300);
        list.push(Message::new("a").unwrap().rich(styled()).unwrap())
            .unwrap();
        // Eighteen columns, two the prefix's: sixteen for the text.
        assert_eq!(
            rows(&list),
            ["H0", "one two three ", "four", "a quote", "G0"],
            "scale {scale}"
        );
        // A row's columns start past its prefix: a press on the first
        // text column of the second row is at "four".
        let mut board = Board::default();
        let row = text_row(&list, 1);
        press(&mut list, &mut board, at(row, 2, scale), false, 0);
        list.event(
            Event::Move {
                x: at(row, 6, scale).0,
                y: at(row, 6, scale).1,
            },
            &mut board,
        );
        release(&mut list, &mut board, at(row, 6, scale), 10);
        assert_eq!(list.selected_text().unwrap().as_deref(), Some("four"));
        // The prefix itself is no text: a press on it is the row's start.
        press(&mut list, &mut board, at(row, 0, scale), false, 1000);
        let point = list.selection().unwrap().0;
        assert_eq!(point.byte, "one two three ".len());
    }
}

#[test]
fn a_styled_copy_takes_the_source_it_shows() {
    let source = "**bold** and [link](http://x) `code`";
    let mut rich = Rich::new(source).unwrap();
    let link = rich.link("http://x").unwrap();
    rich.text(2..6, Look::BOLD, None).unwrap();
    rich.text(8..13, Look::PLAIN, None).unwrap();
    rich.text(14..18, Look::PLAIN, Some(link)).unwrap();
    rich.put(" ", 18..30, Look::PLAIN, None).unwrap();
    rich.text(31..35, Look::CODE, None).unwrap();
    assert_eq!(rich.shown(), "bold and link code");
    let mut list = list(1, 40, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    assert_eq!(rows(&list), ["H0", "bold and link code", "G0"]);
    let mut board = Board::default();
    // The whole shown text copies the whole source, its markup at both
    // ends included.
    assert!(list.select_all());
    key(&mut list, &mut board, Key::Copy);
    assert_eq!(board.copies.last().unwrap(), source);
    // A message copies its source.
    assert_eq!(&*list.message_text(0).unwrap(), source);
    assert_eq!(list.message(0).unwrap().section_text(0), Some(source));
    // Part of it copies the source its ends stand for: from inside the
    // bold word to the end of the link's text, the markup between kept
    // and none past the end.
    let row = text_row(&list, 0);
    press(&mut list, &mut board, at(row, 1, 1), false, 0);
    let end = at(row, 13, 1);
    list.event(Event::Move { x: end.0, y: end.1 }, &mut board);
    release(&mut list, &mut board, end, 10);
    key(&mut list, &mut board, Key::Copy);
    assert_eq!(board.copies.last().unwrap(), "old** and [link");
}

#[test]
fn a_click_on_a_link_reports_it_and_a_drag_does_not() {
    let source = "see [the docs](https://example.com/a) now";
    let mut rich = Rich::new(source).unwrap();
    let link = rich.link("https://example.com/a").unwrap();
    rich.text(0..4, Look::PLAIN, None).unwrap();
    rich.text(5..13, Look::PLAIN, Some(link)).unwrap();
    rich.text(37..41, Look::PLAIN, None).unwrap();
    let mut list = list(2, 40, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    let mut board = Board::default();
    let row = text_row(&list, 0);
    press(&mut list, &mut board, at(row, 6, 2), false, 0);
    assert_eq!(
        release(&mut list, &mut board, at(row, 6, 2), 10),
        Outcome::Link {
            message: 0,
            section: 0,
            link,
        }
    );
    assert_eq!(list.link(0, 0, link), Some("https://example.com/a"));
    assert_eq!(list.link(0, 0, link + 1), None);
    // Off the link, and a drag across it, follow nothing.
    press(&mut list, &mut board, at(row, 1, 2), false, 2000);
    assert_ne!(
        release(&mut list, &mut board, at(row, 1, 2), 2010),
        Outcome::Link {
            message: 0,
            section: 0,
            link,
        }
    );
    press(&mut list, &mut board, at(row, 2, 2), false, 4000);
    let end = at(row, 8, 2);
    list.event(Event::Move { x: end.0, y: end.1 }, &mut board);
    assert!(!matches!(
        release(&mut list, &mut board, end, 4010),
        Outcome::Link { .. }
    ));
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("e [the "));
}

#[test]
fn a_styled_section_is_replaced_whole_and_never_appended_to() {
    let mut list = list(1, 18, 300);
    list.push(Message::new("a").unwrap().rich(styled()).unwrap())
        .unwrap();
    assert_eq!(list.append(0, 0, "more"), Err(Error::Styled));
    let mut longer = Rich::new("- one two three four five").unwrap();
    longer.block("\u{2022} ", "  ", false).unwrap();
    longer.text(2..25, Look::PLAIN, None).unwrap();
    list.set_rich(0, 0, longer).unwrap();
    assert_eq!(rows(&list), ["H0", "one two three ", "four five", "G0"]);
    assert_eq!(list.set_rich(0, 1, styled()), Err(Error::NoSection));
    assert_eq!(list.set_rich(1, 0, styled()), Err(Error::NoMessage));
    // A plain section takes styled text too.
    list.push(text("b", "plain")).unwrap();
    list.set_rich(1, 0, styled()).unwrap();
    assert_eq!(
        list.message(1).unwrap().section_text(0),
        Some(styled().source())
    );
}

#[test]
fn styled_text_refuses_what_a_row_cannot_show() {
    let mut rich = Rich::new("a\nb").unwrap();
    assert_eq!(rich.text(0..3, Look::PLAIN, None), Err(RichError::Invalid));
    assert_eq!(rich.text(0..9, Look::PLAIN, None), Err(RichError::Invalid));
    assert_eq!(
        rich.put("x\ny", 0..0, Look::PLAIN, None),
        Err(RichError::Invalid)
    );
    assert_eq!(
        rich.text(0..1, Look::PLAIN, Some(0)),
        Err(RichError::Invalid)
    );
    assert_eq!(rich.block("> ", " ", false), Err(RichError::Prefix));
    assert_eq!(rich.block("\t", "\t", false), Err(RichError::Invalid));
    assert_eq!(
        rich.put("x", 9..9, Look::PLAIN, None),
        Err(RichError::Invalid)
    );
    // Text before any block is in one with no prefix.
    rich.text(0..1, Look::PLAIN, None).unwrap();
    rich.line(1..2).unwrap();
    rich.text(2..3, Look::PLAIN, None).unwrap();
    let mut list = list(1, 20, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    assert_eq!(rows(&list), ["H0", "a", "b", "G0"]);
    assert!(Rich::new(&"a".repeat(RICH_MAX_BYTES + 1)).is_err());
}

#[test]
fn styled_rows_draw_their_looks_prefixes_and_grounds() {
    let source = "**b** *i* [l](u) ~~s~~ `c`";
    let mut rich = Rich::new(source).unwrap();
    let link = rich.link("u").unwrap();
    rich.block("\u{2022} ", "  ", false).unwrap();
    rich.text(2..3, Look::BOLD, None).unwrap();
    rich.put(" ", 5..5, Look::PLAIN, None).unwrap();
    rich.text(7..8, Look::ITALIC, None).unwrap();
    rich.put(" ", 9..9, Look::PLAIN, None).unwrap();
    rich.text(11..12, Look::PLAIN, Some(link)).unwrap();
    rich.put(" ", 16..16, Look::PLAIN, None).unwrap();
    rich.text(19..20, Look::STRIKE, None).unwrap();
    rich.put(" ", 22..22, Look::PLAIN, None).unwrap();
    rich.text(24..25, Look::CODE, None).unwrap();
    rich.block("", "", true).unwrap();
    rich.put("fn", 26..26, Look::PLAIN, None).unwrap();
    assert_eq!(rich.shown(), "b i l s c\nfn");
    for scale in 1..=2 {
        let s = i64::from(scale);
        let mut list = list(scale, 20, 300);
        list.push(Message::new("a").unwrap().rich(rich.clone()).unwrap())
            .unwrap();
        let row = text_row(&list, 0);
        let mut draws = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| draws.push(draw));
        let code = text_row(&list, 1);
        let glyph = |scalar: char| {
            draws
                .iter()
                .find_map(|draw| match draw.primitive {
                    Primitive::Glyph {
                        x,
                        y,
                        scalar: c,
                        style,
                    } if c == scalar && (y == row.y || y == code.y) => Some((x, style)),
                    _ => None,
                })
                .unwrap()
        };
        let cell = CELL_WIDTH as i64 * s;
        let left = row.x + cell;
        // The prefix in quiet ink, then the text past it.
        let (x, style) = glyph('\u{2022}');
        assert_eq!((x, style.ink), (left, LINE_NUMBER));
        let (x, style) = glyph('b');
        assert_eq!(x, left + 2 * cell);
        assert_eq!(style.font_style, FontStyle::Bold);
        assert_eq!(glyph('i').1.font_style, FontStyle::Italic);
        assert_eq!(glyph('l').1.ink, ACCENT);
        assert_eq!(glyph('s').1.ink, INK);
        // Code stands on the other ground, here chrome on paper.
        assert_eq!(glyph('c').1.background, CHROME);
        assert_eq!(glyph('f').1.background, CHROME);
        let fill = |color: u32, x: i64, y: i64| {
            draws.iter().any(|draw| {
                matches!(draw.primitive, Primitive::Fill { rect, color: c }
                    if c == color && rect.contains(x, y))
            })
        };
        let foot = row.y + (CELL_HEIGHT as i64 - 2) * s;
        let middle = row.y + (CELL_HEIGHT as i64 / 2) * s;
        // The link underlined and the struck letter struck, in their inks.
        assert!(fill(ACCENT, left + 6 * cell, foot));
        assert!(!fill(ACCENT, left + 6 * cell, middle));
        assert!(fill(INK, left + 8 * cell, middle));
        assert!(fill(CHROME, left + 10 * cell, row.y));
        // The code block's row on the code ground to its right edge.
        assert!(fill(
            CHROME,
            code.x + i64::from(code.width) - cell - 1,
            code.y
        ));
    }
}

/// Copies shown bytes `from..to` of the first row by a drag at scale one.
fn drag_copy(list: &mut Controller, from: usize, to: usize, at_ms: u64) -> String {
    let mut board = Board::default();
    let row = text_row(list, 0);
    press(list, &mut board, at(row, from, 1), false, at_ms);
    let end = at(row, to, 1);
    list.event(Event::Move { x: end.0, y: end.1 }, &mut board);
    release(list, &mut board, end, at_ms + 10);
    key(list, &mut board, Key::Copy);
    board.copies.last().cloned().unwrap_or_default()
}

#[test]
fn a_copy_takes_what_a_stand_in_stands_for_and_no_markup_past_its_ends() {
    // An entity shown as its character at a block's end, then a block.
    let source = "a &amp;\n\nb";
    let mut rich = Rich::new(source).unwrap();
    rich.block("", "", false).unwrap();
    rich.text(0..2, Look::PLAIN, None).unwrap();
    rich.put("&", 2..7, Look::PLAIN, None).unwrap();
    rich.gap().unwrap();
    rich.block("", "", false).unwrap();
    rich.text(9..10, Look::PLAIN, None).unwrap();
    let mut list = list(1, 30, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    assert_eq!(rows(&list), ["H0", "a &", "", "b", "G0"]);
    assert_eq!(drag_copy(&mut list, 0, 3, 0), "a &amp;");
    assert_eq!(drag_copy(&mut list, 2, 3, 2000), "&amp;");
    assert_eq!(drag_copy(&mut list, 1, 2, 4000), " ");
    // A part from the shown text's start takes none of the markup before
    // it; only the whole shown text takes the source whole.
    let source = "**a** b";
    let mut rich = Rich::new(source).unwrap();
    rich.text(2..3, Look::BOLD, None).unwrap();
    rich.text(5..7, Look::PLAIN, None).unwrap();
    let mut list = self::list(1, 30, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    assert_eq!(drag_copy(&mut list, 0, 1, 0), "a");
    assert_eq!(drag_copy(&mut list, 1, 3, 2000), " b");
    assert_eq!(drag_copy(&mut list, 0, 3, 4000), source);
}

#[test]
fn a_refused_piece_leaves_the_text_as_it_was() {
    let mut rich = Rich::new("ab").unwrap();
    let before = rich.clone();
    assert_eq!(
        rich.put("x", 9..9, Look::PLAIN, None),
        Err(RichError::Invalid)
    );
    assert_eq!(
        rich.put("x", std::ops::Range { start: 1, end: 0 }, Look::PLAIN, None),
        Err(RichError::Invalid)
    );
    assert_eq!(
        rich.text(0..1, Look::PLAIN, Some(0)),
        Err(RichError::Invalid)
    );
    assert_eq!(rich.line(0..9), Err(RichError::Invalid));
    assert_eq!(rich.block("> ", ">", false), Err(RichError::Prefix));
    assert_eq!(rich, before);
    rich.block("> ", "> ", false).unwrap();
    rich.text(0..2, Look::PLAIN, None).unwrap();
    let mut list = list(1, 30, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    assert_eq!(rows(&list), ["H0", "ab", "G0"]);
    // Links count as records, an empty target too.
    let mut rich = Rich::new("").unwrap();
    let mut made = 0;
    while rich.link("").is_ok() {
        made += 1;
    }
    assert_eq!(made, RICH_MAX_RECORDS);
    assert_eq!(rich.link(""), Err(RichError::Limit));
    assert_eq!(rich.gap(), Err(RichError::Limit));
}

#[test]
fn a_styled_sections_records_count_against_the_lists_budget() {
    // As many one-byte pieces in alternating looks as the records allow:
    // their records cost far more than their shown bytes.
    let source = "ab".repeat(RICH_MAX_RECORDS / 4);
    let mut rich = Rich::new(&source).unwrap();
    for at in 0..source.len() / 2 {
        let look = if at % 2 == 0 { Look::BOLD } else { Look::PLAIN };
        if rich.text(2 * at..2 * at + 1, look, None).is_err() {
            break;
        }
    }
    let mut list = list(1, 30, 300);
    let before = list.storage_bytes();
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    // A run and a segment a piece, each far more than its one shown byte.
    assert!(list.storage_bytes() - before > 20 * (source.len() / 2));
}

#[test]
fn a_deep_prefix_leaves_its_text_half_the_row() {
    let prefix = " ".repeat(40);
    let source = "one two three four five six seven";
    let mut rich = Rich::new(source).unwrap();
    rich.block(&prefix, &prefix, false).unwrap();
    rich.text(0..source.len(), Look::PLAIN, None).unwrap();
    for scale in 1..=2 {
        let s = i64::from(scale);
        let mut list = list(scale, 20, 300);
        list.push(Message::new("a").unwrap().rich(rich.clone()).unwrap())
            .unwrap();
        // Twenty columns: ten the prefix's, ten the text's.
        assert_eq!(
            rows(&list),
            ["H0", "one two ", "three four ", "five six ", "seven", "G0"]
        );
        let row = text_row(&list, 0);
        let mut draws = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| draws.push(draw));
        let o = draws
            .iter()
            .find_map(|draw| match draw.primitive {
                Primitive::Glyph { x, y, scalar, .. } if scalar == 'o' && y == row.y => Some(x),
                _ => None,
            })
            .unwrap();
        assert_eq!(o, row.x + 11 * CELL_WIDTH as i64 * s);
        // A press on the text's first column is at its start.
        let mut board = Board::default();
        press(&mut list, &mut board, at(row, 10, scale), false, 0);
        assert_eq!(list.selection().unwrap().0.byte, 0);
    }
}

#[test]
fn styled_text_set_again_keeps_a_selection_only_over_unchanged_text() {
    let literal = |source: &str| {
        let mut rich = Rich::new(source).unwrap();
        rich.text(0..source.len(), Look::PLAIN, None).unwrap();
        rich
    };
    let bold = |source: &str, range: std::ops::Range<usize>, rest: usize| {
        let mut rich = Rich::new(source).unwrap();
        rich.text(range, Look::BOLD, None).unwrap();
        rich.text(rest..source.len(), Look::PLAIN, None).unwrap();
        rich
    };
    let mut list = list(1, 30, 300);
    list.push(Message::new("a").unwrap().rich(literal("ab **cd")).unwrap())
        .unwrap();
    let mut board = Board::default();
    let row = text_row(&list, 0);
    press(&mut list, &mut board, at(row, 0, 1), false, 0);
    let end = at(row, 2, 1);
    list.event(Event::Move { x: end.0, y: end.1 }, &mut board);
    release(&mut list, &mut board, end, 10);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("ab"));
    // The text before the change stays, and so does the selection.
    list.set_rich(0, 0, literal("ab **cd e")).unwrap();
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("ab"));
    // A selection over text the change restyles is cleared.
    press(&mut list, &mut board, at(row, 5, 1), false, 2000);
    let end = at(row, 7, 1);
    list.event(Event::Move { x: end.0, y: end.1 }, &mut board);
    release(&mut list, &mut board, end, 2010);
    assert_eq!(list.selected_text().unwrap().as_deref(), Some("cd"));
    list.set_rich(0, 0, bold("ab **cd** e", 5..7, 9)).unwrap();
    assert_eq!(list.selection(), None);
    // A change inside a character's encoding keeps none of it.
    let mut list = self::list(1, 30, 300);
    list.push(Message::new("a").unwrap().rich(literal("*é")).unwrap())
        .unwrap();
    assert!(list.select_all());
    list.set_rich(0, 0, bold("*é*", 1..3, 4)).unwrap();
    assert_eq!(list.selection(), None);
}

#[test]
fn a_styled_excerpt_keeps_its_cut() {
    let source = "r\n".repeat(EXCERPT_ROWS + 2);
    let mut rich = Rich::new(&source).unwrap();
    for row in 0..EXCERPT_ROWS + 2 {
        rich.block("- ", "  ", false).unwrap();
        rich.text(2 * row..2 * row + 1, Look::PLAIN, None).unwrap();
    }
    let mut list = list(1, 30, 300);
    list.push(Message::new("a").unwrap().excerpt("out", "x").unwrap())
        .unwrap();
    list.set_rich(0, 0, rich).unwrap();
    let mut expected = vec!["H0".to_string(), "T0.0+".to_string()];
    expected.extend(std::iter::repeat_n("r".to_string(), EXCERPT_ROWS));
    expected.extend(["M0.0".to_string(), "G0".to_string()]);
    assert_eq!(rows(&list), expected);
}

#[test]
fn only_a_still_single_click_follows_a_link_and_its_tip_names_it() {
    let source = "go [a-b](https://example.com/x) now";
    let mut rich = Rich::new(source).unwrap();
    let link = rich.link("https://example.com/x").unwrap();
    rich.text(0..3, Look::PLAIN, None).unwrap();
    rich.text(4..7, Look::PLAIN, Some(link)).unwrap();
    rich.text(31..35, Look::PLAIN, None).unwrap();
    assert_eq!(rich.shown(), "go a-b now");
    let followed = Outcome::Link {
        message: 0,
        section: 0,
        link,
    };
    for scale in 1..=2u8 {
        let s = i64::from(scale);
        let mut list = list(scale, 30, 300);
        list.push(Message::new("a").unwrap().rich(rich.clone()).unwrap())
            .unwrap();
        let mut board = Board::default();
        let row = text_row(&list, 0);
        let dash = at(row, 4, scale);
        // A press and release a few pixels apart, across a cell's middle,
        // is a click, and leaves no selection.
        press(&mut list, &mut board, dash, false, 0);
        let jitter = (dash.0 + 3 * s, dash.1);
        list.event(
            Event::Move {
                x: jitter.0,
                y: jitter.1,
            },
            &mut board,
        );
        assert_eq!(release(&mut list, &mut board, jitter, 10), followed);
        assert!(list.selection().is_none_or(|(anchor, head)| anchor == head));
        // Its second click, quick and near, follows nothing more.
        press(&mut list, &mut board, dash, false, 100);
        assert_ne!(release(&mut list, &mut board, dash, 110), followed);
        // Nor does a drag away and back.
        press(&mut list, &mut board, dash, false, 2000);
        let away = at(row, 9, scale);
        list.event(
            Event::Move {
                x: away.0,
                y: away.1,
            },
            &mut board,
        );
        list.event(
            Event::Move {
                x: dash.0,
                y: dash.1,
            },
            &mut board,
        );
        assert_ne!(release(&mut list, &mut board, dash, 2010), followed);
        // Hovered, the link's tip is its target, under its cells.
        assert!(list.hover(Some(dash)));
        let tip = list.tip().unwrap();
        assert_eq!(tip.text, "https://example.com/x");
        assert_eq!(tip.target, Target::Link { section: 0, link });
        let cell = CELL_WIDTH as i64 * s;
        assert_eq!(
            (tip.rect.x, tip.rect.width),
            (row.x + 4 * cell, 3 * cell as u32)
        );
        assert!(!list.hover(Some(at(row, 5, scale))), "the same link");
        assert!(list.hover(Some(at(row, 1, scale))));
        assert!(list.tip().is_none());
    }
}

// ---------------------------------------------------------------- pictures

fn picture(width: usize, height: usize, rgba: [u8; 4]) -> Picture {
    Picture::new(width, height, rgba.repeat(width * height)).unwrap()
}

fn pictured(header: &str, picture: Picture, alt: &str) -> Message {
    Message::new(header).unwrap().picture(picture, alt).unwrap()
}

#[test]
fn a_picture_is_cell_high_rows_fitted_to_the_columns() {
    let mut first = list(1, 40, 300);
    // 64x40 fits 40 columns of 8: three rows of 16.
    first
        .push(pictured("a", picture(64, 40, [255, 0, 0, 255]), "alt"))
        .unwrap();
    assert_eq!(
        rows(&first),
        ["H0", "I0.0:0/3", "I0.0:1/3", "I0.0:2/3", "G0"]
    );
    // Wider than the columns: shrunk to 320 wide, so 16 tall, one row.
    let mut wide = list(1, 40, 300);
    wide.push(pictured("a", picture(640, 32, [0; 4]), ""))
        .unwrap();
    assert_eq!(rows(&wide), ["H0", "I0.0:0/1", "G0"]);
    // Taller than the rows allow: shrunk to MAX_PICTURE_ROWS, more than
    // the view shows.
    let mut tall = list(1, 40, 300);
    tall.push(pictured("a", picture(10, 1000, [0; 4]), ""))
        .unwrap();
    let laid = tall.shown().find_map(|(_, shown)| match shown {
        Shown::Image { rows, .. } => Some(rows),
        _ => None,
    });
    assert_eq!(laid, Some(MAX_PICTURE_ROWS));
    // At scale 2 a row is 32 pixels, the picture drawn at its own size.
    let mut double = list(2, 40, 300);
    double
        .push(pictured("a", picture(64, 40, [0; 4]), ""))
        .unwrap();
    assert_eq!(rows(&double), ["H0", "I0.0:0/2", "I0.0:1/2", "G0"]);
}

/// The picture draws a list emits, as (id, rect, clip).
fn image_draws(list: &Controller, surface: Surface) -> Vec<(u64, Rect, Rect)> {
    let mut out = Vec::new();
    list.emit(surface.bounds(), &mut |draw| {
        if let Primitive::Image { id, rect } = draw.primitive {
            out.push((id, rect, draw.clip));
        }
    });
    out
}

#[test]
fn each_picture_row_draws_its_slice_of_one_placement() {
    for scale in 1..=3u8 {
        let s = i64::from(scale);
        let mut list = list(scale, 40, 300);
        list.push(pictured("a", picture(64, 40, [255, 0, 0, 255]), ""))
            .unwrap();
        let draws = image_draws(&list, surface(scale));
        let rows: Vec<Rect> = list
            .shown()
            .filter(|(_, shown)| matches!(shown, Shown::Image { .. }))
            .map(|(rect, _)| rect)
            .collect();
        assert_eq!(draws.len(), rows.len());
        let (id, placed, _) = draws[0];
        for (row, (other, rect, clip)) in rows.iter().zip(&draws) {
            // One placement, at the text area's left, each draw clipped
            // to its row.
            assert_eq!((*other, *rect), (id, placed));
            assert_eq!(clip.y, row.y);
            assert_eq!(clip.height, row.height);
        }
        assert_eq!(placed.x, rows[0].x + CELL_WIDTH as i64 * s);
        assert_eq!(placed.y, rows[0].y);
        assert_eq!((placed.width, placed.height), (64, 40));
        // The list hands the picture fitted to that size.
        let mut seen = None;
        list.picture(&td_alloc::Alloc::new(0), id, &mut |_| {
            panic!("no cached fit yet")
        });
        list.picture(&td_alloc::Alloc::new(1), id, &mut |fitted| {
            seen = Some((fitted.width, fitted.height));
        });
        assert_eq!(seen.take(), Some((64, 40)));
        list.picture(&td_alloc::Alloc::new(0), id, &mut |fitted| {
            seen = Some((fitted.width, fitted.height));
        });
        assert_eq!(seen, Some((64, 40)));
        list.picture(&UNLIMITED, id + 1, &mut |_| panic!("no such picture"));
    }
}

#[test]
fn a_painted_picture_lands_on_its_rows_and_refits_on_resize() {
    let font = td_ui::font::pinned().unwrap();
    for scale in 1..=2u8 {
        let surface = surface(scale);
        let mut list = list(scale, 40, 300);
        list.push(pictured("a", picture(400, 40, [255, 0, 0, 255]), ""))
            .unwrap();
        let paint = |list: &Controller| {
            let mut buffer = vec![0x7a; surface.width * surface.height * 4];
            let scene = Scene { surface, list };
            Raster::new(&mut buffer, &font, surface, surface.width * 4)
                .unwrap()
                .paint(&scene, surface.bounds())
                .unwrap();
            buffer
        };
        let (_, placed, _) = image_draws(&list, surface)[0];
        let buffer = paint(&list);
        let right = placed.x + i64::from(placed.width);
        let bottom = placed.y + i64::from(placed.height);
        assert_eq!(pixel(&buffer, surface, placed.x, placed.y), 0xff0000);
        assert_eq!(pixel(&buffer, surface, right - 1, bottom - 1), 0xff0000);
        assert_ne!(pixel(&buffer, surface, right, placed.y), 0xff0000);
        assert_ne!(pixel(&buffer, surface, placed.x, bottom), 0xff0000);
        // Narrower, the picture is fitted again, smaller.
        let s = u32::from(scale);
        list.resize(surface, rect(scale, 20, 300)).unwrap();
        let (id, narrow, _) = image_draws(&list, surface)[0];
        assert_eq!(narrow.width, 20 * CELL_WIDTH as u32 * s);
        assert!(narrow.width < placed.width);
        let mut seen = None;
        list.picture(&UNLIMITED, id, &mut |fitted| seen = Some(fitted.width));
        assert_eq!(seen, Some(narrow.width as usize));
        let buffer = paint(&list);
        let right = narrow.x + i64::from(narrow.width);
        assert_eq!(pixel(&buffer, surface, right - 1, narrow.y), 0xff0000);
        assert_ne!(pixel(&buffer, surface, right, narrow.y), 0xff0000);
    }
}

#[test]
fn a_bubble_is_as_wide_as_its_picture() {
    let mut list = list(1, 40, 300);
    list.push(
        Message::new("you")
            .unwrap()
            .side(Side::Right)
            .picture(picture(40, 16, [0; 4]), "")
            .unwrap(),
    )
    .unwrap();
    let row = list
        .shown()
        .find(|(_, shown)| matches!(shown, Shown::Image { .. }))
        .unwrap()
        .0;
    // Five cells of picture and a cell each side, unless the header asks
    // for more.
    assert!(row.width < rect(1, 40, 300).width / 2, "{row:?}");
    assert!(row.width >= (5 + 2) * CELL_WIDTH as u32);
}

#[test]
fn a_picture_copies_as_its_text_and_holds_no_text_to_change() {
    let mut board = Board::default();
    let mut list = list(1, 40, 300);
    list.push(
        Message::new("you")
            .unwrap()
            .text("look:")
            .unwrap()
            .picture(picture(8, 8, [0; 4]), "[image: shot.png]")
            .unwrap(),
    )
    .unwrap();
    let copied = list.message_text(0).unwrap();
    assert!(
        copied.contains("look:") && copied.contains("[image: shot.png]"),
        "{copied}"
    );
    list.event(Event::Focus(true), &mut board);
    list.select_all();
    let selected = list.selected_text().unwrap().unwrap();
    assert!(selected.contains("[image: shot.png]"), "{selected}");
    assert_eq!(list.append(0, 1, "more"), Err(Error::Picture));
    let rich = Rich::new("x").unwrap();
    assert_eq!(list.set_rich(0, 1, rich), Err(Error::Picture));
}

#[test]
fn pictures_have_a_budget_of_their_own() {
    let mut list = list(1, 40, 300);
    // 8192 x 2048 is 64 MiB; message clones share their pixels but each counts.
    let big = picture(8192, 2048, [1, 2, 3, 255]);
    let count = MAX_PICTURE_BYTES / big.bytes();
    let big = pictured("a", big, "");
    for _ in 0..count {
        list.push(big.clone()).unwrap();
    }
    assert_eq!(list.push(big.clone()), Err(Error::Limit));
    // Text still has its own room.
    list.push(text("t", "words")).unwrap();
    list.remove_first(1);
    list.push(big.clone()).unwrap();
    // A replace counts what it takes away.
    list.replace(0, text("t", "words")).unwrap();
    list.replace(0, big).unwrap();
}

#[test]
fn a_drag_into_a_pictures_lower_half_takes_its_text() {
    let mut board = Board::default();
    let mut list = list(1, 40, 300);
    // Four rows of picture after a text row.
    list.push(
        Message::new("you")
            .unwrap()
            .text("look:")
            .unwrap()
            .picture(picture(8, 64, [0; 4]), "[image]")
            .unwrap(),
    )
    .unwrap();
    let images: Vec<Rect> = list
        .shown()
        .filter(|(_, shown)| matches!(shown, Shown::Image { .. }))
        .map(|(rect, _)| rect)
        .collect();
    assert_eq!(images.len(), 4);
    let start = at(text_row(&list, 0), 0, 1);
    let mut drag = |end: Rect| {
        press(&mut list, &mut board, start, false, 0);
        release(&mut list, &mut board, at(end, 3, 1), 5);
        list.selected_text().unwrap().map(|text| text.to_string())
    };
    // The upper half stands at the text's start: only the text row.
    assert_eq!(drag(images[1]).as_deref(), Some("look:"));
    // The lower half stands at its end: the text whole.
    assert_eq!(drag(images[2]).as_deref(), Some("look:\n\n[image]"));
}

/// Presses at `from` and releases at `to`, then copies.
fn drag_points(list: &mut Controller, from: (i64, i64), to: (i64, i64)) -> String {
    let mut board = Board::default();
    press(list, &mut board, from, false, 0);
    list.event(Event::Move { x: to.0, y: to.1 }, &mut board);
    release(list, &mut board, to, 10);
    key(list, &mut board, Key::Copy);
    board.copies.last().cloned().unwrap_or_default()
}

fn image_rows(list: &Controller) -> Vec<Rect> {
    list.shown()
        .filter(|(_, shown)| matches!(shown, Shown::Image { .. }))
        .map(|(rect, _)| rect)
        .collect()
}

#[test]
fn a_one_row_picture_has_two_halves() {
    let mut list = list(1, 40, 300);
    list.push(
        Message::new("you")
            .unwrap()
            .text("look:")
            .unwrap()
            .picture(picture(300, 16, [0; 4]), "[image]")
            .unwrap(),
    )
    .unwrap();
    let images = image_rows(&list);
    assert_eq!(images.len(), 1);
    let start = at(text_row(&list, 0), 0, 1);
    let row = images[0];
    assert_eq!(
        drag_points(&mut list, start, (row.x + 40, row.y + 3)),
        "look:"
    );
    assert_eq!(
        drag_points(&mut list, start, (row.x + 40, row.y + 12)),
        "look:\n\n[image]"
    );
}

#[test]
fn a_drag_past_the_view_takes_a_pictures_text_whole() {
    let mut board = Board::default();
    let alt = "[image: a-rather-long-file-name.png]";
    // Below: the last shown row is a picture's; the text whole.
    let mut list = list(1, 40, 300);
    list.push(
        Message::new("you")
            .unwrap()
            .text("look:")
            .unwrap()
            .picture(picture(8, 1000, [0; 4]), alt)
            .unwrap(),
    )
    .unwrap();
    key(&mut list, &mut board, Key::Home);
    let last = list.shown().last().unwrap();
    assert!(matches!(last.1, Shown::Image { .. }), "{:?}", last.1);
    let start = at(text_row(&list, 0), 0, 1);
    let below = list.rect().y + i64::from(list.rect().height) + 40;
    let copied = drag_points(&mut list, start, (start.0, below));
    assert_eq!(copied, format!("look:\n\n{alt}"));
    // Above: the first shown row is in a picture's lower half; the
    // pointer is above the picture, so its text whole.
    let mut list = self::list(1, 40, 160);
    list.push(pictured("a", picture(8, 1000, [0; 4]), "[img]"))
        .unwrap();
    list.push(text("b", "after")).unwrap();
    key(&mut list, &mut board, Key::Home);
    list.event(Event::Wheel { rows: 15 }, &mut board);
    let top = list.shown().next().unwrap().1;
    assert!(
        matches!(top, Shown::Image { row, rows: 20, .. } if row >= 10),
        "{top:?} {:?}",
        rows(&list)
    );
    let end = at(text_row(&list, 0), 5, 1);
    let above = list.rect().y - 40;
    let copied = drag_points(&mut list, end, (end.0, above));
    assert_eq!(copied, "[img]\n\nafter");
}

#[test]
fn a_selected_picture_is_framed_in_the_selections_ground() {
    let mut board = Board::default();
    let mut list = list(1, 40, 300);
    list.push(pictured("a", picture(64, 40, [0, 0, 0, 255]), "[image]"))
        .unwrap();
    list.event(Event::Focus(true), &mut board);
    let surface = surface(1);
    let (_, placed, _) = image_draws(&list, surface)[0];
    let frames = |list: &Controller| {
        let mut out = Vec::new();
        list.emit(surface.bounds(), &mut |draw| {
            if let Primitive::Fill { rect, color } = draw.primitive {
                if color == SELECTED && placed.intersection(rect) == Some(rect) {
                    out.push(rect);
                }
            }
        });
        out
    };
    assert!(frames(&list).is_empty());
    list.select_all();
    let framed = frames(&list);
    // Four edges, two pixels deep, along the picture's own: the sides
    // with each of its three rows, the top and foot with theirs.
    assert_eq!(framed.len(), 2 + 2 * 3, "{framed:?}");
    assert!(framed.iter().any(|r| r.y == placed.y && r.height == 2));
    assert!(framed
        .iter()
        .any(|r| r.x + i64::from(r.width) == placed.x + i64::from(placed.width) && r.width == 2));
}

#[test]
fn a_lists_tag_names_its_pictures() {
    let mut list = list(1, 40, 300);
    list.push(pictured("a", picture(8, 8, [0; 4]), "")).unwrap();
    let surface = surface(1);
    let (untagged, _, _) = image_draws(&list, surface)[0];
    list.set_picture_tag(3);
    let (id, _, _) = image_draws(&list, surface)[0];
    assert_eq!(id >> 48, 3);
    assert_eq!(id & ((1 << 48) - 1), untagged);
    let mut seen = 0;
    list.picture(&UNLIMITED, id, &mut |_| seen += 1);
    list.picture(&UNLIMITED, untagged, &mut |_| seen += 10);
    assert_eq!(seen, 1);
}

#[test]
fn a_picture_scrolled_partly_out_paints_its_slice_and_blends() {
    let font = td_ui::font::pinned().unwrap();
    let mut board = Board::default();
    let surface = surface(1);
    let mut list = list(1, 40, 300);
    // Half-alpha white: each channel 128 plus the ground's 127/255.
    list.push(pictured("a", picture(64, 320, [255, 255, 255, 128]), ""))
        .unwrap();
    key(&mut list, &mut board, Key::Home);
    list.event(Event::Wheel { rows: 5 }, &mut board);
    let mut buffer = vec![0x7a; surface.width * surface.height * 4];
    let scene = Scene {
        surface,
        list: &list,
    };
    Raster::new(&mut buffer, &font, surface, surface.width * 4)
        .unwrap()
        .paint(&scene, surface.bounds())
        .unwrap();
    let (_, placed, _) = image_draws(&list, surface)[0];
    let first = image_rows(&list)[0];
    assert!(placed.y < first.y, "placed above the view: {placed:?}");
    let ground = pixel(
        &buffer,
        surface,
        placed.x + i64::from(placed.width) + 2,
        first.y,
    );
    let blend = |c: u32| 128 + (c * 127 + 127) / 255;
    let expected = (blend(ground >> 16 & 0xff) << 16)
        | (blend(ground >> 8 & 0xff) << 8)
        | blend(ground & 0xff);
    assert_eq!(pixel(&buffer, surface, placed.x, first.y), expected);
    // Nothing above the list.
    let above = list.rect().y - 1;
    assert_eq!(pixel(&buffer, surface, placed.x, above), 0x7a7a7a);
}

#[test]
fn a_picture_without_text_is_framed_only_when_the_selection_passes_it() {
    let mut board = Board::default();
    let mut list = list(1, 40, 300);
    list.push(
        Message::new("you")
            .unwrap()
            .text("look:")
            .unwrap()
            .picture(picture(64, 40, [0, 0, 0, 255]), "")
            .unwrap()
            .text("after")
            .unwrap(),
    )
    .unwrap();
    list.event(Event::Focus(true), &mut board);
    let surface = surface(1);
    let framed = |list: &Controller| {
        let mut any = false;
        let (_, placed, _) = image_draws(list, surface)[0];
        list.emit(surface.bounds(), &mut |draw| {
            if let Primitive::Fill { rect, color } = draw.primitive {
                any |= color == SELECTED && placed.intersection(rect) == Some(rect);
            }
        });
        any
    };
    // Into it from above: the copy takes nothing of it, and it is not
    // framed.
    let start = at(text_row(&list, 0), 0, 1);
    let first = image_rows(&list)[0];
    assert_eq!(
        drag_points(&mut list, start, (first.x + 40, first.y + 3)),
        "look:"
    );
    assert!(!framed(&list));
    // Across it: framed.
    let end = at(text_row(&list, 1), 3, 1);
    drag_points(&mut list, start, end);
    assert!(framed(&list));
}

/// A Sans of exact pixel widths at the prose size, 16 pixels an em of
/// 1000 units: 'i' and ' ' 4 pixels, 'x' 8 and 'm' 16; an 800 ascender
/// and a -300 descender, so its line is taller than a cell.
fn prose_faces() -> Faces {
    let sans = fonts::encoded(
        &[
            // Faces measure their cell by '0'.
            (
                '0',
                fonts::Glyph::Simple(vec![fonts::rectangle(0, 0, 500, 500)]),
                600,
            ),
            (' ', fonts::Glyph::Empty, 250),
            // A combining acute: a mark of no width.
            ('\u{301}', fonts::Glyph::Empty, 0),
            (
                'i',
                fonts::Glyph::Simple(vec![fonts::rectangle(0, 0, 150, 500)]),
                250,
            ),
            (
                'm',
                fonts::Glyph::Simple(vec![fonts::rectangle(0, 0, 900, 500)]),
                1000,
            ),
            (
                'x',
                fonts::Glyph::Simple(vec![fonts::rectangle(0, 0, 400, 500)]),
                500,
            ),
        ],
        800,
        -300,
    );
    let four = |bytes: Vec<u8>| [bytes.clone(), bytes.clone(), bytes.clone(), bytes];
    Faces::new(four(sans.clone()), four(sans)).unwrap()
}

/// `source` as one styled paragraph: `link` over the bytes it names, code
/// over `code`'s, the rest plain.
fn paragraph(
    source: &str,
    link: Option<std::ops::Range<usize>>,
    code: Option<std::ops::Range<usize>>,
) -> Rich {
    let mut rich = Rich::new(source).unwrap();
    let mut at = 0;
    let marks = [(link.clone(), true), (code, false)];
    let mut spans: Vec<(std::ops::Range<usize>, bool)> = marks
        .into_iter()
        .filter_map(|(range, link)| range.map(|range| (range, link)))
        .collect();
    spans.sort_by_key(|(range, _)| range.start);
    for (range, is_link) in spans {
        if at < range.start {
            rich.text(at..range.start, Look::PLAIN, None).unwrap();
        }
        if is_link {
            let target = rich.link("http://x").unwrap();
            rich.text(range.clone(), Look::PLAIN, Some(target)).unwrap();
        } else {
            rich.text(range.clone(), Look::CODE, None).unwrap();
        }
        at = range.end;
    }
    if at < source.len() {
        rich.text(at..source.len(), Look::PLAIN, None).unwrap();
    }
    rich
}

/// With prose faces a styled section wraps by measured width, its rows a
/// prose line tall, each glyph in Sans (code in Mono) at its summed pen;
/// a drag selects and a link answers by the same measures, its tip as
/// wide as its glyphs; without them it is laid on the cell as before.
#[test]
fn styled_text_is_measured_in_prose_faces_when_they_are_loaded() {
    let narrow = "iiiiiiiiii iiiiiiiiii iiiiiiiiii";
    let wide = "mmmm mmmm mmmm";
    for scale in 1..=4u8 {
        let s = i64::from(scale);
        let mut list = list(scale, 18, 300);
        assert!(!list.proportional());
        list.push(
            Message::new("a")
                .unwrap()
                .rich(paragraph(narrow, None, None))
                .unwrap(),
        )
        .unwrap();
        list.push(
            Message::new("b")
                .unwrap()
                .rich(paragraph(wide, None, None))
                .unwrap(),
        )
        .unwrap();
        // On the cell: eighteen columns wrap the narrow text, not the wide.
        let cell = rows(&list);
        assert_eq!(
            cell,
            [
                "H0",
                "iiiiiiiiii ",
                "iiiiiiiiii ",
                "iiiiiiiiii",
                "G0",
                "H1",
                wide,
                "G1"
            ],
            "scale {scale}"
        );
        assert_eq!(
            text_row(&list, 0).height,
            CELL_HEIGHT as u32 * u32::from(scale)
        );
        // In prose: 144 pixels hold the narrow text's 128, and not the
        // wide text's 220.
        list.set_prose(Some(prose_faces())).unwrap();
        assert!(list.proportional());
        assert_eq!(
            rows(&list),
            ["H0", narrow, "G0", "H1", "mmmm mmmm ", "mmmm", "G1"],
            "scale {scale}"
        );
        let metrics = Metrics::new(Some(&prose_faces()), Scale::new(scale).unwrap());
        let line = metrics.line().height.div_ceil(u32::from(scale));
        assert!(line > CELL_HEIGHT as u32);
        let row = text_row(&list, 0);
        assert_eq!(row.height, line * u32::from(scale), "scale {scale}");
        // Each glyph in Sans at its pen, four pixels on, from a cell in.
        let mut glyphs = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| {
            if let Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            } = draw.primitive
            {
                if y == row.y && scalar == 'i' {
                    glyphs.push((x, style.family));
                }
            }
        });
        assert_eq!(glyphs.len(), 30, "scale {scale}");
        let left = row.x + CELL_WIDTH as i64 * s;
        for (nth, (x, family)) in glyphs.iter().take(10).enumerate() {
            assert_eq!(*x, left + 4 * s * nth as i64, "scale {scale}");
            assert_eq!(*family, TextFamily::Sans);
        }
        // A drag from the fifth 'i' to the eighth selects three, by the
        // glyphs' measures, not the cell's.
        let mut board = Board::default();
        let point = |nth: i64| (left + 4 * s * nth + s, row.y + 2 * s);
        press(&mut list, &mut board, point(4), false, 0);
        let (x, y) = point(7);
        list.event(Event::Move { x, y }, &mut board);
        release(&mut list, &mut board, point(7), 10);
        assert_eq!(list.selected_text().unwrap().as_deref(), Some("iii"));
        // Back on the cell, the layout is the cell's again.
        list.set_prose(None).unwrap();
        assert!(!list.proportional());
        assert_eq!(rows(&list), cell, "scale {scale}");
    }
}

/// In prose a link answers a press over its measured glyphs, its tip as
/// wide as they are, and a code span draws in Mono.
#[test]
fn a_prose_link_and_code_span_keep_their_measures() {
    // "ii mm x": the link over "mm", code over "x".
    let source = "ii mm x";
    for scale in 1..=4u8 {
        let s = i64::from(scale);
        let mut list = list(scale, 30, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        list.push(
            Message::new("a")
                .unwrap()
                .rich(paragraph(source, Some(3..5), Some(6..7)))
                .unwrap(),
        )
        .unwrap();
        let row = text_row(&list, 0);
        let left = row.x + CELL_WIDTH as i64 * s;
        // "ii " is twelve pixels, so the link runs 12..44.
        let over = (left + 12 * s + 20 * s, row.y + 2 * s);
        list.hover(Some(over));
        let tip = list.tip().unwrap();
        assert_eq!(
            (tip.rect.x, tip.rect.width),
            (left + 12 * s, 32 * scale as u32)
        );
        let mut board = Board::default();
        press(&mut list, &mut board, over, false, 0);
        assert_eq!(
            release(&mut list, &mut board, over, 10),
            Outcome::Link {
                message: 0,
                section: 0,
                link: 0
            },
            "scale {scale}"
        );
        // Off its glyphs, past the link's end, no link.
        list.hover(Some((left + 46 * s, row.y + 2 * s)));
        assert!(list.tip().is_none());
        let mut code = None;
        list.emit(surface(scale).bounds(), &mut |draw| {
            if let Primitive::Glyph {
                scalar: 'x', style, ..
            } = draw.primitive
            {
                code = Some(style.family);
            }
        });
        assert_eq!(code, Some(TextFamily::Mono));
    }
}

/// A resize to another scale measures again at it: a styled row stays a
/// prose line tall there.
#[test]
fn a_new_scale_measures_prose_again() {
    let mut list = list(1, 18, 300);
    list.set_prose(Some(prose_faces())).unwrap();
    list.push(
        Message::new("a")
            .unwrap()
            .rich(paragraph("iiii", None, None))
            .unwrap(),
    )
    .unwrap();
    for scale in [2u8, 3, 1] {
        list.resize(surface(scale), rect(scale, 18, 300)).unwrap();
        assert!(list.proportional());
        let metrics = Metrics::new(Some(&prose_faces()), Scale::new(scale).unwrap());
        let line = metrics.line().height.div_ceil(u32::from(scale));
        assert_eq!(
            text_row(&list, 0).height,
            line * u32::from(scale),
            "scale {scale}"
        );
    }
}

/// A word carried down to a new row in prose leaves the scalar that broke
/// it no room when advances differ: that scalar starts a row of its own,
/// so no row is wider than its limit.
#[test]
fn a_prose_row_never_runs_past_its_limit() {
    // 18 columns: 144 pixels; "i " is 8, seventeen 'x' 136, 'm' 16.
    let source = format!("i {}m", "x".repeat(17));
    for scale in 1..=4u8 {
        let mut list = list(scale, 18, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        list.push(
            Message::new("a")
                .unwrap()
                .rich(paragraph(&source, None, None))
                .unwrap(),
        )
        .unwrap();
        let expected = ["H0", "i ", "xxxxxxxxxxxxxxxxx", "m", "G0"];
        assert_eq!(rows(&list), expected, "scale {scale}");
    }
}

/// A mark of no width goes with the scalar before it, and a control
/// scalar draws as the replacement it was measured as.
#[test]
fn prose_marks_and_controls_draw_as_measured() {
    for scale in 1..=4u8 {
        let s = i64::from(scale);
        let mut list = list(scale, 30, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        // 'i' 'i' a combining acute, 'i' a bell 'i'.
        let source = "ii\u{301}i\u{7}i";
        list.push(
            Message::new("a")
                .unwrap()
                .rich(paragraph(source, None, None))
                .unwrap(),
        )
        .unwrap();
        let row = text_row(&list, 0);
        let left = row.x + CELL_WIDTH as i64 * s;
        // A drag from before the first 'i' to past the second's middle
        // takes the mark with it.
        let mut board = Board::default();
        let at = |pixels: i64| (left + pixels * s, row.y + 2 * s);
        press(&mut list, &mut board, at(1), false, 0);
        let (x, y) = at(7);
        list.event(Event::Move { x, y }, &mut board);
        release(&mut list, &mut board, at(7), 10);
        assert_eq!(
            list.selected_text().unwrap().as_deref(),
            Some("ii\u{301}"),
            "scale {scale}"
        );
        let mut drawn = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| {
            if let Primitive::Glyph { scalar, y, .. } = draw.primitive {
                if y == row.y {
                    drawn.push(scalar);
                }
            }
        });
        assert!(drawn.contains(&'\u{fffd}'), "scale {scale}: {drawn:?}");
        assert!(!drawn.contains(&'\u{7}'), "scale {scale}: {drawn:?}");
    }
}

/// In prose a block's prefix draws in the monospace face a cell a
/// character, on the text's line and kept off its text, and a link's
/// underline sits on the prose baseline.
#[test]
fn a_prose_prefix_and_underline_sit_on_the_baseline() {
    for scale in 1..=4u8 {
        let s = i64::from(scale);
        let cell = CELL_WIDTH as i64 * s;
        let mut list = list(scale, 30, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        let mut rich = Rich::new("- ii").unwrap();
        rich.block("\u{2022} ", "  ", false).unwrap();
        let link = rich.link("http://x").unwrap();
        rich.text(2..4, Look::PLAIN, Some(link)).unwrap();
        list.push(Message::new("a").unwrap().rich(rich).unwrap())
            .unwrap();
        let row = text_row(&list, 0);
        let text = row.x + cell + 2 * cell;
        let baseline = i64::from(
            Metrics::new(Some(&prose_faces()), Scale::new(scale).unwrap())
                .line()
                .baseline,
        );
        let (mut bullet, mut underline) = (None, Vec::new());
        list.emit(surface(scale).bounds(), &mut |draw| match draw.primitive {
            Primitive::Glyph {
                x,
                y,
                scalar: '\u{2022}',
                style,
            } => bullet = Some((x, y, style.family, draw.clip)),
            // Each glyph's underline under its own advance.
            Primitive::Fill { rect, color } if color == ACCENT => underline.push(rect),
            _ => {}
        });
        let (x, y, family, clip) = bullet.unwrap();
        assert_eq!((x, y, family), (row.x + cell, row.y, TextFamily::Mono));
        assert_eq!(clip.x + i64::from(clip.width), text, "scale {scale}");
        assert_eq!(underline.len(), 2, "scale {scale}");
        let mut x = text;
        for rect in underline {
            assert_eq!((rect.x, rect.y), (x, row.y + baseline), "scale {scale}");
            x += i64::from(rect.width);
        }
        assert_eq!(x, text + 8 * s, "scale {scale}");
    }
}

/// A bubble is as wide as its styled text measures in prose, not as many
/// cells as it has characters.
#[test]
fn a_prose_bubble_is_as_wide_as_its_text_measures() {
    for scale in 1..=4u8 {
        let cell = (CELL_WIDTH * usize::from(scale)) as i64;
        let mut list = list(scale, 60, 300);
        let index = list
            .push(
                Message::new("assistant")
                    .unwrap()
                    .rich(paragraph(&"i".repeat(40), None, None))
                    .unwrap()
                    .side(Side::Left),
            )
            .unwrap();
        // Forty columns and a cell each side.
        assert_eq!(i64::from(bubble(&list, index).0.width), 42 * cell);
        // 160 pixels are twenty cells; the header's 21 cells are wider.
        list.set_prose(Some(prose_faces())).unwrap();
        assert_eq!(i64::from(bubble(&list, index).0.width), 22 * cell);
    }
}

/// `Look::MONO` measures and draws in the monospace face without code's
/// ground: on the cell it is plain.
#[test]
fn mono_text_is_monospace_without_a_ground() {
    for scale in 1..=4u8 {
        let mut list = list(scale, 30, 300);
        let mut rich = Rich::new("| x |").unwrap();
        rich.text(0..5, Look::MONO, None).unwrap();
        list.push(Message::new("a").unwrap().rich(rich).unwrap())
            .unwrap();
        let cell_draws = draws(&list, scale);
        list.set_prose(Some(prose_faces())).unwrap();
        let mut families = Vec::new();
        let mut grounds = 0;
        list.emit(surface(scale).bounds(), &mut |draw| match draw.primitive {
            Primitive::Glyph {
                scalar: 'x', style, ..
            } => families.push(style.family),
            Primitive::Fill { color, .. } if color == CHROME => grounds += 1,
            _ => {}
        });
        assert_eq!(families, [TextFamily::Mono], "scale {scale}");
        let mut plain = Rich::new("| x |").unwrap();
        plain.text(0..5, Look::PLAIN, None).unwrap();
        let mut other = list_of(scale, plain);
        assert_eq!(draws(&other, scale), cell_draws, "scale {scale}");
        other.set_prose(Some(prose_faces())).unwrap();
        let mut plain_grounds = 0;
        other.emit(surface(scale).bounds(), &mut |draw| {
            if matches!(draw.primitive, Primitive::Fill { color, .. } if color == CHROME) {
                plain_grounds += 1;
            }
        });
        assert_eq!(grounds, plain_grounds, "scale {scale}");
    }
}

fn list_of(scale: u8, rich: Rich) -> Controller {
    let mut list = list(scale, 30, 300);
    list.push(Message::new("a").unwrap().rich(rich).unwrap())
        .unwrap();
    list
}

fn draws(list: &Controller, scale: u8) -> Vec<Draw> {
    let mut out = Vec::new();
    list.emit(surface(scale).bounds(), &mut |draw| out.push(draw));
    out
}

/// `size` pixels an em at `scale`, as a heading's class takes it.
fn sized(pixels: u32, scale: u8) -> Size {
    Size::new(pixels * u32::from(scale)).unwrap()
}

/// In prose `Look::LARGER` text is half again the prose size: measured
/// and wrapped at it, its row as tall as its line, its glyphs that size.
#[test]
fn larger_text_wraps_and_stands_at_its_size() {
    for scale in 1..=4u8 {
        let s = i64::from(scale);
        // 18 columns: 144 pixels; an 'm' is 24 at 24 pixels an em.
        let mut list = list(scale, 18, 300);
        let mut rich = Rich::new("mmmmmmm").unwrap();
        rich.text(0..7, Look::LARGER, None).unwrap();
        list.push(Message::new("a").unwrap().rich(rich).unwrap())
            .unwrap();
        list.set_prose(Some(prose_faces())).unwrap();
        assert_eq!(rows(&list), ["H0", "mmmmmm", "m", "G0"], "scale {scale}");
        let metrics = Metrics::new(Some(&prose_faces()), Scale::new(scale).unwrap());
        let line = metrics.line_at(sized(24, scale));
        let row = text_row(&list, 0);
        assert_eq!(
            row.height,
            line.height.div_ceil(u32::from(scale)) * u32::from(scale),
            "scale {scale}"
        );
        assert!(row.height > metrics.line().height);
        let left = row.x + CELL_WIDTH as i64 * s;
        let mut glyphs = Vec::new();
        list.emit(surface(scale).bounds(), &mut |draw| {
            if let Primitive::Glyph { x, y, style, .. } = draw.primitive {
                if y == row.y {
                    glyphs.push((x, style.size));
                }
            }
        });
        assert_eq!(glyphs.len(), 6, "scale {scale}");
        for (nth, (x, size)) in glyphs.into_iter().enumerate() {
            assert_eq!(x, left + 24 * s * nth as i64, "scale {scale}");
            assert_eq!(size, sized(24, scale));
        }
        // The wrapped row, starting inside the run, is as large.
        let next = text_row(&list, 1);
        assert_eq!(next.height, row.height, "scale {scale}");
        let mut last = None;
        list.emit(surface(scale).bounds(), &mut |draw| {
            if let Primitive::Glyph { y, style, .. } = draw.primitive {
                if y == next.y {
                    last = Some(style.size);
                }
            }
        });
        assert_eq!(last, Some(sized(24, scale)), "scale {scale}");
    }
}

/// Text of two sizes on one row shares its baseline: the row is the
/// larger's line, and the smaller glyph's top sits lower by the
/// difference of their baselines.
#[test]
fn sizes_on_one_row_share_a_baseline() {
    for scale in 1..=4u8 {
        let mut list = list(scale, 30, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        let mut rich = Rich::new("i m").unwrap();
        rich.text(0..2, Look::PLAIN, None).unwrap();
        rich.text(2..3, Look::LARGE, None).unwrap();
        list.push(Message::new("a").unwrap().rich(rich).unwrap())
            .unwrap();
        let metrics = Metrics::new(Some(&prose_faces()), Scale::new(scale).unwrap());
        let large = metrics.line_at(sized(20, scale));
        let row = text_row(&list, 0);
        assert_eq!(
            row.height,
            large.height.div_ceil(u32::from(scale)) * u32::from(scale)
        );
        let (mut small, mut big) = (None, None);
        list.emit(surface(scale).bounds(), &mut |draw| {
            if let Primitive::Glyph { scalar, y, .. } = draw.primitive {
                match scalar {
                    'i' => small = Some(y),
                    'm' => big = Some(y),
                    _ => {}
                }
            }
        });
        assert_eq!(big, Some(row.y), "scale {scale}");
        let drop = i64::from(large.baseline) - i64::from(metrics.line().baseline);
        assert!(drop > 0);
        assert_eq!(small, Some(row.y + drop), "scale {scale}");
    }
}

/// On the cell the size looks change nothing: the rows and the draw
/// stream are plain text's.
#[test]
fn size_looks_are_plain_on_the_cell() {
    for scale in 1..=4u8 {
        let mut large = Rich::new("mm ii").unwrap();
        large.text(0..2, Look::LARGER, None).unwrap();
        large.text(2..5, Look::LARGE, None).unwrap();
        let mut plain = Rich::new("mm ii").unwrap();
        plain.text(0..5, Look::PLAIN, None).unwrap();
        let (large, plain) = (list_of(scale, large), list_of(scale, plain));
        assert_eq!(rows(&large), rows(&plain));
        assert_eq!(draws(&large, scale), draws(&plain, scale), "scale {scale}");
    }
}

/// On a heading row, a prefix at the prose size stands on the row's
/// baseline, and a strike through larger text sits as high above it as
/// that size's baseline is to the prose size's; both size looks together
/// are the larger.
#[test]
fn a_heading_row_keeps_its_prefix_and_strike_on_its_baseline() {
    for scale in 1..=4u8 {
        let s = i64::from(scale);
        let mut list = list(scale, 30, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        let mut rich = Rich::new("- mm").unwrap();
        rich.block("\u{2022} ", "  ", false).unwrap();
        let look = Look::LARGE.with(Look::LARGER).with(Look::STRIKE);
        rich.text(2..4, look, None).unwrap();
        list.push(Message::new("a").unwrap().rich(rich).unwrap())
            .unwrap();
        let metrics = Metrics::new(Some(&prose_faces()), Scale::new(scale).unwrap());
        let (large, prose) = (
            i64::from(metrics.line_at(sized(24, scale)).baseline),
            i64::from(metrics.line().baseline),
        );
        let row = text_row(&list, 0);
        let (mut bullet, mut sizes, mut strikes) = (None, Vec::new(), Vec::new());
        list.emit(surface(scale).bounds(), &mut |draw| match draw.primitive {
            Primitive::Glyph {
                scalar: '\u{2022}',
                y,
                ..
            } => bullet = Some(y),
            Primitive::Glyph {
                scalar: 'm', style, ..
            } => sizes.push(style.size),
            Primitive::Fill { rect, color } if color == INK => strikes.push(rect.y),
            _ => {}
        });
        assert_eq!(bullet, Some(row.y + large - prose), "scale {scale}");
        assert_eq!(sizes, [sized(24, scale); 2], "scale {scale}");
        let middle = 6 * s * large / prose;
        assert_eq!(strikes, [row.y + large - middle; 2], "scale {scale}");
    }
}

/// Prose rows read back as their text, a scalar a cell: a bullet's
/// prefix and its row, and a heading row of two sizes.
#[test]
fn prose_rows_read_back_as_their_text() {
    for scale in 1..=4u8 {
        let mut list = list(scale, 40, 300);
        list.set_prose(Some(prose_faces())).unwrap();
        // Wide 'm's put a pen past the cells read so far: still one run.
        let mut rich = Rich::new("- iiii mmmm x\n\ni m").unwrap();
        rich.block("\u{2022} ", "  ", false).unwrap();
        rich.text(2..13, Look::PLAIN, None).unwrap();
        rich.gap().unwrap();
        rich.text(15..17, Look::PLAIN, None).unwrap();
        rich.text(17..18, Look::LARGER, None).unwrap();
        list.push(Message::new("a").unwrap().rich(rich).unwrap())
            .unwrap();
        let scene = Scene {
            surface: surface(scale),
            list: &list,
        };
        let (_, _, text) = td_ui::driven::text(&scene).unwrap();
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        assert!(
            lines.contains(&"\u{2022} iiii mmmm x"),
            "scale {scale}: {text}"
        );
        assert!(lines.contains(&"i m"), "scale {scale}: {text}");
    }
}

/// A composition of `draws`, in order, over a surface `width` by `height`
/// at scale one.
struct Draws {
    surface: Surface,
    draws: Vec<Draw>,
}

impl Draws {
    fn new(width: usize, height: usize) -> Self {
        Self {
            surface: Surface::new(width, height, Scale::new(1).unwrap()).unwrap(),
            draws: Vec::new(),
        }
    }

    /// `text` in Sans at `size` pixels an em (the prose size for none),
    /// its tops at `y` and its pens `step` apart from `x`.
    fn prose(mut self, text: &str, x: i64, y: i64, step: i64, size: Option<u32>) -> Self {
        let mut style = GlyphStyle::medium(INK, PAPER).with_family(TextFamily::Sans);
        if let Some(size) = size {
            style = style.with_size(Size::new(size).unwrap());
        }
        for (nth, scalar) in text.chars().enumerate() {
            self.draws.push(Draw {
                clip: self.surface.bounds(),
                primitive: Primitive::Glyph {
                    x: x + step * nth as i64,
                    y,
                    scalar,
                    style,
                },
            });
        }
        self
    }

    /// A cell glyph at cell `column` of grid row `row`.
    fn cell(mut self, scalar: char, column: i64, row: i64) -> Self {
        self.draws.push(Draw {
            clip: self.surface.bounds(),
            primitive: Primitive::Glyph {
                x: column * CELL_WIDTH as i64,
                y: row * CELL_HEIGHT as i64,
                scalar,
                style: GlyphStyle::medium(INK, PAPER),
            },
        });
        self
    }

    fn fill(mut self, x: i64, y: i64, width: u32, height: u32) -> Self {
        self.draws.push(Draw {
            clip: self.surface.bounds(),
            primitive: Primitive::Fill {
                rect: Rect {
                    x,
                    y,
                    width,
                    height,
                },
                color: PAPER,
            },
        });
        self
    }

    fn read(&self) -> String {
        td_ui::driven::text(self).unwrap().2
    }
}

impl Composition for Draws {
    fn surface(&self) -> Surface {
        self.surface
    }
    fn emit(&self, _damage: Rect, sink: &mut dyn FnMut(Draw)) {
        for draw in &self.draws {
            sink(*draw);
        }
    }
}

/// A prose line narrower a scalar than a cell reads whole, past the
/// grid's columns; under paint drawn after it, a glyph is not read, and
/// one read toward that paint reads on past it, never over it.
#[test]
fn prose_reads_past_the_grid_and_not_under_later_paint() {
    let line = "abcdefghijklmnopqrst";
    let whole = Draws::new(80, 32).prose(line, 0, 0, 4, None);
    let (rows, columns, text) = td_ui::driven::text(&whole).unwrap();
    assert_eq!((rows, columns), (2, 10));
    assert_eq!(text, line);
    // Paint over pixels 40 to 80 after the line: 'k' (at 40) onward is
    // under it; "fghij", standing left of it, reads on past it.
    let covered = Draws::new(80, 32)
        .prose(line, 0, 0, 4, None)
        .fill(40, 0, 40, 32);
    assert_eq!(covered.read(), "abcde     fghij");
    // A scrollbar's thumb, drawn last over cell 8 alone, past the line's
    // pixels: none of the line is hidden, and it reads whole through it.
    let thumb = Draws::new(80, 32)
        .prose("abcdefghijkl", 0, 0, 4, None)
        .fill(64, 0, 12, 32);
    assert_eq!(thumb.read(), "abcdefghijkl");
    // Paint before the line hides none of it.
    let under = Draws::new(80, 32)
        .fill(0, 0, 80, 32)
        .prose(line, 0, 0, 4, None);
    assert_eq!(under.read(), line);
}

/// Cell text drawn after prose reads as it did: a dialog's glyph beside
/// or over a prose line is never written over.
#[test]
fn later_cell_text_reads_over_prose() {
    // A glyph two pixels into cell 0, then paint and a cell glyph there.
    let over = Draws::new(80, 32)
        .prose("a", 2, 0, 4, None)
        .fill(0, 0, 8, 16)
        .cell('X', 0, 0);
    assert_eq!(over.read(), "X");
    // A panel over pixels 24 to 80 with a glyph in its cell 3: the line's
    // visible "abcdef" reads around the glyph and the panel's cells.
    let beside = Draws::new(80, 32)
        .prose("abcdefghijklmnopqrst", 0, 0, 4, None)
        .fill(24, 0, 56, 16)
        .cell('Z', 3, 0);
    assert_eq!(beside.read(), "abcZ      def");
    // A tooltip's paint, a pixel below the line's top, covers no whole
    // cell: its glyph alone holds its cell, hiding 'g' and 'h' (at 24
    // and 28) under its ground, and the line reads around it.
    let tip = Draws::new(80, 32)
        .prose("abcdefghij", 0, 0, 4, None)
        .fill(0, 1, 80, 22)
        .cell('Z', 3, 0);
    assert_eq!(tip.read(), "abcZdefij");
}

/// Text of two sizes on one baseline is one line at every phase of the
/// grid: the larger's top higher by its baseline's difference.
#[test]
fn sizes_on_a_baseline_read_as_one_line_at_every_phase() {
    for phase in 0..16 {
        let baseline = 40 + phase;
        // Baselines a little past the em, as in Noto: 26 at 24, 17 at 16.
        let read = Draws::new(160, 96)
            .prose("MM", 0, baseline - 26, 20, Some(24))
            .prose(" ii", 40, baseline - 17, 4, Some(16))
            .read();
        assert_eq!(read.trim(), "MM ii", "phase {phase}");
    }
}

/// Lines closer than a cell read on rows of their own, in order.
#[test]
fn close_lines_read_on_rows_of_their_own() {
    let read = Draws::new(80, 64)
        .prose("aaa", 0, 0, 4, Some(10))
        .prose("bbb", 0, 12, 4, Some(10))
        .read();
    assert_eq!(read, "aaa\nbbb");
}

#[test]
fn the_toolkit_keeps_message_lists_shareable() {
    fn shared<T: Send + Sync>() {}
    shared::<Message>();
    shared::<Controller>();
}
