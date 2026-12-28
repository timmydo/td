//! The mutable document (td-html/DESIGN.md, "Mutable document"): a parsed
//! document edited as the DOM edits one, counted live under the parse's
//! bounds, each edit checked first and recorded for the caller to drain.
use super::*;
use crate::html5::{ATTRIBUTE_CHARGE, BYTE_CHARGE, MAX_NODES, NODE_CHARGE};
use td_alloc::{Budget, BudgetError};

/// The records kept until drained; past it, records are dropped and
/// counted until the caller clears the queue.
pub const MAX_RECORDS: usize = 65_536;
/// The node ids the kept records list, together.
pub const MAX_RECORD_NODES: usize = 2 * MAX_NODES;
/// The bytes of old values the kept records hold, together.
pub const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;
// The queue storage a drain keeps for the next task; a burst's growth
// past it returns to the budget.
const KEPT_RECORDS: usize = 64;
const KEPT_RECORD_NODES: usize = 256;

const NO_SLOT: u32 = u32::MAX;
/// A live slot's `next_free` while its node is watched.
const WATCHED: u32 = NO_SLOT - 1;

/// Why an edit was refused; the document is unchanged by a refused edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationError {
    /// The DOM's `HierarchyRequestError`: the edit would break the tree's
    /// shape, or remove the document node.
    HierarchyRequest,
    /// The DOM's `NotFoundError`: the reference child is not the parent's.
    NotFound,
    /// The edit would take a node past the depth limit, which td-js-web
    /// reports as `HierarchyRequestError` (a documented departure).
    Depth,
    /// An id naming no node: never made here, freed, or its slot reused.
    Stale,
    /// The node is of a kind the operation does not take.
    Kind,
    /// An empty element or attribute name.
    Name,
    /// Markup to parse longer than `limits.input`.
    Input,
    Nodes,
    Attributes,
    Bytes,
    AttributesPerTag,
    NameBytes,
    AttributeBytes,
    /// The caller's fuel ran out, or a fragment's parse reached
    /// `limits.work`; either before the edit changed anything.
    Work,
    /// An inconsistency no valid document reaches.
    State,
    Allocation,
}
impl core::fmt::Display for MutationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "HTML edit refused: {self:?}")
    }
}
impl core::error::Error for MutationError {}
impl From<BudgetError> for MutationError {
    fn from(error: BudgetError) -> Self {
        match error {
            BudgetError::Limit | BudgetError::Overflow => Self::Bytes,
            BudgetError::Allocation => Self::Allocation,
        }
    }
}

/// The caller's work allowance (a task's fuel): an edit spends a step a
/// node it visits and a byte it copies, all before it changes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fuel(usize);
impl Fuel {
    pub const fn new(steps: usize) -> Self {
        Self(steps)
    }
    pub fn left(self) -> usize {
        self.0
    }
    fn spend(&mut self, steps: usize) -> Result<(), MutationError> {
        self.0 = self.0.checked_sub(steps).ok_or(MutationError::Work)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordKind {
    ChildList,
    Attributes,
    CharacterData,
}

/// One drained record, as the DOM's `MutationRecord` has it.
#[derive(Clone, Copy, Debug)]
pub struct MutationRecord<'a> {
    pub kind: RecordKind,
    pub target: NodeId,
    pub added: &'a [NodeId],
    pub removed: &'a [NodeId],
    pub previous_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    /// An attribute record's local name.
    pub attribute_name: Option<&'a str>,
    pub attribute_namespace: AttributeNamespace,
    /// The attribute's value before, None for one added; the character
    /// data before.
    pub old_value: Option<&'a str>,
}

#[derive(Debug)]
struct Record {
    kind: RecordKind,
    target: NodeId,
    start: usize,
    added: usize,
    removed: usize,
    previous: Option<NodeId>,
    next: Option<NodeId>,
    attribute: Option<(BudgetShared<BudgetString>, AttributeNamespace)>,
    old: Option<BudgetString>,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    next_free: u32,
    // A template or a host of an explicitly attached fragment.
    host: Option<NodeId>,
}

#[derive(Clone, Copy)]
enum List {
    Empty,
    One(NodeId),
    Children(NodeId, usize),
}
impl List {
    fn len(self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Children(_, n) => n,
        }
    }
}
#[derive(Clone, Copy)]
struct Tree {
    target: NodeId,
    added: List,
    removed: List,
    previous: Option<NodeId>,
    next: Option<NodeId>,
}
#[derive(Clone, Copy)]
struct Mark {
    records: usize,
    nodes: usize,
    dropping: usize,
}

/// A document under edit. Its ids are its parse's, and a snapshot's are
/// its own; every count is of what it holds now, not what it ever made.
#[derive(Debug)]
pub struct MutableDocument {
    doc: Document,
    slots: BudgetVec<Slot>,
    free_head: u32,
    free_tail: u32,
    free: usize,
    retired: usize,
    limits: ParseLimits,
    live_nodes: usize,
    live_attributes: usize,
    live_bytes: usize,
    records: BudgetVec<Record>,
    record_nodes: BudgetVec<NodeId>,
    dropped: usize,
    record_bytes: usize,
    watched_edit: bool,
    moves: u64,
}

fn string_bytes(len: usize) -> usize {
    len.saturating_mul(BYTE_CHARGE)
}
fn attribute_bytes(a: &Attribute) -> usize {
    ATTRIBUTE_CHARGE.saturating_add(string_bytes(a.name.len().saturating_add(a.value.len())))
}
// What a node holds now, in the parse's charge model.
fn node_bytes(kind: &NodeKind) -> usize {
    let own = match kind {
        NodeKind::Document | NodeKind::DocumentFragment => 0,
        NodeKind::Element(e) => e
            .attributes
            .iter()
            .fold(string_bytes(e.name.len()), |n, a| {
                n.saturating_add(attribute_bytes(a))
            }),
        NodeKind::Text(s) | NodeKind::Comment(s) => string_bytes(s.len()),
        NodeKind::Doctype(d) => string_bytes(
            d.name
                .len()
                .saturating_add(d.public_id.as_ref().map_or(0, |s| s.len()))
                .saturating_add(d.system_id.as_ref().map_or(0, |s| s.len())),
        ),
    };
    NODE_CHARGE.saturating_add(own)
}
fn node_attributes(kind: &NodeKind) -> usize {
    match kind {
        NodeKind::Element(e) => e.attributes.len(),
        _ => 0,
    }
}
// The per-item bounds a parse holds each node to, for a document taken
// under limits lower than its parse's.
fn item_limits(kind: &NodeKind, limits: &ParseLimits) -> Result<(), MutationError> {
    match kind {
        NodeKind::Element(e) => {
            if e.name.len() > limits.name_bytes {
                return Err(MutationError::NameBytes);
            }
            if e.attributes.len() > limits.attributes_per_tag {
                return Err(MutationError::AttributesPerTag);
            }
            for a in &e.attributes {
                if qualified_len(a) > limits.name_bytes {
                    return Err(MutationError::NameBytes);
                }
                if a.value.len() > limits.attribute_bytes {
                    return Err(MutationError::AttributeBytes);
                }
            }
        }
        NodeKind::Doctype(d) if d.name.len() > limits.name_bytes => {
            return Err(MutationError::NameBytes);
        }
        _ => {}
    }
    Ok(())
}
// The name as markup wrote it, which a parse's name bound holds.
fn qualified_len(a: &Attribute) -> usize {
    a.prefix
        .map_or(0, |p| p.as_str().len().saturating_add(1))
        .saturating_add(a.name.len())
}
fn qualified_eq(a: &Attribute, name: &str) -> bool {
    match a.prefix {
        None => a.name == name,
        Some(prefix) => {
            name.strip_prefix(prefix.as_str())
                .and_then(|rest| rest.strip_prefix(':'))
                == Some(a.name.as_str())
        }
    }
}
fn encoding_integration(value: &str) -> bool {
    value.eq_ignore_ascii_case("text/html") || value.eq_ignore_ascii_case("application/xhtml+xml")
}
pub(super) fn copy_kind(kind: &NodeKind, memory: &Budget) -> Result<NodeKind, BudgetError> {
    Ok(match kind {
        NodeKind::Document => NodeKind::Document,
        NodeKind::DocumentFragment => NodeKind::DocumentFragment,
        NodeKind::Element(e) => {
            let mut attributes = td_alloc::BudgetVec::with_capacity(memory, e.attributes.len())?;
            for a in &e.attributes {
                attributes.try_push(Attribute {
                    name: a.name.try_clone()?,
                    prefix: a.prefix,
                    namespace: a.namespace,
                    value: BudgetString::copy(memory, &a.value)?,
                })?;
            }
            NodeKind::Element(Element {
                name: e.name.try_clone()?,
                namespace: e.namespace,
                attributes,
                template_contents: e.template_contents,
                html_integration: e.html_integration,
                duplicate_attributes: e.duplicate_attributes,
                edited_link: e.edited_link,
            })
        }
        NodeKind::Text(s) => NodeKind::Text(BudgetString::copy(memory, s)?),
        NodeKind::Comment(s) => NodeKind::Comment(BudgetString::copy(memory, s)?),
        NodeKind::Doctype(d) => NodeKind::Doctype(d.try_clone()?),
    })
}

impl MutableDocument {
    /// Take a document to edit, under `limits` (clamped as a parse's), in
    /// the budget it was made in. Refuses one already past them.
    pub fn new(document: Document, limits: ParseLimits) -> Result<Self, MutationError> {
        Self::with_limits(document, limits.clamped())
    }

    /// For a page's script, the live budget and edit fuel bound the number
    /// of attributes. Keep any tighter limits the embedding specified.
    /// A fragment parse still clamps its own limits as every parse does.
    pub fn for_script(document: Document, limits: ParseLimits) -> Result<Self, MutationError> {
        let mut limits = limits.clamped();
        if limits.attributes_per_tag == crate::html5::MAX_ATTRIBUTES_PER_TAG {
            limits.attributes_per_tag = usize::MAX;
        }
        if limits.attributes == crate::html5::MAX_ATTRIBUTES {
            limits.attributes = usize::MAX;
        }
        Self::with_limits(document, limits)
    }

    fn with_limits(document: Document, limits: ParseLimits) -> Result<Self, MutationError> {
        let mut doc = document;
        if doc.projection.is_some() {
            return Err(MutationError::State);
        }
        doc.materialize()?;
        let len = doc.nodes.len();
        if doc.generations.is_empty() {
            doc.generations = BudgetVec::filled(doc.budget(), len, 0)?;
        }
        if doc.generations.len() != len {
            return Err(MutationError::State);
        }
        let mut this = Self {
            slots: BudgetVec::filled(
                doc.budget(),
                len,
                Slot {
                    next_free: NO_SLOT,
                    host: None,
                },
            )?,
            records: BudgetVec::new(doc.budget())?,
            record_nodes: BudgetVec::new(doc.budget())?,
            doc,
            free_head: NO_SLOT,
            free_tail: NO_SLOT,
            free: 0,
            retired: 0,
            limits,
            live_nodes: 0,
            live_attributes: 0,
            live_bytes: 0,
            dropped: 0,
            record_bytes: 0,
            watched_edit: false,
            moves: 0,
        };
        for index in 0..len {
            let word = this.doc.generation_word(index);
            if word & RETIRED != 0 {
                this.retired += 1;
            } else if word & VACANT != 0 {
                this.push_free(index)?;
            }
        }
        let mut unlimited = Fuel::new(usize::MAX);
        for (id, n) in this.doc.nodes() {
            item_limits(&n.kind, &limits)?;
            this.live_nodes = this.live_nodes.saturating_add(1);
            this.live_attributes = this
                .live_attributes
                .saturating_add(node_attributes(&n.kind));
            this.live_bytes = this.live_bytes.saturating_add(node_bytes(&n.kind));
            let contents = n
                .element()
                .and_then(|e| e.template_contents)
                .filter(|f| this.doc.node(*f).is_some());
            if let Some(contents) = contents {
                this.slots
                    .get_mut(contents.index())
                    .ok_or(MutationError::State)?
                    .host = Some(id);
            }
            // Every node within the depth limit, each tree walked once.
            if n.parent.is_none() {
                this.height(id, limits.depth, &mut unlimited)?;
            }
        }
        if this.live_nodes > limits.nodes {
            return Err(MutationError::Nodes);
        }
        if this.live_attributes > limits.attributes {
            return Err(MutationError::Attributes);
        }
        if this.live_bytes > limits.bytes {
            return Err(MutationError::Bytes);
        }
        Ok(this)
    }

    pub fn root(&self) -> NodeId {
        self.doc.root
    }
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.doc.node(id)
    }
    pub fn children(&self, id: NodeId) -> Children<'_> {
        self.doc.children(id)
    }
    /// The live tree as a document, borrowed until the next edit.
    pub fn document(&self) -> &Document {
        &self.doc
    }

    /// The host detected a change to which base governs navigation.
    pub fn mark_base_edited(&mut self) {
        self.doc.edited_base = true;
    }
    pub fn budget(&self) -> &Budget {
        self.doc.budget()
    }
    pub fn limits(&self) -> ParseLimits {
        self.limits
    }
    /// Nodes allocated now, attached or not; at most `limits().nodes`.
    pub fn live_nodes(&self) -> usize {
        self.live_nodes
    }
    pub fn live_attributes(&self) -> usize {
        self.live_attributes
    }
    /// The charge of what the document holds now, in the parse's model;
    /// at most `limits().bytes`.
    pub fn live_bytes(&self) -> usize {
        self.live_bytes
    }
    /// Slots retired at the last generation, never to be reused.
    pub fn retired_slots(&self) -> usize {
        self.retired
    }

    /// The template whose contents fragment `id` is.
    pub fn template_of(&self, id: NodeId) -> Option<NodeId> {
        let host = self.slots.get(id.index())?.host?;
        let element = self.doc.node(host)?.element()?;
        (element.template_contents == Some(id)).then_some(host)
    }

    /// Watches a node for an index kept over the tree: `watched_edit`
    /// from then on tells whether its child list, or whether one of its
    /// text children is empty, has changed. A freed node is watched no
    /// longer.
    pub fn watch(&mut self, id: NodeId) -> Result<(), MutationError> {
        self.live(id)?;
        self.slot_mut(id.index())?.next_free = WATCHED;
        Ok(())
    }
    /// Watches no node, none of them edited.
    pub fn unwatch(&mut self) {
        for slot in self.slots.iter_mut() {
            if slot.next_free == WATCHED {
                slot.next_free = NO_SLOT;
            }
        }
        self.watched_edit = false;
    }
    /// Whether a watched node was edited since the last `unwatch`.
    pub fn watched_edit(&self) -> bool {
        self.watched_edit
    }
    /// Counts the nodes linked and unlinked, anywhere: the same count, the
    /// same trees.
    pub fn moves(&self) -> u64 {
        self.moves
    }
    fn edited(&mut self, parent: NodeId) {
        self.watched_edit |= self
            .slots
            .get(parent.index())
            .is_some_and(|s| s.next_free == WATCHED);
    }

    pub fn records(&self) -> impl Iterator<Item = MutationRecord<'_>> {
        (0..self.record_count()).filter_map(|i| self.record(i))
    }

    /// An observer may need only the suffix produced by one edit.
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    pub fn record(&self, index: usize) -> Option<MutationRecord<'_>> {
        let r = self.records.get(index)?;
        let added_end = r.start.checked_add(r.added)?;
        let removed_end = added_end.checked_add(r.removed)?;
        Some(MutationRecord {
            kind: r.kind,
            target: r.target,
            added: self.record_nodes.get(r.start..added_end)?,
            removed: self.record_nodes.get(added_end..removed_end)?,
            previous_sibling: r.previous,
            next_sibling: r.next,
            attribute_name: r.attribute.as_ref().map(|(n, _)| n.as_str()),
            attribute_namespace: r
                .attribute
                .as_ref()
                .map_or(AttributeNamespace::None, |(_, ns)| *ns),
            old_value: r.old.as_ref().map(|s| s.as_str()),
        })
    }
    /// Records dropped since the queue was last cleared: once one is,
    /// every later one is too.
    pub fn dropped_records(&self) -> usize {
        self.dropped
    }
    /// Drain the queue: its old values are freed, and its storage too
    /// past a small queue's, so a burst does not hold the budget.
    pub fn clear_records(&mut self) {
        self.records.clear();
        self.record_nodes.clear();
        if self.records.capacity() > KEPT_RECORDS {
            if let Ok(empty) = BudgetVec::new(self.records.budget()) {
                self.records = empty;
            }
        }
        if self.record_nodes.capacity() > KEPT_RECORD_NODES {
            if let Ok(empty) = BudgetVec::new(self.record_nodes.budget()) {
                self.record_nodes = empty;
            }
        }
        self.dropped = 0;
        self.record_bytes = 0;
    }

    pub fn create_element(
        &mut self,
        name: &str,
        namespace: Namespace,
        fuel: &mut Fuel,
    ) -> Result<NodeId, MutationError> {
        fuel.spend(1)?;
        self.check_name(name)?;
        // An HTML template is made with its contents (HTML's template
        // element), a fragment whose host it is.
        let template = namespace == Namespace::Html && name == "template";
        let count = 1 + usize::from(template);
        let bytes = NODE_CHARGE
            .saturating_mul(count)
            .saturating_add(string_bytes(name.len()));
        self.admit_nodes(count, bytes)?;
        fuel.spend(name.len())?;
        let budget = self.doc.budget();
        let element = Element {
            name: BudgetShared::new(budget, BudgetString::copy(budget, name)?)?,
            namespace,
            attributes: BudgetVec::new(budget)?,
            template_contents: None,
            duplicate_attributes: false,
            edited_link: namespace == Namespace::Html && name == "a",
            html_integration: namespace == Namespace::Svg
                && matches!(name, "foreignObject" | "desc" | "title"),
        };
        self.reserve_slots(count)?;
        let id = self.allocate(NodeKind::Element(element))?;
        if template {
            let contents = self.allocate(NodeKind::DocumentFragment)?;
            self.slot_mut(contents.index())?.host = Some(id);
            if let NodeKind::Element(e) = &mut self.node_mut(id)?.kind {
                e.template_contents = Some(contents);
            }
        }
        Ok(id)
    }
    pub fn create_text(&mut self, data: &str, fuel: &mut Fuel) -> Result<NodeId, MutationError> {
        self.create_data(data, false, fuel)
    }
    pub fn create_comment(&mut self, data: &str, fuel: &mut Fuel) -> Result<NodeId, MutationError> {
        self.create_data(data, true, fuel)
    }
    pub fn create_fragment(&mut self, fuel: &mut Fuel) -> Result<NodeId, MutationError> {
        fuel.spend(1)?;
        self.admit_nodes(1, NODE_CHARGE)?;
        self.reserve_slots(1)?;
        self.allocate(NodeKind::DocumentFragment)
    }
    /// A detached fragment whose host participates in cycle checks.
    /// Ordinary tree traversal never follows this edge.
    pub fn create_hosted_fragment(
        &mut self,
        host: NodeId,
        fuel: &mut Fuel,
    ) -> Result<NodeId, MutationError> {
        if self.live(host)?.element().is_none() {
            return Err(MutationError::Kind);
        }
        let id = self.create_fragment(fuel)?;
        self.slot_mut(id.index())?.host = Some(host);
        Ok(id)
    }

    /// Project hosted fragments onto a private publication, preserving
    /// the identities and parent links of the live tree.
    pub fn snapshot_with_fragments(
        &self,
        memory: &Budget,
        roots: &[(NodeId, NodeId)],
        base: Option<NodeId>,
        fuel: &mut Fuel,
    ) -> Result<Document, MutationError> {
        let mut view = Self::with_limits(self.snapshot(memory)?, self.limits)?;
        let mut shadow = BudgetVec::filled(memory, self.doc.len(), 0u8)?;
        // Discard all light children first so transient depth never
        // depends on the order in which nested roots were attached.
        for &(host, fragment) in roots {
            fuel.spend(1)?;
            if self.slots.get(fragment.index()).and_then(|s| s.host) != Some(host)
                || !matches!(self.live(fragment)?.kind, NodeKind::DocumentFragment)
                || self
                    .live(host)?
                    .element()
                    .is_none_or(|e| e.template_contents.is_some())
            {
                return Err(MutationError::Kind);
            }
            view.replace_children(host, None, fuel)?;
            view.clear_records();
        }
        // The remaining fragments are disjoint. Mark them before any
        // reparenting so controls cannot acquire a light-tree owner.
        for (i, &(_, fragment)) in roots.iter().enumerate() {
            let scope = u8::try_from(i.saturating_add(1)).map_err(|_| MutationError::Nodes)?;
            let mut next = view.live(fragment)?.first;
            while let Some(id) = next {
                fuel.spend(1)?;
                *shadow.get_mut(id.index()).ok_or(MutationError::State)? = scope;
                next = view.live(id)?.first;
                let mut at = id;
                while next.is_none() && at != fragment {
                    fuel.spend(1)?;
                    let n = view.live(at)?;
                    next = n.next;
                    at = n.parent.ok_or(MutationError::State)?;
                }
            }
        }
        for &(host, fragment) in roots {
            view.replace_children(host, Some(fragment), fuel)?;
            view.clear_records();
        }
        view.doc.projection = Some(super::Projection { shadow, base });
        Ok(view.doc)
    }

    fn create_data(
        &mut self,
        data: &str,
        comment: bool,
        fuel: &mut Fuel,
    ) -> Result<NodeId, MutationError> {
        fuel.spend(1)?;
        self.admit_nodes(1, NODE_CHARGE.saturating_add(string_bytes(data.len())))?;
        fuel.spend(data.len())?;
        let data = BudgetString::copy(self.doc.budget(), data)?;
        self.reserve_slots(1)?;
        self.allocate(if comment {
            NodeKind::Comment(data)
        } else {
            NodeKind::Text(data)
        })
    }

    /// The DOM's `appendChild`.
    pub fn append_child(
        &mut self,
        parent: NodeId,
        node: NodeId,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        self.insert_before(parent, node, None, fuel)
    }
    /// The DOM's `insertBefore`: pre-insert, its validity checked first.
    pub fn insert_before(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: Option<NodeId>,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(1)?;
        self.ensure_valid(node, parent, child, false, fuel)?;
        let reference = if child == Some(node) {
            self.live(node)?.next
        } else {
            child
        };
        self.ensure_depth(node, parent, fuel)?;
        let count = self.inserted_count(node, fuel)?;
        let fragment = self.is_fragment(node)?;
        if count == 0 {
            return Ok(());
        }
        let n = self.live(node)?;
        let first = if fragment {
            Some(Tree {
                target: node,
                added: List::Empty,
                removed: List::Children(node, count),
                previous: None,
                next: None,
            })
        } else {
            n.parent.map(|old| Tree {
                target: old,
                added: List::Empty,
                removed: List::One(node),
                previous: n.previous,
                next: n.next,
            })
        };
        let previous = match reference {
            Some(r) => self.live(r)?.previous,
            None => self.live(parent)?.last,
        };
        let added = if fragment {
            List::Children(node, count)
        } else {
            List::One(node)
        };
        let insert = Tree {
            target: parent,
            added,
            removed: List::Empty,
            previous,
            next: reference,
        };
        let mark = self.queue(&[first, Some(insert)])?;
        let result = self.move_into(node, parent, reference);
        self.settle(mark, result)
    }
    /// The DOM's `removeChild`; the node stays allocated until freed.
    pub fn remove_child(
        &mut self,
        parent: NodeId,
        child: NodeId,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(1)?;
        self.live(parent)?;
        let c = self.live(child)?;
        if c.parent != Some(parent) {
            return Err(MutationError::NotFound);
        }
        let record = Tree {
            target: parent,
            added: List::Empty,
            removed: List::One(child),
            previous: c.previous,
            next: c.next,
        };
        let mark = self.queue(&[Some(record)])?;
        let result = self.detach(child);
        self.settle(mark, result)
    }
    /// The DOM's `replaceChild`: `child` replaced by `node`.
    pub fn replace_child(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: NodeId,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(1)?;
        self.ensure_valid(node, parent, Some(child), true, fuel)?;
        let c = self.live(child)?;
        let n = self.live(node)?;
        // "Replace" steps 2 to 4: the reference skips node, the previous
        // sibling is read as it stands, node itself included.
        let reference = if c.next == Some(node) { n.next } else { c.next };
        let previous = c.previous;
        self.ensure_depth(node, parent, fuel)?;
        let count = self.inserted_count(node, fuel)?;
        let fragment = self.is_fragment(node)?;
        // Step 6 adopts node first, its removal recorded with its siblings
        // as they are; step 7 then finds child gone only if it is node.
        let first = if fragment {
            (count > 0).then_some(Tree {
                target: node,
                added: List::Empty,
                removed: List::Children(node, count),
                previous: None,
                next: None,
            })
        } else {
            n.parent.map(|old| Tree {
                target: old,
                added: List::Empty,
                removed: List::One(node),
                previous: n.previous,
                next: n.next,
            })
        };
        let added = match (fragment, count) {
            (true, 0) => List::Empty,
            (true, _) => List::Children(node, count),
            (false, _) => List::One(node),
        };
        let removed = if node == child {
            List::Empty
        } else {
            List::One(child)
        };
        let replace = Tree {
            target: parent,
            added,
            removed,
            previous,
            next: reference,
        };
        let mark = self.queue(&[first, Some(replace)])?;
        let result = self.replace_links(node, child, parent, reference);
        self.settle(mark, result)
    }
    fn replace_links(
        &mut self,
        node: NodeId,
        child: NodeId,
        parent: NodeId,
        reference: Option<NodeId>,
    ) -> Result<(), MutationError> {
        if !self.is_fragment(node)? {
            self.detach(node)?;
        }
        if self.live(child)?.parent.is_some() {
            self.detach(child)?;
        }
        self.move_into(node, parent, reference)
    }
    /// The DOM's `replaceChildren`: the node, or none, checked as an
    /// insertion before null, then every child replaced by it ("replace
    /// all"), which `textContent` and `innerHTML` use too.
    pub fn replace_children(
        &mut self,
        parent: NodeId,
        node: Option<NodeId>,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        self.replace_all(parent, node, false, fuel)
    }
    fn replace_all(
        &mut self,
        parent: NodeId,
        node: Option<NodeId>,
        private_fragment: bool,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(1)?;
        match node {
            Some(node) => self.ensure_valid(node, parent, None, false, fuel)?,
            None => {
                if !matches!(
                    self.live(parent)?.kind,
                    NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
                ) {
                    return Err(MutationError::HierarchyRequest);
                }
            }
        }
        let removed = self.count_children(parent, fuel)?;
        let mut first = None;
        let mut added = List::Empty;
        if let Some(node) = node {
            self.ensure_depth(node, parent, fuel)?;
            let count = self.inserted_count(node, fuel)?;
            let n = self.live(node)?;
            if self.is_fragment(node)? {
                if count > 0 {
                    added = List::Children(node, count);
                    first = Some(Tree {
                        target: node,
                        added: List::Empty,
                        removed: List::Children(node, count),
                        previous: None,
                        next: None,
                    });
                }
            } else {
                added = List::One(node);
                first = n.parent.filter(|old| *old != parent).map(|old| Tree {
                    target: old,
                    added: List::Empty,
                    removed: List::One(node),
                    previous: n.previous,
                    next: n.next,
                });
            }
        }
        let all = (added.len() > 0 || removed > 0).then_some(Tree {
            target: parent,
            added,
            removed: List::Children(parent, removed),
            previous: None,
            next: None,
        });
        // A never-published staging fragment has no observers.
        let mark = self.queue(&[first.filter(|_| !private_fragment), all])?;
        let result = self.replace_all_links(parent, node);
        self.settle(mark, result)
    }
    fn replace_all_links(
        &mut self,
        parent: NodeId,
        node: Option<NodeId>,
    ) -> Result<(), MutationError> {
        while let Some(child) = self.live(parent)?.first {
            self.detach(child)?;
        }
        match node {
            Some(node) => self.move_into(node, parent, None),
            None => Ok(()),
        }
    }

    /// The DOM's `setAttribute` by qualified name, already case-folded
    /// by the caller as the DOM folds it; a new attribute has no
    /// namespace.
    pub fn set_attribute(
        &mut self,
        element: NodeId,
        name: &str,
        value: &str,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(1)?;
        self.check_name(name)?;
        if value.len() > self.limits.attribute_bytes {
            return Err(MutationError::AttributeBytes);
        }
        let found = self.find_attribute(element, name, fuel)?;
        // The bytes copied are paid after the checks below, which need
        // no walk.
        let copied = name.len().saturating_add(value.len());
        let e = self.live(element)?.element().ok_or(MutationError::Kind)?;
        let integration = e.namespace == Namespace::MathMl && e.name == "annotation-xml";
        let budget = self.doc.budget();
        if let Some(index) = found {
            let a = e.attributes.get(index).ok_or(MutationError::State)?;
            let bytes = self
                .live_bytes
                .checked_sub(string_bytes(a.value.len()))
                .and_then(|n| n.checked_add(string_bytes(value.len())))
                .filter(|n| *n <= self.limits.bytes)
                .ok_or(MutationError::Bytes)?;
            fuel.spend(copied)?;
            let encoding = a.namespace == AttributeNamespace::None && a.name == "encoding";
            let fresh = BudgetString::copy(budget, value)?;
            let attribute = Some((a.name.try_clone()?, a.namespace));
            let old_len = a.value.len();
            let keep = self.reserve_record(old_len)?;
            let e = self.element_mut(element)?;
            let a = e.attributes.get_mut(index).ok_or(MutationError::State)?;
            let old = core::mem::replace(&mut a.value, fresh);
            e.record_attribute_edit(name);
            if integration && encoding {
                e.html_integration = encoding_integration(value);
            }
            self.live_bytes = bytes;
            self.commit_record(keep, RecordKind::Attributes, element, attribute, Some(old))
        } else {
            if e.attributes.len() >= self.limits.attributes_per_tag {
                return Err(MutationError::AttributesPerTag);
            }
            if self.live_attributes >= self.limits.attributes {
                return Err(MutationError::Attributes);
            }
            let bytes = self
                .live_bytes
                .checked_add(ATTRIBUTE_CHARGE)
                .and_then(|n| n.checked_add(string_bytes(name.len().saturating_add(value.len()))))
                .filter(|n| *n <= self.limits.bytes)
                .ok_or(MutationError::Bytes)?;
            fuel.spend(copied)?;
            let shared = BudgetShared::new(budget, BudgetString::copy(budget, name)?)?;
            let attribute = Some((shared.try_clone()?, AttributeNamespace::None));
            let fresh = Attribute {
                name: shared,
                prefix: None,
                namespace: AttributeNamespace::None,
                value: BudgetString::copy(budget, value)?,
            };
            let keep = self.reserve_record(0)?;
            let e = self.element_mut(element)?;
            BudgetVec::try_reserve(&mut e.attributes, 1)?;
            e.attributes
                .push_within_capacity(fresh)
                .map_err(|_| MutationError::State)?;
            e.record_attribute_edit(name);
            if integration && name == "encoding" {
                e.html_integration = encoding_integration(value);
            }
            self.live_attributes = self.live_attributes.saturating_add(1);
            self.live_bytes = bytes;
            self.commit_record(keep, RecordKind::Attributes, element, attribute, None)
        }
    }
    /// The DOM's `removeAttribute` by qualified name: whether one was.
    pub fn remove_attribute(
        &mut self,
        element: NodeId,
        name: &str,
        fuel: &mut Fuel,
    ) -> Result<bool, MutationError> {
        fuel.spend(1)?;
        let Some(index) = self.find_attribute(element, name, fuel)? else {
            return Ok(false);
        };
        // The attributes after it shift down a place.
        let e = self.live(element)?.element().ok_or(MutationError::Kind)?;
        fuel.spend(e.attributes.len().saturating_sub(index.saturating_add(1)))?;
        let old = e
            .attributes
            .get(index)
            .ok_or(MutationError::State)?
            .value
            .len();
        let keep = self.reserve_record(old)?;
        let e = self.element_mut(element)?;
        let a = e.attributes.remove(index).ok_or(MutationError::State)?;
        e.record_attribute_edit(name);
        if e.namespace == Namespace::MathMl
            && e.name == "annotation-xml"
            && a.namespace == AttributeNamespace::None
            && a.name == "encoding"
        {
            e.html_integration = false;
        }
        self.live_attributes = self.live_attributes.saturating_sub(1);
        self.live_bytes = self.live_bytes.saturating_sub(attribute_bytes(&a));
        let Attribute {
            name,
            namespace,
            value,
            ..
        } = a;
        self.commit_record(
            keep,
            RecordKind::Attributes,
            element,
            Some((name, namespace)),
            Some(value),
        )?;
        Ok(true)
    }
    /// The DOM's `data` setter on a text or comment node.
    pub fn set_data(
        &mut self,
        node: NodeId,
        data: &str,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(1)?;
        let old_len = match &self.live(node)?.kind {
            NodeKind::Text(s) | NodeKind::Comment(s) => s.len(),
            _ => return Err(MutationError::Kind),
        };
        let bytes = self
            .live_bytes
            .checked_sub(string_bytes(old_len))
            .and_then(|n| n.checked_add(string_bytes(data.len())))
            .filter(|n| *n <= self.limits.bytes)
            .ok_or(MutationError::Bytes)?;
        fuel.spend(data.len())?;
        let fresh = BudgetString::copy(self.doc.budget(), data)?;
        let keep = self.reserve_record(old_len)?;
        let old = match &mut self.node_mut(node)?.kind {
            NodeKind::Text(s) | NodeKind::Comment(s) => core::mem::replace(s, fresh),
            _ => return Err(MutationError::State),
        };
        self.live_bytes = bytes;
        if old.is_empty() != data.is_empty() {
            if let Some(parent) = self.live(node)?.parent {
                self.edited(parent);
            }
        }
        self.commit_record(keep, RecordKind::CharacterData, node, None, Some(old))
    }

    /// Free a node, the holder's call (td-js-web's collector): it is
    /// unlinked from its parent without a record and its children are
    /// left without one, never freed with it. Its slot's generation
    /// advances, so its id names nothing; a slot at `MAX_GENERATION` is
    /// retired instead of reused.
    pub fn free(&mut self, id: NodeId) -> Result<(), MutationError> {
        let n = self.live(id)?;
        if id == self.doc.root {
            return Err(MutationError::HierarchyRequest);
        }
        let bytes = node_bytes(&n.kind);
        let attributes = node_attributes(&n.kind);
        let contents = n.element().and_then(|e| e.template_contents);
        let index = id.index();
        let host = self.slots.get(index).ok_or(MutationError::State)?.host;
        self.detach(id)?;
        self.edited(id);
        self.moves += 1;
        let mut child = self.live(id)?.first;
        while let Some(c) = child {
            let cn = self.node_mut(c)?;
            child = cn.next;
            cn.parent = None;
            cn.previous = None;
            cn.next = None;
        }
        if let Some(f) = contents.filter(|f| self.doc.node(*f).is_some()) {
            let slot = self.slot_mut(f.index())?;
            if slot.host == Some(id) {
                slot.host = None;
            }
        }
        if let Some(h) = host.filter(|h| self.doc.node(*h).is_some()) {
            if let NodeKind::Element(e) = &mut self.node_mut(h)?.kind {
                if e.template_contents == Some(id) {
                    e.template_contents = None;
                }
            }
        }
        let slot = self.doc.nodes.get_mut(index).ok_or(MutationError::State)?;
        *slot = Node {
            kind: NodeKind::DocumentFragment,
            parent: None,
            first: None,
            last: None,
            previous: None,
            next: None,
        };
        self.slot_mut(index)?.host = None;
        let generation = id.generation();
        let word = self
            .doc
            .generations
            .get_mut(index)
            .ok_or(MutationError::State)?;
        if generation >= MAX_GENERATION {
            *word = VACANT | RETIRED | generation;
            self.retired += 1;
        } else {
            *word = VACANT | (generation + 1);
            self.push_free(index)?;
        }
        self.live_nodes = self.live_nodes.saturating_sub(1);
        self.live_attributes = self.live_attributes.saturating_sub(attributes);
        self.live_bytes = self.live_bytes.saturating_sub(bytes);
        Ok(())
    }

    fn live(&self, id: NodeId) -> Result<&Node, MutationError> {
        self.doc.node(id).ok_or(MutationError::Stale)
    }
    fn node_mut(&mut self, id: NodeId) -> Result<&mut Node, MutationError> {
        if self.doc.node(id).is_none() {
            return Err(MutationError::Stale);
        }
        self.doc
            .nodes
            .get_mut(id.index())
            .ok_or(MutationError::State)
    }
    fn element_mut(&mut self, id: NodeId) -> Result<&mut Element, MutationError> {
        match &mut self.node_mut(id)?.kind {
            NodeKind::Element(e) => Ok(e),
            _ => Err(MutationError::Kind),
        }
    }
    fn slot_mut(&mut self, index: usize) -> Result<&mut Slot, MutationError> {
        self.slots.get_mut(index).ok_or(MutationError::State)
    }
    fn is_fragment(&self, id: NodeId) -> Result<bool, MutationError> {
        Ok(matches!(self.live(id)?.kind, NodeKind::DocumentFragment))
    }
    fn check_name(&self, name: &str) -> Result<(), MutationError> {
        if name.is_empty() {
            return Err(MutationError::Name);
        }
        if name.len() > self.limits.name_bytes {
            return Err(MutationError::NameBytes);
        }
        Ok(())
    }
    fn find_attribute(
        &self,
        element: NodeId,
        name: &str,
        fuel: &mut Fuel,
    ) -> Result<Option<usize>, MutationError> {
        let e = self.live(element)?.element().ok_or(MutationError::Kind)?;
        for (index, a) in e.attributes.iter().enumerate() {
            // A step an attribute and a byte it compares, as a parse
            // charges its duplicate check.
            fuel.spend(qualified_len(a).min(name.len()).saturating_add(1))?;
            if qualified_eq(a, name) {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    fn admit_nodes(&self, count: usize, bytes: usize) -> Result<(), MutationError> {
        if self
            .live_nodes
            .checked_add(count)
            .is_none_or(|n| n > self.limits.nodes)
        {
            return Err(MutationError::Nodes);
        }
        // Live, free and retired slots never pass MAX_NODES, so slots
        // retired at their last generation refuse here too, before any
        // copy is paid.
        if self
            .doc
            .nodes
            .len()
            .checked_add(count.saturating_sub(self.free))
            .is_none_or(|n| n > MAX_NODES)
        {
            return Err(MutationError::Nodes);
        }
        if self
            .live_bytes
            .checked_add(bytes)
            .is_none_or(|n| n > self.limits.bytes)
        {
            return Err(MutationError::Bytes);
        }
        Ok(())
    }
    // Room for `count` nodes the free list cannot place, so allocating
    // them cannot fail.
    fn reserve_slots(&mut self, count: usize) -> Result<(), MutationError> {
        let fresh = count.saturating_sub(self.free);
        if self
            .doc
            .nodes
            .len()
            .checked_add(fresh)
            .is_none_or(|n| n > MAX_NODES)
        {
            return Err(MutationError::Nodes);
        }
        BudgetVec::try_reserve(&mut self.doc.nodes, fresh)?;
        BudgetVec::try_reserve(&mut self.doc.generations, fresh)?;
        BudgetVec::try_reserve(&mut self.slots, fresh)?;
        Ok(())
    }
    fn allocate(&mut self, kind: NodeKind) -> Result<NodeId, MutationError> {
        let bytes = node_bytes(&kind);
        let node = Node {
            kind,
            parent: None,
            first: None,
            last: None,
            previous: None,
            next: None,
        };
        let id = if self.free_head != NO_SLOT {
            let index = self.free_head as usize;
            let slot = self.slot_mut(index)?;
            let next = slot.next_free;
            slot.next_free = NO_SLOT;
            slot.host = None;
            let word = self
                .doc
                .generations
                .get_mut(index)
                .ok_or(MutationError::State)?;
            let generation = *word & GENERATION_MASK;
            let id = NodeId::from_parts(index, generation).ok_or(MutationError::State)?;
            *self.doc.nodes.get_mut(index).ok_or(MutationError::State)? = node;
            *word = generation;
            self.free_head = next;
            if next == NO_SLOT {
                self.free_tail = NO_SLOT;
            }
            self.free = self.free.saturating_sub(1);
            id
        } else {
            let index = self.doc.nodes.len();
            let id = NodeId::from_parts(index, 0).ok_or(MutationError::Nodes)?;
            self.doc
                .nodes
                .push_within_capacity(node)
                .map_err(|_| MutationError::State)?;
            self.doc
                .generations
                .push_within_capacity(0)
                .map_err(|_| MutationError::State)?;
            self.slots
                .push_within_capacity(Slot {
                    next_free: NO_SLOT,
                    host: None,
                })
                .map_err(|_| MutationError::State)?;
            id
        };
        self.live_nodes = self.live_nodes.saturating_add(1);
        self.live_bytes = self.live_bytes.saturating_add(bytes);
        Ok(id)
    }
    // Freed slots are reused oldest first, so their generations advance
    // together rather than one slot's racing to retirement.
    fn push_free(&mut self, index: usize) -> Result<(), MutationError> {
        let value = u32::try_from(index).map_err(|_| MutationError::State)?;
        if self.free_tail == NO_SLOT {
            self.free_head = value;
        } else {
            let tail = self.free_tail as usize;
            self.slot_mut(tail)?.next_free = value;
        }
        self.slot_mut(index)?.next_free = NO_SLOT;
        self.free_tail = value;
        self.free += 1;
        Ok(())
    }

    // The DOM's "ensure pre-insertion validity" and, with `replace`, the
    // checks "replace a child" makes; `child` is the reference or the
    // replaced child.
    fn ensure_valid(
        &self,
        node: NodeId,
        parent: NodeId,
        child: Option<NodeId>,
        replace: bool,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        use MutationError::HierarchyRequest as Refused;
        let p = self.live(parent)?;
        let n = self.live(node)?;
        if let Some(child) = child {
            self.live(child)?;
        }
        if !matches!(
            p.kind,
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
        ) {
            return Err(Refused);
        }
        if self.host_including_inclusive_ancestor(node, parent, fuel)? {
            return Err(Refused);
        }
        if let Some(child) = child {
            if self.live(child)?.parent != Some(parent) {
                return Err(MutationError::NotFound);
            }
        }
        if matches!(n.kind, NodeKind::Document) {
            return Err(Refused);
        }
        let document = matches!(p.kind, NodeKind::Document);
        if (matches!(n.kind, NodeKind::Text(_)) && document)
            || (matches!(n.kind, NodeKind::Doctype(_)) && !document)
        {
            return Err(Refused);
        }
        if !document {
            return Ok(());
        }
        let except = if replace { child } else { None };
        let element_refused = |this: &Self, fuel: &mut Fuel| -> Result<bool, MutationError> {
            if this.has_child(parent, except, is_element, fuel)? {
                return Ok(true);
            }
            let Some(child) = child else {
                return Ok(false);
            };
            if !replace && matches!(this.live(child)?.kind, NodeKind::Doctype(_)) {
                return Ok(true);
            }
            this.sibling_after(child, is_doctype, fuel)
        };
        let refused = match n.kind {
            NodeKind::DocumentFragment => {
                let mut elements = 0usize;
                let mut text = false;
                let mut next = n.first;
                while let Some(id) = next {
                    fuel.spend(1)?;
                    let c = self.live(id)?;
                    match c.kind {
                        NodeKind::Element(_) => elements += 1,
                        NodeKind::Text(_) => text = true,
                        _ => {}
                    }
                    next = c.next;
                }
                elements > 1 || text || (elements == 1 && element_refused(self, fuel)?)
            }
            NodeKind::Element(_) => element_refused(self, fuel)?,
            NodeKind::Doctype(_) => {
                self.has_child(parent, except, is_doctype, fuel)?
                    || match child {
                        Some(child) => self.sibling_before(child, is_element, fuel)?,
                        None => self.has_child(parent, None, is_element, fuel)?,
                    }
            }
            _ => false,
        };
        if refused {
            Err(Refused)
        } else {
            Ok(())
        }
    }
    fn has_child(
        &self,
        parent: NodeId,
        except: Option<NodeId>,
        kind: fn(&NodeKind) -> bool,
        fuel: &mut Fuel,
    ) -> Result<bool, MutationError> {
        let mut next = self.live(parent)?.first;
        while let Some(id) = next {
            fuel.spend(1)?;
            let c = self.live(id)?;
            if Some(id) != except && kind(&c.kind) {
                return Ok(true);
            }
            next = c.next;
        }
        Ok(false)
    }
    fn sibling_after(
        &self,
        child: NodeId,
        kind: fn(&NodeKind) -> bool,
        fuel: &mut Fuel,
    ) -> Result<bool, MutationError> {
        let mut next = self.live(child)?.next;
        while let Some(id) = next {
            fuel.spend(1)?;
            let c = self.live(id)?;
            if kind(&c.kind) {
                return Ok(true);
            }
            next = c.next;
        }
        Ok(false)
    }
    fn sibling_before(
        &self,
        child: NodeId,
        kind: fn(&NodeKind) -> bool,
        fuel: &mut Fuel,
    ) -> Result<bool, MutationError> {
        let mut next = self.live(child)?.previous;
        while let Some(id) = next {
            fuel.spend(1)?;
            let c = self.live(id)?;
            if kind(&c.kind) {
                return Ok(true);
            }
            next = c.previous;
        }
        Ok(false)
    }
    // Whether `a` is `b` or an ancestor of it, a template contents
    // fragment's ancestors continuing through its host (the DOM's
    // "host-including inclusive ancestor").
    fn host_including_inclusive_ancestor(
        &self,
        a: NodeId,
        b: NodeId,
        fuel: &mut Fuel,
    ) -> Result<bool, MutationError> {
        let mut current = b;
        for _ in 0..MAX_NODES {
            fuel.spend(1)?;
            if current == a {
                return Ok(true);
            }
            current = match self.live(current)?.parent {
                Some(parent) => parent,
                None => match self
                    .slots
                    .get(current.index())
                    .ok_or(MutationError::State)?
                    .host
                {
                    Some(host) if self.doc.node(host).is_some() => host,
                    _ => return Ok(false),
                },
            };
        }
        Err(MutationError::State)
    }
    // Its ancestors, which never number past the depth limit.
    fn depth(&self, id: NodeId, fuel: &mut Fuel) -> Result<usize, MutationError> {
        let mut depth = 0usize;
        let mut current = self.live(id)?.parent;
        while let Some(parent) = current {
            fuel.spend(1)?;
            depth += 1;
            if depth > self.limits.depth {
                return Err(MutationError::State);
            }
            current = self.live(parent)?.parent;
        }
        Ok(depth)
    }
    // The levels below `root`, refused with `Depth` once past `allowed`.
    fn height(
        &self,
        root: NodeId,
        allowed: usize,
        fuel: &mut Fuel,
    ) -> Result<usize, MutationError> {
        let mut height = 0usize;
        let mut depth = 0usize;
        let mut cursor = root;
        loop {
            fuel.spend(1)?;
            if depth > allowed {
                return Err(MutationError::Depth);
            }
            height = height.max(depth);
            if let Some(child) = self.live(cursor)?.first {
                cursor = child;
                depth += 1;
                continue;
            }
            loop {
                if cursor == root {
                    return Ok(height);
                }
                let c = self.live(cursor)?;
                if let Some(next) = c.next {
                    cursor = next;
                    break;
                }
                cursor = c.parent.ok_or(MutationError::State)?;
                depth = depth.checked_sub(1).ok_or(MutationError::State)?;
            }
        }
    }
    // The nodes inserted (a fragment's children, or the node) land at the
    // parent's depth plus one; refuse any that would pass the limit. A
    // subtree no deeper than it is now needs no walk, as every node is
    // within the limit already.
    fn ensure_depth(
        &self,
        node: NodeId,
        parent: NodeId,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        let fragment = self.is_fragment(node)?;
        // An empty fragment inserts nothing ("insert" step 3).
        if fragment && self.live(node)?.first.is_none() {
            return Ok(());
        }
        let base = self
            .depth(parent, fuel)?
            .checked_add(1)
            .ok_or(MutationError::State)?;
        let Some(room) = self.limits.depth.checked_sub(base) else {
            return Err(MutationError::Depth);
        };
        let current = self
            .depth(node, fuel)?
            .saturating_add(usize::from(fragment));
        if base <= current {
            return Ok(());
        }
        // A fragment's children each start one level below it.
        let allowed = room.saturating_add(usize::from(fragment));
        self.height(node, allowed, fuel).map(|_| ())
    }
    fn count_children(&self, parent: NodeId, fuel: &mut Fuel) -> Result<usize, MutationError> {
        let mut count = 0usize;
        let mut next = self.live(parent)?.first;
        while let Some(id) = next {
            fuel.spend(1)?;
            count += 1;
            next = self.live(id)?.next;
        }
        Ok(count)
    }
    // The nodes an insertion moves, each paid for before any moves.
    fn inserted_count(&self, node: NodeId, fuel: &mut Fuel) -> Result<usize, MutationError> {
        if self.is_fragment(node)? {
            self.count_children(node, fuel)
        } else {
            Ok(1)
        }
    }

    fn detach(&mut self, id: NodeId) -> Result<(), MutationError> {
        let n = self.live(id)?;
        let (parent, previous, next) = (n.parent, n.previous, n.next);
        if let Some(parent) = parent {
            self.edited(parent);
            self.moves += 1;
            match previous {
                Some(p) => self.node_mut(p)?.next = next,
                None => self.node_mut(parent)?.first = next,
            }
            match next {
                Some(n) => self.node_mut(n)?.previous = previous,
                None => self.node_mut(parent)?.last = previous,
            }
        }
        let n = self.node_mut(id)?;
        n.parent = None;
        n.previous = None;
        n.next = None;
        Ok(())
    }
    // Link a detached node into `parent` before `before`, or last.
    fn link(
        &mut self,
        id: NodeId,
        parent: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), MutationError> {
        let previous = match before {
            Some(b) => self.live(b)?.previous,
            None => self.live(parent)?.last,
        };
        self.edited(parent);
        self.moves += 1;
        let n = self.node_mut(id)?;
        n.parent = Some(parent);
        n.previous = previous;
        n.next = before;
        match previous {
            Some(p) => self.node_mut(p)?.next = Some(id),
            None => self.node_mut(parent)?.first = Some(id),
        }
        match before {
            Some(b) => self.node_mut(b)?.previous = Some(id),
            None => self.node_mut(parent)?.last = Some(id),
        }
        Ok(())
    }
    fn move_into(
        &mut self,
        node: NodeId,
        parent: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), MutationError> {
        if self.is_fragment(node)? {
            while let Some(child) = self.live(node)?.first {
                self.detach(child)?;
                self.link(child, parent, before)?;
            }
            Ok(())
        } else {
            self.detach(node)?;
            self.link(node, parent, before)
        }
    }

    // Queue tree records, in order, before the edit they describe, their
    // node lists read from the tree as it stands; the records past the
    // bounds are dropped, as is every one after a drop.
    fn queue(&mut self, trees: &[Option<Tree>]) -> Result<Mark, MutationError> {
        let mut mark = Mark {
            records: self.records.len(),
            nodes: self.record_nodes.len(),
            dropping: 0,
        };
        let mut keep = 0usize;
        let mut nodes = 0usize;
        for tree in trees.iter().flatten() {
            let n = tree.added.len().saturating_add(tree.removed.len());
            let fits = self.dropped == 0
                && mark.dropping == 0
                && mark.records + keep < MAX_RECORDS
                && mark.nodes.saturating_add(nodes).saturating_add(n) <= MAX_RECORD_NODES;
            if fits {
                keep += 1;
                nodes += n;
            } else {
                mark.dropping += 1;
            }
        }
        BudgetVec::try_reserve(&mut self.records, keep)?;
        BudgetVec::try_reserve(&mut self.record_nodes, nodes)?;
        for tree in trees.iter().flatten().take(keep) {
            let start = self.record_nodes.len();
            self.push_list(tree.added)?;
            self.push_list(tree.removed)?;
            self.records
                .push_within_capacity(Record {
                    kind: RecordKind::ChildList,
                    target: tree.target,
                    start,
                    added: tree.added.len(),
                    removed: tree.removed.len(),
                    previous: tree.previous,
                    next: tree.next,
                    attribute: None,
                    old: None,
                })
                .map_err(|_| MutationError::State)?;
        }
        Ok(mark)
    }
    fn push_list(&mut self, list: List) -> Result<(), MutationError> {
        match list {
            List::Empty => {}
            List::One(id) => self
                .record_nodes
                .push_within_capacity(id)
                .map_err(|_| MutationError::State)?,
            List::Children(parent, count) => {
                let mut next = self.live(parent)?.first;
                for _ in 0..count {
                    let id = next.ok_or(MutationError::State)?;
                    self.record_nodes
                        .push_within_capacity(id)
                        .map_err(|_| MutationError::State)?;
                    next = self.live(id)?.next;
                }
            }
        }
        Ok(())
    }
    fn settle(
        &mut self,
        mark: Mark,
        result: Result<(), MutationError>,
    ) -> Result<(), MutationError> {
        match result {
            Ok(()) => {
                self.dropped = self.dropped.saturating_add(mark.dropping);
                Ok(())
            }
            Err(error) => {
                self.records.truncate(mark.records);
                self.record_nodes.truncate(mark.nodes);
                Err(error)
            }
        }
    }
    // Room for an edit's record holding an old value of `old` bytes, or
    // false when it will be dropped, which takes no storage.
    fn reserve_record(&mut self, old: usize) -> Result<bool, MutationError> {
        if self.dropped > 0
            || self.records.len() >= MAX_RECORDS
            || self
                .record_bytes
                .checked_add(old)
                .is_none_or(|n| n > MAX_RECORD_BYTES)
        {
            return Ok(false);
        }
        BudgetVec::try_reserve(&mut self.records, 1)?;
        Ok(true)
    }
    fn commit_record(
        &mut self,
        keep: bool,
        kind: RecordKind,
        target: NodeId,
        attribute: Option<(BudgetShared<BudgetString>, AttributeNamespace)>,
        old: Option<BudgetString>,
    ) -> Result<(), MutationError> {
        // An old value past the queue's byte bound drops its record, and
        // with it every later one, its storage freed now.
        let bytes = old.as_ref().map_or(0, |s| s.len());
        let fits = self
            .record_bytes
            .checked_add(bytes)
            .is_some_and(|n| n <= MAX_RECORD_BYTES);
        if !keep || !fits {
            self.dropped = self.dropped.saturating_add(1);
            return Ok(());
        }
        self.record_bytes = self.record_bytes.saturating_add(bytes);
        let start = self.record_nodes.len();
        self.records
            .push_within_capacity(Record {
                kind,
                target,
                start,
                added: 0,
                removed: 0,
                previous: None,
                next: None,
                attribute,
                old,
            })
            .map_err(|_| MutationError::State)
    }
}
fn is_element(kind: &NodeKind) -> bool {
    matches!(kind, NodeKind::Element(_))
}
fn is_doctype(kind: &NodeKind) -> bool {
    matches!(kind, NodeKind::Doctype(_))
}

#[path = "fragment.rs"]
mod fragment;
pub use fragment::CopyMode;

#[cfg(test)]
#[path = "mutable_tests.rs"]
mod tests;
