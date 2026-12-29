//! A local edit owns its value until the renderer has taken its turn.
use super::{Event, NodeId, Origin, PageTask};
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_page::controls::Public;
use td_page::tree::Tree;

const MAX_WAITING: usize = 32;

pub(super) enum Edit {
    Text(NodeId, BudgetString, Option<char>),
    Check(NodeId, bool),
    Change(NodeId),
}

impl Edit {
    fn writes(&self, target: NodeId) -> bool {
        matches!(self, Self::Text(id, ..) | Self::Check(id, _) if *id == target)
    }

    pub(super) fn event(self) -> Event {
        match self {
            Self::Text(id, value, data) => Event::Text(id, value, data),
            Self::Check(id, checked) => Event::Check(id, checked),
            Self::Change(id) => Event::Change(id),
        }
    }
}

#[derive(Default)]
pub(super) struct Edits(Option<BudgetVec<Edit>>);

impl Edits {
    pub(super) fn pending(&self, id: NodeId) -> bool {
        self.0
            .as_ref()
            .is_some_and(|q| q.iter().any(|e| e.writes(id)))
    }

    pub(super) fn next(&mut self, tree: &Tree) -> Option<Event> {
        let queue = self.0.as_mut()?;
        while let Some(edit) = queue.remove(0) {
            let valid = match &edit {
                Edit::Text(id, ..) | Edit::Change(id) => {
                    matches!(tree.public(*id), Some(Public::Text(_)))
                }
                Edit::Check(id, _) => matches!(tree.public(*id), Some(Public::Checkbox(_))),
            };
            if valid {
                return Some(edit.event());
            }
        }
        None
    }

    // The editor checks room before a cut or paste. Reserve one extra
    // slot for the change event if the person then leaves that field.
    pub(super) fn enqueue(&mut self, edit: Edit, memory: &Budget) -> Option<bool> {
        if self.0.is_none() {
            self.0 = Some(BudgetVec::new(memory).ok()?);
        }
        let queue = self.0.as_mut()?;
        if queue.len() >= MAX_WAITING {
            match edit {
                Edit::Change(_) if queue.len() == MAX_WAITING => {}
                Edit::Text(id, value, _) if matches!(queue.last(), Some(Edit::Text(last, ..)) if *last == id) =>
                {
                    *queue.last_mut()? = Edit::Text(id, value, None);
                    return Some(true);
                }
                _ => return None,
            }
        }
        queue.try_push(edit).ok()?;
        Some(false)
    }
}

pub(in crate::app) fn edit_queue_full(
    task: Option<&PageTask>,
    page: Option<&super::Page>,
    target: NodeId,
) -> bool {
    let Some(Origin::Background(next)) = task.map(|t| &t.origin) else {
        return false;
    };
    next.edits.0.as_ref().is_some_and(|queue| {
        queue.len() >= MAX_WAITING
            && !matches!(queue.last(), Some(Edit::Text(id, ..)) if *id == target)
            && page.is_some_and(|page| page.tree.public(target).is_some())
    })
}
