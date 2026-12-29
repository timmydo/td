//! Group by host-including tree root so a single wrapper can keep the
//! complete component alive through the script heap's ephemeron pass.
use super::*;

#[derive(Clone, Copy, Default)]
struct Slot {
    id: Option<NodeId>,
    parent: Option<NodeId>,
    keep: bool,
}

pub(super) struct Sweep {
    slots: BudgetVec<Slot>,
    pairs: Option<BudgetVec<u16>>,
}

pub(super) fn threshold(tree: &MutableDocument) -> usize {
    let live = tree.live_nodes();
    let room = tree
        .limits()
        .nodes
        .saturating_sub(tree.retired_slots())
        .saturating_sub(live);
    live.saturating_add((live / 16).clamp(64, 1024).min((room / 2).max(1)))
}

pub(super) fn byte_threshold(tree: &MutableDocument, controls: &Controls, pixels: usize) -> usize {
    tree.live_bytes()
        .saturating_add(controls.bytes)
        .saturating_add(pixels)
        .saturating_add(256 << 10)
}

impl Sweep {
    fn plan(
        tree: &MutableDocument,
        ids: &[Option<NodeId>],
        pending: impl Iterator<Item = NodeId>,
        shadows: &[(NodeId, NodeId)],
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Self, Termination> {
        let doc = tree.document();
        let mut slots = BudgetVec::filled(doc.budget(), doc.len(), Slot::default())?;
        let mut pairs = BudgetVec::new(doc.budget())?;
        call.charge((doc.len() as u32).saturating_mul(4));
        for (id, n) in doc.nodes() {
            check(host)?;
            let entry = slots.get_mut(id.index()).ok_or(Fault::Corrupt)?;
            entry.id = Some(id);
            if n.parent().is_some() {
                entry.parent = n.parent();
            }
            if let Some(contents) = n.element().and_then(|e| e.template_contents) {
                slots
                    .get_mut(contents.index())
                    .ok_or(Fault::Corrupt)?
                    .parent = Some(id);
            }
        }
        for &(host, fragment) in shadows {
            call.charge(1);
            slots
                .get_mut(fragment.index())
                .ok_or(Fault::Corrupt)?
                .parent = Some(host);
        }
        slots
            .get_mut(tree.root().index())
            .ok_or(Fault::Corrupt)?
            .keep = true;
        // Compress each path on the way back. Template hosts may chain
        // beyond the element depth limit, so never recurse.
        for (id, _) in doc.nodes() {
            check(host)?;
            let mut root = id;
            let mut left = doc.len();
            while let Some(parent) = slots.get(root.index()).ok_or(Fault::Corrupt)?.parent {
                left = left.checked_sub(1).ok_or(Fault::Corrupt)?;
                check(host)?;
                call.charge(2);
                root = parent;
            }
            let mut node = id;
            while node != root {
                let slot = slots.get_mut(node.index()).ok_or(Fault::Corrupt)?;
                node = slot.parent.ok_or(Fault::Corrupt)?;
                slot.parent = Some(root);
            }
        }
        // A future resource event roots the entire component of its
        // target, including wrappers that hold the original listeners.
        for id in pending {
            let node = slots.get(id.index()).ok_or(Fault::Corrupt)?;
            if node.id != Some(id) {
                return Err(Fault::Corrupt.into());
            }
            let root = node.parent.unwrap_or(id);
            slots.get_mut(root.index()).ok_or(Fault::Corrupt)?.keep = true;
        }
        call.charge((doc.len() as u32).saturating_mul(2));
        for (id, _) in doc.nodes() {
            check(host)?;
            let root = slots
                .get(id.index())
                .ok_or(Fault::Corrupt)?
                .parent
                .unwrap_or(id);
            if !slots.get(root.index()).ok_or(Fault::Corrupt)?.keep
                && ids.get(id.index()) == Some(&Some(id))
            {
                for index in [id.index(), root.index()] {
                    pairs.try_push((index >> 9) as u16)?;
                    pairs.try_push((index & 511) as u16)?;
                }
            }
        }
        Ok(Self {
            slots,
            pairs: Some(pairs),
        })
    }

    fn keep(&mut self, id: NodeId) -> Result<(), Termination> {
        let node = self.slots.get(id.index()).ok_or(Fault::Corrupt)?;
        if node.id != Some(id) {
            return Err(Fault::Corrupt.into());
        }
        let root = node.parent.unwrap_or(id);
        self.slots.get_mut(root.index()).ok_or(Fault::Corrupt)?.keep = true;
        Ok(())
    }

    fn finish(
        self,
        dom: &mut Dom,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<(), Termination> {
        let Self { slots, pairs } = self;
        drop(pairs);
        call.charge((slots.len() as u32).saturating_mul(2));
        let mut freed = false;
        for entry in slots.iter() {
            let Some(id) = entry.id else { continue };
            check(host)?;
            let root = entry.parent.unwrap_or(id);
            if slots.get(root.index()).ok_or(Fault::Corrupt)?.keep {
                continue;
            }
            if let Some(slot) = dom.ids.get_mut(id.index()) {
                *slot = None;
            }
            if let Some(maps) = &mut dom.canvases {
                call.charge(128);
                maps.forget(id);
            }
            dom.free_node(id).map_err(refusal)?;
            freed = true;
        }
        drop(slots);
        if freed {
            call.charge((dom.controls.len() as u32).saturating_mul(20));
            dom.controls.retain_live(dom.tree.document(), host)?;
            for i in (0..dom.shadows.len()).rev() {
                let &(owner, fragment) = dom.shadows.get(i).ok_or(Fault::Corrupt)?;
                if dom.tree.node(owner).is_none() || dom.tree.node(fragment).is_none() {
                    call.charge(dom.shadows.len() as u32);
                    let _ = dom.shadows.remove(i);
                }
            }
        }
        dom.collect_at = threshold(&dom.tree);
        dom.collect_shadows = 48.max(dom.shadows.len() + 1);
        dom.collect_bytes = byte_threshold(&dom.tree, &dom.controls, dom.bitmap_bytes());
        Ok(())
    }
}

impl Dom {
    pub(crate) fn discard_sweep(&mut self) {
        self.sweeping = false;
        self.swept = false;
        self.sweep = None;
    }

    fn bitmap_bytes(&self) -> usize {
        self.canvases.as_ref().map_or(0, canvas::Bitmaps::bytes)
    }

    pub(crate) fn due(&self) -> bool {
        self.shadows.len() >= self.collect_shadows
            || self.tree.live_nodes() >= self.collect_at
            || self
                .tree
                .live_bytes()
                .saturating_add(self.controls.bytes)
                .saturating_add(self.bitmap_bytes())
                >= self.collect_bytes
    }
    pub(super) fn sweep_call(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'_>, BindingError> {
        let bad = Termination::Fault(Fault::Corrupt);
        let op = call.number(1)?;
        if op == 0.0 {
            if self.sweep.is_some() {
                return Err(bad.into());
            }
            let plan = Sweep::plan(
                &self.tree,
                &self.ids,
                self.pending_scripts
                    .iter()
                    .copied()
                    .chain(self.added_scripts.iter().flat_map(|added| added.targets())),
                &self.shadows,
                host,
                call,
            )?;
            self.sweep = Some(plan);
            return Ok(Reply::Utf16(
                self.sweep
                    .as_ref()
                    .and_then(|s| s.pairs.as_deref())
                    .ok_or(bad)?,
            ));
        }
        if op == 4.0 && self.sweep.is_some() {
            self.image_interest = false;
        } else if op == 1.0 {
            self.sweep.as_mut().ok_or(bad)?.pairs = None;
            call.collect_weak_keys(2, 3, || check(host))?;
        } else if op == 2.0 {
            let id = self.resolve(call.number(2)?)?;
            self.sweep.as_mut().ok_or(bad)?.keep(id)?;
        } else if op == 3.0 {
            self.ui = crate::UiInterest::from_mask(call.number(2)?)?;
            self.sweep.take().ok_or(bad)?.finish(self, host, call)?;
            self.swept = true;
        } else {
            return Err(bad.into());
        }
        Ok(Reply::Undefined)
    }
}
