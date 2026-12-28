use td_alloc::{BudgetShared, BudgetString, BudgetVec};
// Arena-indexed HTML documents. Parsing never invokes scripts or I/O; the
// mutable document edits one as the DOM does (td-html/DESIGN.md).
use crate::html5::{self, ParseError, ParseLimits, Token, Tokenizer};
use core::num::NonZeroU32;
mod builder;
mod modes;
mod snapshot;
mod tables;
use modes::ws;
mod foreign;
pub use foreign::svg_tag_round_trips;
mod formatting;
pub mod mutable;

// An id packs a slot index under its slot's generation, so it stays four
// bytes and a parse's ids, all generation 0, are the index plus one.
const INDEX_BITS: u32 = 18;
const INDEX_MASK: u32 = (1 << INDEX_BITS) - 1;
const _: () = assert!(html5::MAX_NODES <= 1 << INDEX_BITS);
/// The last generation a slot takes; one more would not fit the id, so a
/// slot freed at it is retired instead.
pub const MAX_GENERATION: u16 = (1 << (32 - INDEX_BITS)) - 2;
// A slot's generation word: the generation, and whether the slot holds no
// node (vacant) and will never hold one again (retired).
const GENERATION_MASK: u16 = 0x3fff;
const VACANT: u16 = 0x8000;
const RETIRED: u16 = 0x4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(NonZeroU32);
impl NodeId {
    fn new(index: usize) -> Result<Self, ParseError> {
        Self::from_parts(index, 0).ok_or(ParseError::Nodes)
    }
    fn from_parts(index: usize, generation: u16) -> Option<Self> {
        let index = u32::try_from(index).ok().filter(|i| *i <= INDEX_MASK)?;
        if generation > MAX_GENERATION {
            return None;
        }
        let raw = (u32::from(generation) << INDEX_BITS) | index;
        raw.checked_add(1).and_then(NonZeroU32::new).map(Self)
    }
    pub fn index(self) -> usize {
        ((self.0.get() - 1) & INDEX_MASK) as usize
    }
    /// The generation of the slot this id was made for: 0 for a parse's.
    pub fn generation(self) -> u16 {
        ((self.0.get() - 1) >> INDEX_BITS) as u16
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Namespace {
    Html,
    Svg,
    MathMl,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttributeNamespace {
    None,
    Xml,
    Xmlns,
    XLink,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttributePrefix {
    Xml,
    Xmlns,
    XLink,
}
impl AttributePrefix {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xml => "xml",
            Self::Xmlns => "xmlns",
            Self::XLink => "xlink",
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Attribute {
    pub name: BudgetShared<BudgetString>,
    pub prefix: Option<AttributePrefix>,
    pub namespace: AttributeNamespace,
    pub value: BudgetString,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Element {
    pub name: BudgetShared<BudgetString>,
    pub namespace: Namespace,
    pub attributes: BudgetVec<Attribute>,
    pub template_contents: Option<NodeId>,
    html_integration: bool,
    duplicate_attributes: bool,
    edited_link: bool,
}
impl Element {
    fn record_attribute_edit(&mut self, name: &str) {
        if self.namespace == Namespace::Html
            && self.name == "a"
            && matches!(name, "href" | "target" | "rel")
        {
            self.edited_link = true;
        }
    }

    /// CSP3 "Is element nonceable?" for an HTML script. Read before
    /// hiding nonces. The caller still checks the policy and script type.
    pub fn script_nonce(&self) -> Option<&str> {
        if self.namespace != Namespace::Html || self.name != "script" || self.duplicate_attributes {
            return None;
        }
        let nonce = self.attribute("nonce").filter(|s| !s.is_empty())?;
        let suspicious = |s: &str| {
            s.contains('<')
                && [b"<script".as_slice(), b"<style"].iter().any(|needle| {
                    s.as_bytes()
                        .windows(needle.len())
                        .any(|part| part.eq_ignore_ascii_case(needle))
                })
        };
        if self
            .attributes
            .iter()
            .any(|a| suspicious(&a.name) || suspicious(&a.value))
        {
            return None;
        }
        Some(nonce)
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| {
                #[cfg(test)]
                ATTRIBUTE_VISITS.with(|v| v.set(v.get() + 1));
                a.namespace == AttributeNamespace::None && a.name == name
            })
            .map(|a| a.value.as_str())
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    DocumentFragment,
    Element(Element),
    Text(BudgetString),
    Comment(BudgetString),
    Doctype(BudgetShared<html5::Doctype>),
}
#[derive(Debug, PartialEq, Eq)]
pub struct Node {
    kind: NodeKind,
    parent: Option<NodeId>,
    first: Option<NodeId>,
    last: Option<NodeId>,
    previous: Option<NodeId>,
    next: Option<NodeId>,
}
impl Node {
    pub fn kind(&self) -> &NodeKind {
        &self.kind
    }
    pub fn element(&self) -> Option<&Element> {
        if let NodeKind::Element(e) = &self.kind {
            Some(e)
        } else {
            None
        }
    }
    pub fn text(&self) -> Option<&str> {
        if let NodeKind::Text(s) = &self.kind {
            Some(s)
        } else {
            None
        }
    }
    pub fn parent(&self) -> Option<NodeId> {
        self.parent
    }
    pub fn first_child(&self) -> Option<NodeId> {
        self.first
    }
    pub fn last_child(&self) -> Option<NodeId> {
        self.last
    }
    pub fn previous_sibling(&self) -> Option<NodeId> {
        self.previous
    }
    pub fn next_sibling(&self) -> Option<NodeId> {
        self.next
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuirksMode {
    NoQuirks,
    LimitedQuirks,
    Quirks,
}
#[derive(Debug)]
pub struct Document {
    edited_base: bool,
    projection: Option<Projection>,
    // A parsed or editable document has dense slots. A published
    // document can instead hold immutable blocks and a generation per slot.
    nodes: BudgetVec<Node>,
    blocks: Option<BudgetVec<BudgetShared<BudgetVec<Node>>>>,
    // Each slot's generation word, or empty for a parse's, whose slots all
    // hold generation 0.
    generations: BudgetVec<u16>,
    root: NodeId,
    quirks: QuirksMode,
    errors: usize,
    work: usize,
    charged_bytes: usize,
}
#[derive(Debug)]
struct Projection {
    shadow: BudgetVec<u8>,
    base: Option<NodeId>,
}

impl Document {
    /// A navigation attribute from an edit or a fragment, or an edited
    /// base that can change the destination of any link.
    pub fn edited_link(&self, id: NodeId) -> bool {
        self.edited_base
            || self
                .node(id)
                .and_then(Node::element)
                .is_some_and(|e| e.edited_link)
    }

    /// A projected node from a hosted fragment must not acquire a
    /// document-level association by virtue of its rendered parent.
    pub fn in_shadow_tree(&self, id: NodeId) -> bool {
        self.shadow_scope(id) != 0
    }

    /// Within one publication, zero denotes the light tree.
    pub fn shadow_scope(&self, id: NodeId) -> u8 {
        self.projection
            .as_ref()
            .and_then(|p| {
                self.node(id)?;
                p.shadow.get(id.index()).copied()
            })
            .unwrap_or(0)
    }

    /// The base selected before replacing the host's light children.
    pub fn projected_base(&self) -> Option<Option<NodeId>> {
        self.projection.as_ref().map(|p| p.base)
    }
    /// Blank HTML and SVG nonce values before giving the tree to page
    /// code. Walk the arena so detached template contents are covered.
    pub fn hide_nonces(&mut self) -> Result<(), td_alloc::BudgetError> {
        self.materialize()?;
        for node in &mut self.nodes {
            let NodeKind::Element(e) = &mut node.kind else {
                continue;
            };
            if matches!(e.namespace, Namespace::Html | Namespace::Svg) {
                for attr in &mut e.attributes {
                    if attr.namespace == AttributeNamespace::None && attr.name == "nonce" {
                        attr.value.clear();
                    }
                }
            }
        }
        Ok(())
    }

    pub fn budget(&self) -> &td_alloc::Budget {
        self.nodes.budget()
    }
    pub fn root(&self) -> NodeId {
        self.root
    }
    /// The node an id names, or None for an id this document never made,
    /// one whose node was freed, or one made before its slot was reused.
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        let index = id.index();
        // A vacant slot's word carries a flag no id's generation does.
        if self.generation_word(index) != id.generation() {
            return None;
        }
        if let Some(blocks) = &self.blocks {
            return blocks
                .get(index / snapshot::BLOCK)?
                .get(index % snapshot::BLOCK);
        }
        self.nodes.get(index)
    }
    fn generation_word(&self, index: usize) -> u16 {
        self.generations.get(index).copied().unwrap_or(0)
    }
    /// The arena's slots, a vacant one a mutable document left included.
    pub fn len(&self) -> usize {
        if self.blocks.is_some() {
            self.generations.len()
        } else {
            self.nodes.len()
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn quirks_mode(&self) -> QuirksMode {
        self.quirks
    }
    pub fn errors(&self) -> usize {
        self.errors
    }
    /// The parse's work; a snapshot's is 0.
    pub fn work(&self) -> usize {
        self.work
    }
    /// The parse's cumulative charge; a snapshot's is the live charge of
    /// the mutable document it was copied from.
    pub fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }
    pub fn children(&self, id: NodeId) -> Children<'_> {
        Children {
            document: self,
            next: self.node(id).and_then(Node::first_child),
        }
    }
    /// Every node in allocation order, vacant slots skipped.
    pub fn nodes(&self) -> impl Iterator<Item = (NodeId, &Node)> {
        self.nodes
            .iter()
            .chain(
                self.blocks
                    .iter()
                    .flat_map(|list| list.iter().flat_map(|block| block.iter())),
            )
            .enumerate()
            .filter_map(|(i, n)| {
                let word = self.generation_word(i);
                if word & VACANT != 0 {
                    return None;
                }
                NodeId::from_parts(i, word).map(|id| (id, n))
            })
    }
}
pub struct Children<'a> {
    document: &'a Document,
    next: Option<NodeId>,
}
impl<'a> Iterator for Children<'a> {
    type Item = (NodeId, &'a Node);
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.next?;
        let node = self.document.node(id)?;
        self.next = node.next;
        Some((id, node))
    }
}
pub fn parse(input: &str) -> Result<Document, ParseError> {
    parse_with_limits(input, ParseLimits::default())
}
pub fn parse_with_limits(input: &str, limits: ParseLimits) -> Result<Document, ParseError> {
    if input.len() > limits.clamped().input {
        return Err(ParseError::Input);
    }
    let memory = td_alloc::Budget::with_reservation_limit(
        crate::html5::MAX_TREE_BYTES + td_alloc::Budget::metadata_bytes(),
        usize::MAX,
    )?;
    parse_with_budget(input, limits, &memory)
}
/// Parse with a shared budget retained by every owned tree allocation.
pub fn parse_with_budget(
    input: &str,
    limits: ParseLimits,
    memory: &td_alloc::Budget,
) -> Result<Document, ParseError> {
    parse_spent(input, limits, memory).0
}
/// `parse_with_budget`, and the work it spent in `ParseLimits::work`'s
/// steps, parsed or refused: `Document::work` for a document, and the
/// steps taken before a refusal, none past `limits.work`.
pub fn parse_spent(
    input: &str,
    limits: ParseLimits,
    memory: &td_alloc::Budget,
) -> (Result<Document, ParseError>, usize) {
    parse_with_options(input, limits, memory, ParseOptions::default())
}
/// How a document or fragment is parsed, beside its limits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParseOptions {
    /// HTML's scripting flag, off by default: on for a page whose script
    /// will run, so `noscript` holds raw text. td-html runs no script.
    pub scripting: bool,
}
/// `parse_spent` under `options`.
pub fn parse_with_options(
    input: &str,
    limits: ParseLimits,
    memory: &td_alloc::Budget,
    options: ParseOptions,
) -> (Result<Document, ParseError>, usize) {
    let mut builder = match builder::Builder::new(input, limits, memory, options.scripting) {
        Ok(builder) => builder,
        Err(error) => return (Err(error), 0),
    };
    let parsed = builder.run();
    let work = builder.work();
    (parsed.map(|()| builder.finish()), work)
}
#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! { static ATTRIBUTE_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }
