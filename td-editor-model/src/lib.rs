//! Editor menus, prompts and dictionary scans over the shared document model.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_widgets::editor_error::{Error, Result};

pub mod command;
pub mod completion;
pub mod control_frame;
pub mod control_jobs;
pub mod directory;
pub mod menu;
pub mod number;
pub mod replace;
pub mod search;
pub mod spelling;

use td_widgets::editor_model::{Editor, RevisionPoint, Selection, TabId};

/// A prompt may act only on the still-active document and selection it captured.
struct PromptTarget {
    point: RevisionPoint,
    selection: Selection,
}

impl PromptTarget {
    fn capture(editor: &Editor, tab: TabId, revision: u64) -> Result<Self> {
        let point = editor.revision_point(tab, revision)?;
        if editor.active() != Some(tab) {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            point,
            selection: editor.document(tab)?.selection(),
        })
    }

    fn resolve(&self, editor: &Editor) -> Result<(TabId, u64)> {
        editor.check_revision(&self.point)?;
        let tab = self.point.tab();
        if editor.active() != Some(tab) || editor.document(tab)?.selection() != self.selection {
            return Err(Error::StaleRevision);
        }
        Ok((tab, self.point.revision()))
    }
}

/// Both prompt grammars admit only single ASCII bytes.
fn backspace<const N: usize>(text: &mut td_alloc::SmallText<N>) {
    let value = text.as_str();
    if let Some(shorter) = value
        .get(..value.len().saturating_sub(1))
        .and_then(td_alloc::SmallText::copy)
    {
        *text = shorter;
    }
}

pub mod review;
