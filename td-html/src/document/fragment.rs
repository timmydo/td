//! HTML's fragment parsing algorithm ("Parsing HTML fragments") over a
//! mutable document (td-html/DESIGN.md, "Fragment parsing"): the nodes it
//! makes land as one new fragment, or replace a context's children as
//! the `innerHTML` setter does, under the document's live limits.
use super::*;
#[path = "copy.rs"]
mod copy;
use crate::document::builder::{Builder, FragmentContext};
use crate::document::ParseOptions;
use crate::html5::ParseError;
pub use copy::CopyMode;

// What a parse's result takes, counted before any of it is made.
#[derive(Default)]
struct Census {
    nodes: usize,
    attributes: usize,
    bytes: usize,
    // The levels below the root the result lands under.
    height: usize,
    // The most roots (the root, template contents) pending at once.
    peak: usize,
}

// What making the result changed, to be put back exactly: the arena's
// length, the free list and the counts, and the slots taken from the
// free list, oldest first.
struct Undo {
    len: usize,
    free_head: u32,
    free_tail: u32,
    free: usize,
    live_nodes: usize,
    live_attributes: usize,
    live_bytes: usize,
    reused: BudgetVec<u32>,
}

fn refusal(error: ParseError) -> MutationError {
    match error {
        ParseError::Input => MutationError::Input,
        ParseError::Nodes => MutationError::Nodes,
        ParseError::Attributes => MutationError::Attributes,
        ParseError::Bytes => MutationError::Bytes,
        ParseError::Depth => MutationError::Depth,
        ParseError::AttributesPerTag => MutationError::AttributesPerTag,
        ParseError::NameBytes => MutationError::NameBytes,
        ParseError::AttributeBytes => MutationError::AttributeBytes,
        ParseError::Work => MutationError::Work,
        ParseError::State => MutationError::State,
        ParseError::Allocation => MutationError::Allocation,
    }
}

// The next node after `cursor` in tree order within `root`'s subtree.
fn following(
    doc: &Document,
    root: NodeId,
    cursor: NodeId,
) -> Result<Option<NodeId>, MutationError> {
    let n = doc.node(cursor).ok_or(MutationError::State)?;
    if let Some(first) = n.first {
        return Ok(Some(first));
    }
    let mut at = cursor;
    loop {
        if at == root {
            return Ok(None);
        }
        let n = doc.node(at).ok_or(MutationError::State)?;
        if let Some(next) = n.next {
            return Ok(Some(next));
        }
        at = n.parent.ok_or(MutationError::State)?;
    }
}

impl MutableDocument {
    /// HTML's rendered text fragment. Build the literal text and breaks
    /// without publishing nodes or records until the single replacement.
    pub fn set_inner_text(
        &mut self,
        target: NodeId,
        text: &str,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        fuel.spend(text.len().saturating_add(1))?;
        self.live(target)?.element().ok_or(MutationError::Kind)?;
        let breaks = text.matches(['\r', '\n']).count();
        // The fragment, at most one text node per run and one br per break.
        let mut undo = self.mark(breaks.saturating_add(1).saturating_mul(2))?;
        let moves = self.moves;
        let made = (|| {
            let fragment = self.create_fragment(fuel)?;
            let mut rest = text;
            while !rest.is_empty() {
                let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
                let (part, tail) = rest.split_at_checked(end).ok_or(MutationError::State)?;
                if !part.is_empty() {
                    let node = self.create_text(part, fuel)?;
                    self.link(node, fragment, None)?;
                }
                if tail.is_empty() {
                    break;
                }
                let br = self.create_element("br", Namespace::Html, fuel)?;
                self.link(br, fragment, None)?;
                rest = tail
                    .strip_prefix("\r\n")
                    .or_else(|| tail.get(1..))
                    .ok_or(MutationError::State)?;
            }
            self.replace_all(target, Some(fragment), true, fuel)?;
            Ok(fragment)
        })();
        match made {
            Ok(fragment) => self.free(fragment),
            Err(error) => {
                // The build may have stopped partway through the free list.
                undo.reused.truncate(undo.free.saturating_sub(self.free));
                self.undo(undo)?;
                self.moves = moves;
                Err(error)
            }
        }
    }

    /// HTML's fragment parsing algorithm for the element `context`: the
    /// nodes `markup` makes, children of a new fragment in no tree. The
    /// parse is held to the document's limits, its work to `fuel`, and
    /// what it makes to the document's live counts.
    pub fn parse_fragment(
        &mut self,
        context: NodeId,
        markup: &str,
        options: ParseOptions,
        fuel: &mut Fuel,
    ) -> Result<NodeId, MutationError> {
        self.fragment(context, markup, options, 0, fuel)
            .map(|(fragment, _)| fragment)
    }
    /// The `innerHTML` setter: the fragment `markup` makes for `context`
    /// replaces every child of `context` (of a template's contents, for
    /// a template) in one "replace all". A refusal leaves the tree, its
    /// counts and its records as they were.
    pub fn set_inner_html(
        &mut self,
        context: NodeId,
        markup: &str,
        options: ParseOptions,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        // A step before the checks, so a refusal they make costs one.
        fuel.spend(1)?;
        let target = match self.live(context)?.element() {
            Some(e) if e.namespace == Namespace::Html && e.name == "template" => e
                .template_contents
                .filter(|f| self.doc.node(*f).is_some())
                .ok_or(MutationError::State)?,
            Some(_) => context,
            None => return Err(MutationError::Kind),
        };
        let above = self.depth(target, fuel)?;
        let (fragment, undo) = self.fragment(context, markup, options, above, fuel)?;
        match self.replace_children(target, Some(fragment), fuel) {
            // Emptied and held by nothing, the fragment goes now.
            Ok(()) => self.free(fragment),
            Err(error) => {
                self.undo(undo)?;
                Err(error)
            }
        }
    }

    // The algorithm's steps, its result moved into a new fragment, with
    // what undoes that. `above` is the levels over where the result's
    // top nodes will land, so a result too deep is refused before any
    // node is made.
    fn fragment(
        &mut self,
        context: NodeId,
        markup: &str,
        options: ParseOptions,
        above: usize,
        fuel: &mut Fuel,
    ) -> Result<(NodeId, Undo), MutationError> {
        fuel.spend(1)?;
        let budget = self.doc.budget();
        let e = self.live(context)?.element().ok_or(MutationError::Kind)?;
        let element = Element {
            name: e.name.try_clone()?,
            namespace: e.namespace,
            attributes: BudgetVec::new(budget)?,
            template_contents: None,
            html_integration: e.html_integration,
            duplicate_attributes: e.duplicate_attributes,
            edited_link: e.edited_link,
        };
        let form = self.form_ancestor(context, fuel)?;
        // The parse spends at most the fuel left, and charges it all.
        let limits = ParseLimits {
            work: self.limits.work.min(fuel.left()),
            ..self.limits
        };
        let fragment_context = FragmentContext {
            element,
            form,
            quirks: self.doc.quirks,
        };
        let mut builder =
            Builder::fragment(markup, limits, budget, options.scripting, fragment_context)
                .map_err(refusal)?;
        let parsed = builder.run();
        fuel.spend(builder.work())?;
        parsed.map_err(refusal)?;
        let root = builder.fragment_root().ok_or(MutationError::State)?;
        let mut scratch = builder.finish();

        let mut roots = BudgetVec::new(self.doc.budget())?;
        let census = self.census(&scratch, root, &mut roots, fuel)?;
        if census.height.saturating_add(above) > self.limits.depth {
            return Err(MutationError::Depth);
        }
        // The result and the fragment holding it, against what the
        // document holds now.
        let nodes = census.nodes.saturating_add(1);
        self.admit_nodes(nodes, census.bytes.saturating_add(NODE_CHARGE))?;
        if self
            .live_attributes
            .checked_add(census.attributes)
            .is_none_or(|n| n > self.limits.attributes)
        {
            return Err(MutationError::Attributes);
        }
        fuel.spend(census.nodes)?;
        // Everything that can fail is reserved before the first node is
        // made, so the move below cannot stop halfway.
        let mut map: BudgetVec<Option<NodeId>> =
            BudgetVec::filled(self.doc.budget(), scratch.nodes.len(), None)?;
        BudgetVec::try_reserve(&mut roots, census.peak)?;
        let undo = self.mark(nodes)?;
        self.reserve_slots(nodes)?;

        let fragment = self.allocate(NodeKind::DocumentFragment)?;
        *map.get_mut(root.index()).ok_or(MutationError::State)? = Some(fragment);
        roots
            .push_within_capacity(root)
            .map_err(|_| MutationError::State)?;
        while let Some(top) = roots.pop() {
            let mut cursor = scratch.node(top).ok_or(MutationError::State)?.first;
            while let Some(at) = cursor {
                let n = scratch
                    .nodes
                    .get_mut(at.index())
                    .ok_or(MutationError::State)?;
                let kind = core::mem::replace(&mut n.kind, NodeKind::DocumentFragment);
                let parent = n.parent.ok_or(MutationError::State)?;
                let contents = match &kind {
                    NodeKind::Element(e) => e.template_contents,
                    _ => None,
                };
                let id = self.allocate(kind)?;
                *map.get_mut(at.index()).ok_or(MutationError::State)? = Some(id);
                let new_parent = map
                    .get(parent.index())
                    .copied()
                    .flatten()
                    .ok_or(MutationError::State)?;
                self.link(id, new_parent, None)?;
                if let Some(contents) = contents {
                    let made = self.allocate(NodeKind::DocumentFragment)?;
                    *map.get_mut(contents.index()).ok_or(MutationError::State)? = Some(made);
                    self.slot_mut(made.index())?.host = Some(id);
                    self.element_mut(id)?.template_contents = Some(made);
                    roots
                        .push_within_capacity(contents)
                        .map_err(|_| MutationError::State)?;
                }
                cursor = following(&scratch, top, at)?;
            }
        }
        self.live_attributes = self.live_attributes.saturating_add(census.attributes);
        Ok((fragment, undo))
    }

    // What the result under `root` takes: each node below it, and each
    // template's contents fragment and the nodes below that, a step each.
    fn census(
        &self,
        scratch: &Document,
        root: NodeId,
        roots: &mut BudgetVec<NodeId>,
        fuel: &mut Fuel,
    ) -> Result<Census, MutationError> {
        let mut census = Census::default();
        roots.try_push(root)?;
        census.peak = 1;
        while let Some(top) = roots.pop() {
            let mut depth = 0usize;
            let mut cursor = scratch.node(top).ok_or(MutationError::State)?.first;
            if cursor.is_some() {
                depth = 1;
            }
            while let Some(at) = cursor {
                fuel.spend(1)?;
                let n = scratch.node(at).ok_or(MutationError::State)?;
                census.nodes = census.nodes.saturating_add(1);
                census.attributes = census.attributes.saturating_add(node_attributes(&n.kind));
                census.bytes = census.bytes.saturating_add(node_bytes(&n.kind));
                // Template contents are roots of their own, which the
                // parse held to the depth limit already.
                if top == root {
                    census.height = census.height.max(depth);
                }
                if let Some(contents) = n.element().and_then(|e| e.template_contents) {
                    census.nodes = census.nodes.saturating_add(1);
                    census.bytes = census.bytes.saturating_add(NODE_CHARGE);
                    roots.try_push(contents)?;
                    census.peak = census.peak.max(roots.len());
                }
                // Tree order, the depth following the cursor.
                if let Some(first) = n.first {
                    depth += 1;
                    cursor = Some(first);
                    continue;
                }
                let mut back = at;
                cursor = None;
                while back != top {
                    let b = scratch.node(back).ok_or(MutationError::State)?;
                    if let Some(next) = b.next {
                        cursor = Some(next);
                        break;
                    }
                    back = b.parent.ok_or(MutationError::State)?;
                    depth = depth.saturating_sub(1);
                }
            }
        }
        Ok(census)
    }

    // Step 11: whether the context or an ancestor of it is a form.
    fn form_ancestor(&self, context: NodeId, fuel: &mut Fuel) -> Result<bool, MutationError> {
        let mut at = Some(context);
        while let Some(id) = at {
            fuel.spend(1)?;
            let n = self.live(id)?;
            if n.element()
                .is_some_and(|e| e.namespace == Namespace::Html && e.name == "form")
            {
                return Ok(true);
            }
            at = n.parent;
        }
        Ok(false)
    }

    // The arena, free list and counts as they stand, and the `count`
    // slots the next allocations take from the free list.
    fn mark(&self, count: usize) -> Result<Undo, MutationError> {
        let taken = count.min(self.free);
        let mut reused = td_alloc::BudgetVec::with_capacity(self.doc.budget(), taken)?;
        let mut next = self.free_head;
        for _ in 0..taken {
            reused
                .push_within_capacity(next)
                .map_err(|_| MutationError::State)?;
            next = self
                .slots
                .get(next as usize)
                .ok_or(MutationError::State)?
                .next_free;
        }
        Ok(Undo {
            len: self.doc.nodes.len(),
            free_head: self.free_head,
            free_tail: self.free_tail,
            free: self.free,
            live_nodes: self.live_nodes,
            live_attributes: self.live_attributes,
            live_bytes: self.live_bytes,
            reused,
        })
    }
    // Put back what the allocations since `undo` was marked changed: the
    // slots pushed are dropped, and the slots reused are vacant again at
    // the head of the free list, oldest first, at their generations.
    fn undo(&mut self, undo: Undo) -> Result<(), MutationError> {
        self.doc.nodes.truncate(undo.len);
        self.doc.generations.truncate(undo.len);
        self.slots.truncate(undo.len);
        let rest = self.free_head;
        for (i, &index) in undo.reused.iter().enumerate() {
            let next = undo.reused.get(i + 1).copied().unwrap_or(rest);
            let i = index as usize;
            *self.doc.nodes.get_mut(i).ok_or(MutationError::State)? = Node {
                kind: NodeKind::DocumentFragment,
                parent: None,
                first: None,
                last: None,
                previous: None,
                next: None,
            };
            *self
                .doc
                .generations
                .get_mut(i)
                .ok_or(MutationError::State)? |= VACANT;
            let slot = self.slot_mut(i)?;
            slot.next_free = next;
            slot.host = None;
        }
        self.free_head = undo.free_head;
        self.free_tail = undo.free_tail;
        self.free = undo.free;
        self.live_nodes = undo.live_nodes;
        self.live_attributes = undo.live_attributes;
        self.live_bytes = undo.live_bytes;
        Ok(())
    }
}

#[cfg(test)]
#[path = "fragment_tests.rs"]
mod tests;
