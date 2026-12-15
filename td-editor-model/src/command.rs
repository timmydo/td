//! Exact named editor actions and bounded prefix completion; never evaluation.

use crate::menu::Item;
use crate::{Error, Result};
use core::fmt;
use td_widgets::editor_model::{Editor, TabId};

pub const BYTES: usize = 64;
const NAMES: &[(&str, Item)] = &[
    ("auto-fill-mode", Item::AutoFill),
    ("display-line-numbers-mode", Item::LineNumbers),
    ("fill-paragraph", Item::Fill),
    ("goto-line", Item::GoToLine),
    ("ispell-buffer", Item::Spell),
    ("next-misspelling", Item::NextMisspelling),
    ("previous-misspelling", Item::PreviousMisspelling),
    ("set-fill-column", Item::FillColumn),
];

pub struct Prompt {
    target: crate::PromptTarget,
    text: td_alloc::SmallText<BYTES>,
    refused: bool,
}

impl Prompt {
    pub fn new(editor: &Editor, tab: TabId, revision: u64) -> Result<Self> {
        let target = crate::PromptTarget::capture(editor, tab, revision)?;
        Ok(Self {
            target,
            text: td_alloc::SmallText::new(),
            refused: false,
        })
    }

    pub fn target(&self, editor: &Editor) -> Result<(TabId, u64)> {
        self.target.resolve(editor)
    }

    pub fn entry(&self) -> (&str, bool) {
        (self.text.as_str(), self.refused)
    }

    pub fn action(&self) -> Result<Item> {
        NAMES
            .iter()
            .find(|(name, _)| *name == self.text.as_str())
            .map(|(_, item)| *item)
            .ok_or(Error::InvalidArgument)
    }

    /// A stale target cancels the prompt. An incomplete command stays editable.
    pub fn submit(&mut self, editor: &Editor) -> Result<Option<(TabId, u64, Item)>> {
        let (tab, revision) = self.target(editor)?;
        match self.action() {
            Ok(item) => Ok(Some((tab, revision, item))),
            Err(_) => {
                self.refused = true;
                Ok(None)
            }
        }
    }

    fn complete(&mut self) {
        let mut matches = NAMES
            .iter()
            .filter(|(name, _)| name.starts_with(self.text.as_str()));
        let Some((first, _)) = matches.next() else {
            self.refused = true;
            return;
        };
        let mut end = first.len();
        for (name, _) in matches {
            end = end.min(
                first
                    .bytes()
                    .zip(name.bytes())
                    .take_while(|(a, b)| a == b)
                    .count(),
            );
            if end == 0 {
                break;
            }
        }
        if let Some(prefix) = first.get(..end) {
            let Some(completed) = td_alloc::SmallText::copy(prefix) else {
                self.refused = true;
                return;
            };
            self.text = completed;
        }
        self.refused = false;
    }

    pub fn type_chord(&mut self, chord: &str) {
        match chord {
            "Tab" => self.complete(),
            "Backspace" => {
                crate::backspace(&mut self.text);
                self.refused = false;
            }
            "C-u" => {
                self.text = td_alloc::SmallText::new();
                self.refused = false;
            }
            _ if matches!(chord.as_bytes(), [b] if b.is_ascii_lowercase() || *b == b'-')
                && self.text.try_push_str(chord).is_ok() =>
            {
                self.refused = false;
            }
            _ => {}
        }
    }

    /// Include caller-supplied focus feedback in the same bounded write.
    pub fn notice<'a>(
        &self,
        paused: &str,
        storage: &'a mut [u8],
    ) -> core::result::Result<&'a str, fmt::Error> {
        td_alloc::format_into(
            storage,
            format_args!("{paused}{}", fmt::from_fn(|out| self.write_notice(out))),
        )
    }

    fn write_notice(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = NAMES
            .iter()
            .filter(|(name, _)| name.starts_with(self.text.as_str()))
            .count();
        let matches = if count == 1 { "match" } else { "matches" };
        write!(
            out,
            "{}Command ({count} {matches}): {}|",
            if self.refused {
                "Unknown/incomplete command; use Tab.\n"
            } else {
                ""
            },
            self.text.as_str()
        )?;
        for (name, _) in NAMES
            .iter()
            .filter(|(name, _)| name.starts_with(self.text.as_str()))
            .take(3)
        {
            write!(out, "\n{name}")?;
        }
        out.write_str(
            "\nReturn: run exact name; Tab: complete; Escape/Ctrl+G: cancel; Ctrl+U: clear",
        )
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
    fn submission_distinguishes_incomplete_names_from_stale_targets() {
        let mut ui = controller();
        let mut prompt = Prompt::new(ui.editor(), 1, 0).unwrap();
        prompt.type_chord("g");
        assert!(matches!(prompt.submit(ui.editor()), Ok(None)));
        assert_eq!(prompt.entry(), ("g", true));
        prompt.type_chord("Tab");
        assert!(matches!(
            prompt.submit(ui.editor()),
            Ok(Some((1, 0, Item::GoToLine)))
        ));
        ui.dispatch(Event::New).unwrap();
        assert!(matches!(
            prompt.submit(ui.editor()),
            Err(Error::StaleRevision)
        ));
    }

    fn controller() -> Controller {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(b"unchanged")).unwrap();
        ui
    }

    #[test]
    fn only_exact_registered_names_run_and_tab_completes_without_dispatch() {
        let ui = controller();
        let expected = [
            ("auto-fill-mode", Item::AutoFill),
            ("display-line-numbers-mode", Item::LineNumbers),
            ("fill-paragraph", Item::Fill),
            ("goto-line", Item::GoToLine),
            ("ispell-buffer", Item::Spell),
            ("next-misspelling", Item::NextMisspelling),
            ("previous-misspelling", Item::PreviousMisspelling),
            ("set-fill-column", Item::FillColumn),
        ];
        assert_eq!(NAMES, expected);
        assert!(NAMES
            .windows(2)
            .all(|pair| matches!(pair, [(a, _), (b, _)] if a < b)));
        let menu = crate::menu::Data {
            directory: false,
            directory_entry: false,
            directory_sort: crate::menu::Sort::Name,
            directory_reverse: false,
            target: td_widgets::editor_dialog::Target {
                tab: 1,
                revision: 0,
            },
            profile: td_widgets::editor_keys::Profile::Windows,
            file_window: false,
            undo: false,
            redo: false,
            wrap: false,
            line_numbers: true,
            auto_fill: false,
            cut: false,
            copy: false,
            copy_path: false,
            paste: false,
        };
        assert!(NAMES.iter().all(|(_, item)| menu.enabled(*item)));
        for (name, action) in expected {
            let mut prompt = Prompt::new(ui.editor(), 1, 0).unwrap();
            assert!(prompt.action().is_err());
            prompt.type_chord(name.get(..1).unwrap());
            assert!(prompt.action().is_err());
            prompt.type_chord("Tab");
            assert_eq!(prompt.entry().0, name);
            assert!(prompt
                .notice("", &mut [0; 512])
                .unwrap()
                .contains("1 match):"));
            assert_eq!(prompt.action(), Ok(action));
            assert_eq!(prompt.target(ui.editor()), Ok((1, 0)));
        }
        assert_eq!(ui.editor().document(1).unwrap().text(), "unchanged");
        assert_eq!(ui.editor().document(1).unwrap().revision(), 0);
        let mut prompt = Prompt::new(ui.editor(), 1, 0).unwrap();
        prompt.type_chord("Tab");
        assert!(prompt.entry().0.is_empty());
        assert!(prompt.notice("", &mut [0; 8]).is_err());
        assert!(prompt
            .notice("", &mut [0; 512])
            .unwrap()
            .contains("8 matches"));
        assert!(prompt.action().is_err());
        prompt.type_chord("z");
        prompt.type_chord("Tab");
        assert_eq!(prompt.entry().0, "z");
        assert!(prompt
            .notice("", &mut [0; 512])
            .unwrap()
            .contains("Unknown/incomplete"));
        assert!(prompt.action().is_err());
    }

    #[test]
    fn entry_is_bounded_and_target_bound_without_interpreting_any_text() {
        let mut ui = controller();
        let mut prompt = Prompt::new(ui.editor(), 1, 0).unwrap();
        for _ in 0..1000 {
            prompt.type_chord("x");
        }
        assert_eq!(prompt.entry().0.len(), BYTES);
        for chord in ["é", "Space", "C-x", ";", "1", "A"] {
            prompt.type_chord(chord);
        }
        assert_eq!(prompt.entry().0.len(), BYTES);
        assert!(prompt.action().is_err());
        prompt.type_chord("Backspace");
        assert_eq!(prompt.entry().0.len(), BYTES - 1);
        prompt.type_chord("C-u");
        assert!(prompt.entry().0.is_empty());
        for chord in ["a", "-"] {
            prompt.type_chord(chord);
        }
        assert_eq!(prompt.entry().0, "a-");
        assert!(prompt.target(controller().editor()).is_err());
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 1,
                caret: 2,
            }),
        })
        .unwrap();
        assert!(prompt.target(ui.editor()).is_err());
        let prompt = Prompt::new(ui.editor(), 1, 0).unwrap();
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Insert("x".into()),
        })
        .unwrap();
        assert!(prompt.target(ui.editor()).is_err());
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 1,
            command: Command::Undo,
        })
        .unwrap();
        assert!(prompt.target(ui.editor()).is_err());
        let prompt = Prompt::new(ui.editor(), 1, 2).unwrap();
        ui.dispatch(Event::New).unwrap();
        assert!(prompt.target(ui.editor()).is_err());
    }
}
