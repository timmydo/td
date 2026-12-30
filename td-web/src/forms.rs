//! What the person changed of a page's form controls (DESIGN.md §10,
//! "Form controls"): a box checked or cleared, a radio button picked, an
//! option chosen, a text field typed and its caret, held for the page
//! shown and dropped with it, a form's own when it is reset, in the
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

use crate::files::Files;
use td_alloc::{Budget, BudgetError, BudgetVec};
use td_html::document::{Document, NodeId};
use td_page::controls::{self, ChosenFile, Editing, State};
use td_page::tree::Tree;

/// Resolve a label only on activation. The first matching ID wins even
/// when it is not a control, and an explicit association never falls back
/// to a descendant.
pub(crate) fn labelled(tree: &Tree, hit: NodeId) -> Option<NodeId> {
    use td_html::document::Namespace;
    let doc = tree.document();
    let scope = doc.shadow_scope(hit);
    let mut label = hit;
    let target = loop {
        let node = doc.node(label)?;
        if doc.shadow_scope(label) != scope {
            return None;
        }
        if let Some(e) = node.element().filter(|e| e.namespace == Namespace::Html) {
            match e.name.as_str() {
                "label" => break e.attribute("for"),
                "a" if e.attribute("href").is_some() => return None,
                "button" | "input" | "select" | "textarea" | "summary" => return None,
                _ => {}
            }
        }
        label = node.parent()?;
    };
    if target == Some("") {
        return None;
    }
    let first = if target.is_some() { doc.root() } else { label };
    let end = tree.next(first, true);
    let mut next = tree.next(first, false);
    while next != end {
        let id = next?;
        next = tree.next(id, false);
        if doc.shadow_scope(id) != scope {
            continue;
        }
        let Some(e) = doc.node(id)?.element() else {
            continue;
        };
        if let Some(name) = target {
            if e.attribute("id") == Some(name) {
                return controls::ringed(doc, id).then_some(id);
            }
            continue;
        }
        let control = controls::ringed(doc, id);
        let other = e.namespace == Namespace::Html
            && matches!(e.name.as_str(), "meter" | "output" | "progress");
        if control || other {
            return control.then_some(id);
        }
    }
    None
}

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

fn group_name(tree: &Tree, node: NodeId) -> Option<&str> {
    if tree.rank(node) == td_page::tree::NONE {
        return None;
    }
    controls::radio_name(tree.document(), node)
}

/// A radio button checked, its group's others cleared: the radio and
/// its form owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Picked {
    node: NodeId,
    owner: Option<NodeId>,
}

/// A text field's or area's typed bytes, in one buffer made once, its
/// `MAX_FIELD` or `MAX_AREA`,
/// so typing never reallocates and leaves a copy behind: a rewrite
/// zeroes what the old text held past the new, and a drop the whole,
/// best effort as td-ui's editor does (its text may be a password's).
struct Typed {
    bytes: BudgetVec<u8>,
    len: usize,
}

impl Typed {
    fn new(budget: &Budget, most: usize) -> Result<Self, BudgetError> {
        Ok(Self {
            bytes: BudgetVec::filled(budget, most, 0)?,
            len: 0,
        })
    }

    /// `text`, at most its buffer's bytes, in place of what was held.
    fn set(&mut self, text: &str) {
        let new = text.len().min(self.bytes.len());
        if let Some(to) = self.bytes.get_mut(..new) {
            to.copy_from_slice(text.as_bytes().get(..new).unwrap_or_default());
        }
        if let Some(gone) = self.bytes.get_mut(new..self.len.max(new)) {
            gone.fill(0);
        }
        core::hint::black_box(self.bytes.as_slice());
        self.len = new;
    }

    fn text(&self) -> Option<&str> {
        core::str::from_utf8(self.bytes.get(..self.len)?).ok()
    }
}

impl Drop for Typed {
    fn drop(&mut self) {
        self.bytes.fill(0);
        core::hint::black_box(self.bytes.as_slice());
    }
}

/// The page's changed controls, none until the first change.
#[derive(Default)]
pub struct Forms {
    /// Boxes' and selects' changes, by node.
    changed: Option<BudgetVec<(NodeId, Changed)>>,
    /// One pick a group.
    picked: Option<BudgetVec<Picked>>,
    /// Text fields' values as typed, by node.
    typed: Option<BudgetVec<(NodeId, Typed)>>,
    /// The field being edited, its caret and selection.
    editing: Option<(NodeId, Editing)>,
    /// File inputs' chosen files, by node (`files.rs`).
    files: Option<BudgetVec<(NodeId, Files)>>,
}

impl core::fmt::Debug for Forms {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Forms({} changed)", self.count())
    }
}

impl Forms {
    pub(crate) fn edited_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.typed
            .iter()
            .flat_map(|list| list.iter().map(|(id, _)| *id))
    }

    pub(crate) fn count(&self) -> usize {
        self.changed.as_ref().map_or(0, |list| list.len())
            + self.picked.as_ref().map_or(0, |list| list.len())
            + self.typed.as_ref().map_or(0, |list| list.len())
            + self.files.as_ref().map_or(0, |list| list.len())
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
    pub fn pick(&mut self, budget: &Budget, tree: &Tree, node: NodeId) -> Result<(), BudgetError> {
        let full = self.count() >= MAX_CHANGED;
        let document = tree.document();
        let name = group_name(tree, node);
        let owner = controls::form_owner(tree, node);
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
                    && document.shadow_scope(p.node) == document.shadow_scope(node)
                    && group_name(tree, p.node) == name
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

    /// Text field or area `node` holding `text`, at most `most` bytes
    /// (`MAX_FIELD` for a field, `MAX_AREA` for an area), its old value
    /// replaced whole in its own buffer, `most` bytes made at its first
    /// write; refused with nothing changed past that buffer, the budget
    /// or `MAX_CHANGED`.
    pub fn write(
        &mut self,
        budget: &Budget,
        node: NodeId,
        text: &str,
        most: usize,
    ) -> Result<(), BudgetError> {
        if text.len() > most {
            return Err(BudgetError::Limit);
        }
        let full = self.count() >= MAX_CHANGED;
        if self.typed.is_none() {
            self.typed = Some(BudgetVec::new(budget)?);
        }
        let Some(list) = self.typed.as_mut() else {
            return Err(BudgetError::Limit);
        };
        match list.binary_search_by_key(&node, |(at, _)| *at) {
            Ok(at) => match list.get_mut(at) {
                Some((_, held)) if text.len() <= held.bytes.len() => {
                    held.set(text);
                    Ok(())
                }
                _ => Err(BudgetError::Limit),
            },
            Err(_) if full => Err(BudgetError::Limit),
            Err(at) => {
                let mut held = Typed::new(budget, most)?;
                held.set(text);
                list.try_push((node, held))?;
                if let Some(tail) = list.get_mut(at..) {
                    tail.rotate_right(1);
                }
                Ok(())
            }
        }
    }

    /// The field being edited, its caret and selection; none while none
    /// is.
    pub fn edit(&mut self, editing: Option<(NodeId, Editing)>) {
        self.editing = editing;
    }

    /// Form `form` reset (HTML §4.10.21.5): each change to a control it
    /// owns let go, so each is as its markup gives it again; a typed
    /// text's buffer and a chosen file's name and bytes zeroed as they
    /// go. Another form's changes, and one to a control in none, are
    /// kept.
    pub fn reset(&mut self, tree: &Tree, form: NodeId) {
        let owned = |node: NodeId| controls::form_owner(tree, node) == Some(form);
        if let Some(list) = self.changed.as_mut() {
            keep(list, |&(node, _)| !owned(node));
        }
        if let Some(list) = self.picked.as_mut() {
            keep(list, |p| p.owner != Some(form));
        }
        if let Some(list) = self.typed.as_mut() {
            keep(list, |(node, _)| !owned(*node));
        }
        if let Some(list) = self.files.as_mut() {
            keep(list, |(node, _)| !owned(*node));
        }
        if self.editing.is_some_and(|(node, _)| owned(node)) {
            self.editing = None;
        }
    }

    /// File input `node` holding `files` in place of what it held, the
    /// old files dropped; refused with nothing changed past the budget or
    /// `MAX_CHANGED`, `files` dropped.
    pub fn choose_files(
        &mut self,
        budget: &Budget,
        node: NodeId,
        files: Files,
    ) -> Result<(), BudgetError> {
        let full = self.count() >= MAX_CHANGED;
        if self.files.is_none() {
            self.files = Some(BudgetVec::new(budget)?);
        }
        let Some(list) = self.files.as_mut() else {
            return Err(BudgetError::Limit);
        };
        match list.binary_search_by_key(&node, |(at, _)| *at) {
            Ok(at) => match list.get_mut(at) {
                Some((_, held)) => {
                    *held = files;
                    Ok(())
                }
                None => Err(BudgetError::Limit),
            },
            Err(_) if full => Err(BudgetError::Limit),
            Err(at) => {
                list.try_push((node, files))?;
                if let Some(tail) = list.get_mut(at..) {
                    tail.rotate_right(1);
                }
                Ok(())
            }
        }
    }

    /// Forgets every change: the tree they were of is let go.
    pub fn clear(&mut self) {
        self.changed = None;
        self.picked = None;
        self.typed = None;
        self.editing = None;
        self.files = None;
    }

    fn find(&self, node: NodeId) -> Option<Changed> {
        let list = self.changed.as_ref()?;
        let at = list.binary_search_by_key(&node, |&(at, _)| at).ok()?;
        list.get(at).map(|&(_, changed)| changed)
    }
}

/// `list` with only what `kept` keeps, in its order, the rest dropped:
/// one pass of swaps, no allocation.
fn keep<T>(list: &mut BudgetVec<T>, mut kept: impl FnMut(&T) -> bool) {
    let mut count = 0usize;
    for at in 0..list.len() {
        if !list.get(at).is_some_and(&mut kept) {
            continue;
        }
        // What lies between was dropped: the kept one moves down to
        // `count`, after those kept before it.
        if let Some((last, rest)) = list.get_mut(count..=at).and_then(|s| s.split_last_mut()) {
            if let Some(first) = rest.first_mut() {
                core::mem::swap(first, last);
            }
        }
        count += 1;
    }
    list.truncate(count);
}

/// For validation and submission use the same order as paint: local
/// edits before the snapshot's public control values, then markup.
pub struct Displayed<'a> {
    tree: &'a Tree,
    forms: &'a Forms,
}

impl core::fmt::Debug for Displayed<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.forms.fmt(f)
    }
}
impl Forms {
    pub fn displayed<'a>(&'a self, tree: &'a Tree) -> Displayed<'a> {
        Displayed { tree, forms: self }
    }

    /// A public input task reports its final value including any writes
    /// by handlers. Its snapshot now owns the value for those controls.
    pub fn published(&mut self, before: &Tree, tree: &Tree, pending: impl Fn(NodeId) -> bool) {
        // A script can move a private input or replace its named form.
        if let Some(list) = self.files.as_mut() {
            keep(list, |(node, _)| {
                tree.rank(*node) != td_page::tree::NONE
                    && matches!(
                        controls::control(tree.document(), *node),
                        Some(controls::Control::File)
                    )
                    && controls::form_owner(before, *node) == controls::form_owner(tree, *node)
            });
        }
        if let Some(list) = self.picked.as_mut() {
            // Projection can hide picks or move them into one group.
            // Keep the last pick in tree order.
            let doc = tree.document();
            keep(list, |p| {
                matches!(
                    controls::control(doc, p.node),
                    Some(controls::Control::Check { radio: true, .. })
                )
            });
            for p in list.iter_mut() {
                p.owner = controls::form_owner(tree, p.node);
            }
            let group = |p: &Picked| (doc.shadow_scope(p.node), p.owner, group_name(tree, p.node));
            list.sort_unstable_by_key(|p| (group(p), core::cmp::Reverse(tree.rank(p.node))));
            let mut previous = None;
            keep(list, |p| {
                let key = group(p);
                let distinct = key.2.is_none() || previous != Some(key);
                previous = Some(key);
                distinct
            });
        }
        if let Some(list) = self.changed.as_mut() {
            keep(list, |&(node, _)| {
                pending(node) || tree.public(node).is_none()
            });
        }
        if let Some(list) = self.typed.as_mut() {
            // Retain the edit marker for length validation until a script
            // replaces that value or the form is reset.
            keep(list, |(node, text)| match tree.public(*node) {
                Some(controls::Public::Text(public)) => {
                    pending(*node) || tree.edited_text(*node) && text.text() == Some(public)
                }
                _ => true,
            });
        }
    }
}

impl State for Displayed<'_> {
    fn user_edit(&self, node: NodeId) -> bool {
        self.forms.typed(node).is_some() || self.tree.edited_text(node)
    }
    fn checked(&self, tree: &Tree, node: NodeId) -> Option<bool> {
        self.forms
            .checked(tree, node)
            .or_else(|| match self.tree.public(node)? {
                controls::Public::Checkbox(b) => Some(b),
                _ => None,
            })
    }
    fn typed(&self, node: NodeId) -> Option<&str> {
        self.forms
            .typed(node)
            .or_else(|| match self.tree.public(node)? {
                controls::Public::Text(t) => Some(t),
                _ => None,
            })
    }
    fn chosen(&self, doc: &Document, node: NodeId) -> Option<NodeId> {
        self.forms.chosen(doc, node)
    }
    fn file(&self, node: NodeId, index: usize) -> Option<ChosenFile<'_>> {
        self.forms.file(node, index)
    }
}

impl crate::submit::Sources for Forms {
    fn source(&self, (node, index): (NodeId, usize)) -> Option<&crate::files::Source> {
        let list = self.files.as_ref()?;
        let at = list.binary_search_by_key(&node, |(at, _)| *at).ok()?;
        Some(list.get(at)?.1.get(index)?.source())
    }
}

impl State for Forms {
    fn checked(&self, tree: &Tree, node: NodeId) -> Option<bool> {
        let document = tree.document();
        if let Some(Changed::Checked(checked)) = self.find(node) {
            return Some(checked);
        }
        let picks = self.picked.as_ref().filter(|picks| !picks.is_empty())?;
        if picks.iter().any(|p| p.node == node) {
            return Some(true);
        }
        let name = group_name(tree, node)?;
        let owner = controls::form_owner(tree, node);
        picks
            .iter()
            .any(|p| {
                p.owner == owner
                    && document.shadow_scope(p.node) == document.shadow_scope(node)
                    && group_name(tree, p.node) == Some(name)
            })
            .then_some(false)
    }

    fn typed(&self, node: NodeId) -> Option<&str> {
        let list = self.typed.as_ref()?;
        let at = list.binary_search_by_key(&node, |(at, _)| *at).ok()?;
        list.get(at).and_then(|(_, text)| text.text())
    }

    fn editing(&self, node: NodeId) -> Option<Editing> {
        self.editing
            .filter(|&(at, _)| at == node)
            .map(|(_, editing)| editing)
    }

    fn file(&self, node: NodeId, index: usize) -> Option<ChosenFile<'_>> {
        let list = self.files.as_ref()?;
        let at = list.binary_search_by_key(&node, |(at, _)| *at).ok()?;
        let file = list.get(at)?.1.get(index)?;
        Some(ChosenFile {
            name: file.name(),
            media: file.media(),
            len: file.source().len(),
            at: (node, index),
        })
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

    fn parsed(html: &str) -> Result<Tree, td_page::tree::Refusal> {
        let page = Budget::new(1 << 24).unwrap();
        Tree::parse(html, td_page::tree::Source::Markup, &page)
    }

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
        let tree = parsed("<input type=checkbox id=a><select id=b><option id=c></select>").unwrap();
        let document = tree.document();
        let (a, b, c) = (
            by_id(document, "a"),
            by_id(document, "b"),
            by_id(document, "c"),
        );
        let mut forms = Forms::default();
        assert_eq!(forms.checked(&tree, a), None);
        forms.check(&budget, a, true).unwrap();
        forms.choose(&budget, b, c).unwrap();
        assert_eq!(forms.checked(&tree, a), Some(true));
        assert_eq!(forms.chosen(document, b), Some(c));
        assert_eq!(
            (forms.chosen(document, a), forms.checked(&tree, b)),
            (None, None)
        );
        forms.check(&budget, a, false).unwrap();
        assert_eq!(forms.checked(&tree, a), Some(false), "replaced, not added");
        assert_eq!(format!("{forms:?}"), "Forms(2 changed)");
        forms.clear();
        assert_eq!(forms.checked(&tree, a), None);
    }

    #[test]
    fn radio_picks_are_scoped_to_their_own_tree() {
        use td_html::document::mutable::{Fuel, MutableDocument};
        let budget = Budget::new(8 << 20).unwrap();
        let doc = td_html::document::parse(
            "<input type=radio name=r id=l><div id=a></div><div id=b></div>\
             <div id=c><input type=radio name=r id=x></div><input type=radio name=r id=y>",
        )
        .unwrap();
        let c = by_id(&doc, "c");
        let (a, b, l, x, y) = (
            by_id(&doc, "a"),
            by_id(&doc, "b"),
            by_id(&doc, "l"),
            by_id(&doc, "x"),
            by_id(&doc, "y"),
        );
        let mut live = MutableDocument::new(doc, Default::default()).unwrap();
        let mut fuel = Fuel::new(100000);
        let first = live.create_hosted_fragment(a, &mut fuel).unwrap();
        let second = live.create_hosted_fragment(b, &mut fuel).unwrap();
        live.append_child(first, c, &mut fuel).unwrap();
        live.append_child(second, y, &mut fuel).unwrap();
        let doc = live
            .snapshot_with_fragments(&budget, &[(a, first), (b, second)], None, &mut fuel)
            .unwrap();
        let tree = Tree::from_snapshot(doc, &budget).unwrap();
        let mut forms = Forms::default();
        forms.pick(&budget, &tree, x).unwrap();
        for other in [l, y] {
            assert!(!controls::same_group(&tree, x, other));
            assert_eq!(forms.checked(&tree, other), None);
            forms.pick(&budget, &tree, other).unwrap();
            assert_eq!(forms.checked(&tree, x), Some(true));
        }
        live.append_child(first, y, &mut fuel).unwrap();
        let doc = live
            .snapshot_with_fragments(&budget, &[(a, first), (b, second)], None, &mut fuel)
            .unwrap();
        let tree = Tree::from_snapshot(doc, &budget).unwrap();
        forms.published(&tree, &tree, |_| false);
        assert_eq!(forms.checked(&tree, x), Some(false));
        assert_eq!(forms.checked(&tree, y), Some(true));
        forms.pick(&budget, &tree, x).unwrap();
        assert_eq!(forms.checked(&tree, y), Some(false));

        forms.clear();
        forms.pick(&budget, &tree, x).unwrap();
        let nested = live.create_hosted_fragment(c, &mut fuel).unwrap();
        let doc = live
            .snapshot_with_fragments(
                &budget,
                &[(a, first), (b, second), (c, nested)],
                None,
                &mut fuel,
            )
            .unwrap();
        let tree = Tree::from_snapshot(doc, &budget).unwrap();
        forms.published(&tree, &tree, |_| false);
        assert_eq!(forms.checked(&tree, l), None);
        forms.pick(&budget, &tree, l).unwrap();
        assert_eq!(forms.count(), 2);
        live.append_child(second, x, &mut fuel).unwrap();
        let doc = live
            .snapshot_with_fragments(
                &budget,
                &[(a, first), (b, second), (c, nested)],
                None,
                &mut fuel,
            )
            .unwrap();
        let tree = Tree::from_snapshot(doc, &budget).unwrap();
        forms.published(&tree, &tree, |_| false);
        assert_eq!(forms.checked(&tree, l), Some(true));
        assert_eq!(forms.checked(&tree, x), Some(true));
    }

    /// A pick is one change for its group, whatever its size: the picked
    /// radio reads checked, the others of its group cleared, one disabled
    /// or not laid among them, and a radio of another group unchanged.
    #[test]
    fn a_picked_radio_clears_its_group_in_one_change() {
        let budget = Budget::new(1 << 16).unwrap();
        let tree = parsed(
            "<input type=radio name=r id=a checked><input type=radio name=r id=b>\
             <input type=radio name=r id=c disabled checked>\
             <input type=radio name=r id=d style=display:none checked>\
             <input type=radio name=s id=e checked>",
        )
        .unwrap();
        let document = tree.document();
        let id = |name| by_id(document, name);
        let mut forms = Forms::default();
        forms.pick(&budget, &tree, id("b")).unwrap();
        let checked = |forms: &Forms, name| forms.checked(&tree, id(name));
        assert_eq!(checked(&forms, "b"), Some(true));
        for other in ["a", "c", "d"] {
            assert_eq!(checked(&forms, other), Some(false), "{other}");
        }
        assert_eq!(checked(&forms, "e"), None);
        forms.pick(&budget, &tree, id("a")).unwrap();
        assert_eq!(
            (checked(&forms, "a"), checked(&forms, "b")),
            (Some(true), Some(false))
        );
        assert_eq!(format!("{forms:?}"), "Forms(1 changed)");
    }

    #[test]
    fn past_its_budget_or_bound_a_change_is_refused_and_nothing_changed() {
        let budget = Budget::new(Budget::metadata_bytes()).unwrap();
        let tree = parsed("<p>a").unwrap();
        let document = tree.document();
        let node = document.root();
        let mut forms = Forms::default();
        assert!(forms.check(&budget, node, true).is_err());
        assert_eq!(forms.checked(&tree, node), None);
        let budget = Budget::new(1 << 20).unwrap();
        let tree = parsed(&"<i></i>".repeat(MAX_CHANGED + 1)).unwrap();
        let document = tree.document();
        let nodes: Vec<NodeId> = document.nodes().map(|(id, _)| id).collect();
        let (option, past) = (nodes[0], nodes[MAX_CHANGED]);
        let mut forms = Forms::default();
        for &select in &nodes[..MAX_CHANGED] {
            forms.choose(&budget, select, option).unwrap();
        }
        assert!(forms.choose(&budget, past, option).is_err());
        assert_eq!(forms.chosen(document, past), None);
        // A change held is still replaced; a new one, a pick among them,
        // is not made.
        assert!(forms.pick(&budget, &tree, past).is_err());
        assert_eq!(forms.checked(&tree, past), None);
        let first = nodes[0];
        forms.choose(&budget, first, past).unwrap();
        assert_eq!(forms.chosen(document, first), Some(past));
        // Kept by node: each found again after the rest went in around
        // it, the last first.
        let last = nodes[MAX_CHANGED - 1];
        assert_eq!(forms.chosen(document, last), Some(option));
    }

    /// Radios of one name in two forms, and in none, are three groups: a
    /// pick in one clears its own form's alone.
    #[test]
    fn a_pick_clears_its_own_forms_group_alone() {
        let budget = Budget::new(1 << 16).unwrap();
        let tree = parsed(
            "<form><input type=radio name=r id=a checked><input type=radio name=r id=b></form>\
             <form><input type=radio name=r id=c checked><input type=radio name=r id=d></form>\
             <input type=radio name=r id=e checked><input type=radio name=r id=f>",
        )
        .unwrap();
        let document = tree.document();
        let id = |name| by_id(document, name);
        let mut forms = Forms::default();
        forms.pick(&budget, &tree, id("b")).unwrap();
        forms.pick(&budget, &tree, id("f")).unwrap();
        let checked = |name| forms.checked(&tree, id(name));
        assert_eq!((checked("a"), checked("b")), (Some(false), Some(true)));
        assert_eq!((checked("c"), checked("d")), (None, None), "another form");
        assert_eq!((checked("e"), checked("f")), (Some(false), Some(true)));
        assert_eq!(format!("{forms:?}"), "Forms(2 changed)", "two groups");
    }

    /// A field's typed text is held, replaced whole in its one buffer,
    /// its old tail zeroed; fields typed out of order each found; a
    /// refusal past the budget changes nothing; the editing is one
    /// field's.
    #[test]
    fn a_fields_text_is_written_whole_and_its_editing_held() {
        let budget = Budget::new(1 << 18).unwrap();
        let document =
            td_html::document::parse("<input id=a><input id=b><textarea id=t></textarea>").unwrap();
        let [a, b, t] = ["a", "b", "t"].map(|id| by_id(&document, id));
        let mut forms = Forms::default();
        assert_eq!(forms.typed(a), None);
        forms
            .write(&budget, b, "second", controls::MAX_FIELD)
            .unwrap();
        forms
            .write(&budget, a, "hello", controls::MAX_FIELD)
            .unwrap();
        forms.write(&budget, a, "hi", controls::MAX_FIELD).unwrap();
        assert_eq!(
            (forms.typed(a), forms.typed(b)),
            (Some("hi"), Some("second"))
        );
        forms
            .write(&budget, a, "a longer text than before", controls::MAX_FIELD)
            .unwrap();
        assert_eq!(forms.typed(a), Some("a longer text than before"));
        // Past `MAX_FIELD`, refused and kept; a new field past the
        // budget, refused and none.
        let big = "x".repeat(controls::MAX_FIELD + 1);
        assert!(forms.write(&budget, a, &big, controls::MAX_FIELD).is_err());
        assert_eq!(forms.typed(a), Some("a longer text than before"), "kept");
        // An area's buffer holds it; one made for a field never does.
        forms.write(&budget, t, &big, controls::MAX_AREA).unwrap();
        assert_eq!(forms.typed(t), Some(big.as_str()));
        assert!(forms.write(&budget, a, &big, controls::MAX_AREA).is_err());
        assert_eq!(forms.typed(a), Some("a longer text than before"), "kept");
        let tight = Budget::new(Budget::metadata_bytes()).unwrap();
        let c = document.root();
        assert!(forms.write(&tight, c, "x", controls::MAX_FIELD).is_err());
        assert_eq!(forms.typed(c), None);
        // Rewritten shorter, what the old text held past the new is
        // zeroed in place; the buffer is the one made at first.
        let held = |forms: &Forms| {
            let list = forms.typed.as_ref().unwrap();
            let at = list.binary_search_by_key(&a, |(at, _)| *at).unwrap();
            let typed = &list[at].1;
            (typed.bytes.as_ptr(), typed.bytes.to_vec())
        };
        let (before, _) = held(&forms);
        forms.write(&budget, a, "ok", controls::MAX_FIELD).unwrap();
        let (after, bytes) = held(&forms);
        assert_eq!(before, after, "the same buffer");
        assert_eq!(&bytes[..2], b"ok");
        assert!(
            bytes[2..].iter().all(|&b| b == 0),
            "the old text's tail zeroed"
        );
        let editing = Editing {
            caret: 2,
            anchor: Some(0),
            shown: false,
        };
        forms.edit(Some((a, editing)));
        assert_eq!((forms.editing(a), forms.editing(b)), (Some(editing), None));
        forms.edit(None);
        assert_eq!(forms.editing(a), None);
        assert_eq!(format!("{forms:?}"), "Forms(3 changed)");
    }

    /// A reset lets go of each change to a control its form owns, a box,
    /// a pick, a choice, a typed text, a file input's files and the
    /// editing, and keeps another
    /// form's and those of controls in none, each still found in order.
    #[test]
    fn a_reset_lets_go_of_its_forms_changes_alone() {
        let budget = Budget::new(1 << 18).unwrap();
        let tree = parsed(
            "<input id=o1><form id=f><input type=checkbox id=c><input type=radio name=r id=r>\
             <select id=s><option id=x></select><input id=t><input type=file id=fu></form>\
             <form id=g><input type=checkbox id=gc><input type=radio name=r id=gr>\
             <input id=gt><input type=file id=gu></form><input id=o2 type=checkbox>",
        )
        .unwrap();
        let document = tree.document();
        let id = |name| by_id(document, name);
        let mut forms = Forms::default();
        forms
            .write(&budget, id("o1"), "out", controls::MAX_FIELD)
            .unwrap();
        forms.check(&budget, id("c"), true).unwrap();
        forms.pick(&budget, &tree, id("r")).unwrap();
        forms.choose(&budget, id("s"), id("x")).unwrap();
        forms
            .write(&budget, id("t"), "in", controls::MAX_FIELD)
            .unwrap();
        forms.check(&budget, id("gc"), true).unwrap();
        forms.pick(&budget, &tree, id("gr")).unwrap();
        forms
            .write(&budget, id("gt"), "kept", controls::MAX_FIELD)
            .unwrap();
        forms.check(&budget, id("o2"), true).unwrap();
        for input in ["fu", "gu"] {
            let mut files = Files::new(&budget).unwrap();
            files
                .add(&budget, "a.txt", crate::files::tests::holding(b"x"))
                .unwrap();
            forms.choose_files(&budget, id(input), files).unwrap();
        }
        let editing = Editing {
            caret: 0,
            anchor: None,
            shown: false,
        };
        forms.edit(Some((id("t"), editing)));
        forms.reset(&tree, id("f"));
        assert_eq!(forms.checked(&tree, id("c")), None);
        assert_eq!(forms.checked(&tree, id("r")), None);
        assert_eq!(forms.chosen(document, id("s")), None);
        assert_eq!(forms.typed(id("t")), None);
        assert_eq!(forms.editing(id("t")), None);
        assert_eq!(forms.typed(id("o1")), Some("out"));
        assert_eq!(forms.checked(&tree, id("gc")), Some(true));
        assert_eq!(forms.checked(&tree, id("gr")), Some(true));
        assert_eq!(forms.typed(id("gt")), Some("kept"));
        assert_eq!(forms.checked(&tree, id("o2")), Some(true));
        // Its file input's files let go (zeroed as they drop); another
        // form's kept.
        assert!(forms.file(id("fu"), 0).is_none());
        assert_eq!(forms.file(id("gu"), 0).map(|f| f.name), Some("a.txt"));
        assert_eq!(format!("{forms:?}"), "Forms(6 changed)");
        // The editing of a field another form owns is kept.
        forms.edit(Some((id("gt"), editing)));
        forms.reset(&tree, id("f"));
        assert_eq!(forms.editing(id("gt")), Some(editing));
    }

    /// A `form` attribute places a control in the form it names: a reset
    /// of that form reaches it wherever it lies, and a reset of the form
    /// it lies in does not; its radio is in the named form's group.
    #[test]
    fn a_form_attribute_places_a_control_for_reset_and_groups() {
        let budget = Budget::new(1 << 18).unwrap();
        let tree = parsed(
            "<form id=f><input id=away form=g><input type=radio name=r id=r1 checked></form>\
             <form id=g><input id=in></form><input id=named form=f>\
             <input type=radio name=r id=r2 form=f>",
        )
        .unwrap();
        let document = tree.document();
        let id = |name| by_id(document, name);
        let mut forms = Forms::default();
        for field in ["away", "in", "named"] {
            forms
                .write(&budget, id(field), field, controls::MAX_FIELD)
                .unwrap();
        }
        forms.pick(&budget, &tree, id("r2")).unwrap();
        assert_eq!(forms.checked(&tree, id("r1")), Some(false), "one group");
        forms.reset(&tree, id("f"));
        assert_eq!(forms.typed(id("named")), None);
        assert_eq!(forms.checked(&tree, id("r1")), None);
        assert_eq!(forms.typed(id("away")), Some("away"));
        forms.reset(&tree, id("g"));
        assert_eq!(
            (forms.typed(id("away")), forms.typed(id("in"))),
            (None, None)
        );
    }

    /// `keep` keeps what it is asked to, in order, from any place.
    #[test]
    fn keep_keeps_in_order() {
        let budget = Budget::new(1 << 12).unwrap();
        for mask in 0u32..64 {
            let mut list = BudgetVec::new(&budget).unwrap();
            for n in 0..6u32 {
                list.try_push(n).unwrap();
            }
            keep(&mut list, |&n| mask & (1 << n) != 0);
            let want: Vec<u32> = (0..6).filter(|n| mask & (1 << n) != 0).collect();
            assert_eq!(list.as_slice(), want.as_slice(), "{mask:b}");
        }
    }

    /// Changes made out of node order are each found.
    #[test]
    fn changes_made_out_of_order_are_each_found() {
        let budget = Budget::new(1 << 16).unwrap();
        let tree = parsed(&"<i></i>".repeat(8)).unwrap();
        let document = tree.document();
        let nodes: Vec<NodeId> = document.nodes().map(|(id, _)| id).collect();
        let mut forms = Forms::default();
        for (at, &node) in nodes.iter().enumerate().rev().step_by(2) {
            forms.check(&budget, node, at % 3 == 0).unwrap();
        }
        for (at, &node) in nodes.iter().enumerate().step_by(2) {
            forms.check(&budget, node, at % 3 == 0).unwrap();
        }
        for (at, &node) in nodes.iter().enumerate() {
            assert_eq!(forms.checked(&tree, node), Some(at % 3 == 0), "{at}");
        }
    }
}
