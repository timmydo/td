//! What the person changed of a page's form controls (DESIGN.md §10,
//! "Form controls"): a box checked or cleared, a radio button picked, an
//! option chosen, held for the page shown and dropped with it, in the
//! page's own budget. td-page paints each control as this holds it
//! (`controls::State`), else as its markup gives it.
//!
//! A picked radio is one change for its whole group: its group's others,
//! laid or not, disabled or not, read as cleared through it, so a pick is
//! one write, refused whole or made whole. Changes come only of the
//! person's acts and are at most `MAX_CHANGED`. Paint asks of every
//! control drawn, so a box's or a select's change is found by a binary
//! search, and a radio's name and form owner are found once and compared
//! with each pick's, which keeps its own owner.

use td_alloc::{Budget, BudgetError, BudgetVec};
use td_html::document::{Document, NodeId};
use td_page::controls::{self, State};

/// The most changes a page holds; one past it is refused.
const MAX_CHANGED: usize = 4096;

/// A box's or a select's change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Changed {
    /// A check box checked or cleared.
    Checked(bool),
    /// A select's option chosen.
    Chosen(NodeId),
}

/// A radio button checked, its group's others cleared: the radio and
/// its form owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Picked {
    node: NodeId,
    owner: Option<NodeId>,
}

/// The page's changed controls, none until the first change.
#[derive(Default)]
pub struct Forms {
    /// Boxes' and selects' changes, by node.
    changed: Option<BudgetVec<(NodeId, Changed)>>,
    /// One pick a group.
    picked: Option<BudgetVec<Picked>>,
}

impl core::fmt::Debug for Forms {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Forms({} changed)", self.count())
    }
}

impl Forms {
    fn count(&self) -> usize {
        self.changed.as_ref().map_or(0, |list| list.len())
            + self.picked.as_ref().map_or(0, |list| list.len())
    }

    /// Records `changed` for `node`, in its place by node; refused with
    /// nothing changed past the budget or `MAX_CHANGED`.
    fn set(&mut self, budget: &Budget, node: NodeId, changed: Changed) -> Result<(), BudgetError> {
        let full = self.count() >= MAX_CHANGED;
        if self.changed.is_none() {
            self.changed = Some(BudgetVec::new(budget)?);
        }
        let Some(list) = self.changed.as_mut() else {
            return Err(BudgetError::Limit);
        };
        match list.binary_search_by_key(&node, |&(at, _)| at) {
            Ok(at) => {
                if let Some(slot) = list.get_mut(at) {
                    slot.1 = changed;
                }
                Ok(())
            }
            Err(_) if full => Err(BudgetError::Limit),
            Err(at) => {
                list.try_push((node, changed))?;
                if let Some(tail) = list.get_mut(at..) {
                    tail.rotate_right(1);
                }
                Ok(())
            }
        }
    }

    /// Check box `node` checked or cleared.
    pub fn check(
        &mut self,
        budget: &Budget,
        node: NodeId,
        checked: bool,
    ) -> Result<(), BudgetError> {
        self.set(budget, node, Changed::Checked(checked))
    }

    /// Select `node` showing `option`.
    pub fn choose(
        &mut self,
        budget: &Budget,
        node: NodeId,
        option: NodeId,
    ) -> Result<(), BudgetError> {
        self.set(budget, node, Changed::Chosen(option))
    }

    /// Radio button `node` checked, its group's others cleared: the
    /// group's pick replaced, else one added; refused with nothing
    /// changed past the budget or `MAX_CHANGED`.
    pub fn pick(
        &mut self,
        budget: &Budget,
        document: &Document,
        node: NodeId,
    ) -> Result<(), BudgetError> {
        let full = self.count() >= MAX_CHANGED;
        let name = controls::radio_name(document, node);
        let owner = controls::form_owner(document, node);
        if self.picked.is_none() {
            self.picked = Some(BudgetVec::new(budget)?);
        }
        let Some(list) = self.picked.as_mut() else {
            return Err(BudgetError::Limit);
        };
        let picked = Picked { node, owner };
        let group = |p: &Picked| {
            p.node == node
                || name.is_some()
                    && p.owner == owner
                    && controls::radio_name(document, p.node) == name
        };
        if let Some(slot) = list.iter_mut().find(|p| group(p)) {
            *slot = picked;
            return Ok(());
        }
        if full {
            return Err(BudgetError::Limit);
        }
        list.try_push(picked)
    }

    /// Forgets every change: the tree they were of is let go.
    pub fn clear(&mut self) {
        self.changed = None;
        self.picked = None;
    }

    fn find(&self, node: NodeId) -> Option<Changed> {
        let list = self.changed.as_ref()?;
        let at = list.binary_search_by_key(&node, |&(at, _)| at).ok()?;
        list.get(at).map(|&(_, changed)| changed)
    }
}

impl State for Forms {
    fn checked(&self, document: &Document, node: NodeId) -> Option<bool> {
        if let Some(Changed::Checked(checked)) = self.find(node) {
            return Some(checked);
        }
        let picks = self.picked.as_ref().filter(|picks| !picks.is_empty())?;
        if picks.iter().any(|p| p.node == node) {
            return Some(true);
        }
        let name = controls::radio_name(document, node)?;
        let owner = controls::form_owner(document, node);
        picks
            .iter()
            .any(|p| p.owner == owner && controls::radio_name(document, p.node) == Some(name))
            .then_some(false)
    }

    fn chosen(&self, _: &Document, node: NodeId) -> Option<NodeId> {
        match self.find(node)? {
            Changed::Chosen(option) => Some(option),
            Changed::Checked(_) => None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn by_id(document: &Document, id: &str) -> NodeId {
        document
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
            .map(|(node, _)| node)
            .unwrap()
    }

    #[test]
    fn a_change_is_held_and_replaced_and_the_rest_unchanged() {
        let budget = Budget::new(1 << 16).unwrap();
        let document = td_html::document::parse(
            "<input type=checkbox id=a><select id=b><option id=c></select>",
        )
        .unwrap();
        let (a, b, c) = (
            by_id(&document, "a"),
            by_id(&document, "b"),
            by_id(&document, "c"),
        );
        let mut forms = Forms::default();
        assert_eq!(forms.checked(&document, a), None);
        forms.check(&budget, a, true).unwrap();
        forms.choose(&budget, b, c).unwrap();
        assert_eq!(forms.checked(&document, a), Some(true));
        assert_eq!(forms.chosen(&document, b), Some(c));
        assert_eq!(
            (forms.chosen(&document, a), forms.checked(&document, b)),
            (None, None)
        );
        forms.check(&budget, a, false).unwrap();
        assert_eq!(
            forms.checked(&document, a),
            Some(false),
            "replaced, not added"
        );
        assert_eq!(format!("{forms:?}"), "Forms(2 changed)");
        forms.clear();
        assert_eq!(forms.checked(&document, a), None);
    }

    /// A pick is one change for its group, whatever its size: the picked
    /// radio reads checked, the others of its group cleared, one disabled
    /// or not laid among them, and a radio of another group unchanged.
    #[test]
    fn a_picked_radio_clears_its_group_in_one_change() {
        let budget = Budget::new(1 << 16).unwrap();
        let document = td_html::document::parse(
            "<input type=radio name=r id=a checked><input type=radio name=r id=b>\
             <input type=radio name=r id=c disabled checked>\
             <input type=radio name=r id=d style=display:none checked>\
             <input type=radio name=s id=e checked>",
        )
        .unwrap();
        let id = |name| by_id(&document, name);
        let mut forms = Forms::default();
        forms.pick(&budget, &document, id("b")).unwrap();
        let checked = |forms: &Forms, name| forms.checked(&document, id(name));
        assert_eq!(checked(&forms, "b"), Some(true));
        for other in ["a", "c", "d"] {
            assert_eq!(checked(&forms, other), Some(false), "{other}");
        }
        assert_eq!(checked(&forms, "e"), None);
        forms.pick(&budget, &document, id("a")).unwrap();
        assert_eq!(
            (checked(&forms, "a"), checked(&forms, "b")),
            (Some(true), Some(false))
        );
        assert_eq!(format!("{forms:?}"), "Forms(1 changed)");
    }

    #[test]
    fn past_its_budget_or_bound_a_change_is_refused_and_nothing_changed() {
        let budget = Budget::new(Budget::metadata_bytes()).unwrap();
        let document = td_html::document::parse("<p>a").unwrap();
        let node = document.root();
        let mut forms = Forms::default();
        assert!(forms.check(&budget, node, true).is_err());
        assert_eq!(forms.checked(&document, node), None);
        let budget = Budget::new(1 << 20).unwrap();
        let document = td_html::document::parse(&"<i></i>".repeat(MAX_CHANGED + 1)).unwrap();
        let nodes: Vec<NodeId> = document.nodes().map(|(id, _)| id).collect();
        let (option, past) = (nodes[0], nodes[MAX_CHANGED]);
        let mut forms = Forms::default();
        for &select in &nodes[..MAX_CHANGED] {
            forms.choose(&budget, select, option).unwrap();
        }
        assert!(forms.choose(&budget, past, option).is_err());
        assert_eq!(forms.chosen(&document, past), None);
        // A change held is still replaced; a new one, a pick among them,
        // is not made.
        assert!(forms.pick(&budget, &document, past).is_err());
        assert_eq!(forms.checked(&document, past), None);
        let first = nodes[0];
        forms.choose(&budget, first, past).unwrap();
        assert_eq!(forms.chosen(&document, first), Some(past));
        // Kept by node: each found again after the rest went in around
        // it, the last first.
        let last = nodes[MAX_CHANGED - 1];
        assert_eq!(forms.chosen(&document, last), Some(option));
    }

    /// Radios of one name in two forms, and in none, are three groups: a
    /// pick in one clears its own form's alone.
    #[test]
    fn a_pick_clears_its_own_forms_group_alone() {
        let budget = Budget::new(1 << 16).unwrap();
        let document = td_html::document::parse(
            "<form><input type=radio name=r id=a checked><input type=radio name=r id=b></form>\
             <form><input type=radio name=r id=c checked><input type=radio name=r id=d></form>\
             <input type=radio name=r id=e checked><input type=radio name=r id=f>",
        )
        .unwrap();
        let id = |name| by_id(&document, name);
        let mut forms = Forms::default();
        forms.pick(&budget, &document, id("b")).unwrap();
        forms.pick(&budget, &document, id("f")).unwrap();
        let checked = |name| forms.checked(&document, id(name));
        assert_eq!((checked("a"), checked("b")), (Some(false), Some(true)));
        assert_eq!((checked("c"), checked("d")), (None, None), "another form");
        assert_eq!((checked("e"), checked("f")), (Some(false), Some(true)));
        assert_eq!(format!("{forms:?}"), "Forms(2 changed)", "two groups");
    }

    /// Changes made out of node order are each found.
    #[test]
    fn changes_made_out_of_order_are_each_found() {
        let budget = Budget::new(1 << 16).unwrap();
        let document = td_html::document::parse(&"<i></i>".repeat(8)).unwrap();
        let nodes: Vec<NodeId> = document.nodes().map(|(id, _)| id).collect();
        let mut forms = Forms::default();
        for (at, &node) in nodes.iter().enumerate().rev().step_by(2) {
            forms.check(&budget, node, at % 3 == 0).unwrap();
        }
        for (at, &node) in nodes.iter().enumerate().step_by(2) {
            forms.check(&budget, node, at % 3 == 0).unwrap();
        }
        for (at, &node) in nodes.iter().enumerate() {
            assert_eq!(forms.checked(&document, node), Some(at % 3 == 0), "{at}");
        }
    }
}
