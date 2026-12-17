//! A person chooses the destination before requesting a suggestion.
//! The agent can neither choose another field nor approve its own text.
use super::*;

const PREFIX: &str = "Ctrl+Alt+I inserts, Esc cancels. AI draft: ";

pub(in crate::app) enum Draft {
    Waiting,
    Review(td_alloc::BudgetString),
}

impl App {
    fn draft_limit(&self) -> Option<usize> {
        use td_page::controls::{self, Control};
        if !self.desktop_uncovered()
            || self.focus != Focus::Page
            || !self.current.doc.url.as_ref()?.https
            || self.current.cut
            || self.current.relayout.is_some()
            || self.pane().height() <= 0
        {
            return None;
        }
        let field = self.current.field.as_ref()?;
        let page = self.current.doc.page()?;
        let node = field.node;
        if field.readonly
            || field.password
            || !field.entry.text().is_empty()
            || self.focused_control()? != node
            || controls::disabled(&page.tree, node)
        {
            return None;
        }
        let element = page.tree.document().node(node)?.element()?;
        if element.attribute("readonly").is_some()
            || element
                .attribute("autocomplete")
                .is_some_and(|value| !value.eq_ignore_ascii_case("on"))
            || element
                .attribute("inputmode")
                .is_some_and(|mode| !ordinary(mode))
        {
            return None;
        }
        match page.tree.control(node)? {
            Control::Field {
                value: "",
                masked: false,
                ..
            } if !field.area && ordinary(element.attribute("type").unwrap_or("text")) => {}
            Control::Area { text: "", .. } if field.area => {}
            _ => return None,
        }
        let room = self.status().columns().checked_sub(PREFIX.len())?;
        let limit = room.min(90).min(field.most.unwrap_or(90));
        (limit != 0).then_some(limit)
    }

    pub(super) fn draft_requested(&self) -> Option<usize> {
        match self.current.field.as_ref()?.draft {
            Some(Draft::Waiting) => self.draft_limit(),
            _ => None,
        }
    }

    pub(super) fn offer_draft(&mut self, command: &str, out: &mut FrameText) -> Option<()> {
        let value = command.strip_prefix("draft ")?;
        if value.trim().is_empty() || value.len() > self.draft_requested()? {
            return None;
        }
        let mut line = [0; 160];
        let preview = td_alloc::format_into(&mut line, format_args!("{PREFIX}{value}")).ok()?;
        let text = td_alloc::BudgetString::copy(&self.window_budget, preview).ok()?;
        self.current.field.as_mut()?.draft = Some(Draft::Review(text));
        let _ = write!(
            out,
            "Draft ready for review. No text inserted. Finish and let the person decide."
        );
        Some(())
    }

    pub(in crate::app) fn draft_status(&self) -> Option<&str> {
        match self.current.field.as_ref()?.draft.as_ref()? {
            Draft::Waiting => Some("Ask Super+A for a draft. Esc cancels."),
            Draft::Review(text) => Some(text.as_str()),
        }
    }

    pub(in crate::app) fn discard_draft(&mut self) -> bool {
        let discarded = self
            .current
            .field
            .as_mut()
            .and_then(|field| field.draft.take())
            .is_some();
        self.redraw |= discarded;
        discarded
    }

    fn insert_draft(&mut self) {
        // Never apply before the complete preview has been painted.
        if self.redraw || self.message.is_some() || self.slow {
            return;
        }
        if !matches!(
            self.current.field.as_ref().and_then(|f| f.draft.as_ref()),
            Some(Draft::Review(_))
        ) {
            return;
        }
        let limit = self.draft_limit();
        let Some(Draft::Review(preview)) = self.current.field.as_mut().and_then(|f| f.draft.take())
        else {
            return;
        };
        self.redraw = true;
        if let Some(value) = preview
            .as_str()
            .strip_prefix(PREFIX)
            .filter(|s| limit.is_some_and(|n| s.len() <= n))
        {
            self.field_paste(value);
        }
    }

    pub(in crate::app) fn draft_input(&mut self, input: Input<'_>) -> bool {
        match input {
            Input::Key {
                chord: chord @ ("C-M-y" | "C-M-i"),
                repeat,
            } => {
                if self.driven {
                    return true;
                }
                if self.current.pending.is_some() {
                    // A confirmation takes its next key before any shortcut.
                    return false;
                }
                if repeat || self.window_blurred || self.current.task.is_some() {
                    return true;
                }
                if chord == "C-M-i" {
                    self.insert_draft();
                } else {
                    self.message = None;
                    if self.draft_limit().is_some() {
                        if let Some(field) = self.current.field.as_mut() {
                            field.draft = Some(Draft::Waiting);
                        }
                    } else {
                        self.message = Some(Cow::Borrowed(
                            "Choose an empty ordinary HTTPS text field for a draft",
                        ));
                    }
                    self.redraw = true;
                }
                true
            }
            Input::Key {
                chord: "Return",
                repeat,
            } => {
                if repeat && self.draft_return {
                    return true;
                }
                self.draft_return = self.discard_draft();
                self.draft_return
            }
            Input::Key {
                chord: "Escape", ..
            } => self.discard_draft(),
            Input::Key { .. }
            | Input::Pointer {
                phase: PointerPhase::Press,
                ..
            }
            | Input::Paste(_)
            | Input::PasteImage { .. }
            | Input::Resize(_)
            | Input::Wheel { .. }
            | Input::Context { .. } => {
                self.discard_draft();
                false
            }
            _ => false,
        }
    }
}

fn ordinary(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("text") || kind.eq_ignore_ascii_case("search")
}
