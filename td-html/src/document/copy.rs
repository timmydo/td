//! Copy one detached node or subtree without editing the source or
//! publishing mutation records. The binding decides which data is safe.
use super::*;

/// Admission of each source node in a script copy. Clear omits value,
/// checked and the subtree, including a textarea's markup default.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CopyMode {
    Keep,
    Clear,
    Refuse,
}

struct Item {
    source: NodeId,
    parent: Option<usize>,
    clear: bool,
}

fn keep(key: &str, clear: bool) -> bool {
    key != "nonce" && !(clear && matches!(key, "value" | "checked"))
}

// Only admission against the document's byte count can report Bytes.
// Reservation failures are page allocation failures.
fn allocation(error: MutationError) -> MutationError {
    if error == MutationError::Bytes {
        MutationError::Allocation
    } else {
        error
    }
}

impl MutableDocument {
    /// Source to copy pairs in parent-first order, including template
    /// contents in a deep copy. New elements follow create_element so
    /// their creation has the same provenance as script-created nodes.
    pub fn copy_subtree(
        &mut self,
        source: NodeId,
        deep: bool,
        fuel: &mut Fuel,
        mut admit: impl FnMut(NodeId, &Node) -> CopyMode,
    ) -> Result<BudgetVec<(NodeId, NodeId)>, MutationError> {
        let (plan, bytes) = self
            .copy_plan(source, deep, fuel, &mut admit)
            .map_err(allocation)?;
        self.admit_nodes(plan.len(), bytes)?;
        self.build_copy(&plan, fuel).map_err(allocation)
    }
    fn copy_plan(
        &self,
        source: NodeId,
        deep: bool,
        fuel: &mut Fuel,
        admit: &mut impl FnMut(NodeId, &Node) -> CopyMode,
    ) -> Result<(BudgetVec<Item>, usize), MutationError> {
        let mut bytes = 0usize;
        let mut plan = BudgetVec::new(self.budget())?;
        plan.try_push(Item {
            source,
            parent: None,
            clear: false,
        })?;
        let mut index = 0;
        while let Some(item) = plan.get_mut(index) {
            fuel.spend(1)?;
            let node = self.live(item.source)?;
            if matches!(node.kind, NodeKind::Document) {
                return Err(MutationError::Kind);
            }
            if let Some(e) = node.element() {
                fuel.spend(e.attributes.len())?;
            }
            item.clear |= match admit(item.source, node) {
                CopyMode::Keep => false,
                CopyMode::Clear => true,
                CopyMode::Refuse => return Err(MutationError::Kind),
            };
            let clear = item.clear;
            let charge = if let Some(e) = node.element() {
                e.attributes.iter().filter(|a| keep(&a.name, clear)).fold(
                    NODE_CHARGE.saturating_add(string_bytes(e.name.len())),
                    |n, a| n.saturating_add(attribute_bytes(a)),
                )
            } else {
                node_bytes(&node.kind)
            };
            bytes = bytes.saturating_add(charge);
            if deep && !clear {
                let mut child = node.first;
                while let Some(id) = child {
                    fuel.spend(1)?;
                    plan.try_push(Item {
                        source: id,
                        parent: Some(index),
                        clear: false,
                    })?;
                    child = self.live(id)?.next;
                }
            }
            // Shallow templates also receive an empty contents fragment.
            if let Some(element) = node
                .element()
                .filter(|e| e.namespace == Namespace::Html && e.name == "template")
            {
                let id = element.template_contents.ok_or(MutationError::Kind)?;
                plan.try_push(Item {
                    source: id,
                    parent: Some(index),
                    clear,
                })?;
            }
            index += 1;
        }

        Ok((plan, bytes))
    }

    fn build_copy(
        &mut self,
        plan: &[Item],
        fuel: &mut Fuel,
    ) -> Result<BudgetVec<(NodeId, NodeId)>, MutationError> {
        let count = plan.len();
        self.reserve_slots(count)?;
        let mut result = td_alloc::BudgetVec::with_capacity(self.budget(), plan.len())?;
        let mut undo = self.mark(count)?;
        let moves = self.moves;
        let copied = self.copy_items(plan, &mut result, fuel);
        // A detached copy changes no existing collection.
        self.moves = moves;
        if let Err(error) = copied {
            undo.reused.truncate(undo.free.saturating_sub(self.free));
            self.undo(undo)?;
            return Err(error);
        }
        Ok(result)
    }

    fn copy_items(
        &mut self,
        plan: &[Item],
        result: &mut BudgetVec<(NodeId, NodeId)>,
        fuel: &mut Fuel,
    ) -> Result<(), MutationError> {
        for item in plan {
            fuel.spend(1)?;
            let parent = item
                .parent
                .map(|i| result.get(i).map(|p| p.1).ok_or(MutationError::State))
                .transpose()?;
            let source = self.live(item.source)?;
            let contents = matches!(source.kind, NodeKind::DocumentFragment) && parent.is_some();
            let copy = if contents {
                parent
                    .and_then(|p| self.doc.node(p))
                    .and_then(Node::element)
                    .and_then(|e| e.template_contents)
                    .ok_or(MutationError::State)?
            } else if let Some(element) = source.element() {
                let name = element.name.try_clone()?;
                let namespace = element.namespace;
                let duplicate = element.duplicate_attributes;
                let integration = element.html_integration;
                let mut attrs = BudgetVec::new(self.budget())?;
                let mut bytes = 0usize;
                for a in &element.attributes {
                    if !keep(&a.name, item.clear) {
                        continue;
                    }
                    fuel.spend(
                        qualified_len(a)
                            .saturating_add(a.value.len())
                            .saturating_add(crate::html5::CLONE_STEPS),
                    )?;
                    bytes = bytes.saturating_add(attribute_bytes(a));
                    attrs.try_push(Attribute {
                        name: a.name.try_clone()?,
                        prefix: a.prefix,
                        namespace: a.namespace,
                        value: BudgetString::copy(self.budget(), &a.value)?,
                    })?;
                }
                let copy = self.create_element(&name, namespace, fuel)?;
                self.admit_nodes(0, bytes)?;
                self.live_attributes = self
                    .live_attributes
                    .checked_add(attrs.len())
                    .filter(|n| *n <= self.limits.attributes)
                    .ok_or(MutationError::Attributes)?;
                self.live_bytes = self.live_bytes.saturating_add(bytes);
                let to = self.element_mut(copy)?;
                to.duplicate_attributes = duplicate;
                to.html_integration = integration;
                to.attributes = attrs;
                copy
            } else {
                let bytes = node_bytes(&source.kind);
                self.admit_nodes(1, bytes)?;
                fuel.spend(bytes)?;
                self.allocate(copy_kind(&source.kind, self.budget())?)?
            };
            if let Some(parent) = parent.filter(|_| !contents) {
                self.link(copy, parent, None)?;
            }
            result
                .push_within_capacity((item.source, copy))
                .map_err(|_| MutationError::State)?;
        }
        Ok(())
    }
}
