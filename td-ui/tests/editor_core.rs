use td_ui::editor_error::Error;
use td_ui::editor_keys::{Action, Keymap, Profile};
use td_ui::editor_model::{Command, Editor, Limits, Motion, Selection};
use td_ui::{editor_fill as fill, editor_text as text};

#[allow(
    clippy::unwrap_used,
    reason = "test helper: valid fixture commands must succeed"
)]
fn apply(editor: &mut Editor, id: u64, command: Command) {
    let revision = editor.document(id).unwrap().revision();
    editor.dispatch(id, revision, command).unwrap();
}
fn select(editor: &mut Editor, id: u64, anchor: usize, caret: usize) {
    apply(editor, id, Command::Select(Selection { anchor, caret }));
}

#[test]
fn codec_roundtrips_bom_line_endings_and_missing_final_newline() {
    for original in [
        b"".as_slice(),
        b"a\n",
        b"a\r\nb",
        b"\xef\xbb\xbf",
        "\u{feff}naïve\r\nλ".as_bytes(),
        "a\u{feff}b".as_bytes(),
    ] {
        let decoded = text::decode(original).unwrap();
        assert_eq!(
            text::encode(&decoded.text, decoded.format).unwrap(),
            original
        );
    }
    for bad in [
        b"\xff".as_slice(),
        b"a\r",
        b"a\r\nb\nc",
        b"\x1b",
        b"\0",
        b"\x7f",
        "\u{feff}\u{feff}a".as_bytes(),
    ] {
        assert_eq!(text::decode(bad), Err(Error::InvalidText));
    }
}

#[test]
fn scalar_deletion_and_selection_undo_preserve_utf8() {
    let mut e = Editor::default();
    let id = e.load_bytes("aéλ\nz".as_bytes()).unwrap();
    select(&mut e, id, 5, 1);
    apply(&mut e, id, Command::Insert("猫".into()));
    assert_eq!(e.document(id).unwrap().text(), "a猫\nz");
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: 4,
            caret: 4
        }
    );
    apply(&mut e, id, Command::Undo);
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: 5,
            caret: 1
        }
    );
    assert!(!e.document(id).unwrap().dirty());
    select(&mut e, id, 5, 5);
    apply(&mut e, id, Command::Backspace);
    assert_eq!(e.document(id).unwrap().text(), "aé\nz");
    apply(&mut e, id, Command::Delete);
    assert_eq!(e.document(id).unwrap().text(), "aéz");
}

#[test]
fn bad_commands_leave_selection_revision_history_and_text_unchanged() {
    let mut e = Editor::default();
    let id = e.load_bytes("éhello".as_bytes()).unwrap();
    for command in [
        Command::Select(Selection {
            anchor: 1,
            caret: 0,
        }),
        Command::Insert("a\0b".into()),
        Command::FillColumn(0),
    ] {
        assert!(e.dispatch(id, 0, command).is_err());
        let d = e.document(id).unwrap();
        assert_eq!(d.text(), "éhello");
        assert_eq!(d.selection(), Selection::default());
        assert_eq!(d.revision(), 0);
        assert_eq!(d.history_depth(), (0, 0));
    }
    assert_eq!(
        e.dispatch(id, 1, Command::Delete),
        Err(Error::StaleRevision)
    );
    assert_eq!(e.dispatch(100, 0, Command::Delete), Err(Error::MissingTab));
}

#[test]
fn a_deletion_cannot_expose_an_interior_bom_as_file_metadata() {
    let mut e = Editor::default();
    let id = e.load_bytes("a\u{feff}b".as_bytes()).unwrap();
    assert_eq!(e.dispatch(id, 0, Command::Delete), Err(Error::InvalidText));
    assert_eq!(e.document(id).unwrap().text(), "a\u{feff}b");
    assert_eq!(e.document(id).unwrap().revision(), 0);
}

#[test]
fn snapshots_acknowledge_the_written_state_and_undo_restores_it() {
    let mut e = Editor::default();
    let id = e.new_tab().unwrap();
    apply(&mut e, id, Command::Insert("first".into()));
    let (point, bytes) = e.save_snapshot(id).unwrap();
    apply(&mut e, id, Command::Insert(" second".into()));
    e.acknowledge_saved(point).unwrap();
    assert_eq!(bytes, b"first");
    assert!(e.document(id).unwrap().dirty());
    assert_eq!(e.close_tab(id, 2), Err(Error::Dirty));
    apply(&mut e, id, Command::Undo);
    assert!(!e.document(id).unwrap().dirty());
    assert_eq!(e.document(id).unwrap().revision(), 3);
    apply(&mut e, id, Command::Redo);
    assert!(e.document(id).unwrap().dirty());
    apply(&mut e, id, Command::Undo);
    apply(&mut e, id, Command::Insert("!".into()));
    assert_eq!(e.document(id).unwrap().history_depth(), (2, 0));
    apply(&mut e, id, Command::Redo);
    assert_eq!(e.document(id).unwrap().text(), "first!");
}

#[test]
fn save_acknowledgements_belong_to_the_editor_that_captured_them() {
    let mut a = Editor::default();
    let mut b = Editor::default();
    let a_id = a.new_tab().unwrap();
    let b_id = b.new_tab().unwrap();
    apply(&mut a, a_id, Command::Insert("saved elsewhere".into()));
    apply(&mut b, b_id, Command::Insert("not saved".into()));
    let (point, _) = a.save_snapshot(a_id).unwrap();
    assert_eq!(b.acknowledge_saved(point), Err(Error::InvalidArgument));
    assert!(b.document(b_id).unwrap().dirty());
}

#[test]
fn wrapped_find_searches_from_the_selection_before_crossing_the_end() {
    let mut e = Editor::default();
    let id = e.load_bytes("é x é x é".as_bytes()).unwrap();
    for (backward, expected) in [
        (false, 0),
        (false, 5),
        (false, 10),
        (false, 0),
        (true, 10),
        (true, 5),
        (true, 0),
        (true, 10),
    ] {
        apply(
            &mut e,
            id,
            Command::Find {
                needle: "é".into(),
                backward,
                wrap: true,
            },
        );
        assert_eq!(
            e.document(id).unwrap().selection(),
            Selection {
                anchor: expected,
                caret: expected + 2
            }
        );
    }
    assert_eq!(e.document(id).unwrap().revision(), 0);
}

#[test]
fn replacing_a_small_span_does_not_charge_unchanged_text_to_history() {
    let mut e = Editor::with_limits(Limits {
        history_bytes: 4,
        ..Limits::default()
    })
    .unwrap();
    let original = format!("{}é{}", "p".repeat(100), "s".repeat(100));
    let id = e.load_bytes(original.as_bytes()).unwrap();
    apply(
        &mut e,
        id,
        Command::ReplaceAll {
            needle: "é".into(),
            replacement: "λ".into(),
        },
    );
    assert_eq!(e.history_usage(), (4, 1));
    apply(&mut e, id, Command::Undo);
    assert_eq!(e.document(id).unwrap().text(), original);
    apply(&mut e, id, Command::Redo);
    assert!(e.document(id).unwrap().text().contains('λ'));
}

#[test]
fn auto_fill_replaces_multiline_selection_and_undo_restores_all_removed_bytes() {
    let original = format!(
        "one two three four five {}six seven eight",
        "deleted\n".repeat(100)
    );
    let start = "one two three four five ".len();
    let end = original.len() - "six seven eight".len();
    let mut e = Editor::default();
    let id = e.load_bytes(original.as_bytes()).unwrap();
    apply(&mut e, id, Command::AutoFill(true));
    apply(&mut e, id, Command::FillColumn(20));
    select(&mut e, id, start, end);
    apply(&mut e, id, Command::Type(' '));
    assert_eq!(
        e.document(id).unwrap().text(),
        "one two three four\nfive  six seven eight"
    );
    apply(&mut e, id, Command::Undo);
    assert_eq!(e.document(id).unwrap().text(), original);
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: start,
            caret: end
        }
    );
}

#[test]
fn evicting_an_old_undo_does_not_discard_independent_redo() {
    let mut e = Editor::with_limits(Limits {
        transactions: 3,
        ..Limits::default()
    })
    .unwrap();
    let a = e.new_tab().unwrap();
    let b = e.new_tab().unwrap();
    apply(&mut e, a, Command::Type('a'));
    apply(&mut e, a, Command::Type('b'));
    apply(&mut e, a, Command::Undo);
    apply(&mut e, b, Command::Type('c'));
    apply(&mut e, b, Command::Type('d'));
    assert_eq!(e.document(a).unwrap().history_depth(), (0, 1));
    apply(&mut e, a, Command::Redo);
    assert_eq!(e.document(a).unwrap().text(), "ab");
}

#[test]
fn auto_fill_preserves_interior_separators_and_maps_every_caret() {
    for original in [
        "aaaaa bbbb cccc dddd",
        "  alpha  beta gamma delta epsilon",
        "\talpha\tbeta gamma delta",
        "é 猫  alpha beta gamma delta",
    ] {
        for at in original
            .char_indices()
            .map(|(i, _)| i)
            .chain([original.len()])
        {
            for separator in [' ', '\t'] {
                let mut e = Editor::default();
                let id = e.load_bytes(original.as_bytes()).unwrap();
                apply(&mut e, id, Command::AutoFill(true));
                apply(&mut e, id, Command::FillColumn(20));
                select(&mut e, id, at, at);
                apply(&mut e, id, Command::Type(separator));
                let d = e.document(id).unwrap();
                assert!(d.text().len() > original.len());
                assert_eq!(d.revision(), 1);
                assert!(d.text().is_char_boundary(d.selection().caret));
                apply(&mut e, id, Command::Undo);
                assert_eq!(e.document(id).unwrap().text(), original);
                assert_eq!(
                    e.document(id).unwrap().selection(),
                    Selection {
                        anchor: at,
                        caret: at
                    }
                );
            }
        }
    }
    let edit = fill::auto_fill("aaaaa bbbb cccc dddd", 5..5, ' ', 20).unwrap();
    assert_eq!(edit.insert, " ");
    let source = "alpha  beta gamma delta epsilon";
    let edit = fill::auto_fill(source, source.len()..source.len(), ' ', 20).unwrap();
    assert_eq!(edit.insert, "alpha  beta gamma\ndelta epsilon ");
}

#[test]
fn tab_ids_are_not_reused_and_tab_state_is_independent() {
    let mut e = Editor::default();
    let a = e.load_bytes(b"one").unwrap();
    let b = e.load_bytes(b"two").unwrap();
    apply(&mut e, a, Command::FillColumn(20));
    apply(&mut e, a, Command::AutoFill(true));
    select(&mut e, a, 1, 2);
    e.next_tab(false).unwrap();
    assert_eq!(e.active(), Some(a));
    e.close_tab(b, 0).unwrap();
    let c = e.load_bytes(b"three").unwrap();
    assert!(c > b);
    assert_eq!(
        e.document(a).unwrap().selection(),
        Selection {
            anchor: 1,
            caret: 2
        }
    );
    assert_eq!(e.document(c).unwrap().fill_column(), 72);
    assert!(!e.document(c).unwrap().auto_fill());
    assert_eq!(e.document(a).unwrap().text(), "one");
}

#[test]
fn encoded_and_global_limits_admit_transactions_atomically() {
    let mut e = Editor::with_limits(Limits {
        file_bytes: 8,
        text_bytes: 10,
        tabs: 2,
        ..Limits::default()
    })
    .unwrap();
    let a = e.load_bytes(b"a\r\nb").unwrap();
    select(&mut e, a, 3, 3);
    apply(&mut e, a, Command::Insert("\r\nx".into()));
    assert_eq!(e.save_snapshot(a).unwrap().1, b"a\r\nb\r\nx");
    assert_eq!(
        e.dispatch(a, 1, Command::Insert("\n".into())),
        Err(Error::Limit)
    );
    let b = e.load_bytes(b"12345").unwrap();
    assert_eq!(e.new_tab(), Err(Error::Limit));
    assert_eq!(
        e.dispatch(b, 0, Command::Insert("x".into())),
        Err(Error::Limit)
    );
    assert_eq!(e.document(b).unwrap().revision(), 0);
    assert_eq!(e.total_text_bytes(), 10);
}

#[test]
fn undo_that_would_exceed_global_budget_is_not_consumed() {
    let mut e = Editor::with_limits(Limits {
        text_bytes: 6,
        ..Limits::default()
    })
    .unwrap();
    let a = e.load_bytes(b"abcdef").unwrap();
    select(&mut e, a, 0, 6);
    apply(&mut e, a, Command::Delete);
    let b = e.load_bytes(b"123456").unwrap();
    assert_eq!(e.dispatch(a, 1, Command::Undo), Err(Error::Limit));
    assert_eq!(e.document(a).unwrap().history_depth(), (1, 0));
    e.close_tab(b, 0).unwrap();
    apply(&mut e, a, Command::Undo);
    assert_eq!(e.document(a).unwrap().text(), "abcdef");
}

#[test]
fn refused_redo_keeps_the_utf8_replacement_for_retry() {
    let mut e = Editor::with_limits(Limits {
        text_bytes: 6,
        ..Limits::default()
    })
    .unwrap();
    let a = e.load_bytes("aλb".as_bytes()).unwrap();
    select(&mut e, a, 3, 1);
    apply(&mut e, a, Command::Insert("中\n".into()));
    apply(&mut e, a, Command::Undo);
    let b = e.load_bytes(b"x").unwrap();
    assert_eq!(e.dispatch(a, 2, Command::Redo), Err(Error::Limit));
    let doc = e.document(a).unwrap();
    assert_eq!(doc.text(), "aλb");
    assert_eq!(
        doc.selection(),
        Selection {
            anchor: 3,
            caret: 1
        }
    );
    assert_eq!(doc.revision(), 2);
    assert_eq!(doc.history_depth(), (0, 1));
    e.close_tab(b, 0).unwrap();
    apply(&mut e, a, Command::Redo);
    let doc = e.document(a).unwrap();
    assert_eq!(doc.text(), "a中\nb");
    assert_eq!(
        doc.selection(),
        Selection {
            anchor: 5,
            caret: 5
        }
    );
    assert_eq!(doc.history_depth(), (1, 0));
}

#[test]
fn global_history_eviction_keeps_live_state_and_removes_oldest_whole_edits() {
    let mut e = Editor::with_limits(Limits {
        transactions: 2,
        history_bytes: 4,
        ..Limits::default()
    })
    .unwrap();
    let a = e.load_bytes(b"").unwrap();
    let b = e.load_bytes(b"").unwrap();
    apply(&mut e, a, Command::Insert("a".into()));
    apply(&mut e, b, Command::Insert("bb".into()));
    apply(&mut e, a, Command::Insert("c".into()));
    assert_eq!(e.history_usage(), (3, 2));
    apply(&mut e, a, Command::Undo);
    apply(&mut e, a, Command::Undo);
    assert_eq!(e.document(a).unwrap().text(), "a");
    assert!(e.document(a).unwrap().dirty());
    apply(&mut e, b, Command::Insert("dd".into()));
    assert!(e.history_usage().0 <= 4);
    assert!(e.history_usage().1 <= 2);
}

#[test]
fn fill_preserves_boundaries_indentation_and_word_relative_selection() {
    let original = "outside\n\n  alpha beta gamma delta epsilon\n  zeta eta theta\n\nend";
    let mut e = Editor::default();
    let id = e.load_bytes(original.as_bytes()).unwrap();
    let anchor = original.find("epsilon").unwrap() + 2;
    let caret = original.find("beta").unwrap() + 1;
    select(&mut e, id, anchor, caret);
    apply(&mut e, id, Command::FillColumn(20));
    apply(&mut e, id, Command::FillParagraph);
    let expected = "outside\n\n  alpha beta gamma\n  delta epsilon zeta\n  eta theta\n\nend";
    assert_eq!(e.document(id).unwrap().text(), expected);
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: expected.find("epsilon").unwrap() + 2,
            caret: expected.find("beta").unwrap() + 1,
        }
    );
    apply(&mut e, id, Command::FillParagraph);
    assert_eq!(e.document(id).unwrap().revision(), 1);
    assert_eq!(e.document(id).unwrap().history_depth(), (1, 0));
    apply(&mut e, id, Command::Undo);
    assert_eq!(e.document(id).unwrap().text(), original);
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection { anchor, caret }
    );
}

#[test]
fn fill_handles_blank_lines_tabs_and_overlong_words() {
    let blank = fill::paragraph(" \t\n", 0, 1, 20).unwrap();
    assert!(blank.insert.is_empty());
    let result = fill::paragraph("\tlonglonglonglongword foo bar", 1, 1, 20).unwrap();
    assert_eq!(result.insert, "\tlonglonglonglongword\n\tfoo bar");
    assert_eq!(text::column("\tλ\t"), 16);
    let result = fill::paragraph("a b\n  different indent\nc d", 0, 0, 20).unwrap();
    assert_eq!(result.range, 0..3);
}

#[test]
fn fill_keeps_a_caret_at_the_first_word_of_a_continuation_line() {
    let source = "  alpha beta gamma\n  delta epsilon zeta";
    let caret = source.find("delta").unwrap();
    let edit = fill::paragraph(source, caret, caret, 24).unwrap();
    assert_eq!(edit.caret, edit.insert.find("delta").unwrap());
}

#[allow(
    clippy::unwrap_used,
    reason = "test helper: the fixture holds `at` and fills at a valid column"
)]
fn filled(source: &str, at: &str, column: usize) -> String {
    let caret = source.find(at).unwrap();
    let edit = fill::paragraph(source, caret, caret, column).unwrap();
    let mut out = source.to_string();
    out.replace_range(edit.range, &edit.insert);
    out
}

#[test]
fn fill_keeps_a_reply_apart_from_the_quote_above_it() {
    let draft = "On Monday, A wrote:\n> alpha bravo\n> charlie delta echo foxtrot golf\nmy reply runs on\nand on here\n";
    assert_eq!(
        filled(draft, "my reply", 20),
        "On Monday, A wrote:\n> alpha bravo\n> charlie delta echo foxtrot golf\nmy reply runs on and\non here\n"
    );
    assert_eq!(
        filled(draft, "charlie", 20),
        "On Monday, A wrote:\n> alpha bravo\n> charlie delta echo\n> foxtrot golf\nmy reply runs on\nand on here\n"
    );
    assert_eq!(
        filled(draft, "On Monday", 40),
        draft,
        "the attribution is its own paragraph"
    );
}

#[test]
fn fill_separates_quote_depths_and_stops_at_an_empty_quoted_line() {
    let draft = "> > deep one\n> > deep two\n> shallow one\n> shallow two\n> \n> after the gap\n";
    assert_eq!(
        filled(draft, "deep two", 40),
        "> > deep one deep two\n> shallow one\n> shallow two\n> \n> after the gap\n"
    );
    assert_eq!(
        filled(draft, "shallow two", 40),
        "> > deep one\n> > deep two\n> shallow one shallow two\n> \n> after the gap\n"
    );
    let gap = draft.find("> \n").unwrap();
    let blank = fill::paragraph(draft, gap + 1, gap + 1, 40).unwrap();
    assert!(blank.insert.is_empty());
    let bare = "> alpha\n>\n> bravo\n";
    assert_eq!(filled(bare, "alpha", 40), bare);
    let indented = "  > alpha bravo charlie\n  > delta\n";
    assert_eq!(
        filled(indented, "delta", 20),
        "  > alpha bravo\n  > charlie delta\n"
    );
}

#[test]
fn fill_paragraph_in_a_quote_is_idempotent_and_one_undo() {
    let original = "> alpha bravo charlie delta echo foxtrot\n> golf\nreply\n";
    let mut e = Editor::default();
    let id = e.load_bytes(original.as_bytes()).unwrap();
    let caret = original.find("golf").unwrap() + 2;
    select(&mut e, id, caret, caret);
    apply(&mut e, id, Command::FillColumn(20));
    apply(&mut e, id, Command::FillParagraph);
    let expected = "> alpha bravo\n> charlie delta echo\n> foxtrot golf\nreply\n";
    assert_eq!(e.document(id).unwrap().text(), expected);
    let caret = expected.find("golf").unwrap() + 2;
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: caret,
            caret
        }
    );
    apply(&mut e, id, Command::FillParagraph);
    assert_eq!(e.document(id).unwrap().revision(), 1);
    apply(&mut e, id, Command::Undo);
    assert_eq!(e.document(id).unwrap().text(), original);
}

#[test]
fn fill_never_starts_a_wrapped_line_with_a_quote_marker_word() {
    let quoted = "> abcdefghijklmnopqr >>>abc >>>abc >>>abc\n";
    assert_eq!(filled(quoted, ">>>abc", 20), quoted);
    let reply = "alpha bravo charlie delta > echo\n";
    let once = filled(reply, "alpha", 25);
    assert_eq!(once, "alpha bravo charlie delta >\necho\n");
    assert_eq!(filled(&once, "echo", 25), once);
    assert_eq!(filled(&once, "alpha", 72), reply);
    let deeper = "> one two three four five six > seven\n";
    assert_eq!(
        filled(deeper, "one", 30),
        "> one two three four five six >\n> seven\n"
    );
}

#[test]
fn fill_clamps_endpoints_in_a_quote_prefix_to_the_first_line() {
    let source = "> alpha bravo\n> charlie\n";
    let second = source.find("> charlie").unwrap();
    for (point, expected) in [(1, 1), (second, 0), (second + 1, 1)] {
        let edit = fill::paragraph(source, point, point, 40).unwrap();
        assert_eq!(edit.insert, "> alpha bravo charlie");
        assert_eq!(edit.caret, expected, "from {point}");
    }
    let tabbed = "\t>\talpha bravo charlie\n\t>\tdelta\n";
    assert_eq!(
        filled(tabbed, "delta", 30),
        "\t>\talpha bravo\n\t>\tcharlie delta\n"
    );
}

#[test]
fn auto_fill_continues_a_quoted_line_with_its_marker() {
    let text = "> alpha bravo charlie";
    let edit = fill::auto_fill(text, text.len()..text.len(), ' ', 20).unwrap();
    let mut actual = text.to_string();
    actual.replace_range(edit.range, &edit.insert);
    assert_eq!(actual, "> alpha bravo\n> charlie ");
    assert_eq!(edit.caret, actual.len());
    let markers = "> ".repeat(12);
    let edit = fill::auto_fill(&markers, markers.len()..markers.len(), ' ', 20).unwrap();
    assert_eq!(edit.range, markers.len()..markers.len());
    assert_eq!(edit.insert, " ");
    let text = "if alpha bravo charlie >";
    let edit = fill::auto_fill(text, text.len()..text.len(), ' ', 22).unwrap();
    let mut actual = text.to_string();
    actual.replace_range(edit.range, &edit.insert);
    assert_eq!(actual, "if alpha bravo charlie > ");
}

#[test]
fn replacing_a_selection_with_identical_text_collapses_without_history() {
    let mut e = Editor::default();
    let id = e.load_bytes(b"abc").unwrap();
    select(&mut e, id, 0, 2);
    apply(&mut e, id, Command::Insert("ab".into()));
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: 2,
            caret: 2
        }
    );
    assert_eq!(e.document(id).unwrap().revision(), 0);
    select(&mut e, id, 0, 2);
    apply(
        &mut e,
        id,
        Command::Move {
            motion: Motion::Left,
            extend: false,
        },
    );
    assert_eq!(e.document(id).unwrap().selection(), Selection::default());
}

#[test]
fn auto_fill_is_one_undo_and_paste_does_not_trigger_it() {
    let mut e = Editor::default();
    let id = e.load_bytes(b"alpha beta gamma delta\nuntouched").unwrap();
    select(&mut e, id, 22, 22);
    apply(&mut e, id, Command::FillColumn(20));
    apply(&mut e, id, Command::AutoFill(true));
    apply(&mut e, id, Command::Type(' '));
    assert_eq!(
        e.document(id).unwrap().text(),
        "alpha beta gamma\ndelta \nuntouched"
    );
    assert_eq!(e.document(id).unwrap().selection().caret, 23);
    apply(&mut e, id, Command::Undo);
    assert_eq!(
        e.document(id).unwrap().text(),
        "alpha beta gamma delta\nuntouched"
    );
    apply(&mut e, id, Command::Insert(" more words ".into()));
    assert_eq!(
        e.document(id).unwrap().text(),
        "alpha beta gamma delta more words \nuntouched"
    );
}

#[test]
fn auto_fill_does_not_duplicate_an_indentation_only_line() {
    let text = "                        ";
    let result = fill::auto_fill(text, text.len()..text.len(), ' ', 20).unwrap();
    let mut output = text.to_string();
    output.replace_range(result.range, &result.insert);
    assert_eq!(output, format!("{text} "));
    assert_eq!(result.caret, output.len());
}

#[test]
fn auto_fill_wraps_at_caret_without_stranding_untouched_words() {
    let original = "alpha bravo charlie\nshort tail";
    let mut editor = Editor::default();
    let tab = editor.load_bytes(original.as_bytes()).unwrap();
    apply(&mut editor, tab, Command::FillColumn(20));
    apply(&mut editor, tab, Command::AutoFill(true));
    select(&mut editor, tab, 6, 6);
    apply(&mut editor, tab, Command::Insert("extra".into()));
    apply(&mut editor, tab, Command::Type(' '));
    assert_eq!(
        editor.document(tab).unwrap().text(),
        "alpha extra bravo charlie\nshort tail"
    );
    assert_eq!(editor.document(tab).unwrap().selection().caret, 12);
    apply(&mut editor, tab, Command::Insert("longerword".into()));
    apply(&mut editor, tab, Command::Type(' '));
    assert_eq!(
        editor.document(tab).unwrap().text(),
        "alpha extra\nlongerword bravo charlie\nshort tail"
    );
    apply(&mut editor, tab, Command::Undo);
    assert_eq!(
        editor.document(tab).unwrap().text(),
        "alpha extra longerwordbravo charlie\nshort tail"
    );

    let text = "alpha bravo charlies\nshort tail";
    let edit = fill::auto_fill(text, 5..5, ' ', 20).unwrap();
    assert_eq!(edit.range, 5..5);
    assert_eq!(edit.insert, " ");
    assert_eq!(edit.caret, 6);

    let edit = fill::auto_fill(text, 5..5, '\t', 20).unwrap();
    assert_eq!(edit.range, 5..5);
    assert_eq!(edit.insert, "\t");
    assert_eq!(edit.caret, 6);

    let text = "preface\nalpha extrabravo charlie\nshort tail\n";
    let at = "preface\nalpha extra".len();
    let edit = fill::auto_fill(text, at..at, ' ', 20).unwrap();
    let mut actual = text.to_string();
    actual.replace_range(edit.range, &edit.insert);
    assert_eq!(actual, "preface\nalpha extra bravo charlie\nshort tail\n");
    assert_eq!(edit.caret, at + 1);

    let header = "To: alicebob@example.com\nSubject: Re: lunch\n--text follows this line--";
    let at = "To: alicebob@example".len();
    let edit = fill::auto_fill(header, at..at, ' ', 20).unwrap();
    let mut actual = header.to_string();
    actual.replace_range(edit.range, &edit.insert);
    assert!(actual.ends_with("\nSubject: Re: lunch\n--text follows this line--"));
}

#[test]
fn fill_maps_every_unicode_endpoint_to_a_boundary_and_roundtrips() {
    let source = "\tαα    beta  猫dog\n\tmore words words  \n\n";
    for (point, _) in source
        .char_indices()
        .chain(std::iter::once((source.len(), '\0')))
    {
        let mut e = Editor::default();
        let id = e.load_bytes(source.as_bytes()).unwrap();
        select(&mut e, id, point, 3);
        apply(&mut e, id, Command::FillColumn(20));
        apply(&mut e, id, Command::FillParagraph);
        let doc = e.document(id).unwrap();
        assert!(doc.text().is_char_boundary(doc.selection().anchor));
        assert!(doc.text().is_char_boundary(doc.selection().caret));
        apply(&mut e, id, Command::Undo);
        assert_eq!(e.document(id).unwrap().text(), source);
    }
}

#[test]
fn search_failure_does_not_move_and_replace_all_is_nonoverlapping_and_undoable() {
    let mut e = Editor::default();
    let id = e.load_bytes(b"aaaa").unwrap();
    select(&mut e, id, 1, 3);
    assert_eq!(
        e.dispatch(
            id,
            0,
            Command::Find {
                needle: "x".into(),
                backward: false,
                wrap: false
            }
        ),
        Err(Error::Unavailable)
    );
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: 1,
            caret: 3
        }
    );
    apply(
        &mut e,
        id,
        Command::ReplaceAll {
            needle: "aa".into(),
            replacement: "b".into(),
        },
    );
    assert_eq!(e.document(id).unwrap().text(), "bb");
    apply(&mut e, id, Command::Undo);
    assert_eq!(e.document(id).unwrap().text(), "aaaa");
    assert_eq!(
        e.document(id).unwrap().selection(),
        Selection {
            anchor: 1,
            caret: 3
        }
    );
}

#[test]
fn logical_key_profiles_conflict_explicitly_and_cancel_prefixes() {
    let mut k = Keymap::default();
    for profile in [Profile::Windows, Profile::Emacs] {
        k.set_profile(profile);
        assert!(matches!(
            k.translate("M-q").unwrap(),
            Action::Edit(Command::FillParagraph)
        ));
        assert!(matches!(
            k.translate("C-l").unwrap(),
            Action::Request("center-caret")
        ));
    }
    k.set_profile(Profile::Windows);
    assert!(matches!(
        k.translate("C-x").unwrap(),
        Action::Request("cut")
    ));
    assert!(matches!(k.translate("C-a").unwrap(), Action::SelectAll));
    k.set_profile(Profile::Emacs);
    assert!(matches!(k.translate("C-x").unwrap(), Action::Prefix));
    assert!(matches!(
        k.translate("C-s").unwrap(),
        Action::Request("save")
    ));
    assert!(matches!(
        k.translate("C-a").unwrap(),
        Action::Edit(Command::Move {
            motion: Motion::Home,
            ..
        })
    ));
    k.translate("C-x").unwrap();
    assert!(k.translate("nonsense").is_err());
    assert!(!k.pending());
    k.translate("C-x").unwrap();
    assert!(matches!(k.translate("C-g").unwrap(), Action::Cancel));
    k.translate("C-x").unwrap();
    k.set_profile(Profile::Windows);
    assert!(!k.pending());
    assert!(matches!(
        k.translate("F7").unwrap(),
        Action::Request("check-spelling")
    ));
}

#[test]
fn deterministic_generated_edit_history_matches_a_scalar_vector() {
    let mut e = Editor::default();
    let id = e.load_bytes(b"").unwrap();
    let mut reference = Vec::<char>::new();
    let mut seed = 71u64;
    for _ in 0..1500 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let at = (seed as usize) % (reference.len() + 1);
        let offset = reference.iter().take(at).map(|c| c.len_utf8()).sum();
        select(&mut e, id, offset, offset);
        if seed & 4 == 0 && at < reference.len() {
            reference.remove(at);
            apply(&mut e, id, Command::Delete);
        } else {
            let c = ['a', 'é', '猫', '\n', '\t'][(seed as usize >> 16) % 5];
            reference.insert(at, c);
            apply(&mut e, id, Command::Type(c));
        }
        assert_eq!(
            e.document(id).unwrap().text(),
            reference.iter().collect::<String>()
        );
        let snapshot = e.document(id).unwrap().text().to_string();
        apply(&mut e, id, Command::Undo);
        apply(&mut e, id, Command::Redo);
        assert_eq!(e.document(id).unwrap().text(), snapshot);
    }
}

/// The consumer half of td-ui's modifier-snapshot case: the profiles
/// translate the chords the shared keymap spells, so a chord named by the
/// toolkit and a chord named in the profile table are one language.
#[test]
fn profiles_translate_the_chords_the_shared_keymap_spells() {
    let map = td_ui::keyboard::Keymap::parse(include_str!("fixtures/us.xkb")).unwrap();
    let chord = |code: u32, mask: u32| {
        let modifiers = td_ui::keyboard::Modifiers {
            depressed: mask,
            ..Default::default()
        };
        map.translate(code, modifiers)
            .unwrap()
            .map(|stroke| stroke.chord)
    };
    let mut profile = Keymap::default();
    assert!(matches!(
        profile.translate(&chord(31, 4).unwrap()).unwrap(),
        Action::Request("save")
    ));
    profile.set_profile(Profile::Emacs);
    assert!(matches!(
        profile.translate(&chord(45, 4).unwrap()).unwrap(),
        Action::Prefix
    ));
    assert!(matches!(
        profile.translate(&chord(31, 4).unwrap()).unwrap(),
        Action::Request("save")
    ));
}

#[test]
fn the_codec_admits_each_buffer_once_and_rejects_bad_input_first() {
    let none = td_alloc::Alloc::new(0);
    let original = "\u{feff}λ\r\n\r\nx".as_bytes();
    assert_eq!(text::decode_in(original, &none), Err(Error::Limit));
    assert_eq!(
        text::decode_in("\u{feff}\u{feff}".as_bytes(), &none),
        Err(Error::InvalidText)
    );
    assert_eq!(
        text::insertion_in("x\r\r\n", &none),
        Err(Error::InvalidText)
    );
    assert_eq!(text::decode_in(b"x\r\ny\n", &none), Err(Error::InvalidText));
    assert_eq!(
        text::insertion_in("a\r\nb\n", &td_alloc::Alloc::new(1)).unwrap(),
        "a\nb\n"
    );
    assert_eq!(text::decode_in(b"", &none).unwrap().text, "");
    assert!(text::encode_in("", text::Format::default(), &none)
        .unwrap()
        .is_empty());
    let admission = td_alloc::Alloc::new(1);
    let decoded = text::decode_in(original, &admission).unwrap();
    assert_eq!(decoded.text, "λ\n\nx");
    assert_eq!(
        text::encode_in(&decoded.text, decoded.format, &admission),
        Err(Error::Limit)
    );
    assert_eq!(
        text::encode_in(&decoded.text, decoded.format, &td_alloc::Alloc::new(1)).unwrap(),
        original
    );
}

#[test]
fn filling_admits_only_the_replacement_and_scratch_it_needs() {
    let none = td_alloc::Alloc::new(0);
    assert!(fill::paragraph_in("> \n", 0, 1, 20, &none)
        .unwrap()
        .insert
        .is_empty());
    let source = "> éléphant elephant elephant";
    let end = source.len();
    for auto in [false, true] {
        let plan = |admission: &dyn td_alloc::Reservations| {
            if auto {
                fill::auto_fill_in(source, end..end, ' ', 20, admission)
            } else {
                fill::paragraph_in(source, 0, end, 20, admission)
            }
        };
        let (attempts, edit) = (0..=32)
            .find_map(|attempts| match plan(&td_alloc::Alloc::new(attempts)) {
                Ok(edit) => Some((attempts, edit)),
                Err(error) => {
                    assert_eq!(error, Error::Limit);
                    None
                }
            })
            .unwrap();
        assert!(attempts > usize::from(auto));
        let expected = if auto {
            "> éléphant elephant\n> elephant "
        } else {
            "> éléphant elephant\n> elephant"
        };
        assert_eq!(edit.insert, expected);
        assert_eq!(edit.range, 0..end);
        assert_eq!(edit.caret, expected.len());
        assert_eq!(edit.anchor, if auto { edit.caret } else { 0 });
        let unrestricted = td_alloc::Alloc::UNLIMITED;
        assert_eq!(plan(&unrestricted).unwrap(), edit);
    }
    let joined = fill::auto_fill_in("hé\nλ", 1..4, '\t', 20, &td_alloc::Alloc::new(2)).unwrap();
    assert_eq!(joined.range, 1..4);
    assert_eq!(joined.insert, "\t");
    assert_eq!(joined.caret, 2);
}
