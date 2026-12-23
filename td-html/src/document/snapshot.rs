//! Published blocks have no link to the document they came from. An
//! edit can share an unchanged block even after the record queue overflowed.
use super::mutable::{copy_kind, MutableDocument, MutationError};
use super::*;
use td_alloc::{Budget, BudgetError};

pub(super) const BLOCK: usize = 64;

// Equal strings from a different document can keep its budget alive.
// Only reuse the immutable handles a fresh copy would have kept.
fn matches_block(old: &[Node], live: &[Node]) -> bool {
    old == live
        && old.iter().zip(live).all(|(a, b)| match (&a.kind, &b.kind) {
            (NodeKind::Element(x), NodeKind::Element(y)) => {
                BudgetShared::ptr_eq(&x.name, &y.name)
                    && x.attributes
                        .iter()
                        .zip(y.attributes.iter())
                        .all(|(x, y)| BudgetShared::ptr_eq(&x.name, &y.name))
            }
            (NodeKind::Doctype(x), NodeKind::Doctype(y)) => BudgetShared::ptr_eq(x, y),
            _ => true,
        })
}

fn copy_slots(out: &mut BudgetVec<Node>, slots: &[Node]) -> Result<(), BudgetError> {
    for n in slots {
        out.try_push(Node {
            kind: copy_kind(&n.kind, out.budget())?,
            parent: n.parent,
            first: n.first,
            last: n.last,
            previous: n.previous,
            next: n.next,
        })?;
    }
    Ok(())
}

impl Document {
    pub(super) fn materialize(&mut self) -> Result<(), BudgetError> {
        let Some(blocks) = &self.blocks else {
            return Ok(());
        };
        let mut dense = td_alloc::BudgetVec::with_capacity(self.budget(), self.len())?;
        for block in blocks.iter() {
            copy_slots(&mut dense, block)?;
        }
        self.nodes = dense;
        self.blocks = None;
        Ok(())
    }
}

impl MutableDocument {
    /// Deep copy with stable ids. Immutable names and doctypes stay shared.
    pub fn snapshot(&self, memory: &Budget) -> Result<Document, MutationError> {
        let mut snapshot = self.skeleton(memory)?;
        BudgetVec::try_reserve_exact(&mut snapshot.nodes, self.document().len())?;
        copy_slots(&mut snapshot.nodes, &self.document().nodes)?;
        Ok(snapshot)
    }

    /// Start or update a sequence of immutable snapshots. Only reuse
    /// complete blocks on the same budget, with matching content and links.
    pub fn snapshot_over(
        &self,
        memory: &Budget,
        previous: Option<&Document>,
    ) -> Result<Document, MutationError> {
        let doc = self.document();
        let mut snapshot = self.skeleton(memory)?;
        let prior = previous
            .filter(|d| d.budget().ptr_eq(memory))
            .and_then(|d| d.blocks.as_ref());
        let mut blocks =
            td_alloc::BudgetVec::with_capacity(memory, doc.nodes.len().div_ceil(BLOCK))?;
        for (i, slots) in doc.nodes.chunks(BLOCK).enumerate() {
            let block = if let Some(same) = prior
                .and_then(|list| list.get(i))
                .filter(|old| matches_block(old, slots))
            {
                same.try_clone()?
            } else {
                let mut copy = td_alloc::BudgetVec::with_capacity(memory, slots.len())?;
                copy_slots(&mut copy, slots)?;
                BudgetShared::new(memory, copy)?
            };
            blocks.try_push(block)?;
        }
        snapshot.blocks = Some(blocks);
        Ok(snapshot)
    }

    fn skeleton(&self, memory: &Budget) -> Result<Document, MutationError> {
        let doc = self.document();
        let mut generations = td_alloc::BudgetVec::with_capacity(memory, doc.generations.len())?;
        generations.try_extend_from_slice(&doc.generations)?;
        let snapshot = Document {
            nodes: BudgetVec::new(memory)?,
            blocks: None,
            projection: None,
            generations,
            root: doc.root,
            quirks: doc.quirks,
            errors: doc.errors,
            work: 0,
            charged_bytes: self.live_bytes(),
        };
        Ok(snapshot)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::super::mutable::Fuel;
    use super::*;

    fn tree(count: usize) -> MutableDocument {
        let memory = Budget::new(2 << 20).unwrap();
        let mut text = BudgetString::new(&memory).unwrap();
        for _ in 0..count {
            text.try_push_str("<p class='line' title='title'>example</p>")
                .unwrap()
        }
        let doc = parse(&text).unwrap();
        MutableDocument::new(doc, ParseLimits::default()).unwrap()
    }

    fn check(live: &MutableDocument, copy: &Document) {
        let doc = live.document();
        assert_eq!(copy.len(), doc.len());
        assert_eq!(copy.root(), doc.root());
        assert!(copy.nodes().eq(doc.nodes()));
        for (id, node) in doc.nodes() {
            assert_eq!(copy.node(id), Some(node));
        }
    }

    #[test]
    fn publication_reuses_equal_blocks_only_within_one_budget() {
        let mut d = tree(1024);
        let b = Budget::new(8 << 20).unwrap();
        let before = b.used();
        let mut original = d.snapshot_over(&b, None).unwrap();
        original.suppress_base().unwrap();
        assert_eq!(original.projected_base(), Some(None));
        assert!(!original.in_shadow_tree(original.root()));
        let full = b.used() - before;
        let (id, _) = original.nodes().find(|(_, n)| n.text().is_some()).unwrap();
        d.set_data(id, "changed", &mut Fuel::new(1000)).unwrap();
        d.clear_records();
        let first = b.used();
        let updated = d.snapshot_over(&b, Some(&original)).unwrap();
        assert!((b.used() - first) * 8 < full);
        assert_eq!(original.node(id).unwrap().text(), Some("example"));
        assert_eq!(updated.node(id).unwrap().text(), Some("changed"));
        check(&d, &updated);
        let a = original.blocks.as_ref().unwrap();
        let c = updated.blocks.as_ref().unwrap();
        assert!(!BudgetShared::ptr_eq(&a[0], &c[0]));
        assert!(BudgetShared::ptr_eq(&a[1], &c[1]));
        let other = Budget::new(8 << 20).unwrap();
        let foreign = d.snapshot_over(&other, Some(&original)).unwrap();
        assert!(!BudgetShared::ptr_eq(
            &a[1],
            &foreign.blocks.as_ref().unwrap()[1]
        ));
        drop(original);
        check(&d, &updated);
        drop(updated);
        assert_eq!(b.used(), before);
        check(&d, &foreign);
    }

    #[test]
    fn equal_markup_does_not_pin_another_sources_names() {
        let a = tree(64);
        let b = tree(64);
        let memory = Budget::new(2 << 20).unwrap();
        let first = a.snapshot_over(&memory, None).unwrap();
        let next = b.snapshot_over(&memory, Some(&first)).unwrap();
        check(&b, &next);
        assert!(!BudgetShared::ptr_eq(
            &first.blocks.as_ref().unwrap()[0],
            &next.blocks.as_ref().unwrap()[0]
        ));
    }

    #[test]
    fn growth_past_a_block_and_materialization_refusals() {
        let mut d = tree(30);
        let b = Budget::new(4 << 20).unwrap();
        let mut fuel = Fuel::new(usize::MAX);
        let dense = d.snapshot(&b).unwrap();
        let mut prior = d.snapshot_over(&b, Some(&dense)).unwrap();
        for _ in 0..3 {
            d.create_text("grow", &mut fuel).unwrap();
            prior = d.snapshot_over(&b, Some(&prior)).unwrap();
            check(&d, &prior);
        }
        let mut failures = 0;
        for free in (0..1 << 17).step_by(127) {
            let mut attempt = d.snapshot_over(&b, Some(&prior)).unwrap();
            let before = b.used();
            let spare = b.charge(b.limit() - before - free).unwrap();
            let result = attempt.hide_nonces();
            drop(spare);
            check(&d, &prior);
            check(&d, &attempt);
            if result.is_ok() {
                assert!(attempt.blocks.is_none());
                break;
            }
            assert_eq!(before, b.used());
            assert!(attempt.blocks.is_some());
            failures += 1;
        }
        assert!((10..1000).contains(&failures));
        let mut failures = 0;
        for free in (0..1 << 17).step_by(127) {
            let before = b.used();
            let spare = b.charge(b.limit() - before - free).unwrap();
            let result = d.snapshot_over(&b, Some(&dense));
            drop(spare);
            if let Ok(doc) = result {
                check(&d, &doc);
                break;
            }
            assert_eq!(before, b.used());
            failures += 1;
        }
        assert!((10..1000).contains(&failures));
    }

    #[test]
    fn shared_snapshot_keeps_generations_and_is_editable_after_copy() {
        let mut d = tree(250);
        let b = Budget::new(4 << 20).unwrap();
        let mut fuel = Fuel::new(usize::MAX);
        let id = d.create_text("same", &mut fuel).unwrap();
        let old = d.snapshot_over(&b, None).unwrap();
        d.free(id).unwrap();
        let vacant = d.snapshot_over(&b, Some(&old)).unwrap();
        check(&d, &vacant);
        assert!(vacant.node(id).is_none());
        let new = d.create_text("same", &mut fuel).unwrap();
        assert_eq!(id.index(), new.index());
        assert_ne!(id, new);
        let next = d.snapshot_over(&b, Some(&old)).unwrap();
        assert!(next.node(id).is_none());
        assert!(old.node(new).is_none());
        check(&d, &next);
        let mut branched = MutableDocument::new(next, ParseLimits::default()).unwrap();
        branched.set_data(new, "branch", &mut fuel).unwrap();
        assert_eq!(old.node(id).unwrap().text(), Some("same"));
        assert_eq!(d.document().node(new).unwrap().text(), Some("same"));
        assert_eq!(
            branched.document().node(new).unwrap().text(),
            Some("branch")
        );
    }

    #[test]
    fn shared_snapshot_nonce_hiding_is_private_and_refusal_is_atomic() {
        let mut d = tree(90);
        let b = Budget::new(4 << 20).unwrap();
        let (id, _) = d
            .document()
            .nodes()
            .find(|(_, n)| n.element().is_some())
            .unwrap();
        d.set_attribute(id, "nonce", "abc", &mut Fuel::new(10000))
            .unwrap();
        let first = d.snapshot_over(&b, None).unwrap();
        let mut second = d.snapshot_over(&b, Some(&first)).unwrap();
        second.hide_nonces().unwrap();
        assert_eq!(
            first
                .node(id)
                .unwrap()
                .element()
                .unwrap()
                .attribute("nonce"),
            Some("abc")
        );
        assert_eq!(
            second
                .node(id)
                .unwrap()
                .element()
                .unwrap()
                .attribute("nonce"),
            Some("")
        );
        let spare = b.charge(b.limit() - b.used()).unwrap();
        assert!(d.snapshot_over(&b, Some(&first)).is_err());
        drop(spare);
        check(&d, &first);
        assert!(d.record_count() > 0);
    }
}
