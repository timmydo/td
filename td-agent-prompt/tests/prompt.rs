#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use td_agent_prompt::*;

fn local() -> Input {
    Input {
        local: true,
        connected: true,
        ..Input::default()
    }
}

#[test]
fn enter_respects_seat_and_recording_state() {
    let mut card = Card::<()>::default();
    let host = Input {
        local: false,
        ..local()
    };
    assert_eq!(card.plan(Key::Submit, local()).action, Action::Listen);
    assert_eq!(card.plan(Key::HandsFree, host).action, Action::None);
    assert_eq!(
        card.plan(Key::Submit, host).action,
        Action::Edit(Key::Submit)
    );
    assert!(!card.edit(Key::Submit));
    let recording = Input {
        recording: true,
        ..local()
    };
    assert_eq!(card.plan(Key::Submit, recording).action, Action::SendVoice);
    assert_eq!(
        card.plan(Key::VoiceMode, recording).action,
        Action::ToggleVoiceMode
    );
    assert_eq!(
        card.plan(
            Key::VoiceMode,
            Input {
                submitting: true,
                ..recording
            }
        )
        .action,
        Action::None
    );
    let key = Key::Type(b'a');
    assert_eq!(
        card.plan(key, recording),
        Plan {
            stop_voice: true,
            stop: Some(Stop::Discard),
            action: Action::Edit(key)
        }
    );
    card.edit(key);
    for seat in [local(), host] {
        assert_eq!(
            card.plan(Key::Submit, seat).action,
            Action::Edit(Key::Submit)
        );
        assert!(card.edit(Key::Submit));
    }
    assert_eq!(
        card.plan(
            Key::Submit,
            Input {
                connected: false,
                ..local()
            }
        )
        .action,
        Action::None
    );
}

#[test]
fn tab_interrupts_work_and_cycles_a_draft() {
    let mut card = Card::<u8>::default();
    let busy = Input {
        busy: true,
        pending: true,
        ..local()
    };
    assert_eq!(
        card.plan(Key::Tab, busy),
        Plan {
            stop_voice: true,
            stop: Some(Stop::Interrupt),
            action: Action::Pause
        }
    );
    assert_eq!(
        card.plan(Key::Backspace, busy).stop,
        Some(Stop::RestoreQuestion)
    );
    assert_eq!(card.plan(Key::Submit, busy).action, Action::None);
    card.edit(Key::Type(b'q'));
    card.end_turn(b"hello", true, false, None, |_| false);
    card.review(Some(1));
    card.edit(Key::Type(b'!'));
    assert_eq!(card.plan(Key::Tab, local()).action, Action::Review);
    card.review(Some(2));
    assert_eq!(card.draft.as_ref().unwrap().text(), b"hello!");
    assert_eq!(card.answer(), b"hello");
    card.pause();
    assert!(card.draft.is_none());
    card.resume();
    assert_eq!(card.answer(), b"hello");
}

#[test]
fn only_published_turns_adopt_an_id_and_only_successes_enter_history() {
    let mut card = Card::<()>::default();
    let id = [b'a'; 32];
    card.voice_request(None);
    let mut sent = false;
    card.end_turn(b"", false, true, Some(id), |_| {
        sent = true;
        true
    });
    assert!(!sent);
    assert_eq!(card.session, None);
    card.voice_request(None);
    card.end_turn(b"failed", false, true, Some(id), |record| {
        assert_eq!(record[0], 1);
        assert!(record[33..].starts_with(VOICE.as_bytes()));
        false
    });
    assert_eq!(card.history, [[0; td_agent_prompt::TURN]; 3]);
    assert_eq!(card.session, None);
    for n in 1..=4 {
        let mut words = [0; td_agent_prompt::QUESTION];
        words[..n * 100].fill(b'a' + n as u8);
        card.voice_request(Some(words));
        card.end_turn(
            b"yes\n",
            true,
            true,
            Some(if n == 1 { id } else { [b'b'; 32] }),
            |record| {
                assert_eq!(record[0], if n == 1 { 3 } else { 2 });
                assert_eq!(record[1..33], id);
                assert_eq!(record[33..33 + td_agent_prompt::QUESTION], words);
                assert!(record[33 + td_agent_prompt::QUESTION..].starts_with(b"yes "));
                true
            },
        );
        assert_eq!(card.session, Some(id));
        assert!(card.shown_question().is_empty());
    }
    let mut replay = [[0; td_agent_prompt::TURN]; 3];
    for n in 2..=4 {
        remember(&mut replay, &vec![b'a' + n as u8; n * 100], b"yes ");
    }
    assert_eq!(card.history, replay);
    assert!(card.history[2].starts_with(&[b'e'; 400]));
}

fn view() -> View<'static> {
    View {
        task: None,
        viewer: Ok(false),
        recording: None,
        local_mic: true,
        hands_free: false,
        speech_failed: false,
        page: false,
        changed: None,
        target: None,
        opening: false,
        choices: false,
        approval: None,
    }
}

#[test]
fn card_centers_the_title_and_keeps_paused_content_out_of_draws() {
    let mut card = Card::<()>::default();
    card.edit(Key::Type(b'x'));
    card.end_turn(b"private", true, false, None, |_| false);
    let labels = |card: &Card<()>, view| {
        let mut lines = Vec::new();
        card.paint((1024, 768), view, |op| {
            if let Draw::Text((x, _), label, _, _) = op {
                lines.push((x, label.to_string()));
            }
        });
        lines
    };
    let lines = labels(&card, view());
    assert_eq!(lines[0].0 * 2 + lines[0].1.len() * CELL_WIDTH, 1024);
    assert!(lines.iter().any(|(_, line)| line == "private"));
    card.pause();
    let badge = labels(&card, view());
    assert_eq!(badge.len(), 1);
    assert!(badge[0].1.contains("Answer ready"));
    card.resume();
    let progress = labels(
        &card,
        View {
            task: Some(Progress {
                steps: 7,
                limit: 48,
                waiting: true,
                ..Progress::default()
            }),
            ..view()
        },
    );
    assert!(progress[0]
        .1
        .contains("Step 8 of 48   Waiting for the desktop"));
}

#[test]
fn viewer_recording_draws_levels_and_captions_without_access_to_audio() {
    let card = Card::<()>::default();
    let mut words = [0; td_agent_prompt::QUESTION];
    display(&mut words, b"hello");
    let recording = Microphone {
        words: &words,
        wave: &[32000; WAVE_LENGTH],
        received: true,
        failed: false,
        submitting: false,
        held: false,
        as_text: true,
        remote: true,
        transcribing: false,
    };
    let mut bars = 0;
    let mut lines = Vec::new();
    card.paint(
        (800, 600),
        View {
            recording: Some(recording),
            ..view()
        },
        |op| match op {
            Draw::Fill(_, [100, 140, 255, 0]) => bars += 1,
            Draw::Text(_, text, _, _) => lines.push(text.to_owned()),
            _ => {}
        },
    );
    assert_eq!(bars, WAVE_LENGTH);
    assert!(lines[0].contains("Remote desktop"));
    assert!(lines[1].contains("Clipping"));
    assert!(lines.iter().any(|s| s == "hello"));
}

#[test]
fn a_long_question_leaves_room_for_the_answer() {
    let mut card = Card::<()>::default();
    card.question.fill(b'x');
    card.end_turn(b"last line", true, false, None, |_| false);
    let mut visible = false;
    card.paint((640, 480), view(), |op| {
        if let Draw::Text((_, y), "last line", _, _) = op {
            visible = y + 16 <= 480;
        }
    });
    assert!(visible);
}

#[test]
fn a_live_caption_leaves_room_for_the_last_hands_free_answer() {
    let mut card = Card::<()>::default();
    card.end_turn(&[b'a'; 512], true, false, None, |_| false);
    let mut visible = 0;
    card.paint(
        (640, 480),
        View {
            hands_free: true,
            recording: Some(Microphone {
                words: &[b'x'; td_agent_prompt::QUESTION],
                wave: &[100; WAVE_LENGTH],
                received: true,
                failed: false,
                submitting: false,
                held: false,
                as_text: false,
                remote: false,
                transcribing: false,
            }),
            ..view()
        },
        |op| {
            if let Draw::Text((_, y), text, _, (_, top, _, height)) = op {
                if text.starts_with('a') && y + 16 <= top + height {
                    visible += text.len();
                }
            }
        },
    );
    assert_eq!(visible, 512);
}

/// The rows of the open page as they read, once each lies inside the card
/// and the display.
fn card_rows(approval: &Approval, size: (usize, usize)) -> Vec<String> {
    let mut rows = Vec::<(usize, String)>::new();
    let mut card = (0, 0, 0, 0);
    Card::<()>::default().paint(
        size,
        View {
            approval: Some(approval),
            ..view()
        },
        |op| match op {
            Draw::Fill(rect, _) => card = rect,
            Draw::Text((x, y), text, _, (left, top, width, height)) => {
                assert_eq!((left, top, width, height), card);
                assert!(x >= left && x + text.len() * CELL_WIDTH <= left + width);
                assert!(y >= top && y + 16 <= top + height, "{size:?} {text}");
                assert!(left + width <= size.0 && top + height <= size.1);
                match rows.last_mut().filter(|(row, _)| *row == y) {
                    Some((_, row)) => row.push_str(text),
                    None => {
                        assert!(rows.last().is_none_or(|(row, _)| *row + 19 <= y));
                        rows.push((y, text.to_string()));
                    }
                }
            }
            Draw::Border(..) => {}
        },
    );
    rows.into_iter().map(|(_, row)| row).collect()
}

/// The command on the open page: what is between why and the keys.
fn command_rows(approval: &Approval, size: (usize, usize)) -> Vec<String> {
    let rows = card_rows(approval, size);
    let why = rows.iter().rposition(|row| row.contains("wwww")).unwrap();
    rows[why + 1..rows.len() - 1].to_vec()
}

fn turned(approval: &mut Approval, key: Key) {
    assert_eq!(approval.answer(key, Pressed::After), Some(Answer::Turned));
}

#[test]
fn a_command_is_shown_whole_on_as_many_pages_as_it_needs() {
    let mut field = [0; td_agent_prompt::QUESTION];
    let command = format!("printf '%s' '{}' |\nssh host issue-new", "word ".repeat(60));
    field[..command.len()].copy_from_slice(command.as_bytes());
    let why = [b'w'; td_agent_prompt::WHY];
    let mut approval = Approval::new(&field, &why).unwrap();
    for size in [(1024, 768), (800, 600)] {
        assert_eq!(approval.count(size.0, size.1), Some(1));
        assert_eq!(approval.lay_out(size.0, size.1), Some(true));
        assert_eq!(approval.lay_out(size.0, size.1), Some(false));
        let rows = card_rows(&approval, size);
        assert_eq!(rows[0], "TD-AGENT   Run this command as you?");
        assert!(rows.last().unwrap().starts_with("Y run   N refuse"));
        let shown = command_rows(&approval, size);
        assert_eq!(shown.iter().filter(|row| row.starts_with('>')).count(), 2);
        assert_eq!(shown.concat().replace('>', ""), command.replace('\n', ""));
    }
    // Too small for a card, which then draws nothing.
    for (width, height) in [(200, 4000), (800, 160), (0, 0)] {
        assert_eq!(approval.lay_out(width, height), None);
        assert_eq!(card_rows(&approval, (width, height)), [""; 0]);
    }

    // The longest issue the forge takes, in lines of 72 columns.
    let lines: Vec<String> = (0..56)
        .map(|n| format!("{n:02} {}", "x".repeat(69)))
        .collect();
    let issue = format!("issue-new <<'EOF'\n{}\nEOF", lines.join("\n"));
    let mut approval = Approval::new(issue.as_bytes(), &why).unwrap();
    // Each page's rows, and the rows of the last one.
    for (size, rooms) in [
        ((1920, 1080), [45, 13].as_slice()),
        ((1920, 1200), &[51, 7]),
        ((640, 480), &[11, 11, 11, 11, 11, 3]),
    ] {
        let pages = rooms.len();
        assert_eq!(approval.lay_out(size.0, size.1), Some(true));
        assert_eq!(approval.count(size.0, size.1), Some(pages));
        let mut shown = Vec::new();
        let mut top = Vec::new();
        for (page, room) in rooms.iter().enumerate() {
            let rows = card_rows(&approval, size);
            let heading = format!("   Page {} of {pages}", page + 1);
            assert!(rows[0].ends_with(&heading), "{}", rows[0]);
            assert!(rows.iter().any(|row| row.contains("your files")));
            let last = page + 1 == pages;
            let keys = rows.last().unwrap();
            assert_eq!(keys.contains("Y run"), last, "{keys}");
            assert_eq!(keys.contains("Space more"), !last, "{keys}");
            assert_eq!(keys.contains("Left back"), page > 0, "{keys}");
            assert!(keys.contains("N refuse") && keys.contains("Esc end"));
            let command = command_rows(&approval, size);
            assert_eq!(command.len(), *room, "{size:?} {page}");
            shown.extend(command);
            top.push(rows[0].clone());
            if !last {
                turned(&mut approval, Key::Type(b' '));
            }
        }
        // Each row once and in order.
        let whole: Vec<String> = issue.split('\n').map(|line| format!(">{line}")).collect();
        assert_eq!(shown, whole);
        for page in (0..pages - 1).rev() {
            turned(&mut approval, Key::Left);
            assert_eq!(card_rows(&approval, size)[0], top[page]);
        }
    }

    // A wide display has rows of 120 characters and no longer ones.
    let mut wide = Approval::new(&[b'x'; 1200], b"wwww").unwrap();
    for width in [1920, 3840] {
        wide.lay_out(width, 1080).unwrap();
        let rows = command_rows(&wide, (width, 1080));
        assert_eq!(rows.len(), 10);
        assert!(rows
            .iter()
            .all(|row| row.trim_start_matches('>').len() == 120));
    }

    // The most a command can be, on the smallest display with a card.
    let most = [b'\n', b'x'].repeat(td_agent_prompt::COMMAND / 2);
    let mut approval = Approval::new(&most, b"wwww").unwrap();
    assert_eq!(approval.lay_out(520, 161), Some(true));
    assert_eq!(approval.count(520, 161), Some(most.len() / 2 + 1));
    turned(&mut approval, Key::Right);
    assert!(card_rows(&approval, (520, 161))[0].ends_with("Page 2 of 10241"));
    for bad in [
        b"".as_slice(),
        b" \n ",
        b"echo \x1b[2K",
        b"echo\rrm",
        b"a\0b",
        b"a\tb",
        "caf\u{e9}".as_bytes(),
        "ls \u{202e}".as_bytes(),
        &[b'x'; td_agent_prompt::COMMAND + 1],
    ] {
        assert!(Approval::new(bad, b"").is_none(), "{bad:?}");
    }
}

#[test]
fn only_y_runs_a_command_and_only_once_every_page_appeared() {
    use Pressed::{After, Before, Settled};
    const RUN: Option<Answer> = Some(Answer::Verdict(Verdict::Run));
    const REFUSED: Option<Answer> = Some(Answer::Verdict(Verdict::Refused));
    const NOTHING: Option<Answer> = Some(Answer::Nothing);
    let mut approval = Approval::new(b"ls", b"").unwrap();
    approval.lay_out(800, 600).unwrap();
    for byte in 0..=255 {
        let expected = match byte {
            b'y' | b'Y' => RUN,
            b'n' | b'N' => REFUSED,
            _ => NOTHING,
        };
        assert_eq!(approval.answer(Key::Type(byte), Settled), expected);
    }
    for key in [Key::Submit, Key::Left, Key::Right] {
        assert_eq!(approval.answer(key, Settled), NOTHING);
    }
    for key in [Key::Pause, Key::Tab, Key::Backspace, Key::PointerPress] {
        assert_eq!(approval.answer(key, Settled), None);
    }
    for pressed in [Before, After] {
        assert_eq!(approval.answer(Key::Type(b'y'), pressed), NOTHING);
        assert_eq!(approval.answer(Key::Type(b'n'), pressed), REFUSED);
    }

    let size = (800, 600);
    let mut approval = Approval::new(&b"echo\n".repeat(50), b"wwww").unwrap();
    approval.lay_out(size.0, size.1).unwrap();
    assert_eq!(approval.count(size.0, size.1), Some(3));
    let keys = |approval: &Approval| card_rows(approval, size).pop().unwrap();
    let page = |approval: &Approval| card_rows(approval, size)[0].clone();
    let (y, n, space) = (Key::Type(b'y'), Key::Type(b'n'), Key::Type(b' '));
    for (key, number) in [(space, "Page 2 of 3"), (Key::Right, "Page 3 of 3")] {
        // Early, it says that there is more, whenever it was pressed.
        for pressed in [Before, After, Settled] {
            assert_eq!(approval.answer(y, pressed), NOTHING);
            assert!(keys(&approval).starts_with("There is more. Space shows it."));
        }
        assert_eq!(approval.answer(n, Before), REFUSED);
        // A page that did not appear yet is not left.
        assert_eq!(approval.answer(key, Before), NOTHING);
        assert_eq!(approval.answer(Key::Left, Before), NOTHING);
        turned(&mut approval, key);
        assert!(page(&approval).ends_with(number));
        assert!(!keys(&approval).starts_with("There is more"));
    }
    // The last page alone is not enough: the key has to answer it.
    assert_eq!(approval.answer(y, Before), NOTHING);
    assert_eq!(approval.answer(y, After), NOTHING);
    assert_eq!(approval.answer(space, After), NOTHING);
    assert_eq!(approval.answer(n, After), REFUSED);
    assert_eq!(approval.answer(y, Settled), RUN);
    // Leaving it before it appeared would not have shown it.
    assert_eq!(approval.answer(Key::Left, Before), NOTHING);
    // All read, any page takes the answer once it appeared.
    turned(&mut approval, Key::Left);
    assert!(keys(&approval).starts_with("Y run   Space more   Left back"));
    turned(&mut approval, Key::Left);
    assert!(keys(&approval).starts_with("Y run   Space more   N refuse"));
    assert_eq!(approval.answer(y, Before), NOTHING);
    assert_eq!(approval.answer(y, Settled), RUN);
    // Another size starts over, and the same one does not.
    assert_eq!(approval.lay_out(size.0, size.1), Some(false));
    assert_eq!(approval.answer(y, Settled), RUN);
    assert_eq!(approval.lay_out(800, 620), Some(true));
    assert_eq!(approval.answer(y, Settled), NOTHING);
    assert_eq!(approval.lay_out(size.0, size.1), Some(true));
    assert!(page(&approval).ends_with("Page 1 of 3"));
    assert_eq!(approval.answer(y, Settled), NOTHING);

    for byte in 0..=255 {
        assert!(Verdict::parse(byte).is_none_or(|v| v.byte() == byte));
    }
    assert_eq!(Verdict::parse(1), Some(Verdict::Run));
    assert_eq!(Verdict::parse(4), None);
}
