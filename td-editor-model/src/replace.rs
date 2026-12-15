//! Bounded literal replacement entry; edits use the ordinary controller.

use crate::Result;
use core::fmt;
use td_std::prelude::*;
use td_widgets::editor::{Controller, Event};
use td_widgets::editor_model::{Command, Editor, TabId};
use td_widgets::editor_search::{Found, History, QUERY_BYTES};

#[derive(Clone, Copy)]
enum Action {
    Find,
    One,
    All,
}

enum Status {
    Message(&'static str),
    Report(td_alloc::SmallText<64>),
}

impl From<&'static str> for Status {
    fn from(value: &'static str) -> Self {
        Self::Message(value)
    }
}

impl Status {
    fn report(args: fmt::Arguments<'_>) -> Self {
        // The edit has already completed. Formatting must never turn it into a refusal.
        let mut storage = [0; 64];
        td_alloc::format_into(&mut storage, args)
            .ok()
            .and_then(td_alloc::SmallText::copy)
            .map(Self::Report)
            .unwrap_or(Self::Message("Replacement result unavailable."))
    }

    fn text(&self) -> &str {
        match self {
            Self::Message(message) => message,
            Self::Report(report) => report.as_str(),
        }
    }
}

pub struct Prompt {
    target: crate::PromptTarget,
    query: String,
    replacement: String,
    with: bool,
    status: Status,
}

impl Prompt {
    pub fn new(
        editor: &Editor,
        tab: TabId,
        revision: u64,
        history: &History,
        admission: &dyn td_alloc::Reservations,
    ) -> Result<Self> {
        let target = crate::PromptTarget::capture(editor, tab, revision)?;
        Ok(Self {
            target,
            query: crate::search::initial_query(editor, tab, history, admission)?,
            replacement: crate::search::field("", admission)?,
            with: false,
            status: "Literal, case-sensitive".into(),
        })
    }

    pub fn target(&self, editor: &Editor) -> Result<(TabId, u64)> {
        self.target.resolve(editor)
    }

    pub fn entry(&self) -> (&str, &str, bool, &str) {
        (
            &self.query,
            &self.replacement,
            self.with,
            self.status.text(),
        )
    }

    /// Cancellation and key repeat are handled by the window before entry.
    pub fn input(
        &mut self,
        ui: &mut Controller,
        history: &mut History,
        chord: &str,
        admission: &dyn td_alloc::Reservations,
    ) -> Result<()> {
        let action = match chord {
            "Return" => Action::Find,
            "M-r" => Action::One,
            "M-a" => Action::All,
            _ => {
                self.type_chord(chord, history);
                return Ok(());
            }
        };
        match self.try_apply(ui, history, action, admission) {
            Err(crate::Error::Limit) => {
                // Keep the prompt and both fields available for correction.
                self.status = "Replace refused: limit".into();
                Ok(())
            }
            result => result,
        }
    }

    fn try_apply(
        &mut self,
        ui: &mut Controller,
        history: &mut History,
        action: Action,
        admission: &dyn td_alloc::Reservations,
    ) -> Result<()> {
        let (tab, revision) = self.target(ui.editor())?;
        if self.query.is_empty() {
            self.status = "Enter a nonempty Find string.".into();
            return Ok(());
        }
        match action {
            Action::Find => {
                self.status =
                    match history.find_in(ui, tab, revision, &self.query, false, admission)? {
                        Found::Match => "Match selected.",
                        Found::Wrapped => "Wrapped; match selected.",
                        Found::End => "End; Return again to wrap.",
                        Found::Missing => "No matches in this document.",
                    }
                    .into();
            }
            Action::One | Action::All => {
                let doc = ui.editor().document(tab)?;
                let copy = |text: &str| {
                    td_alloc::string_in(admission, text).map_err(|_| crate::Error::Limit)
                };
                let (count, command) = if matches!(action, Action::All) {
                    let count = doc.text().matches(&self.query).count();
                    if count == 0 {
                        self.status = "No matches in this document.".into();
                        history.cancel_wrap();
                        return Ok(());
                    }
                    (
                        count,
                        Command::ReplaceAll {
                            needle: copy(&self.query)?,
                            replacement: copy(&self.replacement)?,
                        },
                    )
                } else {
                    if doc.text().get(doc.selection().range()) != Some(self.query.as_str()) {
                        self.status = "Select a match with Return first.".into();
                        return Ok(());
                    }
                    (1, Command::Insert(copy(&self.replacement)?))
                };
                match ui.dispatch(Event::Edit {
                    tab,
                    revision,
                    command,
                }) {
                    Ok(_) => {
                        history.cancel_wrap();
                        let noun = if count == 1 { "match" } else { "matches" };
                        self.status = if self.query == self.replacement {
                            Status::report(format_args!("{count} {noun}; text unchanged."))
                        } else {
                            Status::report(format_args!("Replaced {count} {noun}."))
                        };
                    }
                    Err(detail) => {
                        self.status = Status::report(format_args!("Replace refused: {detail}"));
                        return Ok(());
                    }
                }
            }
        }
        let doc = ui.editor().document(tab)?;
        self.target = crate::PromptTarget::capture(ui.editor(), tab, doc.revision())?;
        Ok(())
    }

    pub fn type_chord(&mut self, chord: &str, history: &mut History) {
        if matches!(chord, "Tab" | "S-Tab") {
            self.with = !self.with;
            return;
        }
        let text = if self.with {
            &mut self.replacement
        } else {
            &mut self.query
        };
        let before = text.len();
        match chord {
            "Backspace" => {
                text.pop();
            }
            "C-u" => text.clear(),
            _ => {
                let scalar = if chord == "Space" { " " } else { chord };
                let mut chars = scalar.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    if !c.is_control() && text.len() + c.len_utf8() <= QUERY_BYTES {
                        text.push(c);
                    }
                }
            }
        }
        if text.len() != before {
            self.status = "Literal, case-sensitive".into();
            if !self.with {
                history.cancel_wrap();
            }
        }
    }

    pub fn notice<'a>(
        &self,
        paused: Option<&str>,
        storage: &'a mut [u8],
    ) -> core::result::Result<&'a str, fmt::Error> {
        fn tail(text: &str) -> impl fmt::Display + '_ {
            let start = text.char_indices().rev().nth(23).map_or(0, |(at, _)| at);
            fmt::from_fn(move |out| {
                write!(
                    out,
                    "{}{}",
                    if start == 0 { "" } else { "..." },
                    text.get(start..).unwrap_or_default()
                )
            })
        }
        td_alloc::format_into(storage, format_args!(
            "{}\nFind {} {}\nWith {} {}\nTab: field; Return: find next\nAlt+R: replace; Alt+A: replace all\nEsc/Ctrl+G: close; Ctrl+U: clear",
            paused.unwrap_or(self.status.text()),
            if self.with { " " } else { ">" }, tail(&self.query),
            if self.with { ">" } else { " " }, tail(&self.replacement),
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_widgets::editor_model::Selection;

    #[test]
    fn refused_command_copies_preserve_the_target_and_permit_retry() {
        let mut ui = controller("x x");
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        prompt
            .input(&mut ui, &mut history, "x", &td_alloc::Alloc::new(0))
            .unwrap();
        prompt
            .input(&mut ui, &mut history, "Return", &td_alloc::Alloc::new(2))
            .unwrap();
        prompt.type_chord("Tab", &mut history);
        prompt.type_chord("y", &mut history);
        for (action, attempts) in [("Return", 0), ("M-r", 0), ("M-a", 0), ("M-a", 1)] {
            assert_eq!(
                prompt.input(
                    &mut ui,
                    &mut history,
                    action,
                    &td_alloc::Alloc::new(attempts)
                ),
                Ok(())
            );
            assert_eq!(prompt.entry(), ("x", "y", true, "Replace refused: limit"));
            assert_eq!(prompt.target(ui.editor()), Ok((1, 0)));
            assert_eq!(ui.editor().document(1).unwrap().text(), "x x");
            assert_eq!(history.query(), "x");
        }
        prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text(), "y y");
        prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(0))
            .unwrap();
        assert_eq!(prompt.entry().3, "No matches in this document.");
    }

    #[test]
    fn reports_fit_the_largest_count_and_keep_a_static_fallback() {
        let count = usize::MAX;
        let report = Status::report(format_args!("{count} matches; text unchanged."));
        assert_eq!(report.text(), format!("{count} matches; text unchanged."));
        let overflow = Status::report(format_args!("{count:065}"));
        assert_eq!(overflow.text(), "Replacement result unavailable.");
    }

    fn controller(text: &str) -> Controller {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        ui
    }

    #[test]
    fn explicit_find_replace_and_wrap_keep_one_edit_per_confirmation() {
        let mut ui = controller("é é");
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        prompt.type_chord("é", &mut history);
        prompt.type_chord("Tab", &mut history);
        prompt.type_chord("λ", &mut history);
        prompt
            .input(&mut ui, &mut history, "M-r", &td_alloc::Alloc::new(2))
            .unwrap();
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("Select a match"));
        assert_eq!(ui.editor().document(1).unwrap().text(), "é é");
        prompt
            .input(&mut ui, &mut history, "Return", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().selection().range(), 0..2);
        prompt
            .input(&mut ui, &mut history, "M-r", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text(), "λ é");
        assert_eq!(prompt.target(ui.editor()), Ok((1, 1)));
        prompt
            .input(&mut ui, &mut history, "Return", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().selection().range(), 3..5);
        prompt
            .input(&mut ui, &mut history, "Return", &td_alloc::Alloc::new(2))
            .unwrap();
        assert!(prompt.notice(None, &mut [0; 512]).unwrap().contains("End;"));
        prompt
            .input(&mut ui, &mut history, "Return", &td_alloc::Alloc::new(2))
            .unwrap();
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("Wrapped;"));
        prompt.type_chord("C-u", &mut history); // Empty replacement deletes.
        prompt
            .input(&mut ui, &mut history, "M-r", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text(), "λ ");
        assert_eq!(ui.editor().document(1).unwrap().history_depth(), (2, 0));
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 2,
            command: Command::Undo,
        })
        .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text(), "λ é");
        assert_eq!(ui.editor().document(1).unwrap().selection().range(), 3..5);
        assert!(prompt.target(ui.editor()).is_err());
    }

    #[test]
    fn replace_all_is_nonoverlapping_atomic_and_undo_restores_directed_selection() {
        let mut ui = controller("aaaaa");
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 2,
                caret: 0,
            }),
        })
        .unwrap();
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        assert_eq!(prompt.query, "aa");
        assert!(prompt.query.capacity() >= QUERY_BYTES);
        assert!(prompt.replacement.capacity() >= QUERY_BYTES);
        prompt.type_chord("Tab", &mut history);
        prompt.type_chord("λ", &mut history);
        prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text(), "λλa");
        assert_eq!(ui.editor().document(1).unwrap().selection().caret, 5);
        assert_eq!(ui.editor().document(1).unwrap().history_depth(), (1, 0));
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("Replaced 2"));
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 1,
            command: Command::Undo,
        })
        .unwrap();
        assert_eq!(
            ui.editor().document(1).unwrap().selection(),
            Selection {
                anchor: 2,
                caret: 0
            }
        );
        assert_eq!(ui.editor().document(1).unwrap().text(), "aaaaa");
    }

    #[test]
    fn entries_are_scalar_bounded_and_unknown_empty_identical_or_missing_are_nonediting() {
        let mut ui = controller("x");
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        for action in ["M-r", "M-a", "Return"] {
            prompt
                .input(&mut ui, &mut history, action, &td_alloc::Alloc::new(2))
                .unwrap();
            assert!(prompt
                .notice(None, &mut [0; 512])
                .unwrap()
                .contains("nonempty"));
        }
        for _ in 0..QUERY_BYTES {
            prompt.type_chord("λ", &mut history);
        }
        assert_eq!(prompt.query.len(), QUERY_BYTES);
        prompt.type_chord("Backspace", &mut history);
        assert_eq!(prompt.query.len(), QUERY_BYTES - 2);
        prompt.type_chord("x", &mut history);
        prompt.type_chord("λ", &mut history);
        assert_eq!(prompt.query.len(), QUERY_BYTES - 1);
        let before = prompt.query.clone();
        for chord in ["F10", "C-x", "Return", "\n", "\0"] {
            prompt.type_chord(chord, &mut history);
        }
        assert_eq!(prompt.query, before);
        prompt.type_chord("S-Tab", &mut history);
        for _ in 0..QUERY_BYTES + 1 {
            prompt.type_chord("x", &mut history);
        }
        assert_eq!(prompt.replacement.len(), QUERY_BYTES);
        prompt.type_chord("C-u", &mut history);
        prompt.type_chord("x", &mut history);
        prompt.type_chord("Tab", &mut history);
        prompt.type_chord("C-u", &mut history);
        prompt.type_chord("X", &mut history);
        let before = ui.generation();
        prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .unwrap();
        assert_eq!(ui.generation(), before);
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("No matches"));
        prompt.type_chord("C-u", &mut history);
        prompt.type_chord("x", &mut history);
        prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .unwrap();
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("text unchanged"));
        assert_eq!(ui.editor().document(1).unwrap().text(), "x");
        assert_eq!(ui.editor().document(1).unwrap().revision(), 0);
        assert_eq!(ui.editor().document(1).unwrap().history_depth(), (0, 0));
        assert!(!ui.editor().document(1).unwrap().dirty());
    }

    #[test]
    fn foreign_tab_selection_revision_and_document_limit_never_retarget_or_partially_edit() {
        let mut ui = controller(&"x".repeat(4097));
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        prompt.query = "x".into();
        prompt.replacement = "y".repeat(QUERY_BYTES);
        let before = format!("{:?}", ui.editor());
        prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .unwrap(); // > 16 MiB.
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("refused: limit"));
        assert_eq!(format!("{:?}", ui.editor()), before);
        assert!(prompt.target(controller("x").editor()).is_err());
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 0,
                caret: 1,
            }),
        })
        .unwrap();
        assert!(prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .is_err());
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        ui.dispatch(Event::New).unwrap();
        assert!(prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .is_err());
        ui.dispatch(Event::SelectTab(1)).unwrap();
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Insert("z".into()),
        })
        .unwrap();
        assert!(prompt
            .input(&mut ui, &mut history, "M-a", &td_alloc::Alloc::new(2))
            .is_err());
        assert_eq!(ui.editor().document(1).unwrap().revision(), 1);
    }

    #[test]
    fn identical_single_replacement_collapses_without_editing_and_field_switch_keeps_result() {
        let mut ui = controller("x x");
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 1,
                caret: 0,
            }),
        })
        .unwrap();
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        prompt.type_chord("Tab", &mut history);
        prompt.type_chord("x", &mut history);
        prompt
            .input(&mut ui, &mut history, "M-r", &td_alloc::Alloc::new(2))
            .unwrap();
        let doc = ui.editor().document(1).unwrap();
        assert_eq!(doc.text(), "x x");
        assert_eq!(doc.revision(), 0);
        assert_eq!(doc.history_depth(), (0, 0));
        assert!(!doc.dirty());
        assert_eq!(
            doc.selection(),
            Selection {
                anchor: 1,
                caret: 1
            }
        );
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("1 match; text unchanged."));
        prompt.type_chord("Tab", &mut history);
        assert!(prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("1 match; text unchanged."));
        prompt.type_chord("y", &mut history);
        assert!(!prompt
            .notice(None, &mut [0; 512])
            .unwrap()
            .contains("text unchanged"));
    }

    #[test]
    fn long_scalar_tails_and_pause_preserve_six_rows_of_action_guidance() {
        let ui = controller("");
        let mut history = History::default();
        let mut prompt =
            Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2)).unwrap();
        for _ in 0..25 {
            prompt.type_chord("λ", &mut history);
        }
        prompt.type_chord("Tab", &mut history);
        for _ in 0..24 {
            prompt.type_chord("é", &mut history);
        }
        assert!(prompt.notice(None, &mut [0; 16]).is_err());
        let mut storage = [0; 512];
        let notice = prompt.notice(None, &mut storage).unwrap();
        assert!(notice.contains(&format!("Find   ...{}", "λ".repeat(24))));
        assert!(notice.contains(&format!("With > {}", "é".repeat(24))));
        assert!(!notice.contains(&"é".repeat(25)));
        for pause in [
            None,
            Some("Replace paused: restore seat/keymap."),
            Some("Replace paused: focus; tap Shift."),
        ] {
            let notice = prompt.notice(pause, &mut storage).unwrap();
            assert_eq!(notice.lines().count(), 6);
            assert!(notice.lines().all(|line| line.chars().count() <= 38));
            assert!(notice.ends_with("Esc/Ctrl+G: close; Ctrl+U: clear"));
        }
    }
}
