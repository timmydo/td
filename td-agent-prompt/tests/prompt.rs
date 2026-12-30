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

#[test]
fn a_command_is_shown_whole_or_not_offered() {
    let mut field = [0; td_agent_prompt::QUESTION];
    let command = format!("printf '%s' '{}' |\nssh host issue-new", "word ".repeat(60));
    field[..command.len()].copy_from_slice(command.as_bytes());
    let why = [b'w'; td_agent_prompt::WHY];
    let approval = Approval::new(&field, &why).unwrap();
    let card = Card::<()>::default();
    for (size, whole) in [((1024, 768), true), ((800, 600), true), ((800, 160), false)] {
        assert_eq!(approval.fits(size.0, size.1), whole, "{size:?}");
        let mut shown = String::new();
        let mut lines = 0;
        card.paint(
            size,
            View {
                approval: Some(&approval),
                ..view()
            },
            |op| {
                if let Draw::Text((x, y), text, _, (left, top, width, height)) = op {
                    if whole {
                        assert!(x + text.len() * CELL_WIDTH <= left + width, "{text}");
                        assert!(y + 16 <= top + height && y + 16 <= size.1, "{text}");
                    }
                    if text == ">" {
                        lines += 1;
                    } else {
                        shown.push_str(text);
                    }
                }
            },
        );
        assert!(shown.contains(&command.replace('\n', "")), "{shown}");
        assert!(shown.contains(std::str::from_utf8(&why).unwrap()));
        assert_eq!(lines, 2);
    }
    assert!(!approval.fits(200, 4000));
    // A text to file, longer than a question, shows whole where it fits.
    let long = format!("cat <<'EOF'\n{}\nEOF", "word ".repeat(700));
    let approval = Approval::new(long.as_bytes(), &why).unwrap();
    assert!(approval.fits(1920, 1080));
    assert!(!approval.fits(1024, 768));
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
fn only_y_runs_a_command() {
    let approval = Approval::new(b"ls", b"").unwrap();
    for byte in 0..=255 {
        assert_eq!(
            approval.answer(Key::Type(byte)),
            Some(match byte {
                b'y' | b'Y' => Some(Verdict::Run),
                b'n' | b'N' => Some(Verdict::Refused),
                _ => None,
            })
        );
    }
    assert_eq!(approval.answer(Key::Submit), Some(None));
    for key in [Key::Pause, Key::Tab, Key::Backspace, Key::PointerPress] {
        assert_eq!(approval.answer(key), None);
    }
    for byte in 0..=255 {
        assert!(Verdict::parse(byte).is_none_or(|v| v.byte() == byte));
    }
    assert_eq!(Verdict::parse(1), Some(Verdict::Run));
    assert_eq!(Verdict::parse(5), None);
}
