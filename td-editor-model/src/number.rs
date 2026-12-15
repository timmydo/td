//! Bounded numeric entry for logical lines and per-document fill columns.

use crate::{Error, Result};
use core::fmt;
use td_widgets::editor_model::{Command, Editor, TabId};

pub const DIGITS: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Line,
    FillColumn,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Line => "Go To Line",
            Self::FillColumn => "Fill Column",
        }
    }
    pub fn success(self) -> &'static str {
        match self {
            Self::Line => "Moved to logical line.",
            Self::FillColumn => "Fill column set; existing text is unchanged.",
        }
    }
    pub fn changed(self) -> &'static str {
        match self {
            Self::Line => "document or selection changed",
            Self::FillColumn => "document, selection or setting changed",
        }
    }
}

pub enum Submission {
    ChangedTarget(Error),
    Refused(Error),
    Retry,
    Applied,
}

pub struct Prompt {
    target: crate::PromptTarget,
    text: td_alloc::SmallText<DIGITS>,
    invalid: bool,
    kind: Kind,
    column: usize,
}

impl Prompt {
    pub fn new(editor: &Editor, tab: TabId, revision: u64, kind: Kind) -> Result<Self> {
        let target = crate::PromptTarget::capture(editor, tab, revision)?;
        let doc = editor.document(tab)?;
        Ok(Self {
            target,
            text: td_alloc::SmallText::new(),
            invalid: false,
            kind,
            column: doc.fill_column(),
        })
    }

    pub fn target(&self, editor: &Editor) -> Result<(TabId, u64)> {
        let (tab, revision) = self.target.resolve(editor)?;
        if self.kind == Kind::FillColumn && editor.document(tab)?.fill_column() != self.column {
            return Err(Error::StaleRevision);
        }
        Ok((tab, revision))
    }

    pub fn entry(&self) -> (&str, bool) {
        (self.text.as_str(), self.invalid)
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn command(&self) -> Result<Command> {
        let value = self.parse_value()?;
        match self.kind {
            Kind::Line => Ok(Command::GoToLine(value)),
            Kind::FillColumn if (20..=240).contains(&value) => Ok(Command::FillColumn(value)),
            Kind::FillColumn => Err(Error::InvalidArgument),
        }
    }

    fn parse_value(&self) -> Result<usize> {
        let line = self
            .text
            .as_str()
            .parse::<usize>()
            .map_err(|_| Error::InvalidArgument)?;
        if line == 0 {
            return Err(Error::InvalidArgument);
        }
        Ok(line)
    }

    /// Validate the target before interpreting the number. Only a bad
    /// value or missing line leaves the same prompt open for correction.
    pub fn submit(&mut self, ui: &mut td_widgets::editor::Controller) -> Submission {
        let (tab, revision) = match self.target(ui.editor()) {
            Ok(target) => target,
            Err(e) => return Submission::ChangedTarget(e),
        };
        let result = self.command().and_then(|command| {
            ui.dispatch(td_widgets::editor::Event::Edit {
                tab,
                revision,
                command,
            })
        });
        match result {
            Ok(_) => Submission::Applied,
            Err(Error::InvalidArgument | Error::InvalidPosition) => {
                self.invalid = true;
                Submission::Retry
            }
            Err(e) => Submission::Refused(e),
        }
    }

    pub fn type_chord(&mut self, chord: &str) {
        match chord {
            "Backspace" => {
                crate::backspace(&mut self.text);
                self.invalid = false;
            }
            "C-u" => {
                self.text = td_alloc::SmallText::new();
                self.invalid = false;
            }
            _ if matches!(chord.as_bytes(), [b] if b.is_ascii_digit())
                && self.text.try_push_str(chord).is_ok() =>
            {
                self.invalid = false;
            }
            _ => {}
        }
    }

    pub fn notice<'a>(
        &self,
        pause: &str,
        storage: &'a mut [u8],
    ) -> core::result::Result<&'a str, fmt::Error> {
        let paused = fmt::from_fn(|out| {
            if pause.is_empty() {
                Ok(())
            } else {
                write!(out, "{} paused: {pause}", self.kind.label())
            }
        });
        if self.kind == Kind::FillColumn {
            return td_alloc::format_into(storage, format_args!(
                "{paused}{}Fill Column: {}|\nAt open: {}; enter 20 through 240\nReturn: set; Escape/Ctrl+G: cancel; Ctrl+U: clear",
                if self.invalid { "Invalid fill column; use 20 through 240.\n" } else { "" },
                self.text.as_str(), self.column,
            ));
        }
        td_alloc::format_into(storage, format_args!(
            "{paused}{}Go To Line: {}|\nOne-based logical line\nReturn: go; Escape/Ctrl+G: cancel; Ctrl+U: clear",
            if self.invalid { "Invalid line number; use an existing line.\n" } else { "" },
            self.text.as_str(),
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_widgets::editor::{Controller, Event};
    use td_widgets::editor_model::Command;
    use td_widgets::editor_model::Selection;

    #[test]
    fn numeric_fill_validation_matches_model_admission_at_the_bounds() {
        let mut ui = Controller::default();
        ui.dispatch(Event::New).unwrap();
        for value in (0..=260).chain([1000, usize::MAX]) {
            let mut prompt = Prompt::new(ui.editor(), 1, 0, Kind::FillColumn).unwrap();
            for c in value.to_string().chars() {
                prompt.type_chord(&c.to_string());
            }
            let parsed = prompt.command().is_ok();
            let admitted = ui
                .dispatch(Event::Edit {
                    tab: 1,
                    revision: 0,
                    command: Command::FillColumn(value),
                })
                .is_ok();
            assert_eq!(parsed, admitted, "{value}");
        }
    }

    #[test]
    fn fill_column_entry_preserves_text_and_refuses_stale_settings() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(b"one two three")).unwrap();
        for value in ["20", "72", "240", "0024"] {
            let mut prompt = Prompt::new(ui.editor(), 1, 0, Kind::FillColumn).unwrap();
            for c in value.chars() {
                prompt.type_chord(&c.to_string());
            }
            prompt.target(ui.editor()).unwrap();
            ui.dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command: prompt.command().unwrap(),
            })
            .unwrap();
            let doc = ui.editor().document(1).unwrap();
            assert_eq!(doc.fill_column(), value.parse::<usize>().unwrap());
            assert_eq!(doc.text(), "one two three");
            assert_eq!(doc.revision(), 0);
            assert_eq!(doc.history_depth(), (0, 0));
            assert!(!doc.dirty());
            assert_eq!(
                doc.selection(),
                Selection {
                    anchor: 0,
                    caret: 0
                }
            );
        }
        for value in ["", "0", "19", "241", "2400", "99999999999999999999"] {
            let mut prompt = Prompt::new(ui.editor(), 1, 0, Kind::FillColumn).unwrap();
            for c in value.chars() {
                prompt.type_chord(&c.to_string());
            }
            assert!(matches!(prompt.command(), Err(Error::InvalidArgument)));
            assert!(matches!(prompt.submit(&mut ui), Submission::Retry));
            assert!(prompt.notice("focus", &mut [0; 4]).is_err());
            assert!(prompt
                .notice("", &mut [0; 512])
                .unwrap()
                .starts_with("Invalid fill column"));
        }
        let prompt = Prompt::new(ui.editor(), 1, 0, Kind::FillColumn).unwrap();
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::FillColumn(40),
        })
        .unwrap();
        assert_eq!(prompt.target(ui.editor()), Err(Error::StaleRevision));
    }

    #[test]
    fn logical_lines_include_empty_final_line_and_refuse_missing_lines() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("é long line\n\nlast\n".as_bytes()))
            .unwrap();
        let before = ui.generation();
        for (line, at) in [(1, 0), (2, 13), (3, 14), (4, 19)] {
            ui.dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command: Command::GoToLine(line),
            })
            .unwrap();
            assert_eq!(
                ui.editor().document(1).unwrap().selection(),
                Selection {
                    anchor: at,
                    caret: at
                }
            );
        }
        assert!(ui.generation() > before);
        let generation = ui.generation();
        for (line, error) in [
            (0, Error::InvalidArgument),
            (5, Error::InvalidPosition),
            (usize::MAX, Error::InvalidPosition),
        ] {
            assert_eq!(
                ui.dispatch(Event::Edit {
                    tab: 1,
                    revision: 0,
                    command: Command::GoToLine(line)
                }),
                Err(error)
            );
            assert_eq!(ui.generation(), generation);
            assert_eq!(ui.editor().document(1).unwrap().selection().caret, 19);
        }
        assert!(!ui.editor().document(1).unwrap().dirty());
        assert_eq!(ui.editor().document(1).unwrap().history_depth(), (0, 0));
        ui.dispatch(Event::New).unwrap();
        ui.dispatch(Event::Edit {
            tab: 2,
            revision: 0,
            command: Command::GoToLine(1),
        })
        .unwrap();
        assert_eq!(
            ui.dispatch(Event::Edit {
                tab: 2,
                revision: 0,
                command: Command::GoToLine(2)
            }),
            Err(Error::InvalidPosition)
        );
    }

    #[test]
    fn logical_line_destination_is_independent_of_visual_wrapping() {
        let mut ui = Controller::default();
        let text = format!("é{}\nnext", "x".repeat(200));
        ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        ui.dispatch(Event::Resize {
            width: 320,
            height: 240,
            scale: 1,
        })
        .unwrap();
        for enabled in [false, true] {
            ui.dispatch(Event::Wrap {
                tab: 1,
                revision: 0,
                enabled,
            })
            .unwrap();
            ui.dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command: Command::GoToLine(2),
            })
            .unwrap();
            assert_eq!(
                ui.editor().document(1).unwrap().selection(),
                Selection {
                    anchor: 203,
                    caret: 203
                }
            );
        }
    }

    #[test]
    fn numeric_entry_is_bounded_and_bound_to_original_document_selection() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(b"a\nb")).unwrap();
        let mut prompt = Prompt::new(ui.editor(), 1, 0, Kind::Line).unwrap();
        for chord in ["-", "Space", "x", "λ", "C-x"] {
            prompt.type_chord(chord);
        }
        assert!(prompt.parse_value().is_err());
        prompt.type_chord("0");
        assert!(prompt.parse_value().is_err());
        prompt.type_chord("2");
        assert_eq!(prompt.parse_value(), Ok(2));
        prompt.type_chord("C-u");
        for _ in 0..30 {
            prompt.type_chord("9");
        }
        assert_eq!(prompt.entry().0.len(), 20);
        assert!(prompt.parse_value().is_err());
        prompt.type_chord("Backspace");
        assert_eq!(prompt.entry().0.len(), 19);
        assert!(prompt.target(ui.editor()).is_ok());
        let mut foreign = Controller::default();
        foreign.dispatch(Event::Load(b"a\nb")).unwrap();
        assert!(prompt.target(foreign.editor()).is_err());
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::GoToLine(2),
        })
        .unwrap();
        assert!(prompt.target(ui.editor()).is_err());
        let prompt = Prompt::new(ui.editor(), 1, 0, Kind::Line).unwrap();
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Insert("c".into()),
        })
        .unwrap();
        assert!(prompt.target(ui.editor()).is_err());
    }
}
