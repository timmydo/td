//! HTML selector navigation over a borrowed td-html document.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
use td_alloc::{Budget, BudgetError, BudgetVec};
use td_css::selectors::{Element, State};
use td_html::document::mutable::MutableDocument;
use td_html::document::{AttributeNamespace, Document, Namespace, NodeId, NodeKind};
pub const MAX_INDEX_NODES: usize = td_html::html5::MAX_NODES;
pub const MAX_INDEX_WORK: usize = MAX_INDEX_NODES * 4;
/// Element types one parent's children are placed among. Children of any
/// others have no known place among their type.
const MAX_PLACED_TYPES: usize = 16;
/// The marks of the document's tree, and of the one beside it.
const DOCUMENT: u8 = 1;
const DETACHED: u8 = 2;
/// Maximum index payload, excluding allocator metadata and the borrowed tree.
pub const MAX_INDEX_BYTES: usize =
    MAX_INDEX_NODES * (core::mem::size_of::<Links>() + core::mem::size_of::<NodeId>());
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Nodes,
    Work,
    InvalidTree,
    Memory(BudgetError),
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "HTML selector index refused: {self:?}")
    }
}
impl core::error::Error for Error {}
impl From<BudgetError> for Error {
    fn from(value: BudgetError) -> Self {
        Self::Memory(value)
    }
}
/// Stable for a matching operation. The caller owns focus, hover propagation
/// and checked/selected semantics. Browsing history has no query.
pub trait StateProvider {
    fn state(&self, node: NodeId, state: State) -> bool;

    /// Script queries can withhold private input defaults.
    fn input_value_visible(&self, _node: NodeId) -> bool {
        true
    }

    /// The native disclosure state. None keeps the parsed attribute.
    fn details_open(&self, _node: NodeId) -> Option<bool> {
        None
    }

    /// The summary exempt from a closed disclosure's box suppression.
    fn summary(&self, _node: NodeId) -> bool {
        false
    }
}
struct NoState;
impl StateProvider for NoState {
    fn state(&self, _node: NodeId, _state: State) -> bool {
        false
    }
}
static NO_STATE: NoState = NoState;
#[derive(Clone, Copy, Default)]
struct Links {
    parent: Option<NodeId>,
    previous: Option<NodeId>,
    next: Option<NodeId>,
    first: Option<NodeId>,
    last: Option<NodeId>,
    /// Its place among its siblings, and among those of its type from the
    /// first and from the last, or zero, not known.
    place: u32,
    typed: u32,
    typed_back: u32,
    /// The `Tree::mark` of the one it is linked in, or zero, none.
    mark: u8,
    text: bool,
    /// A drawing, a leaf, holds an element: not `:empty`.
    holds: bool,
}
struct Work<'a> {
    left: usize,
    cancelled: &'a mut dyn FnMut() -> bool,
}
impl Work<'_> {
    fn step(&mut self) -> Result<(), Error> {
        if self.left.is_multiple_of(1024) && (self.cancelled)() {
            return Err(Error::Work);
        }
        self.left = self.left.checked_sub(1).ok_or(Error::Work)?;
        Ok(())
    }
}
fn check_size(nodes: usize) -> Result<(), Error> {
    if nodes > MAX_INDEX_NODES {
        Err(Error::Nodes)
    } else {
        Ok(())
    }
}
/// Trees' elements linked: `links` by slot, each slot in at most one of
/// the trees, and `order` a tree after another, each in its own order.
struct Index {
    links: BudgetVec<Links>,
    order: BudgetVec<NodeId>,
}
/// One tree in an `Index`; by default none, of no elements.
#[derive(Clone, Copy, Default)]
struct Tree {
    mark: u8,
    start: usize,
    end: usize,
    /// The last element without a projected parent.
    last_top: Option<NodeId>,
}
impl Index {
    fn new(budget: &Budget, slots: usize) -> Result<Self, Error> {
        check_size(slots)?;
        Ok(Self {
            links: BudgetVec::filled(budget, slots, Links::default())?,
            order: td_alloc::BudgetVec::with_capacity(budget, slots)?,
        })
    }
    fn bytes(&self) -> usize {
        self.links.capacity() * core::mem::size_of::<Links>()
            + self.order.capacity() * core::mem::size_of::<NodeId>()
    }
    /// Forgets the elements past the first `kept` of `order`.
    fn truncate(&mut self, kept: usize) {
        for id in self.order.get(kept..).unwrap_or_default() {
            if let Some(link) = self.links.get_mut(id.index()) {
                *link = Links::default();
            }
        }
        self.order.truncate(kept);
    }
    /// Room for `slots` nodes.
    fn grow(&mut self, slots: usize) -> Result<(), Error> {
        check_size(slots)?;
        let more = slots.saturating_sub(self.links.len());
        BudgetVec::try_reserve(&mut self.links, more)?;
        while self.links.len() < slots {
            self.links
                .push_within_capacity(Links::default())
                .map_err(|_| Error::InvalidTree)?;
        }
        let more = slots.saturating_sub(self.order.len());
        Ok(BudgetVec::try_reserve(&mut self.order, more)?)
    }
    /// Links the elements of the tree at `root`, none of them linked yet.
    fn add(
        &mut self,
        document: &Document,
        mark: u8,
        root: NodeId,
        work: &mut Work<'_>,
    ) -> Result<Tree, Error> {
        let mut tree = Tree {
            mark,
            start: self.order.len(),
            end: self.order.len(),
            last_top: None,
        };
        let start = document.node(root).ok_or(Error::InvalidTree)?;
        let mut next = match start.kind() {
            NodeKind::Document | NodeKind::DocumentFragment => start.first_child(),
            NodeKind::Element(_) => Some(root),
            _ => return Err(Error::InvalidTree),
        };
        while let Some(id) = next {
            work.step()?;
            let n = document.node(id).ok_or(Error::InvalidTree)?;
            let mut descend = true;
            let parent = n
                .parent()
                .filter(|p| self.links.get(p.index()).is_some_and(|l| l.mark == mark));
            // The walk enters only the root and projected elements'
            // children, so an element reached has a projected parent but
            // for the root.
            match n.kind() {
                NodeKind::Element(e) if e.namespace == Namespace::Html || drawing(e) => {
                    let previous = if let Some(parent) = parent {
                        self.links.get(parent.index()).and_then(|l| l.last)
                    } else {
                        core::mem::replace(&mut tree.last_top, Some(id))
                    };
                    let link = self.links.get_mut(id.index()).ok_or(Error::InvalidTree)?;
                    link.mark = mark;
                    link.parent = parent;
                    link.previous = previous;
                    self.order
                        .push_within_capacity(id)
                        .map_err(|_| Error::InvalidTree)?;
                    if let Some(previous) = previous {
                        self.links
                            .get_mut(previous.index())
                            .ok_or(Error::InvalidTree)?
                            .next = Some(id);
                    }
                    if let Some(parent) = parent {
                        let link = self
                            .links
                            .get_mut(parent.index())
                            .ok_or(Error::InvalidTree)?;
                        if link.first.is_none() {
                            link.first = Some(id);
                        }
                        link.last = Some(id);
                    }
                    // A drawing is a leaf: what it holds counts only
                    // against `:empty`.
                    if e.namespace != Namespace::Html {
                        descend = false;
                        let (text, element) = holds(document, n, work)?;
                        let link = self.links.get_mut(id.index()).ok_or(Error::InvalidTree)?;
                        link.text = text;
                        link.holds = element;
                    }
                }
                NodeKind::Element(_) => descend = false,
                NodeKind::Text(s) if !s.is_empty() => {
                    if let Some(parent) = n.parent() {
                        let l = self
                            .links
                            .get_mut(parent.index())
                            .ok_or(Error::InvalidTree)?;
                        if l.mark == mark {
                            l.text = true;
                        }
                    }
                }
                _ => {}
            }
            if descend {
                if let Some(child) = n.first_child() {
                    next = Some(child);
                    continue;
                }
            }
            let mut current = id;
            loop {
                let node = document.node(current).ok_or(Error::InvalidTree)?;
                if let Some(sibling) = node.next_sibling() {
                    next = Some(sibling);
                    break;
                }
                match node.parent() {
                    Some(parent) if parent != root || start.element().is_some() => {
                        work.step()?;
                        current = parent;
                    }
                    _ => {
                        next = None;
                        break;
                    }
                }
            }
        }
        tree.end = self.order.len();
        self.place_siblings(document, self.order.get(tree.start).copied(), work)?;
        for at in tree.start..tree.end {
            let parent = self.order.get(at).ok_or(Error::InvalidTree)?.index();
            let first = self.links.get(parent).ok_or(Error::InvalidTree)?.first;
            self.place_siblings(document, first, work)?;
        }
        Ok(tree)
    }
    /// Places `first` and the siblings after it, visiting each twice: a
    /// place from the last needs the count of its type.
    fn place_siblings(
        &mut self,
        document: &Document,
        first: Option<NodeId>,
        work: &mut Work<'_>,
    ) -> Result<(), Error> {
        let mut types = [("", 0u32); MAX_PLACED_TYPES];
        let mut place = 0;
        let mut next = first;
        while let Some(id) = next {
            work.step()?;
            place += 1;
            let element = document.node(id).and_then(|n| n.element());
            let tag = element.ok_or(Error::InvalidTree)?.name.as_str();
            let known = types
                .iter_mut()
                .enumerate()
                .find(|(_, (name, count))| *count == 0 || name.eq_ignore_ascii_case(tag));
            let link = self.links.get_mut(id.index()).ok_or(Error::InvalidTree)?;
            link.place = place;
            if let Some((at, (name, count))) = known {
                *name = tag;
                *count += 1;
                link.typed = *count;
                // Which type, until its count is known.
                link.typed_back = at as u32;
            }
            next = link.next;
        }
        next = first;
        while let Some(id) = next {
            work.step()?;
            let link = self.links.get_mut(id.index()).ok_or(Error::InvalidTree)?;
            if link.typed != 0 {
                let (_, count) = types
                    .get(link.typed_back as usize)
                    .ok_or(Error::InvalidTree)?;
                link.typed_back = count - link.typed + 1;
            }
            next = link.next;
        }
        Ok(())
    }
    /// The element after `id` in tree order among `scope`'s descendants.
    fn after(&self, id: NodeId, scope: NodeId) -> Option<NodeId> {
        let link = self.links.get(id.index())?;
        if link.first.is_some() {
            return link.first;
        }
        let mut at = id;
        while at != scope {
            let link = self.links.get(at.index())?;
            if link.next.is_some() {
                return link.next;
            }
            at = link.parent?;
        }
        None
    }
}
/// A live document's index, kept from one query to the next. The nodes it
/// reads are watched (td-html's `MutableDocument::watch`), so it is
/// `current` until an edit changes what it holds; attributes it reads live.
pub struct LiveIndex {
    index: Index,
    document: Tree,
}
impl LiveIndex {
    /// Indexes the document's tree and watches its nodes, giving the steps
    /// that took. A cancelled build returns Error::Work and keeps nothing.
    pub fn new(
        live: &mut MutableDocument,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(Self, usize), Error> {
        let slots = live.document().len();
        live.unwatch();
        let mut work = Work {
            left: MAX_INDEX_WORK,
            cancelled,
        };
        let mut index = Index::new(live.budget(), slots)?;
        let document = index.add(live.document(), DOCUMENT, live.root(), &mut work)?;
        for &id in core::iter::once(&live.root()).chain(index.order.iter()) {
            live.watch(id).map_err(|_| Error::InvalidTree)?;
        }
        let steps = 2 * slots + index.order.len() + MAX_INDEX_WORK - work.left;
        Ok((Self { index, document }, steps))
    }
    /// Whether no edit has changed the document's tree since.
    pub fn current(&self, live: &MutableDocument) -> bool {
        !live.watched_edit()
    }
    pub fn bytes(&self) -> usize {
        self.index.bytes()
    }
    /// The document's elements in tree order.
    pub fn elements(&self) -> &[NodeId] {
        self.index
            .order
            .get(self.document.start..self.document.end)
            .unwrap_or_default()
    }
    /// Forgets the last query's detached tree, giving the steps it took.
    fn settle(&mut self) -> usize {
        let steps = self.index.order.len() - self.document.end;
        self.index.truncate(self.document.end);
        steps
    }
    /// Whether `id` is one of them.
    pub fn contains(&mut self, id: NodeId) -> bool {
        self.settle();
        let link = self.index.links.get(id.index());
        link.is_some_and(|l| l.mark == DOCUMENT)
    }
    /// The live tree of `receiver`, the document's or a detached one, for
    /// one query with interaction state stable throughout the borrow, and
    /// the steps it took: a detached tree is indexed beside the
    /// document's until the next query. The index must be `current`.
    pub fn query<'q>(
        &'q mut self,
        live: &'q MutableDocument,
        receiver: NodeId,
        state: &'q dyn StateProvider,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(HtmlTree<'q>, usize), Error> {
        let document = live.document();
        let mut steps = self.settle();
        let scope = match document.node(receiver).ok_or(Error::InvalidTree)?.kind() {
            NodeKind::Document | NodeKind::DocumentFragment => None,
            NodeKind::Element(_) => Some(receiver),
            _ => return Err(Error::InvalidTree),
        };
        let mut root = receiver;
        if self.contains(receiver) {
            root = document.root();
        }
        let mut left = td_html::html5::MAX_DEPTH;
        while let Some(parent) = document.node(root).ok_or(Error::InvalidTree)?.parent() {
            left = left.checked_sub(1).ok_or(Error::InvalidTree)?;
            steps += 1;
            root = parent;
        }
        let tree = if root == document.root() {
            self.document
        } else {
            steps += document.len().saturating_sub(self.index.links.len());
            self.index.grow(document.len())?;
            let mut work = Work {
                left: MAX_INDEX_WORK,
                cancelled,
            };
            let tree = self.index.add(document, DETACHED, root, &mut work)?;
            steps += MAX_INDEX_WORK - work.left;
            tree
        };
        let tree = HtmlTree {
            document,
            index: Held::Kept(&self.index),
            tree,
            state,
            scope,
        };
        Ok((tree, steps))
    }
}
enum Held<'d> {
    Own(Index),
    Kept(&'d Index),
}
/// An HTML projection within a single tree, never through a template to
/// its contents. Foreign subtrees are excluded except for an inline SVG
/// drawing as a leaf. Structural selectors, including
/// :empty, observe this projection. Navigation is indexed once so
/// comments/text never make CSS callbacks scan.
pub struct HtmlTree<'d> {
    document: &'d Document,
    index: Held<'d>,
    tree: Tree,
    state: &'d dyn StateProvider,
    scope: Option<NodeId>,
}
impl<'d> HtmlTree<'d> {
    pub fn new(document: &'d Document) -> Result<Self, Error> {
        Self::with_state(document, &NO_STATE)
    }
    pub fn with_state(document: &'d Document, state: &'d dyn StateProvider) -> Result<Self, Error> {
        Self::with_state_and_budget(document, state, document.budget())
    }
    /// Allocate the index from a caller-selected page budget.
    pub fn with_budget(document: &'d Document, budget: &Budget) -> Result<Self, Error> {
        Self::with_state_and_budget(document, &NO_STATE, budget)
    }
    pub fn with_state_and_budget(
        document: &'d Document,
        state: &'d dyn StateProvider,
        budget: &Budget,
    ) -> Result<Self, Error> {
        let mut index = Index::new(budget, document.len())?;
        let mut work = Work {
            left: MAX_INDEX_WORK,
            cancelled: &mut || false,
        };
        let tree = index.add(document, DOCUMENT, document.root(), &mut work)?;
        Ok(Self {
            document,
            index: Held::Own(index),
            tree,
            state,
            scope: None,
        })
    }
    #[inline]
    fn index(&self) -> &Index {
        match &self.index {
            Held::Own(index) => index,
            Held::Kept(index) => index,
        }
    }
    #[inline]
    fn links(&self, id: NodeId) -> Option<&Links> {
        self.index().links.get(id.index())
    }
    fn order(&self) -> &[NodeId] {
        self.index()
            .order
            .get(self.tree.start..self.tree.end)
            .unwrap_or_default()
    }
    /// Projected strict descendants of the query receiver in tree order.
    pub fn candidates(&self) -> impl Iterator<Item = ElementRef<'_, 'd>> {
        let index = self.index();
        let (whole, within) = match self.scope {
            None => (self.order(), None),
            Some(scope) => {
                let first = self.links(scope).and_then(|l| l.first);
                let walk = core::iter::successors(first, move |&id| index.after(id, scope));
                (Default::default(), Some(walk))
            }
        };
        whole
            .iter()
            .copied()
            .chain(within.into_iter().flatten())
            .filter_map(|id| self.element(id))
    }
    pub fn document(&self) -> &'d Document {
        self.document
    }
    pub fn len(&self) -> usize {
        self.order().len()
    }
    pub fn is_empty(&self) -> bool {
        self.order().is_empty()
    }
    pub fn index_bytes(&self) -> usize {
        self.index().bytes()
    }
    /// `id`, where it is an element of this tree: a kept index holds
    /// another's beside it.
    pub fn element(&self, id: NodeId) -> Option<ElementRef<'_, 'd>> {
        let mark = self.links(id)?.mark;
        if mark == 0 || mark != self.tree.mark {
            return None;
        }
        Some(ElementRef {
            tree: self,
            id,
            element: self.document.node(id)?.element()?,
        })
    }
    /// Actual document order, not arena allocation order after HTML repair.
    pub fn elements(&self) -> impl Iterator<Item = ElementRef<'_, 'd>> {
        self.order().iter().filter_map(|id| self.element(*id))
    }
}
#[derive(Clone, Copy)]
pub struct ElementRef<'t, 'd> {
    tree: &'t HtmlTree<'d>,
    id: NodeId,
    element: &'d td_html::document::Element,
}
impl ElementRef<'_, '_> {
    pub fn node_id(&self) -> NodeId {
        self.id
    }
}
impl<'t, 'd> Element for ElementRef<'t, 'd> {
    fn tag_name(&self) -> &str {
        &self.element.name
    }
    fn attribute(&self, name: &str) -> Option<&str> {
        if self.element.namespace != Namespace::Html {
            return self.element.attribute(name);
        }
        if self.element.name == "input"
            && name.eq_ignore_ascii_case("value")
            && !self.tree.state.input_value_visible(self.id)
        {
            return None;
        }
        if self.element.name == "details" && name.eq_ignore_ascii_case("open") {
            if let Some(open) = self.tree.state.details_open(self.id) {
                return open.then_some("");
            }
        }
        // An HTML element's names are lowercase as td-html reads them.
        self.element
            .attributes
            .iter()
            .find(|a| a.namespace == AttributeNamespace::None && a.name.eq_ignore_ascii_case(name))
            .map(|a| a.value.as_str())
    }
    fn class_key(&self) -> Option<usize> {
        Some(self.id.index())
    }
    #[inline]
    fn attribute_count(&self) -> usize {
        self.element.attributes.len()
    }
    #[inline]
    fn link_attribute_count(&self) -> usize {
        if link_element(self.element) {
            self.element.attributes.len()
        } else {
            0
        }
    }
    fn parent(&self) -> Option<Self> {
        self.tree.element(self.tree.links(self.id)?.parent?)
    }
    fn is_root(&self) -> bool {
        let doc = self.tree.document;
        doc.node(self.id)
            .is_some_and(|node| node.parent() == Some(doc.root()))
    }
    fn is_scope(&self) -> bool {
        self.tree
            .scope
            .map_or_else(|| self.is_root(), |id| self.id == id)
    }
    fn previous_sibling(&self) -> Option<Self> {
        self.tree.element(self.tree.links(self.id)?.previous?)
    }
    fn next_sibling(&self) -> Option<Self> {
        self.tree.element(self.tree.links(self.id)?.next?)
    }
    fn place(&self, reverse: bool, of_type: bool) -> Option<u32> {
        let links = &self.tree.index().links;
        let link = links.get(self.id.index())?;
        let place = match (of_type, reverse) {
            (false, false) => link.place,
            (false, true) => {
                let last = match link.parent {
                    Some(parent) => links.get(parent.index())?.last?,
                    None => self.tree.tree.last_top?,
                };
                links.get(last.index())?.place.checked_sub(link.place)? + 1
            }
            (true, false) => link.typed,
            (true, true) => link.typed_back,
        };
        (place != 0).then_some(place)
    }
    fn first_child(&self) -> Option<Self> {
        self.tree.element(self.tree.links(self.id)?.first?)
    }
    fn has_text(&self) -> bool {
        self.tree.links(self.id).is_some_and(|l| l.text)
    }
    fn empty(&self) -> bool {
        self.first_child().is_none() && !self.tree.links(self.id).is_some_and(|l| l.text || l.holds)
    }
    fn is_link(&self) -> bool {
        link_element(self.element) && self.element.attribute("href").is_some()
    }
    fn state(&self, state: State) -> bool {
        self.tree.state.state(self.id, state)
    }
    /// An HTML `button` is laid as an inline-block where it computes
    /// inline (HTML §15.5.3).
    fn inline_as_block(&self) -> bool {
        self.element.namespace == Namespace::Html
            && (self.element.name.as_str() == "button" || self.tree.state.summary(self.id))
    }
}
/// A cheap negative membership test before building a layout snapshot.
/// Hosted fragments can still be projected by the snapshot, so leave
/// their membership to the host.
pub fn may_project(document: &Document, element: NodeId, mut visit: impl FnMut()) -> bool {
    let mut at = element;
    while let Some(node) = document.node(at) {
        visit();
        match node.kind() {
            NodeKind::Document | NodeKind::DocumentFragment => return at != element,
            NodeKind::Element(e)
                if e.namespace == Namespace::Html || (at == element && drawing(e)) => {}
            _ => return false,
        }
        let Some(parent) = node.parent() else {
            return false;
        };
        at = parent;
    }
    false
}

/// Whether `e`, reached by the walk, is an inline drawing.
fn drawing(e: &td_html::document::Element) -> bool {
    e.namespace == Namespace::Svg && e.name.as_str() == "svg"
}
/// Whether `n` has a nonempty text child, and an element child, each
/// child looked at a step of `work`.
fn holds(
    document: &Document,
    n: &td_html::document::Node,
    work: &mut Work<'_>,
) -> Result<(bool, bool), Error> {
    let (mut text, mut element) = (false, false);
    let mut child = n.first_child();
    while let Some(id) = child {
        if text && element {
            break;
        }
        work.step()?;
        let node = document.node(id).ok_or(Error::InvalidTree)?;
        match node.kind() {
            NodeKind::Element(_) => element = true,
            NodeKind::Text(s) if !s.is_empty() => text = true,
            _ => {}
        }
        child = node.next_sibling();
    }
    Ok((text, element))
}
/// Only these look for `href`.
#[inline]
fn link_element(element: &td_html::document::Element) -> bool {
    matches!(element.name.as_str(), "a" | "area")
}
#[cfg(test)]
mod tests;
