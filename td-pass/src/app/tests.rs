#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use super::*;
use crate::protocol::Role;
use std::path::PathBuf;
use td_ui::window::Refusal;

#[test]
fn an_unretained_refusal_still_shows_why_the_notebook_stopped() {
    let mut app = watched();
    app.reply(Reply::Refused {
        text: String::new(),
    });
    assert!(matches!(&app.phase, Phase::Refused(text) if !text.is_empty()));
    assert!(matches!(&app.status, Cow::Borrowed(_)));
    let op = 47;
    app.busy = Some(Busy::Keys {
        op,
        what: KeyOp::Add,
    });
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: String::new(),
            stale: false,
            uncertain: true,
            cancelled: false,
        },
    });
    assert!(app.status.contains("lock and unlock again"));
}

/// A clipboard that records what it is offered and answers pastes.
#[derive(Default)]
struct Board {
    copies: Vec<String>,
    pastes: usize,
}

impl Clipboard for Board {
    fn available(&self) -> bool {
        true
    }
    fn has_text(&self) -> bool {
        true
    }
    fn pasting(&self) -> bool {
        false
    }
    fn copy(&mut self, text: Arc<str>) -> Result<(), Refusal> {
        self.copies.push(text.to_string());
        Ok(())
    }
    fn paste(&mut self) -> Result<(), Refusal> {
        self.pastes += 1;
        Ok(())
    }
}

/// A new app whose host's lock is watched, so it may unlock.
fn watched() -> App {
    let mut app = App::new().unwrap();
    app.host(HostEvent::Watched);
    app
}

fn key(app: &mut App, board: &mut Board, chord: &str) {
    app.input(
        Input::Key {
            chord,
            repeat: false,
        },
        board,
    );
}

fn typed(app: &mut App, board: &mut Board, text: &str) {
    for c in text.chars() {
        key(app, board, &c.to_string());
    }
}

fn label(role: Role, fingerprint: &str) -> KeyLabel {
    KeyLabel {
        role,
        kind: KeyKind::SecurityKey,
        fingerprint: fingerprint.to_owned(),
    }
}

/// What the open question says, its title, details and buttons.
fn dialog_text(app: &App) -> String {
    format!("{:?}", app.dialog.as_ref().map(|(dialog, _)| dialog))
}

fn item(id: u8, title: &str) -> Item {
    Item {
        id: [id; 16],
        revision: 1,
        title: Text::new(title.to_owned()),
    }
}

fn op_of(out: &[Out]) -> Op {
    out.iter()
        .find_map(|out| match out {
            Out::Send(
                Command::Unlock { op, .. }
                | Command::Create { op, .. }
                | Command::Apply { op, .. }
                | Command::AddKey { op, .. }
                | Command::ReplaceKeys { op, .. }
                | Command::Export { op, .. }
                | Command::ReadCopy { op, .. }
                | Command::Import { op, .. },
            ) => Some(*op),
            _ => None,
        })
        .expect("an operation")
}

/// An app unlocked with the primary key over `entries`, its PIN typed
/// at the prompt.
fn unlocked(board: &mut Board, entries: Vec<Item>) -> App {
    let mut app = watched();
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Open)]));
    app.reply(Reply::Opened {
        keys: Some(vec![
            label(Role::Primary, "0a0b0c0d"),
            label(Role::Backup, "01020304"),
        ]),
    });
    key(&mut app, board, "Return");
    let out = app.take_out();
    assert!(matches!(
        out[..],
        [Out::Send(Command::Unlock { key: 0, .. })]
    ));
    let op = op_of(&out);
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "unlock",
            role: Role::Primary,
            key: Some("0a0b0c0d".to_owned()),
            pin: None,
            computer: false,
        },
    });
    key(&mut app, board, "Return");
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Proceed)] if o == op));
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "unlock",
            role: Role::Primary,
            key: Some("0a0b0c0d".to_owned()),
            pin: Some(PinUse::Authorize),
            computer: false,
        },
    });
    // A PIN too short keeps the prompt and sends nothing.
    typed(&mut app, board, "123");
    key(&mut app, board, "Return");
    assert!(app.take_out().is_empty());
    assert!(app.prompt.is_some());
    assert_eq!(app.status, "A PIN has 4 to 63 printable ASCII characters");
    typed(&mut app, board, "4");
    key(&mut app, board, "Return");
    match &app.take_out()[..] {
        [Out::Answer(o, Answer::Pin(pin))] => {
            assert_eq!(*o, op);
            assert_eq!(pin.as_slice(), b"1234");
        }
        other => panic!("{other:?}"),
    }
    assert!(app.prompt.is_none());
    app.reply(Reply::Unlocked {
        op,
        entries,
        keys: two_keys(),
    });
    assert!(matches!(app.phase, Phase::Unlocked(_)));
    app
}

/// The primary, which unlocked the notebook, and one backup.
fn two_keys() -> Keys {
    Keys {
        labels: vec![
            label(Role::Primary, "0a0b0c0d"),
            label(Role::Backup, "01020304"),
        ],
        using: Some(0),
    }
}

/// Opens the keys view of an unlocked notebook.
fn keys_view(board: &mut Board) -> App {
    let mut app = unlocked(board, vec![item(1, "Bank")]);
    key(&mut app, board, "C-k");
    assert!(notebook(&app).keys.showing);
    assert_eq!(app.focus, Focus::Keys);
    assert_eq!(notebook(&app).keys.list.selected(), Some(0));
    app
}

fn notebook(app: &App) -> &Notebook {
    match &app.phase {
        Phase::Unlocked(notebook) => notebook,
        _ => panic!("locked"),
    }
}

/// Opens the entry the list selects after `chord`, answering its read.
fn open(app: &mut App, board: &mut Board, chord: &str, body: &str) {
    key(app, board, chord);
    let id = match &app.take_out()[..] {
        [Out::Send(Command::Read { id })] => *id,
        other => panic!("{other:?}"),
    };
    let title = notebook(app)
        .entries
        .iter()
        .find(|item| item.id == id)
        .unwrap()
        .title
        .clone();
    app.reply(Reply::Entry {
        id,
        revision: 1,
        title,
        body: Bytes::copy(body.as_bytes()),
        password: Text::default(),
    });
}

fn text(app: &App) -> String {
    let (tab, _) = app.open_tab().unwrap();
    app.pane.editor().document(tab).unwrap().text().to_owned()
}

#[test]
fn unlocking_lists_the_titles_and_the_search_filters_them() {
    let mut board = Board::default();
    let mut app = unlocked(
        &mut board,
        vec![item(1, "Bank"), item(2, "Mail"), item(3, "Bike lock")],
    );
    assert_eq!(app.focus, Focus::Search);
    assert_eq!(notebook(&app).shown, [0, 1, 2]);
    typed(&mut app, &mut board, "b");
    assert_eq!(notebook(&app).shown, [0, 2]);
    key(&mut app, &mut board, "Escape");
    assert_eq!(notebook(&app).shown, [0, 1, 2]);
    assert!(app.take_out().is_empty());
}

#[test]
fn an_entry_opens_under_the_vault_policy_and_saves_its_revision() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    key(&mut app, &mut board, "Return");
    assert_eq!(app.focus, Focus::List);
    open(&mut app, &mut board, "Down", "pin 1234\r\nmore\r\n");
    let (tab, _) = app.open_tab().unwrap();
    let document = app.pane.editor().document(tab).unwrap();
    assert!(!document.fillable());
    assert!(!app.dirty());
    key(&mut app, &mut board, "Return");
    assert_eq!(app.focus, Focus::Editor);
    typed(&mut app, &mut board, "x");
    assert!(app.dirty());
    key(&mut app, &mut board, "C-s");
    let out = app.take_out();
    let op = op_of(&out);
    match &out[..] {
        [Out::Send(Command::Apply {
            change:
                Change::Edit {
                    id,
                    base,
                    title,
                    body,
                },
            ..
        })] => {
            assert_eq!((*id, *base), ([1; 16], 1));
            assert_eq!(title.as_str(), "Bank");
            // The entry keeps its own line endings.
            assert_eq!(body.as_str(), "xpin 1234\r\nmore\r\n");
        }
        other => panic!("{other:?}"),
    }
    // An edit while saving stays unsaved after the save.
    typed(&mut app, &mut board, "y");
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    assert_eq!(notebook(&app).open.as_ref().unwrap().revision, 2);
    assert!(app.dirty());
    assert_eq!(app.status, "Saved");
}

#[test]
fn a_failed_save_keeps_the_entry_dirty() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-s");
    let op = op_of(&app.take_out());
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "the entry changed since it was opened; nothing was saved".to_owned(),
            stale: true,
            uncertain: false,
            cancelled: false,
        },
    });
    assert!(app.dirty());
    assert!(app.busy.is_none());
    assert!(app.status.contains("nothing was saved"));
}

#[test]
fn leaving_a_dirty_entry_asks_and_discard_reads_the_next() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "F6");
    assert_eq!(app.focus, Focus::Search);
    key(&mut app, &mut board, "Return");
    key(&mut app, &mut board, "Down");
    assert!(app.dialog.is_some());
    assert!(app.take_out().is_empty());
    // The list keeps the open entry while the choice waits.
    assert_eq!(notebook(&app).list.selected(), Some(0));
    // Cancel, Discard, Save: focus starts on Cancel.
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    assert!(app.dialog.is_none());
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::Read { id: [2, ..] })]
    ));
    assert!(!app.dirty());
}

#[test]
fn copy_and_cut_take_exactly_the_selection() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "one\r\ntwo\r\n");
    key(&mut app, &mut board, "Return");
    // Without a selection a copy takes nothing, not the caret's line.
    key(&mut app, &mut board, "C-c");
    assert!(board.copies.is_empty());
    key(&mut app, &mut board, "C-a");
    key(&mut app, &mut board, "C-c");
    assert_eq!(board.copies, ["one\r\ntwo\r\n"]);
    key(&mut app, &mut board, "C-x");
    assert_eq!(board.copies.len(), 2);
    assert_eq!(text(&app), "");
    key(&mut app, &mut board, "C-v");
    assert_eq!(board.pastes, 1);
    app.input(Input::Paste("pasted\n"), &mut board);
    // Held with LF, saved with the entry's own ending.
    assert_eq!(text(&app), "pasted\n");
    key(&mut app, &mut board, "C-s");
    assert!(matches!(&app.take_out()[..], [Out::Send(Command::Apply {
        change: Change::Edit { body, .. }, ..
    })] if body.as_str() == "pasted\r\n"));
}

#[test]
fn lock_forgets_every_title_body_and_query_and_withdraws_the_clipboard() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    typed(&mut app, &mut board, "ba");
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "secret");
    key(&mut app, &mut board, "C-l");
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    assert!(matches!(app.phase, Phase::Locking));
    assert_eq!(app.pane.editor().tabs().count(), 0);
    assert!(app.take_withdrawal());
    assert!(!app.take_withdrawal());
    assert!(app.take_scrub());
    assert!(!app.take_scrub());
    app.reply(Reply::Locked {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    assert!(matches!(app.phase, Phase::Locked { keys: Some(_), .. }));
}

#[test]
fn lock_during_an_operation_cancels_it_and_ignores_its_late_answers() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-s");
    let op = op_of(&app.take_out());
    // A dirty entry asks even on lock; a save in flight leaves Discard.
    key(&mut app, &mut board, "C-l");
    let (dialog, _) = app.dialog.as_ref().unwrap();
    assert!(dialog
        .action_rect(confirmations::Focus::Alternate)
        .is_none());
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    // The save's late commit is not taken for the locked notebook's.
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    assert!(app.notebook().is_none());
    assert!(app.take_out().is_empty());
    // A key addition locked in flight: its late prompt is declined.
    let mut app = keys_view(&mut board);
    key(&mut app, &mut board, "Insert");
    let op = op_of(&app.take_out());
    key(&mut app, &mut board, "C-l");
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    app.reply(Reply::Ask {
        op,
        ask: add_ask(None),
    });
    assert!(app.prompt.is_none());
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Decline)] if o == op));
}

#[test]
fn a_new_entry_needs_a_title_and_saves_as_a_creation() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, Vec::new());
    key(&mut app, &mut board, "C-n");
    assert_eq!(app.focus, Focus::Title);
    key(&mut app, &mut board, "C-s");
    assert_eq!(app.status, "An entry needs a title");
    typed(&mut app, &mut board, "Wifi");
    key(&mut app, &mut board, "Return");
    assert_eq!(app.focus, Focus::Password);
    key(&mut app, &mut board, "Tab");
    typed(&mut app, &mut board, "pass");
    key(&mut app, &mut board, "C-s");
    let out = app.take_out();
    let op = op_of(&out);
    match &out[..] {
        [Out::Send(Command::Apply {
            change: Change::Create { title, body },
            ..
        })] => {
            assert_eq!(title.as_str(), "Wifi");
            assert_eq!(body.as_str(), "pass");
        }
        other => panic!("{other:?}"),
    }
    app.reply(Reply::Committed {
        op,
        id: [9; 16],
        revision: Some(1),
    });
    assert_eq!(notebook(&app).entries.len(), 1);
    assert_eq!(notebook(&app).list.selected(), Some(0));
    assert!(!app.dirty());
}

#[test]
fn rename_saves_only_the_title_and_delete_asks_first() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "F2");
    assert_eq!(app.focus, Focus::Title);
    typed(&mut app, &mut board, "Credit union");
    key(&mut app, &mut board, "C-s");
    let out = app.take_out();
    assert!(matches!(&out[..], [Out::Send(Command::Apply {
        change: Change::Rename { title, .. }, ..
    })] if title.as_str() == "Credit union"));
    app.reply(Reply::Committed {
        op: op_of(&out),
        id: [1; 16],
        revision: Some(2),
    });
    assert_eq!(notebook(&app).entries[0].title.as_str(), "Credit union");
    key(&mut app, &mut board, "S-Tab");
    assert_eq!(app.focus, Focus::List);
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_some());
    assert!(app.take_out().is_empty());
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(matches!(
        &out[..],
        [Out::Send(Command::Apply {
            change: Change::Delete {
                id: [1, ..],
                base: 2
            },
            ..
        })]
    ));
    app.reply(Reply::Committed {
        op: op_of(&out),
        id: [1; 16],
        revision: None,
    });
    assert!(notebook(&app).entries.is_empty());
    assert!(app.open_tab().is_none());
}

#[test]
fn declining_the_prompt_answers_decline_and_a_cancel_reads_as_cancelled() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened { keys: None });
    key(&mut app, &mut board, "Return");
    // Cancel, One key only, Primary and backup.
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(matches!(
        out[..],
        [Out::Send(Command::Create {
            backup: Some(KeyKind::SecurityKey),
            ..
        })]
    ));
    let op = op_of(&out);
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "create",
            role: Role::Primary,
            key: None,
            pin: None,
            computer: false,
        },
    });
    key(&mut app, &mut board, "Escape");
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Decline)] if o == op));
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "the operation was cancelled".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: true,
        },
    });
    assert_eq!(app.status, "Cancelled");
    assert!(matches!(app.phase, Phase::Locked { keys: None, .. }));
}

#[test]
fn the_pin_field_is_masked_and_refuses_copy() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "unlock",
            role: Role::Primary,
            key: Some("0a0b0c0d".to_owned()),
            pin: Some(PinUse::Authorize),
            computer: false,
        },
    });
    typed(&mut app, &mut board, "1234");
    key(&mut app, &mut board, "C-a");
    key(&mut app, &mut board, "C-c");
    assert!(board.copies.is_empty());
    let prompt = app.prompt.as_ref().unwrap();
    assert!(prompt.pin.masked());
    assert!(!format!("{:?}", prompt.pin).contains("1234"));
}

/// The fields, the list and the pane each show their bounds: the pane's
/// bezel closes it on every side round a face that is not bezel, and the
/// left side meets the right at their two bezels with no divider between,
/// with an entry open and without.
#[test]
fn the_pane_is_outlined_like_the_fields_and_the_list() {
    use td_ui::raster::BORDER;
    let font = td_ui::font::pinned().unwrap();
    let surface = Surface::new(640, 480, td_ui::raster::Scale::default()).unwrap();
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    app.input(Input::Resize(surface), &mut board);
    let pixels = |app: &mut App| {
        let mut pixels = vec![0u8; 640 * 480 * 4];
        let mut raster = Raster::new(&mut pixels, &font, surface, 640 * 4).unwrap();
        app.paint(&mut raster, surface).unwrap();
        pixels
    };
    let check = |pixels: &[u8], finding: bool| {
        let color = |x: i64, y: i64| {
            let at = (y as usize * 640 + x as usize) * 4;
            u32::from_le_bytes(pixels[at..at + 4].try_into().unwrap()) & 0xff_ffff
        };
        let border = BORDER & 0xff_ffff;
        let panes = layout::panes(surface, finding);
        let (frame, pane) = (panes.frame, panes.pane);
        let (right, bottom) = (
            frame.x + i64::from(frame.width) - 1,
            frame.y + i64::from(frame.height) - 1,
        );
        let (mid_x, mid_y) = (pane.x + 40, pane.y + 40);
        for (x, y) in [
            (frame.x, mid_y),
            (right, mid_y),
            (mid_x, frame.y),
            (mid_x, bottom),
        ] {
            assert_eq!(color(x, y), border, "the pane's bezel at {x},{y}");
        }
        for (x, y) in [(pane.x, mid_y), (mid_x, pane.y), (mid_x, mid_y)] {
            assert_ne!(color(x, y), border, "the pane's face at {x},{y}");
        }
        // The title row: the search's right bezel, then the title's left.
        let title = panes.title.unwrap().rect();
        let y = title.y + 12;
        assert_ne!(color(title.x - 2, y), border);
        assert_eq!(color(title.x - 1, y), border);
        assert_eq!(color(title.x, y), border);
        assert_ne!(color(title.x + 1, y), border);
        // Beside the pane: the list's right bezel, then the pane's left.
        assert_ne!(color(frame.x - 2, mid_y), border);
        assert_eq!(color(frame.x - 1, mid_y), border);
    };
    check(&pixels(&mut app), false);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    check(&pixels(&mut app), false);
    key(&mut app, &mut board, "C-f");
    check(&pixels(&mut app), true);
}

/// On a window too short for the pane, neither the placeholder line nor
/// an open entry's scene paints over the pane's lower bezel.
#[test]
fn a_short_pane_keeps_its_bezel() {
    use td_ui::raster::BORDER;
    let font = td_ui::font::pinned().unwrap();
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let full = Surface::new(640, 480, td_ui::raster::Scale::default()).unwrap();
    app.input(Input::Resize(full), &mut board);
    key(&mut app, &mut board, "Return");
    let check = |app: &mut App, board: &mut Board| {
        let mut checked = 0;
        for height in 40..300 {
            let surface = Surface::new(640, height, td_ui::raster::Scale::default()).unwrap();
            app.input(Input::Resize(surface), board);
            let frame = layout::panes(surface, false).frame;
            // A frame with no room for a row of text inside its bezel.
            if frame.height == 0 || frame.height >= layout::row(surface) as u32 + 2 {
                continue;
            }
            let mut pixels = vec![0u8; 640 * height * 4];
            let mut raster = Raster::new(&mut pixels, &font, surface, 640 * 4).unwrap();
            app.paint(&mut raster, surface).unwrap();
            let (x, y) = (frame.x + 40, frame.y + i64::from(frame.height) - 1);
            let at = (y as usize * 640 + x as usize) * 4;
            let color = u32::from_le_bytes(pixels[at..at + 4].try_into().unwrap());
            assert_eq!(
                color & 0xff_ffff,
                BORDER & 0xff_ffff,
                "height {height}: the bezel at {x},{y}"
            );
            checked += 1;
        }
        assert!(checked > 0);
    };
    check(&mut app, &mut board);
    open(&mut app, &mut board, "Down", "body");
    assert!(app.open_tab().is_some());
    check(&mut app, &mut board);
}

#[test]
fn every_phase_paints() {
    let font = td_ui::font::pinned().unwrap();
    let surface = Surface::new(640, 480, td_ui::raster::Scale::default()).unwrap();
    let mut pixels = vec![0u8; 640 * 480 * 4];
    let mut board = Board::default();
    let mut frames = Vec::new();
    let mut paint = |app: &mut App, frames: &mut Vec<Vec<u8>>| {
        let mut raster = Raster::new(&mut pixels, &font, surface, 640 * 4).unwrap();
        app.paint(&mut raster, surface).unwrap();
        assert!(!app.needs_redraw());
        frames.push(pixels.clone());
    };
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    app.input(Input::Resize(surface), &mut board);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    // The notebook with its list, title, pane and find field.
    key(&mut app, &mut board, "C-f");
    paint(&mut app, &mut frames);
    // The keys view, a key marked, and the question before replacing it.
    key(&mut app, &mut board, "Escape");
    key(&mut app, &mut board, "C-k");
    key(&mut app, &mut board, "Space");
    paint(&mut app, &mut frames);
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_some());
    paint(&mut app, &mut frames);
    key(&mut app, &mut board, "Escape");
    key(&mut app, &mut board, "Escape");
    assert!(!notebook(&app).keys.showing);
    key(&mut app, &mut board, "C-f");
    // The unsaved-changes question over it.
    key(&mut app, &mut board, "Escape");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-n");
    assert!(app.dialog.is_some());
    paint(&mut app, &mut frames);
    // Cancelled, then adding a key brings the PIN prompt.
    key(&mut app, &mut board, "Escape");
    assert!(app.dialog.is_none());
    key(&mut app, &mut board, "C-k");
    key(&mut app, &mut board, "Insert");
    let op = op_of(&app.take_out());
    app.reply(Reply::Ask {
        op,
        ask: add_ask(Some(PinUse::Authorize)),
    });
    typed(&mut app, &mut board, "12");
    paint(&mut app, &mut frames);
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "cancelled".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: true,
        },
    });
    key(&mut app, &mut board, "C-l");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    paint(&mut app, &mut frames);
    for keys in [None, Some(vec![label(Role::Backup, "01020304")])] {
        app.reply(Reply::Locked { keys });
        paint(&mut app, &mut frames);
    }
    app.reply(Reply::Refused {
        text: "swap is on".to_owned(),
    });
    paint(&mut app, &mut frames);
    // Each phase drew something of its own.
    for (index, frame) in frames.iter().enumerate() {
        for other in frames.get(index + 1..).unwrap() {
            assert_ne!(frame, other);
        }
    }
}

#[test]
fn a_question_asked_during_a_save_is_asked_again_when_it_ends() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-s");
    let op = op_of(&app.take_out());
    key(&mut app, &mut board, "C-l");
    assert!(app.dialog.is_some());
    // A resize lays the open question out again rather than losing it.
    let surface = Surface::new(700, 500, td_ui::raster::Scale::default()).unwrap();
    let before = app.dialog.as_ref().unwrap().0.rect();
    app.input(Input::Resize(surface), &mut board);
    let after = app.dialog.as_ref().unwrap().0.rect();
    assert_ne!(after, before);
    assert_eq!(after, layout::dialog(surface, layout::DIALOG_ROWS)[0]);
    // The save committed what was asked: nothing is left to discard, and
    // the lock goes ahead.
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    assert!(app.dialog.is_none());
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
}

#[test]
fn discard_leaves_no_edit_on_screen_when_the_next_entry_is_gone() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "F6");
    key(&mut app, &mut board, "Return");
    key(&mut app, &mut board, "Down");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    app.take_out();
    app.reply(Reply::Missing { id: [2; 16] });
    assert!(app.open_tab().is_none());
    assert!(notebook(&app).open.is_none());
    assert_eq!(app.pane.editor().tabs().count(), 0);
}

/// Unsaved text in the open entry, under the keys view, while a backup
/// key is added: an operation that waits on a token with text unsaved.
fn adding(app: &mut App, board: &mut Board) -> Op {
    key(app, board, "Return");
    open(app, board, "Down", "body");
    key(app, board, "Return");
    typed(app, board, "x");
    key(app, board, "C-k");
    key(app, board, "Insert");
    let out = app.take_out();
    assert!(matches!(out[..], [Out::Send(Command::AddKey { .. })]));
    op_of(&out)
}

/// The add's first presentation.
fn add_ask(pin: Option<PinUse>) -> Ask {
    Ask {
        operation: "authorize adding a key with an enrolled key",
        role: Role::Primary,
        key: Some("0a0b0c0d".to_owned()),
        pin,
        computer: false,
    }
}

/// An app with entry 1 of two open, its text edited in the pane, and its
/// save sent: the save's operation.
fn saving(app: &mut App, board: &mut Board) -> Op {
    key(app, board, "Return");
    open(app, board, "Down", "body");
    key(app, board, "Return");
    typed(app, board, "x");
    key(app, board, "C-s");
    op_of(&app.take_out())
}

#[test]
fn new_and_another_entry_wait_for_a_save_in_flight() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    saving(&mut app, &mut board);
    key(&mut app, &mut board, "C-n");
    assert!(app.dialog.is_none());
    assert!(app.status.starts_with("Wait"));
    key(&mut app, &mut board, "S-F6");
    key(&mut app, &mut board, "S-F6");
    key(&mut app, &mut board, "S-F6");
    assert_eq!(app.focus, Focus::List);
    key(&mut app, &mut board, "Down");
    assert!(app.dialog.is_none());
    assert!(app.take_out().is_empty());
    assert_eq!(notebook(&app).list.selected(), Some(0));
    assert_eq!(text(&app), "xbody");
}

#[test]
fn a_read_answered_after_edits_keeps_the_edited_entry() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Down");
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::Read { id: [2, ..] })]
    ));
    key(&mut app, &mut board, "F6");
    key(&mut app, &mut board, "F6");
    key(&mut app, &mut board, "F6");
    assert_eq!(app.focus, Focus::Editor);
    typed(&mut app, &mut board, "x");
    // No save can start for an entry about to be replaced.
    key(&mut app, &mut board, "C-s");
    assert!(app.take_out().is_empty());
    assert_eq!(app.status, "Wait for the entry to open");
    app.reply(Reply::Entry {
        id: [2; 16],
        revision: 1,
        title: Text::new("Mail".to_owned()),
        body: Bytes::copy(b"other"),
        password: Text::default(),
    });
    let open = notebook(&app).open.as_ref().unwrap();
    assert_eq!(open.id, Some([1; 16]));
    assert_eq!(text(&app), "xbody");
    assert_eq!(notebook(&app).list.selected(), Some(0));
}

#[test]
fn save_and_leave_asks_again_about_edits_made_while_saving() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-n");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    typed(&mut app, &mut board, "y");
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    // The later edit is not given up for New without a question.
    assert!(app.dialog.is_some());
    assert_eq!(text(&app), "xybody");
    assert!(app.dirty());
}

#[test]
fn closing_declines_a_waiting_prompt_and_asks_about_unsaved_text() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = adding(&mut app, &mut board);
    app.reply(Reply::Ask {
        op,
        ask: add_ask(None),
    });
    app.input(Input::Close, &mut board);
    assert!(app.prompt.is_none());
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Decline)] if o == op));
    assert!(app.dialog.is_some());
    assert!(!app.quitting());
}

#[test]
fn a_prompt_replaces_a_question_it_would_hide() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = adding(&mut app, &mut board);
    key(&mut app, &mut board, "C-l");
    assert!(app.dialog.is_some());
    app.reply(Reply::Ask {
        op,
        ask: add_ask(Some(PinUse::Authorize)),
    });
    assert!(app.dialog.is_none());
    assert!(app.prompt.is_some());
    // The add fails: the lock asked meanwhile is asked again.
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "cancelled".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: true,
        },
    });
    assert_eq!(app.dialog.as_ref().unwrap().1, Some(Then::Lock));
}

#[test]
fn a_quit_asked_during_save_and_new_is_not_replaced_by_new() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-n");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    typed(&mut app, &mut board, "y");
    app.input(Input::Close, &mut board);
    assert_eq!(app.dialog.as_ref().unwrap().1, Some(Then::Quit));
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    assert_eq!(app.dialog.as_ref().unwrap().1, Some(Then::Quit));
    assert!(!app.quitting());
}

#[test]
fn no_delete_starts_while_another_entry_is_read() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Down");
    app.take_out();
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_none());
    assert_eq!(app.status, "Wait for the entry to open");
}

#[test]
fn a_paste_goes_only_where_it_was_asked() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    key(&mut app, &mut board, "C-v");
    assert_eq!(board.pastes, 1);
    // The entry is replaced before the clipboard answers.
    key(&mut app, &mut board, "C-n");
    app.input(Input::Paste("late"), &mut board);
    assert_eq!(text(&app), "");
    // A PIN paste ends with its prompt.
    app.reply(Reply::Locked { keys: None });
    let mut app = watched();
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    let ask = |pin| Ask {
        operation: "unlock",
        role: Role::Primary,
        key: Some("0a0b0c0d".to_owned()),
        pin,
        computer: false,
    };
    app.reply(Reply::Ask {
        op,
        ask: ask(Some(PinUse::Authorize)),
    });
    key(&mut app, &mut board, "C-v");
    assert_eq!(app.paste, Some(Target::Pin));
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "no key".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: false,
        },
    });
    assert_eq!(app.paste, None);
}

#[test]
fn a_question_opened_by_the_pointer_keeps_its_actions_away_from_it() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    let centre = layout::dialog(app.surface, layout::DIALOG_ROWS)[0];
    let details = ["This entry has changes that are not saved."];
    let probe = Model::new("Unsaved changes", "Save", &details, Act::Save, 0)
        .and_then(|model| model.with_alternate("Discard", Act::Discard))
        .and_then(|model| Dialog::new(model, app.surface, centre, None))
        .unwrap();
    for focus in [
        confirmations::Focus::Confirm,
        confirmations::Focus::Alternate,
    ] {
        let action = probe.action_rect(focus).unwrap();
        let at = (
            action.x + i64::from(action.width) / 2,
            action.y + i64::from(action.height) / 2,
        );
        app.request(Then::Lock, Some(at));
        let (dialog, _) = app.dialog.take().unwrap();
        assert_ne!(dialog.rect(), centre, "moved away from {focus:?}");
        for action in [
            confirmations::Focus::Confirm,
            confirmations::Focus::Alternate,
        ] {
            assert!(!dialog.action_rect(action).unwrap().contains(at.0, at.1));
        }
    }
    // Asked from the keys, the question takes the centre.
    app.request(Then::Lock, None);
    assert_eq!(app.dialog.as_ref().unwrap().0.rect(), centre);
}

#[test]
fn search_folds_case_without_copies() {
    assert!(matches_folded("Bank Ölbaum", "ölb"));
    assert!(matches_folded("MAIL", "ail"));
    assert!(matches_folded("abc", ""));
    assert!(!matches_folded("ab", "abc"));
    assert!(!matches_folded("", "a"));
}

#[test]
fn the_keys_view_lists_the_keys_and_marks_the_one_that_authorizes_adding() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    assert_eq!(notebook(&app).keys.keys.using, Some(0));
    // Return chooses nothing: a save asks no key.
    key(&mut app, &mut board, "Down");
    key(&mut app, &mut board, "Return");
    assert!(app.take_out().is_empty());
    // A key operation in flight holds the next.
    key(&mut app, &mut board, "Insert");
    let op = op_of(&app.take_out());
    key(&mut app, &mut board, "Insert");
    assert!(app.take_out().is_empty());
    // The added backup is listed; the unlocking key stays marked.
    let mut three = two_keys();
    three.labels.push(label(Role::Backup, "05060708"));
    app.reply(Reply::Keys { op, keys: three });
    assert!(app.busy.is_none());
    assert_eq!(notebook(&app).keys.keys.labels.len(), 3);
    assert_eq!(notebook(&app).keys.keys.using, Some(0));
    assert_eq!(app.status, "Added the backup key 05060708");
    // A late or foreign answer changes nothing.
    app.reply(Reply::Keys {
        op,
        keys: two_keys(),
    });
    assert_eq!(notebook(&app).keys.keys.labels.len(), 3);
    key(&mut app, &mut board, "Escape");
    assert!(!notebook(&app).keys.showing);
    // Back to the field focused before the view.
    assert_eq!(app.focus, Focus::Search);
}

#[test]
fn adding_a_key_goes_through_the_prompt_and_lists_the_new_key() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    key(&mut app, &mut board, "Insert");
    let out = app.take_out();
    assert!(matches!(out[..], [Out::Send(Command::AddKey { .. })]));
    let op = op_of(&out);
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "add a key",
            role: Role::Backup,
            key: None,
            pin: Some(PinUse::Enroll),
            computer: false,
        },
    });
    assert!(app.prompt.is_some());
    typed(&mut app, &mut board, "5678");
    key(&mut app, &mut board, "Return");
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Pin(_))] if o == op));
    let mut keys = two_keys();
    keys.labels.push(label(Role::Backup, "0f0f0f0f"));
    app.reply(Reply::Keys { op, keys });
    assert!(app.prompt.is_none());
    assert_eq!(notebook(&app).keys.keys.labels.len(), 3);
    // The status line names the key before the operation.
    assert!(asking(&Ask {
        operation: "authorize key replacement with a retained key",
        role: Role::Backup,
        key: Some("01020304".to_owned()),
        pin: None,
        computer: false,
    })
    .starts_with("Connect the backup key 01020304, to "));
    assert_eq!(notebook(&app).keys.marked, vec![false; 3]);
    assert_eq!(app.status, "Added the backup key 0f0f0f0f");
}

#[test]
fn replacing_asks_first_revokes_the_marked_keys_and_keeps_one() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    // Every key marked leaves none to authorize the replacement.
    key(&mut app, &mut board, "Space");
    key(&mut app, &mut board, "Down");
    key(&mut app, &mut board, "Space");
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_none());
    assert!(app.status.starts_with("Keep at least one key"));
    // The backup unmarked, the primary alone is revoked, after the question.
    key(&mut app, &mut board, "Space");
    assert_eq!(notebook(&app).keys.marked, vec![true, false]);
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_some());
    assert!(app.take_out().is_empty());
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(
        matches!(&out[..], [Out::Send(Command::ReplaceKeys { revoked, .. })] if *revoked == [0]),
        "{out:?}"
    );
    let op = op_of(&out);
    app.reply(Reply::Keys {
        op,
        keys: Keys {
            labels: vec![
                label(Role::Backup, "01020304"),
                label(Role::Primary, "0e0e0e0e"),
            ],
            using: Some(1),
        },
    });
    assert_eq!(notebook(&app).keys.marked, vec![false, false]);
    assert!(app
        .status
        .starts_with("Replaced: the new key is the primary key 0e0e0e0e"));
    // With nothing marked, the selected key is the one asked about.
    key(&mut app, &mut board, "Home");
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_some());
    key(&mut app, &mut board, "Escape");
    assert!(app.dialog.is_none());
    assert!(app.take_out().is_empty());
}

#[test]
fn lock_during_a_key_operation_cancels_it_and_keeps_no_view() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    key(&mut app, &mut board, "Insert");
    let op = op_of(&app.take_out());
    key(&mut app, &mut board, "C-l");
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    app.reply(Reply::Keys {
        op,
        keys: two_keys(),
    });
    assert!(matches!(app.phase, Phase::Locking));
    app.reply(Reply::Locked {
        keys: Some(two_keys().labels),
    });
    assert!(matches!(app.phase, Phase::Locked { .. }));
}

#[test]
fn the_keys_view_keeps_the_open_entrys_unsaved_edits() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    // A paste asked for the pane is dropped when the view comes up.
    key(&mut app, &mut board, "C-v");
    key(&mut app, &mut board, "C-k");
    assert!(notebook(&app).keys.showing);
    app.input(Input::Paste("pasted"), &mut board);
    // The editor does not take keys while the view is up.
    typed(&mut app, &mut board, "y");
    key(&mut app, &mut board, "Escape");
    assert!(app.dirty());
    assert_eq!(text(&app), "xbody");
    // The focus goes back where it was.
    assert_eq!(app.focus, Focus::Editor);
}

/// Presses at `(x, y)`, with Shift when `extend`.
fn press(app: &mut App, board: &mut Board, (x, y): (i64, i64), extend: bool) {
    for phase in [PointerPhase::Press, PointerPhase::Release] {
        app.input(
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                follow: false,
            },
            board,
        );
    }
}

fn click_button(app: &mut App, board: &mut Board, labels: &'static [&'static str], index: usize) {
    let at = button(app, labels, index);
    press(app, board, at, false);
}

/// The index of the strip's Quit, its last button.
fn quit(labels: &[&str]) -> usize {
    assert_eq!(labels.last(), Some(&layout::QUIT));
    labels.len() - 1
}

/// The index of the strip's Help, just before Quit.
fn help(labels: &[&str]) -> usize {
    assert_eq!(labels.get(quit(labels) - 1), Some(&td_ui::keys::BUTTON));
    labels.len() - 2
}

/// A press on the strip's Help asks the window for its key list once,
/// and does nothing else.
fn asks_for_the_key_list(app: &mut App, board: &mut Board, labels: &'static [&'static str]) {
    let strip = app.strip();
    assert_eq!(strip, labels);
    let showing = app.notebook().map(|notebook| notebook.keys.showing);
    let status = app.status.clone();
    assert!(!app.take_key_list_asked());
    click_button(app, board, labels, help(labels));
    assert!(app.take_key_list_asked(), "{labels:?}");
    assert!(!app.take_key_list_asked(), "asked once");
    assert!(app.take_out().is_empty());
    assert!(!app.quitting());
    assert_eq!(app.strip(), strip);
    assert_eq!(app.notebook().map(|n| n.keys.showing), showing);
    assert_eq!(app.status, status);
}

#[test]
fn every_strip_has_help_before_quit_and_it_asks_for_the_key_list() {
    let mut board = Board::default();
    for labels in [
        layout::NOTEBOOK,
        layout::KEYS,
        layout::LOCKED,
        layout::IMPORT,
    ] {
        help(labels);
        // Not the notebook's Keys, the encryption keys' view.
        assert!(!labels.contains(&td_ui::keys::ITEM) || labels == layout::NOTEBOOK);
    }
    // Before the vault answers, and locked.
    let mut app = watched();
    app.take_out();
    asks_for_the_key_list(&mut app, &mut board, layout::LOCKED);
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    asks_for_the_key_list(&mut app, &mut board, layout::LOCKED);
    // The notebook, and its keys view; the finder open over the body
    // stays open.
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    asks_for_the_key_list(&mut app, &mut board, layout::NOTEBOOK);
    let mut app = keys_view(&mut board);
    asks_for_the_key_list(&mut app, &mut board, layout::KEYS);
    key(&mut app, &mut board, "C-e");
    app.take_out();
    assert!(app.chooser.is_some());
    asks_for_the_key_list(&mut app, &mut board, layout::KEYS);
    assert!(app.chooser.is_some());
    // The swap question is open over the body, and Help still answers.
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    asks_for_the_key_list(&mut app, &mut board, layout::LOCKED);
    assert!(app.dialog.is_some());
    // A copy read for import.
    let mut app = empty();
    key(&mut app, &mut board, "C-o");
    app.listed(
        chooser_id(&app),
        PathBuf::from("/media/usb"),
        Ok(listing("/media/usb", &[], &["copy.tdpass"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    app.reply(Reply::Copy {
        op,
        keys: two_keys().labels,
    });
    asks_for_the_key_list(&mut app, &mut board, layout::IMPORT);
    // A press elsewhere asks nothing.
    click_button(&mut app, &mut board, layout::IMPORT, 1);
    assert!(!app.take_key_list_asked());
}

/// Every strip holds each of its buttons whole at the narrowest surface
/// the tests lay one out on but the tiny one, wrapping there: Help moves
/// the locked strip's Quit to a second row at 320 pixels, as the
/// notebook toolbar now needs three rows at 320 and two at 640.
#[test]
fn every_strip_holds_its_buttons_at_the_narrowest_width() {
    for (width, rows) in [(320, [3, 2, 2, 1]), (640, [2, 1, 1, 1])] {
        let surface = Surface::new(width, 240, td_ui::raster::Scale::default()).unwrap();
        let strips = [
            layout::NOTEBOOK,
            layout::KEYS,
            layout::LOCKED,
            layout::IMPORT,
        ];
        for (labels, rows) in strips.into_iter().zip(rows) {
            let strip = layout::strip(surface, labels);
            assert!(
                strip.buttons().all(|button| button.is_some()),
                "{width}: {labels:?}"
            );
            assert_eq!(strip.rows(), rows, "{width}: {labels:?}");
        }
    }
}

fn click_row(app: &mut App, board: &mut Board, index: usize, extend: bool) {
    let at = key_row(app, index);
    press(app, board, at, extend);
}

/// A point on the strip's button `index`.
fn button(app: &App, labels: &'static [&'static str], index: usize) -> (i64, i64) {
    let strip = layout::strip(app.surface, labels);
    let rect = strip.rect();
    let y = rect.y + i64::from(rect.height) / 2;
    let x = (rect.x..rect.x + i64::from(rect.width))
        .find(|&x| strip.hit(x, y) == Some(index))
        .expect("the button is on the strip");
    (x, y)
}

/// A point on the keys view's row `index`.
fn key_row(app: &App, index: usize) -> (i64, i64) {
    let list = layout::enrolled(app.surface).unwrap().rect();
    let row = layout::row(app.surface);
    (
        list.x + 4 * layout::cell(app.surface),
        list.y + row * index as i64 + row / 2,
    )
}

#[test]
fn the_strips_buttons_reach_the_keys_view_and_its_actions() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    click_button(&mut app, &mut board, layout::NOTEBOOK, 5);
    assert!(notebook(&app).keys.showing);
    // Shift and a press marks a row; a press alone selects it.
    click_row(&mut app, &mut board, 1, true);
    assert_eq!(notebook(&app).keys.marked, vec![false, true]);
    assert_eq!(notebook(&app).keys.list.selected(), Some(1));
    click_row(&mut app, &mut board, 0, false);
    assert_eq!(notebook(&app).keys.marked, vec![false, true]);
    // Replace asks about the marked key, not the selected one.
    click_button(&mut app, &mut board, layout::KEYS, 2);
    assert!(app.dialog.is_some());
    key(&mut app, &mut board, "Escape");
    assert!(app.take_out().is_empty());
    click_button(&mut app, &mut board, layout::KEYS, 1);
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::AddKey { .. })]
    ));
    app.busy = None;
    click_button(&mut app, &mut board, layout::KEYS, 0);
    assert!(!notebook(&app).keys.showing);
    assert_eq!(notebook(&app).keys.marked, vec![false, false]);
    click_button(&mut app, &mut board, layout::NOTEBOOK, 7);
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
}

#[test]
fn every_strip_ends_with_a_quit_that_asks_as_closing_does() {
    let mut board = Board::default();
    // Before the vault answers, and when locked, nothing is unsaved and
    // nothing is held to lock.
    let mut app = watched();
    app.take_out();
    click_button(&mut app, &mut board, layout::LOCKED, quit(layout::LOCKED));
    assert!(app.quitting());
    assert!(app.take_out().is_empty());
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    click_button(&mut app, &mut board, layout::LOCKED, quit(layout::LOCKED));
    assert!(app.quitting());
    assert!(app.take_out().is_empty());
    // The swap question is open over the body, and Quit still answers.
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    assert!(app.dialog.is_some());
    click_button(&mut app, &mut board, layout::LOCKED, quit(layout::LOCKED));
    assert!(app.quitting());
    assert!(app.take_out().is_empty());
    // A copy read for import.
    let mut app = empty();
    key(&mut app, &mut board, "C-o");
    app.listed(
        chooser_id(&app),
        PathBuf::from("/media/usb"),
        Ok(listing("/media/usb", &[], &["copy.tdpass"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    app.reply(Reply::Copy {
        op,
        keys: two_keys().labels,
    });
    assert!(matches!(app.phase, Phase::Importing { .. }));
    click_button(&mut app, &mut board, layout::IMPORT, quit(layout::IMPORT));
    assert!(app.quitting());
    // The keys view locks the vault as it quits.
    let mut app = keys_view(&mut board);
    click_button(&mut app, &mut board, layout::KEYS, quit(layout::KEYS));
    assert!(app.quitting());
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    // A waiting prompt is declined, and unsaved text asks first, as
    // closing the window does; Quit again asks again.
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = adding(&mut app, &mut board);
    app.reply(Reply::Ask {
        op,
        ask: add_ask(None),
    });
    click_button(&mut app, &mut board, layout::KEYS, quit(layout::KEYS));
    assert!(app.prompt.is_none());
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Decline)] if o == op));
    assert_eq!(app.dialog.as_ref().unwrap().1, Some(Then::Quit));
    click_button(&mut app, &mut board, layout::KEYS, quit(layout::KEYS));
    assert_eq!(app.dialog.as_ref().unwrap().1, Some(Then::Quit));
    assert!(!app.quitting());
}

#[test]
fn a_held_space_marks_once_and_the_hint_does_not_outlive_the_view() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    assert_eq!(app.status, KEYS_HINT);
    key(&mut app, &mut board, "Space");
    app.input(
        Input::Key {
            chord: "Space",
            repeat: true,
        },
        &mut board,
    );
    assert_eq!(notebook(&app).keys.marked, vec![true, false]);
    key(&mut app, &mut board, "Escape");
    assert_eq!(app.status, "");
    // A failure's report stays when the view is put away.
    key(&mut app, &mut board, "C-k");
    key(&mut app, &mut board, "Insert");
    let op = op_of(&app.take_out());
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "the vault store did not answer".to_owned(),
            stale: false,
            uncertain: true,
            cancelled: false,
        },
    });
    let report =
        "the vault store did not answer: lock and unlock again to see what keys the vault holds";
    assert_eq!(app.status, report);
    key(&mut app, &mut board, "Escape");
    assert_eq!(app.status, report);
}

#[test]
fn return_does_nothing_in_the_keys_view_and_is_not_listed() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    app.take_out();
    key(&mut app, &mut board, "Return");
    assert!(app.take_out().is_empty());
    assert_eq!(app.status, KEYS_HINT);
    let (_, rows) = input::SECTIONS
        .iter()
        .find(|(title, _)| *title == "Keys view")
        .unwrap();
    assert!(rows.iter().all(|(keys, _)| !keys.contains("Return")));
}

#[test]
fn a_list_laid_out_without_room_takes_its_keys_when_the_window_grows() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let tiny = Surface::new(40, 30, td_ui::raster::Scale::default()).unwrap();
    app.input(Input::Resize(tiny), &mut board);
    let mut keys = two_keys();
    keys.labels.push(label(Role::Backup, "0f0f0f0f"));
    app.set_keys(keys);
    let roomy = Surface::new(800, 600, td_ui::raster::Scale::default()).unwrap();
    app.input(Input::Resize(roomy), &mut board);
    assert_eq!(notebook(&app).keys.list.count(), 3);
    // The locked list as well.
    app.input(Input::Resize(tiny), &mut board);
    key(&mut app, &mut board, "C-l");
    app.reply(Reply::Locked {
        keys: Some(two_keys().labels),
    });
    app.input(Input::Resize(roomy), &mut board);
    let Phase::Locked { list, .. } = &app.phase else {
        panic!("locked");
    };
    assert_eq!(list.count(), 2);
}

#[test]
fn an_operation_ending_under_the_keys_view_moves_the_focus_it_returns() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    assert_eq!(app.focus, Focus::Editor);
    app.delete(None);
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    key(&mut app, &mut board, "C-k");
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: None,
    });
    assert_eq!(app.focus, Focus::Keys, "the view keeps the keys");
    key(&mut app, &mut board, "Escape");
    assert_eq!(app.focus, Focus::List, "not the closed entry's pane");
}

/// A listing of `folders` then `files`, each file enabled.
fn listing(path: &str, folders: &[&str], files: &[&str]) -> finder::Listing {
    let entries = folders
        .iter()
        .map(|name| finder::Entry::new(name, "", finder::Kind::Folder, true).unwrap())
        .chain(
            files
                .iter()
                .map(|name| finder::Entry::new(name, "1 KiB", finder::Kind::File, true).unwrap()),
        )
        .collect();
    finder::Listing::new(path, entries, false).unwrap()
}

/// The open finder's number, for its listings.
fn chooser_id(app: &App) -> u64 {
    app.chooser.as_ref().map_or(0, |chooser| chooser.id)
}

/// The one listing the app asks for, as (folder, select, files).
fn asked(app: &mut App) -> (Option<PathBuf>, Option<String>, bool) {
    match app.take_out().into_iter().next() {
        Some(Out::List {
            folder,
            select,
            files,
            ..
        }) => (folder, select, files),
        other => panic!("{other:?}"),
    }
}

#[test]
fn export_writes_into_the_folder_the_finder_accepts() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    key(&mut app, &mut board, "C-e");
    assert_eq!(asked(&mut app), (None, None, false));
    app.listed(
        chooser_id(&app),
        PathBuf::from("/home/u"),
        Ok(listing("/home/u", &["docs"], &["notes.txt"])),
        None,
    );
    assert!(app.chooser.as_ref().unwrap().finder.is_some());
    // Return opens the selected folder; Alt+Up goes back, the folder
    // left selected.
    key(&mut app, &mut board, "Return");
    assert_eq!(
        asked(&mut app),
        (Some(PathBuf::from("/home/u/docs")), None, false)
    );
    app.listed(
        chooser_id(&app),
        PathBuf::from("/home/u/docs"),
        Ok(listing("/home/u/docs", &[], &[])),
        None,
    );
    key(&mut app, &mut board, "M-Up");
    assert_eq!(
        asked(&mut app),
        (
            Some(PathBuf::from("/home/u")),
            Some("docs".to_owned()),
            false
        )
    );
    // A folder that cannot be read is noted and the finder stays.
    app.listed(
        chooser_id(&app),
        PathBuf::from("/home/u"),
        Err("denied".to_owned()),
        None,
    );
    assert!(app.chooser.is_some());
    // Ctrl+Return exports into the listed folder.
    key(&mut app, &mut board, "C-Return");
    assert!(app.chooser.is_none());
    let out = app.take_out();
    let op = match &out[..] {
        [Out::Send(Command::Export { op, folder })] => {
            assert_eq!(folder, &PathBuf::from("/home/u/docs"));
            *op
        }
        other => panic!("{other:?}"),
    };
    app.reply(Reply::Exported {
        op,
        path: "/home/u/docs/td-pass-notebook-r3.tdpass".to_owned(),
    });
    assert!(app.busy.is_none());
    app.tick(1);
    assert_eq!(
        app.status,
        "Exported an encrypted copy to /home/u/docs/td-pass-notebook-r3.tdpass"
    );
}

/// An app whose account holds no notebook.
fn empty() -> App {
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened { keys: None });
    app
}

#[test]
fn import_reads_the_chosen_copy_then_places_it_with_one_of_its_keys() {
    let mut board = Board::default();
    let mut app = empty();
    key(&mut app, &mut board, "C-o");
    assert_eq!(asked(&mut app), (None, None, true));
    app.listed(
        chooser_id(&app),
        PathBuf::from("/media/usb"),
        Ok(listing("/media/usb", &[], &["copy.tdpass"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    let op = match &out[..] {
        [Out::Send(Command::ReadCopy { op, path })] => {
            assert_eq!(path, &PathBuf::from("/media/usb/copy.tdpass"));
            *op
        }
        other => panic!("{other:?}"),
    };
    app.reply(Reply::Copy {
        op,
        keys: two_keys().labels,
    });
    assert!(matches!(app.phase, Phase::Importing { .. }));
    key(&mut app, &mut board, "Down");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(matches!(
        out[..],
        [Out::Send(Command::Import { key: 1, .. })]
    ));
    let op = op_of(&out);
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "import a portable vault copy into this empty location",
            role: Role::Backup,
            key: Some("01020304".to_owned()),
            pin: Some(PinUse::Authorize),
            computer: false,
        },
    });
    typed(&mut app, &mut board, "1234");
    key(&mut app, &mut board, "Return");
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Pin(_))] if o == op));
    app.reply(Reply::Unlocked {
        op,
        entries: vec![item(1, "Bank")],
        keys: two_keys(),
    });
    assert!(matches!(app.phase, Phase::Unlocked(_)));
    assert_eq!(notebook(&app).entries.len(), 1);
}

#[test]
fn a_copy_given_up_or_unread_leaves_the_account_without_a_notebook() {
    let mut board = Board::default();
    let mut app = empty();
    // Escape before any listing closes the finder.
    key(&mut app, &mut board, "C-o");
    app.take_out();
    key(&mut app, &mut board, "Escape");
    assert!(app.chooser.is_none());
    // A start folder that cannot be read closes it with the reason.
    key(&mut app, &mut board, "C-o");
    app.take_out();
    app.listed(
        chooser_id(&app),
        PathBuf::from("/"),
        Err("/: denied".to_owned()),
        None,
    );
    assert!(app.chooser.is_none());
    assert_eq!(app.status, "/: denied");
    // A copy that cannot be read is reported; the account stays empty.
    key(&mut app, &mut board, "C-o");
    app.take_out();
    app.listed(
        chooser_id(&app),
        PathBuf::from("/m"),
        Ok(listing("/m", &[], &["bad"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let op = op_of_read(&app.take_out());
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "not a portable vault".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: false,
        },
    });
    assert!(matches!(app.phase, Phase::Locked { keys: None, .. }));
    assert_eq!(app.status, "not a portable vault");
    // A copy read and then given up goes back to the empty account.
    key(&mut app, &mut board, "C-o");
    app.take_out();
    app.listed(
        chooser_id(&app),
        PathBuf::from("/m"),
        Ok(listing("/m", &[], &["good"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let op = op_of_read(&app.take_out());
    app.reply(Reply::Copy {
        op,
        keys: two_keys().labels,
    });
    key(&mut app, &mut board, "Escape");
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    app.reply(Reply::Locked { keys: None });
    assert!(matches!(app.phase, Phase::Locked { keys: None, .. }));
    // With a notebook, Import is not offered.
    app.reply(Reply::Locked {
        keys: Some(two_keys().labels),
    });
    key(&mut app, &mut board, "C-o");
    assert!(app.chooser.is_none());
    assert!(app.take_out().is_empty());
}

fn op_of_read(out: &[Out]) -> Op {
    match out {
        [Out::Send(Command::ReadCopy { op, .. })] => *op,
        other => panic!("{other:?}"),
    }
}

#[test]
fn lock_closes_the_finder_and_the_finder_paints() {
    let font = td_ui::font::pinned().unwrap();
    let surface = Surface::new(640, 480, td_ui::raster::Scale::default()).unwrap();
    let mut pixels = vec![0u8; 640 * 480 * 4];
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    app.input(Input::Resize(surface), &mut board);
    let mut paint = |app: &mut App| {
        let mut raster = Raster::new(&mut pixels, &font, surface, 640 * 4).unwrap();
        app.paint(&mut raster, surface).unwrap();
        pixels.clone()
    };
    let view = paint(&mut app);
    key(&mut app, &mut board, "C-e");
    app.take_out();
    app.listed(
        chooser_id(&app),
        PathBuf::from("/home/u"),
        Ok(listing("/home/u", &["docs"], &[])),
        None,
    );
    let chooser = paint(&mut app);
    assert_ne!(view, chooser);
    // The finder takes typed characters as its filter, not the view's.
    key(&mut app, &mut board, "d");
    assert_eq!(
        app.chooser
            .as_ref()
            .unwrap()
            .finder
            .as_ref()
            .unwrap()
            .query(),
        "d"
    );
    // Lock is not held back by the finder.
    key(&mut app, &mut board, "C-l");
    assert!(app.chooser.is_none());
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    // A listing for a finder since closed is dropped, even under a new one.
    let mut app = empty();
    key(&mut app, &mut board, "C-o");
    app.take_out();
    let first = chooser_id(&app);
    key(&mut app, &mut board, "Escape");
    key(&mut app, &mut board, "C-o");
    app.take_out();
    assert_ne!(chooser_id(&app), first);
    app.listed(
        first,
        PathBuf::from("/old"),
        Ok(listing("/old", &[], &["c"])),
        None,
    );
    assert!(app.chooser.as_ref().unwrap().finder.is_none());
    // The copy's keys paint as their own view.
    let mut app = empty();
    app.input(Input::Resize(surface), &mut board);
    let locked = paint(&mut app);
    key(&mut app, &mut board, "C-o");
    app.take_out();
    app.listed(
        chooser_id(&app),
        PathBuf::from("/m"),
        Ok(listing("/m", &[], &["c"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let op = op_of_read(&app.take_out());
    app.reply(Reply::Copy {
        op,
        keys: two_keys().labels,
    });
    assert_ne!(paint(&mut app), locked);
}

#[test]
fn the_strips_lock_is_not_held_back_by_the_finder() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    key(&mut app, &mut board, "C-e");
    app.take_out();
    app.listed(
        chooser_id(&app),
        PathBuf::from("/home/u"),
        Ok(listing("/home/u", &["docs"], &[])),
        None,
    );
    // A press inside the finder is the finder's.
    let inside = layout::finder(app.surface, layout::KEYS);
    press(
        &mut app,
        &mut board,
        (inside.x + 8, inside.y + i64::from(inside.height) / 2),
        false,
    );
    assert!(app.chooser.is_some());
    click_button(&mut app, &mut board, layout::KEYS, 4);
    assert!(app.chooser.is_none());
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
}

#[test]
fn an_export_that_finishes_during_a_lock_is_reported_with_the_locked_view() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    let op = exporting(&mut app, &mut board);
    key(&mut app, &mut board, "C-l");
    // The thread serves the export before the lock.
    app.reply(exported(op));
    app.reply(Reply::Locked {
        keys: Some(two_keys().labels),
    });
    assert_eq!(
        app.status,
        "Exported an encrypted copy to /home/u/td-pass-notebook-r1.tdpass. \
         Locked: choose a key and press Unlock"
    );
}

/// Starts an export into the home folder.
fn exporting(app: &mut App, board: &mut Board) -> Op {
    key(app, board, "C-e");
    app.take_out();
    app.listed(
        chooser_id(app),
        PathBuf::from("/home/u"),
        Ok(listing("/home/u", &[], &[])),
        None,
    );
    key(app, board, "C-Return");
    op_of(&app.take_out())
}

fn exported(op: Op) -> Reply {
    Reply::Exported {
        op,
        path: "/home/u/td-pass-notebook-r1.tdpass".to_owned(),
    }
}

fn primary_only() -> Option<Vec<KeyLabel>> {
    Some(vec![label(Role::Primary, "0a0b0c0d")])
}

/// Unlocks a locked app again with its first key; the prompts are not
/// what is tested.
fn unlock_again(app: &mut App, board: &mut Board) {
    key(app, board, "Return");
    let op = op_of(&app.take_out());
    app.reply(Reply::Unlocked {
        op,
        entries: vec![item(1, "Bank")],
        keys: two_keys(),
    });
    assert!(matches!(app.phase, Phase::Unlocked(_)));
}

#[test]
fn a_host_lock_asks_nothing_and_the_next_unlock_reports_the_edits() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    assert!(app.dirty());
    assert!(!app.settled());
    app.host(HostEvent::Lock);
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    assert!(app.dialog.is_none());
    assert!(matches!(app.phase, Phase::Locking));
    assert_eq!(app.pane.editor().tabs().count(), 0);
    assert!(app.take_withdrawal());
    assert!(app.take_scrub());
    assert_eq!(app.status, "Locking with the screen");
    // Sleep waits on the thread's answer, not on the window alone.
    assert!(!app.settled());
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert!(app.settled());
    assert_eq!(
        app.status,
        "Locked with the screen: choose a key and press Unlock"
    );
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The host's lock gave up unsaved edits"
    );
    // Reported once: a lock of the person's own, with nothing unsaved,
    // reports nothing.
    key(&mut app, &mut board, "C-l");
    app.take_out();
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert_eq!(app.status, "Locked: choose a key and press Unlock");
    unlock_again(&mut app, &mut board);
    assert_eq!(app.status, "Unlocked: 1 entry");
}

/// An app on td, unlocked at its first second, and when it locks.
fn unlocked_on_td(board: &mut Board) -> (App, u64) {
    let mut app = watched();
    app.on_td = true;
    app.take_out();
    app.reply(Reply::Opened {
        keys: primary_only(),
    });
    app.tick(1_000);
    unlock_again(&mut app, board);
    (app, 1_000 + SESSION_MINUTES * 60_000 - LIMIT_MARGIN_MS)
}

/// Whether the status row leads with `text`, the time left.
fn notes(app: &App, text: &str) -> bool {
    app.limit_note().eq(text.chars())
}

#[test]
fn the_time_limit_is_counted_down_locks_and_is_reported() {
    let mut board = Board::default();
    let (mut app, limit) = unlocked_on_td(&mut board);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    app.tick(limit - LIMIT_WARNING_MS - 1);
    assert!(notes(&app, ""));
    app.redraw = false;
    app.tick(limit - LIMIT_WARNING_MS);
    assert!(app.needs_redraw());
    assert!(notes(&app, "Locks in 2:00. "));
    // Typing asks for a save and moves nothing.
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    app.tick(limit - 65_000);
    assert!(notes(&app, "Locks in 1:05: save your changes. "));
    app.tick(limit - 1);
    assert!(notes(&app, "Locks in 0:01: save your changes. "));
    assert!(app.take_out().is_empty());
    app.tick(limit);
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    assert!(matches!(app.phase, Phase::Locking));
    assert_eq!(app.pane.editor().tabs().count(), 0);
    assert!(app.take_withdrawal() && app.take_scrub());
    assert!(notes(&app, ""));
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert_eq!(
        app.status,
        "Locked at the time limit: choose a key and press Unlock"
    );
    // Locked, time passes without another lock; an unlock has the whole
    // time again.
    let later = limit + 3_600_000;
    app.tick(later);
    assert!(app.take_out().is_empty());
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The time limit gave up unsaved edits"
    );
    app.tick(later + SESSION_MINUTES * 60_000 - LIMIT_MARGIN_MS - 1);
    assert!(matches!(app.phase, Phase::Unlocked(_)));
    app.tick(later + SESSION_MINUTES * 60_000 - LIMIT_MARGIN_MS);
    assert!(matches!(app.phase, Phase::Locking));
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    // Nothing was unsaved this time.
    unlock_again(&mut app, &mut board);
    assert_eq!(app.status, "Unlocked: 1 entry");
}

#[test]
fn an_operation_under_way_at_the_time_limit_is_answered_before_the_lock() {
    let mut board = Board::default();
    let (mut app, limit) = unlocked_on_td(&mut board);
    let op = saving(&mut app, &mut board);
    app.tick(limit + 1);
    assert!(app.take_out().is_empty(), "nothing is cancelled");
    assert!(notes(&app, "Locks when this finishes. "));
    typed(&mut app, &mut board, "y");
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    app.tick(limit + 2);
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    // The save held; what was typed after it was sent did not.
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The time limit gave up unsaved edits"
    );
}

/// A turn hears the vault's answers before the host and the clock, or an
/// answer comes the turn after: in both orders the save's answer counts,
/// what was typed since is reported, and no entry is read.
#[test]
fn a_turn_that_locks_reads_nothing_whichever_comes_first() {
    for case in 0..8 {
        let (by_limit, answer_first, later) = (case & 1 == 0, case & 2 == 0, case & 4 == 0);
        let mut board = Board::default();
        let (mut app, limit) = unlocked_on_td(&mut board);
        let op = saving(&mut app, &mut board);
        if later {
            typed(&mut app, &mut board, "y");
        }
        // Another entry was chosen, to be opened once this one is saved.
        app.deferred = Some(Then::Select(0));
        app.tick(limit - 1);
        let committed = |app: &mut App| {
            app.reply(Reply::Committed {
                op,
                id: [1; 16],
                revision: Some(2),
            })
        };
        if answer_first {
            committed(&mut app);
        }
        if by_limit {
            app.tick(limit);
        } else {
            app.host(HostEvent::Lock);
        }
        if !answer_first {
            committed(&mut app);
            app.tick(limit + 1);
        }
        let stopped = !by_limit && !answer_first;
        let out = app.take_out();
        assert!(
            match &out[..] {
                [Out::Send(Command::Lock)] => !stopped,
                [Out::Cancel, Out::Send(Command::Lock)] => stopped,
                _ => false,
            },
            "{case}: {out:?}"
        );
        app.reply(Reply::Locked {
            keys: primary_only(),
        });
        unlock_again(&mut app, &mut board);
        assert_eq!(
            app.status.strip_prefix("Unlocked: 1 entry"),
            Some(match (by_limit, later, stopped) {
                (_, false, false) => "",
                (true, ..) => ". The time limit gave up unsaved edits",
                (_, true, false) => ". The host's lock gave up unsaved edits",
                (_, false, true) => ". The host's lock may have stopped a change",
                (_, true, true) => ". The host's lock gave up edits and may have stopped a change",
            }),
            "{case}"
        );
    }
}

#[test]
fn an_export_answered_as_the_time_limit_passes_is_reported() {
    // The last turn before the answer was before the limit, or past it.
    for before in [1_000, 0] {
        let mut board = Board::default();
        let (mut app, limit) = unlocked_on_td(&mut board);
        key(&mut app, &mut board, "C-k");
        let op = exporting(&mut app, &mut board);
        app.tick(limit - before);
        app.reply(exported(op));
        app.tick(limit + 1);
        assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
        app.reply(Reply::Locked {
            keys: primary_only(),
        });
        assert_eq!(
            app.status,
            "Exported an encrypted copy to /home/u/td-pass-notebook-r1.tdpass. \
             Locked at the time limit: choose a key and press Unlock"
        );
    }
}

#[test]
fn an_uncertain_save_on_td_locks_the_window_with_the_service() {
    for later in [false, true] {
        let mut board = Board::default();
        let (mut app, _) = unlocked_on_td(&mut board);
        let op = saving(&mut app, &mut board);
        if later {
            typed(&mut app, &mut board, "y");
        }
        app.reply(Reply::Failed {
            op,
            failure: Failure {
                text: String::new(),
                stale: false,
                uncertain: true,
                cancelled: false,
            },
        });
        // The operation is over: a cancel would meet the next one.
        assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
        assert!(matches!(app.phase, Phase::Locking));
        app.reply(Reply::Locked {
            keys: primary_only(),
        });
        assert_eq!(
            app.status,
            "Locked, as the last change may not be saved: choose a key and press Unlock"
        );
        unlock_again(&mut app, &mut board);
        assert_eq!(
            app.status,
            if later {
                "Unlocked: 1 entry. Later edits were given up, and the last change may not have \
                 been saved"
            } else {
                "Unlocked: 1 entry. The last change may not have been saved: check it"
            }
        );
    }
}

#[test]
fn only_td_has_a_time_limit_and_its_locked_view_names_it() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, Vec::new());
    app.tick(10 * SESSION_MINUTES * 60_000);
    assert!(app.take_out().is_empty());
    assert!(notes(&app, ""));
    assert!(matches!(app.phase, Phase::Unlocked(_)));
    let mut words = paint::LOCKS_ON_TD
        .split(' ')
        .skip_while(|word| *word != "after");
    assert_eq!(words.nth(1).unwrap().parse(), Ok(SESSION_MINUTES));
    // What an 80-column window shows of the row.
    assert!(paint::LOCKS_ON_TD.len() <= 78);
}

#[test]
fn sleep_during_a_save_cancels_it_and_the_unlock_says_it_may_not_be_saved() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = saving(&mut app, &mut board);
    app.host(HostEvent::Suspend);
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    assert!(app.busy.is_none());
    // The save's late result changes nothing shown.
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    assert!(matches!(app.phase, Phase::Locking));
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert_eq!(
        app.status,
        "Locked for sleep: choose a key and press Unlock"
    );
    // The edits went with the save, which may have committed.
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The host's lock may have stopped a change"
    );
}

#[test]
fn an_edit_made_after_a_save_was_sent_is_reported_given_up() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    saving(&mut app, &mut board);
    typed(&mut app, &mut board, "y");
    app.host(HostEvent::Lock);
    app.take_out();
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The host's lock gave up edits and may have stopped a change"
    );
}

#[test]
fn a_host_lock_during_an_unlock_has_the_thread_lock_as_well() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened {
        keys: primary_only(),
    });
    // Locked and idle: nothing to do.
    app.host(HostEvent::Lock);
    assert!(app.take_out().is_empty());
    assert!(app.settled());
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "unlock",
            role: Role::Primary,
            key: Some("0a0b0c0d".to_owned()),
            pin: None,
            computer: false,
        },
    });
    assert!(app.prompt.is_some());
    app.host(HostEvent::Suspend);
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    assert!(app.prompt.is_none());
    assert!(!app.settled());
    // An unlock that finished as it was cancelled shows nothing; the
    // thread drops its vault on the lock that follows.
    app.reply(Reply::Unlocked {
        op,
        entries: vec![item(1, "Bank")],
        keys: two_keys(),
    });
    assert!(matches!(app.phase, Phase::Locking));
    assert!(!app.settled());
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert!(app.settled());
    // Nothing was being edited.
    unlock_again(&mut app, &mut board);
    assert_eq!(app.status, "Unlocked: 1 entry");
}

#[test]
fn nothing_held_has_nothing_to_lock() {
    let mut app = watched();
    app.take_out();
    app.host(HostEvent::Lock);
    assert!(app.take_out().is_empty());
    assert!(app.settled());
    app.reply(Reply::Refused {
        text: "swap is on".to_owned(),
    });
    app.host(HostEvent::Suspend);
    assert!(app.take_out().is_empty());
    assert!(app.settled());
    assert_eq!(app.status, "swap is on");
}

#[test]
fn a_host_that_is_not_watched_is_warned_of_on_the_locked_view() {
    let mut board = Board::default();
    let mut app = App::new().unwrap();
    app.take_out();
    app.host(HostEvent::Unwatched("no system bus".to_owned()));
    assert!(app.unwatched);
    // A weaker warning does not hide it.
    app.host(HostEvent::Undelayed);
    app.reply(Reply::Opened {
        keys: primary_only(),
    });
    assert_eq!(
        app.status,
        "Locked: choose a key and press Unlock. Screen lock not watched: no system bus"
    );
    // Told, so the notebook may be unlocked.
    key(&mut app, &mut board, "Return");
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::Unlock { .. })]
    ));

    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    app.host(HostEvent::Undelayed);
    assert_eq!(
        app.status,
        "Sleep does not wait for the notebook to lock, so it may lock only on waking"
    );
    assert_eq!(
        app.host_warning.as_deref(),
        Some("Sleep may come before the lock")
    );
    assert!(!app.unwatched);
    app.host(HostEvent::Lost("the system bus closed".to_owned()));
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    assert!(app.unwatched);
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert_eq!(
        app.status,
        "Locked as the host's events stopped: choose a key and press Unlock. \
         Screen lock no longer watched: the system bus closed"
    );
}

#[test]
fn unlocking_waits_until_the_host_s_lock_is_watched() {
    let mut board = Board::default();
    let mut app = App::new().unwrap();
    app.take_out();
    app.reply(Reply::Opened {
        keys: primary_only(),
    });
    key(&mut app, &mut board, "Return");
    assert!(app.take_out().is_empty());
    assert_eq!(
        app.status,
        "Starting to watch the host's screen lock: try again in a moment"
    );
    app.host(HostEvent::Watched);
    key(&mut app, &mut board, "Return");
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::Unlock { .. })]
    ));

    // Creation waits as well.
    let mut app = App::new().unwrap();
    app.take_out();
    app.reply(Reply::Opened { keys: None });
    key(&mut app, &mut board, "Return");
    assert!(app.take_out().is_empty());
    assert!(app.dialog.is_none());
    app.host(HostEvent::Undelayed);
    key(&mut app, &mut board, "Return");
    assert!(app.dialog.is_some());
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::Create {
            backup: Some(KeyKind::SecurityKey),
            ..
        })]
    ));
}

#[test]
fn a_host_event_while_locking_sends_no_second_lock() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "C-l");
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    app.host(HostEvent::Lock);
    app.host(HostEvent::Suspend);
    assert!(app.take_out().is_empty());
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert_eq!(
        app.status,
        "Locked for sleep: choose a key and press Unlock"
    );
    // Locked and idle, a later event leaves the status as it is.
    app.host(HostEvent::Lock);
    assert!(app.take_out().is_empty());
    assert_eq!(
        app.status,
        "Locked for sleep: choose a key and press Unlock"
    );
}

#[test]
fn a_host_lock_during_a_key_change_says_it_may_be_stopped() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    key(&mut app, &mut board, "Insert");
    let op = op_of(&app.take_out());
    app.host(HostEvent::Lock);
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    app.reply(Reply::Keys {
        op,
        keys: two_keys(),
    });
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The host's lock may have stopped a change"
    );
}

#[test]
fn a_host_lock_closes_the_question_it_finds() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "body");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-l");
    assert!(app.dialog.is_some());
    assert!(app.take_out().is_empty());
    app.host(HostEvent::Suspend);
    assert!(app.dialog.is_none());
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
    assert!(matches!(app.phase, Phase::Locking));
}

#[test]
fn a_host_lock_gives_up_a_copy_being_imported() {
    let mut board = Board::default();
    let mut app = empty();
    key(&mut app, &mut board, "C-o");
    asked(&mut app);
    app.listed(
        chooser_id(&app),
        PathBuf::from("/media/usb"),
        Ok(listing("/media/usb", &[], &["copy.tdpass"])),
        None,
    );
    key(&mut app, &mut board, "Return");
    let op = op_of_read(&app.take_out());
    app.reply(Reply::Copy {
        op,
        keys: two_keys().labels,
    });
    assert!(matches!(app.phase, Phase::Importing { .. }));
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    app.host(HostEvent::Lock);
    let out = app.take_out();
    assert!(
        matches!(out[..], [Out::Cancel, Out::Send(Command::Lock)]),
        "{out:?}"
    );
    // A cancelled import may still have placed the copy.
    app.reply(Reply::Unlocked {
        op,
        entries: vec![item(1, "Bank")],
        keys: two_keys(),
    });
    assert!(matches!(app.phase, Phase::Locking));
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    unlock_again(&mut app, &mut board);
    assert_eq!(
        app.status,
        "Unlocked: 1 entry. The host's lock may have stopped a change"
    );
}

#[test]
fn a_warning_waits_behind_a_prompt() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened {
        keys: primary_only(),
    });
    key(&mut app, &mut board, "Return");
    let op = op_of(&app.take_out());
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "unlock",
            role: Role::Primary,
            key: Some("0a0b0c0d".to_owned()),
            pin: None,
            computer: false,
        },
    });
    let asking = app.status.clone();
    app.host(HostEvent::Undelayed);
    assert_eq!(app.status, asking);
    assert_eq!(
        app.host_warning.as_deref(),
        Some("Sleep may come before the lock")
    );
}

#[test]
fn a_later_warning_keeps_why_the_notebook_locked() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    app.host(HostEvent::Suspend);
    app.take_out();
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    app.host(HostEvent::Undelayed);
    assert_eq!(
        app.status,
        "Locked for sleep: choose a key and press Unlock. Sleep may come before the lock"
    );
    unlock_again(&mut app, &mut board);
    key(&mut app, &mut board, "C-l");
    app.take_out();
    app.reply(Reply::Locked {
        keys: primary_only(),
    });
    assert_eq!(
        app.status,
        "Locked: choose a key and press Unlock. Sleep may come before the lock"
    );
}

#[test]
fn swap_on_storage_is_asked_about_and_opens_only_when_accepted() {
    let mut board = Board::default();
    let mut app = watched();
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Open)]));
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned(), "/swapfile".to_owned()],
    });
    assert!(matches!(&app.phase, Phase::Swap(devices) if devices == &["/dev/sda2", "/swapfile"]));
    assert!(app.dialog.is_some());
    assert!(app.settled());
    // Cancel, Open anyway: focus starts on Cancel, which keeps it closed.
    key(&mut app, &mut board, "Return");
    assert!(app.dialog.is_none());
    assert!(app.take_out().is_empty());
    assert!(matches!(app.phase, Phase::Swap(_)));
    assert!(app.status.contains("stays closed"));
    // Unlock is not offered while the swap stands.
    key(&mut app, &mut board, "C-o");
    assert!(app.take_out().is_empty());
    key(&mut app, &mut board, "Return");
    assert!(app.dialog.is_some());
    key(&mut app, &mut board, "Escape");
    assert!(app.dialog.is_none());
    assert!(app.take_out().is_empty());
    key(&mut app, &mut board, "Return");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::AcceptSwap)]
    ));
    assert!(matches!(app.phase, Phase::Opening));
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    assert!(matches!(app.phase, Phase::Locked { .. }));
}

#[test]
fn the_swap_question_names_the_devices_and_what_they_risk() {
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    let text = dialog_text(&app);
    for said in [
        "/dev/sda2",
        "the PIN you type, the key that opens the vault and entry text",
        "stay after td-pass exits",
        "does not erase",
        "full-disk encryption",
        "Hibernation",
        "swapoff -a",
        "zram",
        "this run only",
        "Open anyway",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
}

#[test]
fn all_the_swap_question_says_shows_in_an_800_by_600_window() {
    let mut app = watched();
    app.take_out();
    assert_eq!((app.surface.width, app.surface.height), (800, 600));
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned(), "/swapfile".to_owned()],
    });
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let shown = i64::from(dialog.details_rect().height) / layout::row(app.surface);
    assert!(
        dialog.detail_rows() as i64 <= shown,
        "{} rows in {shown}",
        dialog.detail_rows()
    );
}

#[test]
fn any_swap_table_can_be_asked_about() {
    for devices in [
        vec!["/swap\u{7}one".to_owned()],
        vec!["/".repeat(5000)],
        (0..200).map(|n| format!("/swap/{n:0>300}")).collect(),
    ] {
        let mut app = watched();
        app.take_out();
        app.reply(Reply::Swap { devices });
        assert!(app.dialog.is_some(), "{}", app.status);
    }
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/swap\u{7}one".to_owned()],
    });
    let text = dialog_text(&app);
    assert!(text.contains(r"/swap\\u{7}one"), "{text}");
    assert_eq!(shown("/swap\\040one"), "/swap\\040one");
    assert_eq!(shown("/a\u{7}\u{a0}b"), "/a\\u{7}\u{a0}b");
    assert_eq!(
        shown(&"x".repeat(600)),
        format!("{}…", "x".repeat(SWAP_NAME))
    );
}

#[test]
fn the_swap_question_opens_away_from_the_pointer() {
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let open = dialog.action_rect(confirmations::Focus::Confirm).unwrap();
    let pointer = (open.x + 1, open.y + 1);
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.pointer = Some(pointer);
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    match app.dialog.as_ref() {
        Some((dialog, _)) => assert!(!dialog
            .action_rect(confirmations::Focus::Confirm)
            .unwrap()
            .contains(pointer.0, pointer.1)),
        None => {
            assert_eq!(
                app.status,
                "No place for the question away from the pointer; use the keys"
            );
            // Asked for with Return, it opens where it fits.
            key(&mut app, &mut board, "Return");
            assert!(app.dialog.is_some());
        }
    }
    assert!(app.take_out().is_empty());
}

#[test]
fn closing_while_swap_is_asked_about_quits_with_nothing_open() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    // The question takes the keys; closing the window answers it.
    app.input(Input::Close, &mut board);
    assert!(app.quitting());
    assert!(!app
        .take_out()
        .iter()
        .any(|out| matches!(out, Out::Send(Command::AcceptSwap))));
    // Declined, Ctrl+Q quits.
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Swap {
        devices: vec!["/dev/sda2".to_owned()],
    });
    key(&mut app, &mut board, "Escape");
    key(&mut app, &mut board, "C-q");
    assert!(app.quitting());
    assert!(app.take_out().is_empty());
}

#[test]
fn a_prompt_shows_its_words_and_keeps_its_field_and_buttons_on_the_window() {
    let operations = [
        "create a portable vault: enroll the primary key",
        "create a portable vault: enroll the separate backup key",
        "authorize key replacement with a retained key",
        "import a portable vault copy into this empty location",
    ];
    let mut asks = Vec::new();
    for operation in operations {
        for role in [Role::Primary, Role::Backup] {
            for key in [None, Some("40e3e41c".to_owned())] {
                for pin in [None, Some(PinUse::Enroll), Some(PinUse::Proof)] {
                    asks.push(Ask {
                        operation,
                        role,
                        key: key.clone(),
                        pin,
                        computer: false,
                    });
                }
            }
        }
    }
    let words = |text: &str| text.replace(' ', "");
    for (width, height) in [
        (320, 120),
        (320, 240),
        (400, 600),
        (480, 600),
        (600, 600),
        (800, 600),
        (1280, 600),
    ] {
        let surface = Surface::new(width, height, td_ui::raster::Scale::default()).unwrap();
        let columns = layout::prompt_columns(surface);
        let row = layout::row(surface);
        for ask in &asks {
            let (view, title, line) = prompt_view(surface, ask);
            for rows in [&title, &line] {
                assert!(!rows.is_empty());
                assert!(
                    rows.iter().all(|r| r.chars().count() <= columns),
                    "{rows:?}"
                );
            }
            if height >= 600 {
                // Room for every row: no word is cut or dropped.
                assert_eq!(words(&title.concat()), words(ask.operation), "{width}");
                assert_eq!(words(&line.concat()), words(&instruction(ask)), "{width}");
            }
            // Title, instruction, field and buttons in order, none
            // overlapping, all within the prompt and the window.
            assert_eq!(i64::from(view.title.height), row * title.len() as i64);
            assert_eq!(view.line.y, view.title.y + i64::from(view.title.height));
            assert_eq!(i64::from(view.line.height), row * line.len() as i64);
            let mut below = view.line.y + i64::from(view.line.height);
            if let Some(entry) = view.pin {
                assert_eq!(entry.rect().y, below);
                below += row;
            } else {
                assert!(ask.pin.is_none());
            }
            let buttons = view.buttons.rect();
            assert_eq!(buttons.y, below, "{width}x{height}");
            for part in [view.title, view.line, buttons] {
                assert_eq!(part.intersection(view.rect), Some(part), "{width}x{height}");
            }
            assert_eq!(
                view.rect.intersection(surface.bounds()),
                Some(view.rect),
                "{width}x{height} {ask:?}"
            );
        }
    }
    // The wording: a backup to enroll is a key not already enrolled, and
    // the proof's PIN is asked once more; the status line adds the
    // operation the prompt's title shows.
    let ask = |role, key: Option<&str>, pin| Ask {
        operation: operations[1],
        role,
        key: key.map(str::to_owned),
        pin,
        computer: false,
    };
    for (asked, said) in [
        (
            ask(Role::Backup, None, None),
            "Connect the key to enroll as backup, not one already enrolled",
        ),
        (
            ask(Role::Primary, None, None),
            "Connect the key to enroll as primary",
        ),
        (
            ask(Role::Backup, None, Some(PinUse::Enroll)),
            "Type the PIN of the key to enroll as backup",
        ),
        (
            ask(Role::Backup, None, Some(PinUse::Proof)),
            "Once more, type the PIN of the key to enroll as backup",
        ),
        (
            ask(Role::Primary, Some("40e3e41c"), Some(PinUse::Authorize)),
            "Type the PIN of the primary key 40e3e41c",
        ),
    ] {
        assert_eq!(instruction(&asked), said);
        assert_eq!(asking(&asked), format!("{said}, to {}", operations[1]));
    }
    // Cut short, a text ends in an ellipsis within its columns.
    let mut rows = td_ui::text::wrap("one two three four five six", 9);
    shorten(&mut rows, 2, 9);
    assert_eq!(rows, ["one two", "three…"]);
    let mut rows = td_ui::text::wrap("abcdefghijk", 4);
    shorten(&mut rows, 2, 4);
    assert_eq!(rows, ["abcd", "efg…"]);
}

#[test]
fn create_asks_which_keys_and_one_key_is_an_explicit_choice() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened { keys: None });
    assert!(app
        .status
        .contains("Create enrolls a key, and a backup if you choose"));
    // The question comes first, saying what one key risks; Cancel, the
    // focus it opens on, creates nothing.
    key(&mut app, &mut board, "Return");
    assert!(app.take_out().is_empty());
    let text = dialog_text(&app);
    for said in [
        "Create a notebook with which keys?",
        "no password and no reset",
        "either key opens it alone",
        "losing that key or blocking its PIN loses the notebook",
        "added later from Keys",
        "One key only",
        "Primary and backup",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    // Every row shows in an 800x600 window, without scrolling.
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let shown = i64::from(dialog.details_rect().height) / layout::row(app.surface);
    assert!(
        dialog.detail_rows() as i64 <= shown,
        "{} rows in {shown}",
        dialog.detail_rows()
    );
    assert_eq!(dialog.first(), 0);
    let visible: String = (0..dialog.detail_rows())
        .filter_map(|row| dialog.detail_text(row))
        .collect();
    assert!(visible.contains("loses the notebook and everything in it for good"));
    key(&mut app, &mut board, "Return");
    assert!(app.dialog.is_none());
    assert!(app.take_out().is_empty());
    assert!(app.busy.is_none());
    // One key only is the alternate, after Cancel.
    key(&mut app, &mut board, "Return");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(matches!(
        out[..],
        [Out::Send(Command::Create { backup: None, .. })]
    ));
    assert_eq!(app.status, "Creating the notebook with one key");
    let op = op_of(&out);
    app.reply(Reply::Unlocked {
        op,
        entries: Vec::new(),
        keys: Keys {
            labels: vec![label(Role::Primary, "40e3e41c")],
            using: Some(0),
        },
    });
    assert!(app.status.ends_with(ONE_KEY_NOTE), "{}", app.status);
    key(&mut app, &mut board, "C-k");
    assert_eq!(app.status, ONE_KEY_HINT);
    key(&mut app, &mut board, "Escape");
    assert_eq!(app.status, "");
    // The sole key cannot be replaced; a backup comes first.
    key(&mut app, &mut board, "C-k");
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_none());
    assert_eq!(
        app.status,
        "Add a backup first (Insert): a kept key authorizes the replacement"
    );
}

fn titles(app: &App) -> Vec<&'static str> {
    app.key_list().iter().map(|section| section.title).collect()
}

#[test]
fn the_key_list_puts_what_has_the_keyboard_first() {
    // Every section, always; the phase's first while it shows.
    let mut board = Board::default();
    let mut app = watched();
    assert_eq!(titles(&app)[0], "Not open");
    app.reply(Reply::Swap {
        devices: vec!["/swapfile".to_owned()],
    });
    // The question comes unasked; under it, the screen's Return.
    assert_eq!(&titles(&app)[..2], ["Question", "Swap on storage"]);
    key(&mut app, &mut board, "Escape");
    assert_eq!(titles(&app)[0], "Swap on storage");
    let mut app = watched();
    app.reply(Reply::Refused {
        text: "refused".to_owned(),
    });
    assert_eq!(titles(&app)[0], "Not open");
    let mut app = watched();
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    let locked = titles(&app);
    assert_eq!(locked.len(), 15);
    assert_eq!(locked[0], "Locked");
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    assert_eq!(&titles(&app)[..2], ["Search", "Notebook"]);
    let sections = app.key_list();
    assert!(sections[1]
        .rows
        .iter()
        .any(|row| (row.keys, row.what) == ("F2", "rename the entry")));
    key(&mut app, &mut board, "Return");
    assert_eq!(&titles(&app)[..2], ["Titles", "Notebook"]);
    // The keys view takes every key: the notebook's shortcuts and its
    // focuses' keys are dead under it, so they come last.
    key(&mut app, &mut board, "C-k");
    let shown = titles(&app);
    assert_eq!(shown[0], "Keys view");
    assert_eq!(
        shown[shown.len() - 7..],
        [
            "Notebook",
            "Search",
            "Titles",
            "Title",
            "Password/token",
            "Text",
            "Find"
        ]
    );
    key(&mut app, &mut board, "Delete");
    assert!(app.dialog.is_some());
    assert_eq!(&titles(&app)[..2], ["Question", "Keys view"]);
    assert_eq!(titles(&app).last(), Some(&"Find"));
}

/// Every list the window can show is spelled as td-ui's keymap spells
/// chords: each phase and focus orders the same sections.
#[test]
fn the_key_list_passes_the_check_in_every_phase_and_focus() {
    fn checked(app: &App) {
        let sections = app.key_list();
        assert_eq!(sections.len(), input::SECTIONS.len());
        let problems = td_ui::keys::check(&sections);
        assert!(problems.is_empty(), "{:?}: {problems:#?}", titles(app));
    }
    let mut board = Board::default();
    let mut app = watched();
    checked(&app);
    app.reply(Reply::Swap {
        devices: vec!["/swapfile".to_owned()],
    });
    checked(&app);
    let mut app = watched();
    app.reply(Reply::Opened {
        keys: Some(vec![label(Role::Primary, "0a0b0c0d")]),
    });
    checked(&app);
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    for chord in ["Return", "Tab", "Tab", "C-f", "C-k", "Delete"] {
        checked(&app);
        key(&mut app, &mut board, chord);
    }
    checked(&app);
}

// A password store's import.

const STORE: &str = "/home/u/.password-store";

/// Opens the finder on the password store from the notebook, by `how`,
/// and reads the listed folder: the read's operation.
fn read_store(app: &mut App, board: &mut Board, how: &str) -> Op {
    match how {
        "strip" => click_button(app, board, layout::NOTEBOOK, 6),
        chord => key(app, board, chord),
    }
    match app.take_out().into_iter().next() {
        Some(Out::List {
            folder: None,
            files: false,
            store: true,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    app.listed(
        chooser_id(app),
        PathBuf::from(STORE),
        Ok(listing(STORE, &["bank"], &[])),
        None,
    );
    key(app, board, "C-Return");
    assert!(app.chooser.is_none());
    match &app.take_out()[..] {
        [Out::Send(Command::ReadStore { op, folder })] => {
            assert_eq!(folder, &PathBuf::from(STORE));
            assert!(matches!(app.busy, Some(Busy::ReadStore(o)) if o == *op));
            *op
        }
        other => panic!("{other:?}"),
    }
}

fn texts(titles: &[&str]) -> Vec<Text> {
    titles
        .iter()
        .map(|title| Text::new((*title).to_owned()))
        .collect()
}

/// The open question's details, its wrapped rows joined.
fn details(app: &App) -> String {
    let (dialog, _) = app.dialog.as_ref().expect("a question");
    (0..dialog.detail_rows())
        .filter_map(|row| dialog.detail_text(row))
        .collect()
}

/// Answers the open question with the action `tabs` Tabs from Cancel:
/// for a title the notebook holds, 1 is No, 2 Yes and 3 Yes to all.
fn answer(app: &mut App, board: &mut Board, tabs: usize) {
    for _ in 0..tabs {
        key(app, board, "Tab");
    }
    key(app, board, "Return");
}

/// The answers the import sent, and its operation.
fn import_sent(app: &mut App) -> (Op, Vec<bool>) {
    match app.take_out().into_iter().next() {
        Some(Out::Send(Command::ImportStore { op, replace, .. })) => (op, replace),
        other => panic!("{other:?}"),
    }
}

#[test]
fn import_reads_the_store_and_asks_before_replacing_each_title_it_holds() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank"), item(2, "Mail")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Reading {
        op,
        done: 1,
        total: 4,
    });
    assert_eq!(
        app.status,
        "Reading the password store: 1 of 4; Escape cancels"
    );
    app.reply(Reply::Store {
        op,
        found: 4,
        held: texts(&["Bank", "Mail"]),
        skipped: Vec::new(),
    });
    assert!(app.busy.is_none());
    let asked = details(&app);
    assert!(asked.starts_with("Bank"), "{asked}");
    assert!(asked.contains("1 more title"), "{asked}");
    // No keeps Bank; the next title is asked.
    answer(&mut app, &mut board, 1);
    assert!(app.take_out().is_empty());
    assert!(details(&app).starts_with("Mail"));
    assert!(!details(&app).contains("more title"));
    // Yes replaces Mail, and with every answer given the import is sent.
    answer(&mut app, &mut board, 2);
    assert!(app.dialog.is_none());
    let (op, replace) = import_sent(&mut app);
    assert_eq!(replace, [false, true]);
    assert_eq!(app.status, "Importing 3 entries");
    let mut mail = item(2, "Mail");
    mail.revision = 2;
    app.reply(Reply::Imported {
        op,
        entries: vec![item(1, "Bank"), mail, item(3, "Shop"), item(4, "Web")],
        created: 2,
        replaced: 1,
        kept: 1,
    });
    assert!(app.busy.is_none());
    assert!(app.store.is_none());
    let titles: Vec<_> = notebook(&app)
        .entries
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(titles, ["Bank", "Mail", "Shop", "Web"]);
    assert_eq!(notebook(&app).shown.len(), 4);
    assert_eq!(
        app.status,
        "Imported: 2 new, 1 replaced, 1 kept as they were"
    );
}

#[test]
fn yes_to_all_replaces_every_later_title_and_the_strip_starts_an_import() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "a"), item(2, "b"), item(3, "c")]);
    let op = read_store(&mut app, &mut board, "strip");
    app.reply(Reply::Store {
        op,
        found: 3,
        held: texts(&["a", "b", "c"]),
        skipped: Vec::new(),
    });
    // Yes to all is Confirm, the last row; its rows stand in order.
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let rows = [
        confirmations::Focus::Cancel,
        confirmations::Focus::Alternate,
        confirmations::Focus::Further,
        confirmations::Focus::Confirm,
    ]
    .map(|focus| dialog.action_rect(focus).unwrap().y);
    assert!(rows.windows(2).all(|pair| pair[0] < pair[1]), "{rows:?}");
    answer(&mut app, &mut board, 1);
    answer(&mut app, &mut board, 3);
    assert!(app.dialog.is_none());
    assert_eq!(import_sent(&mut app).1, [false, true, true]);
}

#[test]
fn a_store_whose_titles_are_all_new_imports_without_asking() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 2,
        held: Vec::new(),
        skipped: Vec::new(),
    });
    assert!(app.dialog.is_none());
    assert_eq!(import_sent(&mut app).1, Vec::<bool>::new());
    assert_eq!(app.status, "Importing 2 entries");
    // A store with nothing in it imports nothing and keeps nothing.
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 0,
        held: Vec::new(),
        skipped: Vec::new(),
    });
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::DropStore { .. })]
    ));
    assert_eq!(app.status, "The password store holds no entries");
    // Keeping every title the notebook holds sends nothing to save.
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 1,
        held: texts(&["Bank"]),
        skipped: Vec::new(),
    });
    answer(&mut app, &mut board, 1);
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::DropStore { .. })]
    ));
    assert_eq!(app.status, "Nothing was imported: every title was kept");
}

#[test]
fn entries_that_cannot_be_imported_are_shown_first_and_cancel_imports_nothing() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 2,
        held: texts(&["Bank"]),
        skipped: vec![
            (Text::new("bin\nary".to_owned()), "its text is not UTF-8"),
            (
                Text::new("huge".to_owned()),
                "its text is larger than an entry can be",
            ),
        ],
    });
    let shown = details(&app);
    assert!(shown.starts_with("These 2 entries"), "{shown}");
    // A control character in a name is shown escaped.
    assert!(
        shown.contains("bin\\nary: its text is not UTF-8"),
        "{shown}"
    );
    assert!(shown.contains("The other 2 entries can be imported."));
    // Import goes on to the title the notebook holds.
    answer(&mut app, &mut board, 1);
    assert!(details(&app).starts_with("Bank"));
    // Cancel gives the store up.
    key(&mut app, &mut board, "Escape");
    assert!(app.dialog.is_none());
    assert!(app.store.is_none());
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::DropStore { .. })]
    ));
    assert_eq!(app.status, "Import cancelled; nothing was imported");
    // A store none of whose entries can be imported says so and drops.
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 0,
        held: Vec::new(),
        skipped: vec![(Text::new("x".to_owned()), "gpg could not decrypt it")],
    });
    assert!(details(&app).starts_with("This entry"));
    answer(&mut app, &mut board, 1);
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::DropStore { .. })]
    ));
    assert_eq!(app.status, "Nothing was imported");
}

#[test]
fn escape_or_lock_while_reading_cancels_and_a_late_read_is_dropped() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    key(&mut app, &mut board, "Escape");
    assert!(matches!(app.take_out()[..], [Out::Cancel]));
    assert!(app.busy.is_none());
    assert_eq!(app.status, "Import cancelled; nothing was imported");
    // A read that finished as it was cancelled is given up.
    app.reply(Reply::Store {
        op,
        found: 1,
        held: Vec::new(),
        skipped: Vec::new(),
    });
    assert!(app.dialog.is_none());
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::DropStore { .. })]
    ));
    // Another import waits for an operation in flight.
    read_store(&mut app, &mut board, "C-o");
    key(&mut app, &mut board, "C-o");
    assert!(app.take_out().is_empty());
    assert_eq!(app.status, "Wait for the current operation to finish");
    // Lock cancels the read and locks.
    key(&mut app, &mut board, "C-l");
    assert!(matches!(
        app.take_out()[..],
        [Out::Cancel, Out::Send(Command::Lock)]
    ));
}

#[test]
fn closing_or_a_host_lock_over_a_question_gives_the_store_up() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    let held = || Reply::Store {
        op,
        found: 1,
        held: texts(&["Bank"]),
        skipped: Vec::new(),
    };
    app.reply(held());
    // The question takes the keyboard; the strip's Quit answers over it.
    let labels = layout::NOTEBOOK;
    click_button(&mut app, &mut board, labels, quit(labels));
    assert!(app.store.is_none());
    let out = app.take_out();
    assert!(
        matches!(
            out[..],
            [
                Out::Send(Command::DropStore { .. }),
                Out::Send(Command::Lock)
            ]
        ),
        "{out:?}"
    );
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 1,
        held: texts(&["Bank"]),
        skipped: Vec::new(),
    });
    app.host(HostEvent::Lock);
    assert!(app.store.is_none());
    assert!(app.dialog.is_none());
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
}

#[test]
fn unsaved_edits_are_asked_about_and_a_replaced_open_entry_is_read_again() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "old");
    key(&mut app, &mut board, "Return");
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-o");
    assert!(matches!(app.dialog, Some((_, Some(Then::Import)))));
    assert!(app.chooser.is_none());
    // Discard, the alternate, gives the edits up and opens the finder.
    answer(&mut app, &mut board, 1);
    assert!(app.chooser.is_some());
    key(&mut app, &mut board, "Escape");
    app.take_out();
    // With the entry open and clean, replacing it reads it again.
    app.set_focus(Focus::List);
    open(&mut app, &mut board, "Home", "old");
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 1,
        held: texts(&["Bank"]),
        skipped: Vec::new(),
    });
    answer(&mut app, &mut board, 2);
    let (op, replace) = import_sent(&mut app);
    assert_eq!(replace, [true]);
    let mut bank = item(1, "Bank");
    bank.revision = 2;
    app.reply(Reply::Imported {
        op,
        entries: vec![bank],
        created: 0,
        replaced: 1,
        kept: 0,
    });
    assert!(matches!(
        app.out[..],
        [Out::Send(Command::Read { id })] if id == [1; 16]
    ));
    assert_eq!(app.status, "Imported: 0 new, 1 replaced");
    // Not when the same turn locks.
    app.host(HostEvent::Lock);
    assert!(matches!(app.take_out()[..], [Out::Send(Command::Lock)]));
}

#[test]
fn the_stores_questions_paint_and_fit_a_narrow_window() {
    let font = td_ui::font::pinned().unwrap();
    for (width, height) in [(800, 600), (320, 480)] {
        let surface = Surface::new(width, height, td_ui::raster::Scale::default()).unwrap();
        let mut pixels = vec![0u8; width * height * 4];
        let mut board = Board::default();
        let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
        app.input(Input::Resize(surface), &mut board);
        let op = read_store(&mut app, &mut board, "C-o");
        app.reply(Reply::Store {
            op,
            found: 2,
            held: texts(&["Bank"]),
            skipped: vec![(Text::new("x".to_owned()), "gpg could not decrypt it")],
        });
        for tabs in [1, 1] {
            assert!(app.dialog.is_some(), "{width}x{height}: {}", app.status);
            let mut raster = Raster::new(&mut pixels, &font, surface, width * 4).unwrap();
            app.paint(&mut raster, surface).unwrap();
            answer(&mut app, &mut board, tabs);
        }
        assert_eq!(import_sent(&mut app).1, [false]);
    }
}

#[test]
fn a_store_read_under_a_lock_question_is_given_up_for_it() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "old");
    let op = read_store(&mut app, &mut board, "C-o");
    // Edits made while the store is read, then Lock asks about them.
    app.set_focus(Focus::Editor);
    typed(&mut app, &mut board, "x");
    key(&mut app, &mut board, "C-l");
    assert!(matches!(app.dialog, Some((_, Some(Then::Lock)))));
    app.reply(Reply::Store {
        op,
        found: 1,
        held: texts(&["Bank"]),
        skipped: Vec::new(),
    });
    // The question to lock stays, asked again now that Save is possible,
    // and the store is dropped by its read.
    let (dialog, then) = app.dialog.as_ref().unwrap();
    assert_eq!(*then, Some(Then::Lock));
    assert!(dialog
        .action_rect(confirmations::Focus::Alternate)
        .is_some());
    assert!(app.store.is_none());
    assert!(matches!(
        app.take_out()[..],
        [Out::Send(Command::DropStore { op: o })] if o == op
    ));
}

#[test]
fn the_next_question_opens_away_from_the_pointer_that_answered() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "a"), item(2, "b")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 2,
        held: texts(&["a", "b"]),
        skipped: Vec::new(),
    });
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let yes = dialog.action_rect(confirmations::Focus::Further).unwrap();
    press(&mut app, &mut board, (yes.x + 1, yes.y + 1), false);
    // The second click of a double-click lands on no action of the next.
    let (dialog, _) = app.dialog.as_ref().expect("the next question");
    for focus in [
        confirmations::Focus::Alternate,
        confirmations::Focus::Further,
        confirmations::Focus::Confirm,
    ] {
        assert!(!dialog
            .action_rect(focus)
            .unwrap()
            .contains(yes.x + 1, yes.y + 1));
    }
}

#[test]
fn a_replaced_entry_with_unsaved_edits_stays_and_a_failed_import_says_why() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "old");
    let op = read_store(&mut app, &mut board, "C-o");
    // Edited while the store is read.
    app.set_focus(Focus::Editor);
    typed(&mut app, &mut board, "x");
    app.reply(Reply::Store {
        op,
        found: 1,
        held: texts(&["Bank"]),
        skipped: Vec::new(),
    });
    answer(&mut app, &mut board, 2);
    let (op, _) = import_sent(&mut app);
    let mut bank = item(1, "Bank");
    bank.revision = 2;
    app.reply(Reply::Imported {
        op,
        entries: vec![bank],
        created: 0,
        replaced: 1,
        kept: 0,
    });
    assert!(app.take_out().is_empty());
    assert!(app.dirty());
    assert_eq!(
        app.status,
        "Imported: 0 new, 1 replaced; the open entry was replaced under its unsaved edits"
    );
    // A refused import says why and leaves the list as it was.
    let mut app = unlocked(&mut board, vec![item(1, "Bank")]);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 1,
        held: Vec::new(),
        skipped: Vec::new(),
    });
    let (op, _) = import_sent(&mut app);
    app.reply(Reply::Failed {
        op,
        failure: Failure {
            text: "the notebook is full".to_owned(),
            stale: false,
            uncertain: false,
            cancelled: false,
        },
    });
    assert!(app.busy.is_none());
    assert_eq!(app.status, "the notebook is full");
    assert_eq!(notebook(&app).entries.len(), 1);
}

#[test]
fn a_window_too_short_to_avoid_the_pointer_still_asks_the_next_question() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "a"), item(2, "b")]);
    let surface = Surface::new(800, 400, td_ui::raster::Scale::default()).unwrap();
    app.input(Input::Resize(surface), &mut board);
    let op = read_store(&mut app, &mut board, "C-o");
    app.reply(Reply::Store {
        op,
        found: 2,
        held: texts(&["a", "b"]),
        skipped: Vec::new(),
    });
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let yes = dialog.action_rect(confirmations::Focus::Further).unwrap();
    press(&mut app, &mut board, (yes.x + 1, yes.y + 1), false);
    // The answer given is kept and the next title is asked about.
    assert!(app.dialog.is_some());
    assert_eq!(app.store.as_ref().unwrap().replace, [true]);
}

#[test]
fn password_field_masks_and_saves_separately_from_notes() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "notes remain");
    app.set_focus(Focus::Password);
    typed(&mut app, &mut board, "secret-token");
    assert!(notebook(&app).password.masked());
    assert!(app.dirty());
    key(&mut app, &mut board, "C-a");
    key(&mut app, &mut board, "C-c");
    assert!(board.copies.is_empty());
    key(&mut app, &mut board, "C-r");
    key(&mut app, &mut board, "C-c");
    assert_eq!(board.copies, ["secret-token"]);
    key(&mut app, &mut board, "C-s");
    let out = app.take_out();
    let op = op_of(&out);
    assert!(
        matches!(&out[..], [Out::Send(Command::Apply { change: Change::Credential { id: Some(id), base: 1, body: None, password, .. }, .. })] if *id == [1;16] && password.as_str() == "secret-token")
    );
    typed(&mut app, &mut board, "later-token");
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    assert!(app.dirty());
    assert_eq!(
        notebook(&app)
            .open
            .as_ref()
            .unwrap()
            .saved_password
            .as_str(),
        "secret-token"
    );
    assert_eq!(text(&app), "notes remain");
    key(&mut app, &mut board, "Escape");
    assert_eq!(notebook(&app).password.text(), "secret-token");
    assert!(notebook(&app).password.masked());
    assert!(!app.dirty());
    app.clear();
    assert!(!matches!(app.phase, Phase::Unlocked(_)));
}

#[test]
fn long_passwords_keep_the_caret_visible_during_edit_and_resize() {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "notes");
    app.input(
        Input::Resize(Surface::new(640, 480, td_ui::raster::Scale::default()).unwrap()),
        &mut board,
    );
    app.set_focus(Focus::Password);
    typed(&mut app, &mut board, &"a".repeat(200));
    let visible = |app: &App| {
        let field = layout::panes(app.surface, false).password.unwrap();
        let model = &notebook(app).password;
        assert!(model.first() <= model.caret());
        assert!(model.caret() <= model.first() + field.columns());
    };
    visible(&app);
    assert!(notebook(&app).password.first() > 0);
    key(&mut app, &mut board, "C-r");
    key(&mut app, &mut board, "Home");
    visible(&app);
    assert_eq!(notebook(&app).password.first(), 0);
    key(&mut app, &mut board, "End");
    visible(&app);
    for width in [520, 800, 600] {
        app.input(
            Input::Resize(Surface::new(width, 480, td_ui::raster::Scale::default()).unwrap()),
            &mut board,
        );
        visible(&app);
    }
}

fn mail_ready() -> App {
    let mut board = Board::default();
    let mut app = unlocked(&mut board, vec![item(1, "Mail")]);
    key(&mut app, &mut board, "Return");
    open(&mut app, &mut board, "Down", "notes");
    app.set_focus(Focus::Password);
    typed(&mut app, &mut board, "token");
    app.save(None);
    let op = op_of(&app.take_out());
    app.reply(Reply::Committed {
        op,
        id: [1; 16],
        revision: Some(2),
    });
    app.take_out();
    app
}

#[test]
fn mail_approval_captures_the_entry_revision_and_exact_request() {
    use crate::protocol::MailBinding;
    let mut app = mail_ready();
    let first = MailBinding::new(
        "work".into(),
        "https://one.invalid/jmap".into(),
        "alice".into(),
    )
    .unwrap();
    let second = MailBinding::new(
        "work".into(),
        "https://two.invalid/jmap".into(),
        "alice".into(),
    )
    .unwrap();
    app.reply(Reply::MailRequests(vec![first.clone()]));
    app.mail(None);
    assert!(app.dialog.is_some());
    app.reply(Reply::MailRequests(vec![second]));
    app.bind_mail();
    assert!(
        matches!(&app.take_out()[..], [Out::Send(Command::BindMail { id, base: 2, binding, .. })] if *id == [1; 16] && *binding == first)
    );
}

#[test]
fn mail_approval_is_discarded_by_lock_and_refuses_stale_entry() {
    use crate::protocol::MailBinding;
    let mut app = mail_ready();
    let binding = MailBinding::new(
        "work".into(),
        "https://one.invalid/jmap".into(),
        "alice".into(),
    )
    .unwrap();
    app.reply(Reply::MailRequests(vec![binding]));
    app.mail(None);
    app.notebook().unwrap().open.as_mut().unwrap().revision += 1;
    app.bind_mail();
    assert!(app.take_out().is_empty());
    app.mail(None);
    app.clear();
    assert!(app.mail_question.is_none());
    assert!(app.mail_requests.is_empty());
    app.bind_mail();
    assert!(app.take_out().is_empty());
}

#[cfg(test)]
mod scrollbars {
    use super::*;

    #[test]
    fn title_scrollbar_drags_without_opening_an_entry_and_cancels_cleanly() {
        let mut board = Board::default();
        let entries = (0..100)
            .map(|i| item(i, &format!("entry {i:03}")))
            .collect();
        let mut app = unlocked(&mut board, entries);
        app.take_out();
        let list = layout::panes(app.surface, false).list.unwrap();
        let bar = list.scrollbar(100, 0);
        let x = bar.track.x + 1;
        let y = bar.thumb.y + 3;
        let pointer = |app: &mut App, board: &mut Board, phase, x, y| {
            app.input(
                Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: true,
                    follow: false,
                },
                board,
            );
        };
        let selected = app.notebook().unwrap().list.selected();
        pointer(&mut app, &mut board, PointerPhase::Press, x, y);
        pointer(&mut app, &mut board, PointerPhase::Move, -50, 10_000);
        let last = 100 - list.rows();
        assert_eq!(app.notebook().unwrap().list.first(), last);
        assert_eq!(app.notebook().unwrap().list.selected(), selected);
        assert!(app.take_out().is_empty());
        assert!(app.dialog.is_none());
        pointer(&mut app, &mut board, PointerPhase::Release, x, -100);
        assert_eq!(app.notebook().unwrap().list.first(), 0);
        pointer(&mut app, &mut board, PointerPhase::Move, x, 10_000);
        assert_eq!(app.notebook().unwrap().list.first(), 0);
        // Keyboard navigation, loss of focus/input, overlays and resizing
        // must not leave a grab that can resume on a later motion.
        for cancel in 0..6 {
            pointer(&mut app, &mut board, PointerPhase::Press, x, y);
            match cancel {
                0 => app.input(Input::CancelPointer, &mut board),
                1 => app.input(Input::Focus(false), &mut board),
                2 => app.input(Input::Resize(app.surface), &mut board),
                3 => key(&mut app, &mut board, "F6"),
                4 => {
                    app.show_keys(true);
                    app.show_keys(false);
                }
                _ => {
                    app.refilter(None);
                }
            }
            let first = app.notebook().unwrap().list.first();
            pointer(&mut app, &mut board, PointerPhase::Move, x, 10_000);
            assert_eq!(app.notebook().unwrap().list.first(), first);
        }
    }

    #[test]
    fn an_asynchronous_prompt_retires_a_held_scrollbar() {
        let mut board = Board::default();
        let entries = (0..100)
            .map(|i| item(i, &format!("entry {i:03}")))
            .collect();
        let mut app = unlocked(&mut board, entries);
        app.show_keys(true);
        app.add_key();
        let op = op_of(&app.take_out());
        app.show_keys(false);
        let list = layout::panes(app.surface, false).list.unwrap();
        let bar = list.scrollbar(100, 0);
        app.input(
            Input::Pointer {
                phase: PointerPhase::Press,
                x: bar.track.x + 1,
                y: bar.thumb.y + 3,
                extend: false,
                follow: false,
            },
            &mut board,
        );
        app.reply(Reply::Ask {
            op,
            ask: Ask {
                operation: "add key",
                role: Role::Backup,
                key: None,
                pin: None,
                computer: false,
            },
        });
        assert!(app.prompt.is_some());
        // No input is needed for the backend to withdraw its prompt.
        app.reply(Reply::Failed {
            op,
            failure: Failure {
                text: "wrong PIN".into(),
                stale: false,
                uncertain: false,
                cancelled: false,
            },
        });
        assert!(app.prompt.is_none());
        app.input(
            Input::Pointer {
                phase: PointerPhase::Move,
                x: bar.track.x + 1,
                y: 10_000,
                extend: false,
                follow: false,
            },
            &mut board,
        );
        assert_eq!(app.notebook().unwrap().list.first(), 0);
    }

    #[test]
    fn key_list_scrollbars_scroll_without_selecting_or_marking_keys() {
        let mut board = Board::default();
        let keys: Vec<_> = (0..100)
            .map(|i| label(Role::Backup, &format!("key {i:03}")))
            .collect();
        for phase in 0..3 {
            let mut app = if phase == 2 {
                unlocked(&mut board, vec![])
            } else {
                watched()
            };
            let view = match phase {
                0 => {
                    app.reply(Reply::Opened {
                        keys: Some(keys.clone()),
                    });
                    layout::keys(app.surface)
                }
                1 => {
                    let mut list = ListModel::default();
                    let view = layout::copy_keys(app.surface).unwrap();
                    list.set_items(keys.len(), Some(0), view);
                    app.phase = Phase::Importing {
                        keys: keys.clone(),
                        list,
                    };
                    Some(view)
                }
                _ => {
                    app.show_keys(true);
                    let view = layout::enrolled(app.surface).unwrap();
                    let notebook = app.notebook().unwrap();
                    notebook.keys.keys.labels = keys.clone();
                    notebook.keys.marked = vec![false; keys.len()];
                    notebook.keys.list.set_items(keys.len(), Some(0), view);
                    Some(view)
                }
            }
            .unwrap();
            app.take_out();
            let bar = view.scrollbar(keys.len(), 0);
            for (phase, y) in [
                (PointerPhase::Press, bar.thumb.y + 3),
                (PointerPhase::Release, 10_000),
            ] {
                app.input(
                    Input::Pointer {
                        phase,
                        x: bar.track.x + 1,
                        y,
                        extend: true,
                        follow: false,
                    },
                    &mut board,
                );
            }
            let list = match &app.phase {
                Phase::Locked { list, .. } | Phase::Importing { list, .. } => list,
                Phase::Unlocked(n) => {
                    assert!(n.keys.marked.iter().all(|marked| !marked));
                    &n.keys.list
                }
                _ => panic!("list vanished"),
            };
            assert_eq!(list.first(), 100 - view.rows());
            assert_eq!(list.selected(), Some(0));
            assert!(app.take_out().is_empty());
        }
    }
}

/// On td, the create question offers this computer's TPM as the primary,
/// with a security key backup or alone, and says what binds it; its PIN
/// is the device PIN's 6 to 63 characters.
#[test]
fn on_td_this_computer_can_be_the_primary_and_takes_a_device_pin() {
    let mut board = Board::default();
    let mut app = watched();
    app.on_td = true;
    app.take_out();
    app.reply(Reply::Opened { keys: None });
    key(&mut app, &mut board, "Return");
    let text = dialog_text(&app);
    for said in [
        "a security key, or this computer's TPM",
        "opens only on this computer",
        "the disk's TPM PIN shares",
        "Computer and backup",
        "Computer only",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    // Every row of the longer td question shows in an 800x600 window,
    // without scrolling.
    assert_eq!((app.surface.width, app.surface.height), (800, 600));
    let (dialog, _) = app.dialog.as_ref().unwrap();
    let shown = i64::from(dialog.details_rect().height) / layout::row(app.surface);
    assert!(
        dialog.detail_rows() as i64 <= shown,
        "{} rows in {shown}",
        dialog.detail_rows()
    );
    assert_eq!(dialog.first(), 0);
    // Cancel, One key only, Computer and backup.
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(
        matches!(
            out[..],
            [Out::Send(Command::Create {
                primary: KeyKind::Computer,
                backup: Some(KeyKind::SecurityKey),
                ..
            })]
        ),
        "{out:?}"
    );
    let op = op_of(&out);
    app.reply(Reply::Ask {
        op,
        ask: Ask {
            operation: "create",
            role: Role::Primary,
            key: None,
            pin: Some(PinUse::Enroll),
            computer: true,
        },
    });
    assert!(app.status.starts_with("Choose a PIN of 6 to 63 characters"));
    // A security key's 4 is too short for the TPM.
    typed(&mut app, &mut board, "12345");
    key(&mut app, &mut board, "Return");
    assert!(app.take_out().is_empty());
    assert!(app
        .status
        .starts_with("A PIN for this computer's TPM has 6"));
    typed(&mut app, &mut board, "6");
    key(&mut app, &mut board, "Return");
    assert!(matches!(app.take_out()[..], [Out::Answer(o, Answer::Pin(_))] if o == op));
}

/// Off td, the create question offers security keys alone.
#[test]
fn standalone_creation_offers_no_computer_key() {
    let mut board = Board::default();
    let mut app = watched();
    app.take_out();
    app.reply(Reply::Opened { keys: None });
    key(&mut app, &mut board, "Return");
    let text = dialog_text(&app);
    assert!(!text.contains("Computer"), "{text}");
    assert!(!text.contains("TPM"), "{text}");
}

/// On td, Insert asks which kind of backup to add, and a computer key is
/// listed as this computer's.
#[test]
fn on_td_a_backup_is_a_security_key_or_this_computer() {
    let mut board = Board::default();
    let mut app = keys_view(&mut board);
    app.on_td = true;
    key(&mut app, &mut board, "Insert");
    assert!(app.take_out().is_empty());
    assert!(app.dialog.is_some());
    // Cancel, This computer.
    key(&mut app, &mut board, "Tab");
    key(&mut app, &mut board, "Return");
    let out = app.take_out();
    assert!(
        matches!(
            out[..],
            [Out::Send(Command::AddKey {
                kind: KeyKind::Computer,
                ..
            })]
        ),
        "{out:?}"
    );
    let op = op_of(&out);
    // The computer key took the old backup's place.
    let mut keys = two_keys();
    keys.labels[1] = KeyLabel {
        kind: KeyKind::Computer,
        ..label(Role::Backup, "0f0f0f0f")
    };
    app.reply(Reply::Keys { op, keys });
    assert_eq!(
        app.status,
        "Added the backup key 0f0f0f0f, a computer's TPM"
    );
}
