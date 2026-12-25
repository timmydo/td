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
    eligible: bool,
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
/// An HTML projection. Foreign subtrees and template fragments are excluded,
/// but for an inline drawing: an SVG `svg` whose parent is projected is a
/// leaf of it, its own subtree excluded. Structural selectors, including
/// :empty, observe this projection. Navigation is indexed once so
/// comments/text never make CSS callbacks scan.
pub struct HtmlTree<'d> {
    document: &'d Document,
    links: BudgetVec<Links>,
    order: BudgetVec<NodeId>,
    /// The last element without a projected parent.
    last_top: Option<NodeId>,
    state: &'d dyn StateProvider,
    scope: Option<NodeId>,
    descendants: core::ops::Range<usize>,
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
        Self::index(document, state, budget, document.root(), None, &mut || {
            false
        })
    }
    /// Borrow the live tree for one query. Retain the receiver's context,
    /// even after detachment. A cancelled build returns Error::Work.
    pub fn for_query(
        live: &'d MutableDocument,
        receiver: NodeId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Self, Error> {
        Self::for_query_with_state(live, receiver, &NO_STATE, cancelled)
    }
    /// As for_query with interaction state stable throughout the borrow.
    pub fn for_query_with_state(
        live: &'d MutableDocument,
        receiver: NodeId,
        state: &'d dyn StateProvider,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Self, Error> {
        let document = live.document();
        let scope = match document.node(receiver).ok_or(Error::InvalidTree)?.kind() {
            NodeKind::Document | NodeKind::DocumentFragment => None,
            NodeKind::Element(_) => Some(receiver),
            _ => return Err(Error::InvalidTree),
        };
        let mut root = receiver;
        let mut left = td_html::html5::MAX_DEPTH;
        while let Some(parent) = document.node(root).ok_or(Error::InvalidTree)?.parent() {
            left = left.checked_sub(1).ok_or(Error::InvalidTree)?;
            root = parent;
        }
        Self::index(document, state, document.budget(), root, scope, cancelled)
    }
    fn index(
        document: &'d Document,
        state: &'d dyn StateProvider,
        budget: &Budget,
        root: NodeId,
        scope: Option<NodeId>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Self, Error> {
        check_size(document.len())?;
        let mut tree = Self {
            document,
            links: BudgetVec::filled(budget, document.len(), Links::default())?,
            order: td_alloc::BudgetVec::with_capacity(budget, document.len())?,
            last_top: None,
            state,
            scope,
            descendants: 0..0,
        };
        let mut work = Work {
            left: MAX_INDEX_WORK,
            cancelled,
        };
        let start = document.node(root).ok_or(Error::InvalidTree)?;
        let mut next = match start.kind() {
            NodeKind::Document => start.first_child(),
            NodeKind::Element(_) => Some(root),
            NodeKind::DocumentFragment => {
                // An ordinary fragment may be observable after conversion.
                // Exclude the separate tree hosted by a template.
                for (i, (_, node)) in document.nodes().enumerate() {
                    if i.is_multiple_of(1024) && (work.cancelled)() {
                        return Err(Error::Work);
                    }
                    if node.element().and_then(|e| e.template_contents) == Some(root) {
                        return Ok(tree);
                    }
                }
                start.first_child()
            }
            _ => return Err(Error::InvalidTree),
        };
        while let Some(id) = next {
            work.step()?;
            let n = document.node(id).ok_or(Error::InvalidTree)?;
            let mut descend = true;
            let parent = n
                .parent()
                .filter(|p| tree.links.get(p.index()).is_some_and(|l| l.eligible));
            // The walk enters only the root and projected elements'
            // children, so an element reached has a projected parent but
            // for the root.
            match n.kind() {
                NodeKind::Element(e) if e.namespace == Namespace::Html || drawing(e) => {
                    let previous = if let Some(parent) = parent {
                        tree.links.get(parent.index()).and_then(|l| l.last)
                    } else {
                        core::mem::replace(&mut tree.last_top, Some(id))
                    };
                    let link = tree.links.get_mut(id.index()).ok_or(Error::InvalidTree)?;
                    link.eligible = true;
                    link.parent = parent;
                    link.previous = previous;
                    if let Some(previous) = previous {
                        tree.links
                            .get_mut(previous.index())
                            .ok_or(Error::InvalidTree)?
                            .next = Some(id);
                    }
                    if let Some(parent) = parent {
                        let link = tree
                            .links
                            .get_mut(parent.index())
                            .ok_or(Error::InvalidTree)?;
                        if link.first.is_none() {
                            link.first = Some(id);
                        }
                        link.last = Some(id);
                    }
                    tree.order
                        .push_within_capacity(id)
                        .map_err(|_| Error::InvalidTree)?;
                    if scope == Some(id) {
                        tree.descendants.start = tree.order.len();
                    }
                    // A drawing is a leaf: what it holds counts only
                    // against `:empty`.
                    if e.namespace != Namespace::Html {
                        descend = false;
                        let (text, element) = holds(document, n, &mut work)?;
                        let link = tree.links.get_mut(id.index()).ok_or(Error::InvalidTree)?;
                        link.text = text;
                        link.holds = element;
                    }
                }
                NodeKind::Element(_) => descend = false,
                NodeKind::Text(s) if !s.is_empty() => {
                    if let Some(parent) = n.parent() {
                        let l = tree
                            .links
                            .get_mut(parent.index())
                            .ok_or(Error::InvalidTree)?;
                        if l.eligible {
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
                if scope == Some(current)
                    && tree
                        .links
                        .get(current.index())
                        .is_some_and(|link| link.eligible)
                {
                    tree.descendants.end = tree.order.len();
                }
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
        if scope.is_none() {
            tree.descendants.end = tree.order.len();
        }
        tree.place(&mut work)?;
        Ok(tree)
    }
    /// Places every element among its siblings.
    fn place(&mut self, work: &mut Work<'_>) -> Result<(), Error> {
        self.place_siblings(self.order.first().copied(), work)?;
        for at in 0..self.order.len() {
            let parent = self.order.get(at).ok_or(Error::InvalidTree)?.index();
            let first = self.links.get(parent).ok_or(Error::InvalidTree)?.first;
            self.place_siblings(first, work)?;
        }
        Ok(())
    }
    /// Places `first` and the siblings after it, visiting each twice: a
    /// place from the last needs the count of its type.
    fn place_siblings(&mut self, first: Option<NodeId>, work: &mut Work<'_>) -> Result<(), Error> {
        let mut types = [("", 0u32); MAX_PLACED_TYPES];
        let mut place = 0;
        let mut next = first;
        let document = self.document;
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
    /// Projected strict descendants of the query receiver in tree order.
    pub fn candidates(&self) -> impl Iterator<Item = ElementRef<'_, 'd>> {
        self.order
            .get(self.descendants.start..self.descendants.end)
            .unwrap_or_default()
            .iter()
            .filter_map(|id| self.element(*id))
    }
    pub fn document(&self) -> &'d Document {
        self.document
    }
    pub fn len(&self) -> usize {
        self.order.len()
    }
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
    pub fn index_bytes(&self) -> usize {
        self.links.capacity() * core::mem::size_of::<Links>()
            + self.order.capacity() * core::mem::size_of::<NodeId>()
    }
    pub fn element(&self, id: NodeId) -> Option<ElementRef<'_, 'd>> {
        if !self.links.get(id.index())?.eligible {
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
        self.order.iter().filter_map(|id| self.element(*id))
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
        self.tree
            .element(self.tree.links.get(self.id.index())?.parent?)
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
        self.tree
            .element(self.tree.links.get(self.id.index())?.previous?)
    }
    fn next_sibling(&self) -> Option<Self> {
        self.tree
            .element(self.tree.links.get(self.id.index())?.next?)
    }
    fn place(&self, reverse: bool, of_type: bool) -> Option<u32> {
        let links = &self.tree.links;
        let link = links.get(self.id.index())?;
        let place = match (of_type, reverse) {
            (false, false) => link.place,
            (false, true) => {
                let last = match link.parent {
                    Some(parent) => links.get(parent.index())?.last?,
                    None => self.tree.last_top?,
                };
                links.get(last.index())?.place.checked_sub(link.place)? + 1
            }
            (true, false) => link.typed,
            (true, true) => link.typed_back,
        };
        (place != 0).then_some(place)
    }
    fn first_child(&self) -> Option<Self> {
        self.tree
            .element(self.tree.links.get(self.id.index())?.first?)
    }
    fn has_text(&self) -> bool {
        self.tree.links.get(self.id.index()).is_some_and(|l| l.text)
    }
    fn empty(&self) -> bool {
        self.first_child().is_none()
            && !self
                .tree
                .links
                .get(self.id.index())
                .is_some_and(|l| l.text || l.holds)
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
