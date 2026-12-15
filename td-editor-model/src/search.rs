//! The find prompt: the query typed in the minibuffer and the intent it
//! was opened against. The history and end-before-wrap admission are
//! td-ui's (`td_widgets::editor_search`).

use crate::{Error, Result};
use td_std::prelude::*;
use td_widgets::editor_model::{Editor, TabId};
use td_widgets::editor_search::{History, Intent, QUERY_BYTES};

pub(crate) fn initial_query(
    editor: &Editor,
    tab: TabId,
    history: &History,
    admission: &dyn td_alloc::Reservations,
) -> Result<String> {
    let doc = editor.document(tab)?;
    let selected = doc.text().get(doc.selection().range()).unwrap_or_default();
    let query = if !selected.is_empty()
        && selected.len() <= QUERY_BYTES
        && !selected.chars().any(char::is_control)
    {
        selected
    } else {
        history.query()
    };
    field(query, admission)
}

pub(crate) fn field(value: &str, admission: &dyn td_alloc::Reservations) -> Result<String> {
    if value.len() > QUERY_BYTES {
        return Err(Error::Limit);
    }
    let mut text = String::new();
    td_alloc::reserve_string_in(admission, &mut text, QUERY_BYTES).map_err(|_| Error::Limit)?;
    td_alloc::push_str_in(admission, &mut text, value).map_err(|_| Error::Limit)?;
    Ok(text)
}

pub struct Prompt {
    intent: Intent,
    text: String,
    pub backward: bool,
}

impl Prompt {
    pub fn new(
        editor: &Editor,
        tab: TabId,
        revision: u64,
        history: &History,
        backward: bool,
        admission: &dyn td_alloc::Reservations,
    ) -> Result<Self> {
        let intent = Intent::capture(editor, tab, revision, backward)?;
        let text = initial_query(editor, tab, history, admission)?;
        Ok(Self {
            intent,
            text,
            backward,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn target(&self, editor: &Editor) -> Result<(TabId, u64)> {
        // Query entry does not move the document selection. External changes
        // cannot silently choose a different search start when submitted.
        if !self.intent.matches_target(editor) {
            return Err(Error::StaleRevision);
        }
        Ok((self.intent.point().tab(), self.intent.point().revision()))
    }

    /// Empty submissions keep the prompt and any chosen direction.
    pub fn input(
        &mut self,
        editor: &Editor,
        profile: td_widgets::editor_keys::Profile,
        chord: &str,
    ) -> Result<Option<(TabId, u64)>> {
        match chord {
            "Return" => {}
            "C-s" | "C-r" if profile == td_widgets::editor_keys::Profile::Emacs => {
                self.backward = chord == "C-r";
            }
            _ => {
                self.type_chord(chord);
                return Ok(None);
            }
        }
        if self.text.is_empty() {
            return Ok(None);
        }
        self.target(editor).map(Some)
    }

    pub fn notice<'a>(
        &self,
        paused: &str,
        storage: &'a mut [u8],
    ) -> core::result::Result<&'a str, core::fmt::Error> {
        let start = self
            .text
            .char_indices()
            .rev()
            .nth(159)
            .map_or(0, |(at, _)| at);
        td_alloc::format_into(storage, format_args!(
            "{paused}Find {}: literal, case-sensitive\nReturn: search; Escape/Ctrl+G: cancel; Ctrl+U: clear\n{}{}|",
            if self.backward { "backward" } else { "forward" },
            if start != 0 { "..." } else { "" },
            self.text.get(start..).unwrap_or_default()
        ))
    }

    pub fn type_chord(&mut self, chord: &str) {
        match chord {
            "Backspace" => {
                self.text.pop();
            }
            "C-u" => self.text.clear(),
            _ => {
                let text = if chord == "Space" { " " } else { chord };
                let mut chars = text.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    if !c.is_control() && self.text.len() + c.len_utf8() <= QUERY_BYTES {
                        // The full query was reserved at capture. Edits retain capacity.
                        self.text.push(c);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_widgets::editor::{Controller, Event};
    use td_widgets::editor_model::{Command, Selection};

    #[test]
    fn an_empty_reverse_search_changes_direction_without_submitting() {
        use td_widgets::editor_keys::Profile;
        let ui = controller("a");
        let editor = ui.editor();
        let mut prompt = Prompt::new(
            editor,
            1,
            0,
            &History::default(),
            false,
            &td_alloc::Alloc::new(1),
        )
        .unwrap();
        assert_eq!(prompt.input(editor, Profile::Emacs, "C-r").unwrap(), None);
        assert!(prompt.backward);
        assert_eq!(prompt.input(editor, Profile::Emacs, "a").unwrap(), None);
        assert_eq!(prompt.input(editor, Profile::Windows, "C-s").unwrap(), None);
        assert!(prompt.backward);
        assert_eq!(
            prompt.input(editor, Profile::Emacs, "Return").unwrap(),
            Some((1, 0))
        );
        assert_eq!(
            prompt.input(editor, Profile::Emacs, "C-s").unwrap(),
            Some((1, 0))
        );
        assert!(!prompt.backward);
    }

    fn controller(text: &str) -> Controller {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        ui
    }

    #[test]
    fn each_prompt_field_can_refuse_before_capture_succeeds() {
        let ui = controller("text");
        let history = History::default();
        let open = |n| Prompt::new(ui.editor(), 1, 0, &history, false, &td_alloc::Alloc::new(n));
        assert!(matches!(open(0), Err(Error::Limit)));
        assert!(open(1).is_ok());
        let replace =
            |n| crate::replace::Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(n));
        for n in 0..2 {
            assert!(matches!(replace(n), Err(Error::Limit)));
        }
        assert!(replace(2).is_ok());
        let admission = td_alloc::Alloc::UNLIMITED;
        assert!(Prompt::new(ui.editor(), 1, 0, &history, false, &admission).is_ok());
        assert!(crate::replace::Prompt::new(ui.editor(), 1, 0, &history, &admission).is_ok());
    }

    #[test]
    fn a_single_line_selection_wins_over_history_for_both_prompts() {
        let mut ui = controller("a\nλ");
        let mut history = History::default();
        history.find(&mut ui, 1, 0, "old", false).unwrap();
        for (start, expected) in [(2, "λ"), (0, "old"), (4, "old")] {
            ui.dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command: Command::Select(Selection {
                    anchor: 4,
                    caret: start,
                }),
            })
            .unwrap();
            let find =
                Prompt::new(ui.editor(), 1, 0, &history, false, &td_alloc::Alloc::new(1)).unwrap();
            let replace =
                crate::replace::Prompt::new(ui.editor(), 1, 0, &history, &td_alloc::Alloc::new(2))
                    .unwrap();
            assert_eq!(find.text(), expected);
            assert_eq!(replace.entry().0, expected);
        }
    }

    #[test]
    fn paused_notice_keeps_the_last_160_four_byte_scalars() {
        let ui = controller("");
        let mut prompt = Prompt::new(
            ui.editor(),
            1,
            0,
            &History::default(),
            true,
            &td_alloc::Alloc::new(1),
        )
        .unwrap();
        for _ in 0..161 {
            prompt.type_chord("🦀");
        }
        let mut storage = [0; 1024];
        let text = prompt
            .notice(
                "Find paused: focus the editor; tap and release Shift.\n",
                &mut storage,
            )
            .unwrap();
        assert!(text.starts_with("Find paused:"));
        assert!(text.ends_with(&format!("...{}|", "🦀".repeat(160))));
        assert!(prompt.notice("", &mut [0; 512]).is_err());
    }

    #[test]
    fn prompt_is_scalar_bounded_and_submits_only_its_original_intent() {
        let mut ui = controller("λ");
        let mut prompt = Prompt::new(
            ui.editor(),
            1,
            0,
            &History::default(),
            false,
            &td_alloc::Alloc::new(1),
        )
        .unwrap();
        for chord in ["λ", "Space", "C-x", "Return", "F10"] {
            prompt.type_chord(chord);
        }
        assert_eq!(prompt.text, "λ ");
        prompt.type_chord("Backspace");
        assert_eq!(prompt.text, "λ");
        prompt.type_chord("Backspace");
        assert!(prompt.text.is_empty());
        let capacity = prompt.text.capacity();
        assert!(capacity >= QUERY_BYTES);
        prompt.text.push_str(&"x".repeat(QUERY_BYTES - 1));
        prompt.type_chord("λ");
        assert_eq!(prompt.text.len(), QUERY_BYTES - 1);
        prompt.type_chord("y");
        prompt.type_chord("z");
        assert_eq!(prompt.text.len(), QUERY_BYTES);
        assert_eq!(prompt.text.capacity(), capacity);
        assert!(prompt.notice("", &mut [0; 1024]).unwrap().contains("..."));
        assert!(prompt.target(ui.editor()).is_ok());
        prompt.backward = true;
        assert!(prompt.target(ui.editor()).is_ok());
        let foreign = controller("λ");
        assert!(prompt.target(foreign.editor()).is_err());
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 2,
                caret: 2,
            }),
        })
        .unwrap();
        assert!(prompt.target(ui.editor()).is_err());
        assert!(field(&"x".repeat(QUERY_BYTES + 1), &td_alloc::Alloc::new(1)).is_err());
        assert!(History::default().find(&mut ui, 1, 0, "", false).is_err());
        assert_eq!(
            History::default().find(&mut ui, 1, 0, &"x".repeat(QUERY_BYTES + 1), false),
            Err(Error::Limit)
        );
    }
}
