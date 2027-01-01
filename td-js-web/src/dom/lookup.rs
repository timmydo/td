//! What a task's lookups keep of the tree from one call to the next: the
//! document's selector index, its elements by id and one form's controls.
//! `Lookups::clear` drops them all when the task ends.
use super::*;
use td_dom::LiveIndex;
use td_html::document::Element as Tag;

/// Slots of the id table one hash is looked for in, from its own on.
const PROBES: usize = 32;

/// The live elements of ids of one hash, as far as the table knows.
#[derive(Clone, Copy)]
enum Holder {
    /// No other has such an id; this one had, and may yet.
    One(NodeId),
    /// There have been two at once.
    Many,
}

/// Elements by a keyed hash of their id: hints a lookup checks against the
/// tree. An element is entered when it gains an id. No slot is ever
/// emptied, so an id whose slots are all taken is not entered: looking it
/// up finds them taken too, and walks.
struct Ids {
    table: BudgetVec<Option<(u32, Holder)>>,
    used: usize,
}

struct Form {
    id: NodeId,
    version: u64,
    /// The tree's `moves`, where the index does not vouch for the form.
    moves: Option<u64>,
    controls: BudgetVec<NodeId>,
}

#[derive(Default)]
pub(super) struct Lookups {
    /// The page's hash key.
    seed: [u64; 2],
    index: Option<LiveIndex>,
    /// Counts the indexes made and the id edits: what a form's controls
    /// depend on.
    version: u64,
    /// Nodes this task's walks for an id have visited since it last had a
    /// table: as many as the tree has slots make one.
    walked: usize,
    /// The budget had no room for the table: this task goes on walking.
    crowded: bool,
    ids: Option<Ids>,
    form: Option<Form>,
}

impl Ids {
    /// Its id, unless empty, which no lookup asks for.
    fn of<'a>(tree: &'a MutableDocument, id: NodeId, call: &mut Binding<'_>) -> Option<&'a str> {
        let e = tree.node(id)?.element()?;
        call.charge(e.attributes.len() as u32);
        let key = e.attribute("id")?;
        (!key.is_empty()).then_some(key)
    }
    /// The document's and every detached element's ids, or none when there
    /// is no room for them.
    fn new(
        tree: &MutableDocument,
        seed: [u64; 2],
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Option<Self>, Termination> {
        let mut count = 0usize;
        for (id, _) in tree.document().nodes() {
            check(host)?;
            call.charge(1);
            count += usize::from(Self::of(tree, id, call).is_some());
        }
        // Room for as many more than twice over.
        let slots = count.saturating_add(16).saturating_mul(3);
        let table = slots
            .checked_next_power_of_two()
            .and_then(|slots| BudgetVec::filled(tree.budget(), slots, None).ok());
        let Some(table) = table else {
            return Ok(None);
        };
        let mut ids = Self { table, used: 0 };
        for (id, _) in tree.document().nodes() {
            check(host)?;
            call.charge(1);
            if !ids.enter(tree, seed, id, call) {
                return Ok(None);
            }
        }
        Ok(Some(ids))
    }
    /// The slots `hash` may be in: its low half says where they start, and
    /// its high half is what they hold.
    fn probe(&self, hash: u64) -> impl Iterator<Item = usize> {
        let mask = self.table.len().wrapping_sub(1);
        (0..PROBES.min(self.table.len())).map(move |n| {
            tally(1);
            (hash as u32 as usize).wrapping_add(n) & mask
        })
    }
    /// Enters `id`, whose element may now have one; false when the table
    /// is half full.
    fn enter(
        &mut self,
        tree: &MutableDocument,
        seed: [u64; 2],
        id: NodeId,
        call: &mut Binding<'_>,
    ) -> bool {
        let Some(key) = Self::of(tree, id, call) else {
            return true;
        };
        call.charge(key.len() as u32);
        let hash = hash(seed, key);
        let tag = (hash >> 32) as u32;
        let full = (self.used + 1).saturating_mul(2) > self.table.len();
        for at in self.probe(hash) {
            call.charge(1);
            let Some(slot) = self.table.get_mut(at) else {
                continue;
            };
            match slot {
                None if full => return false,
                None => {
                    *slot = Some((tag, Holder::One(id)));
                    self.used += 1;
                    return true;
                }
                Some((known, holder)) if *known == tag => {
                    if let Holder::One(other) = *holder {
                        let stands = Self::of(tree, other, call).is_some_and(|key| {
                            call.charge(key.len() as u32);
                            (self::hash(seed, key) >> 32) as u32 == tag
                        });
                        *holder = if other != id && stands {
                            Holder::Many
                        } else {
                            Holder::One(id)
                        };
                    }
                    return true;
                }
                Some(_) => {}
            }
        }
        true
    }
    /// The document's one element of that id. Err when only a walk can
    /// tell.
    fn find(
        &self,
        tree: &MutableDocument,
        seed: [u64; 2],
        key: &str,
        call: &mut Binding<'_>,
    ) -> Result<Option<NodeId>, ()> {
        call.charge(key.len() as u32);
        let hash = hash(seed, key);
        for at in self.probe(hash) {
            call.charge(1);
            let Some((tag, holder)) = self.table.get(at).copied().flatten() else {
                return Ok(None);
            };
            if tag != (hash >> 32) as u32 {
                continue;
            }
            let Holder::One(id) = holder else {
                return Err(());
            };
            let Some(e) = tree.node(id).and_then(|n| n.element()) else {
                return Ok(None);
            };
            call.charge((e.attributes.len() + key.len()) as u32);
            if e.attribute("id") != Some(key) {
                return Ok(None);
            }
            let mut root = id;
            while let Some(parent) = tree.node(root).and_then(|n| n.parent()) {
                call.charge(1);
                root = parent;
            }
            return Ok((root == tree.root()).then_some(id));
        }
        Err(())
    }
}

#[cfg(not(test))]
fn tally(_: u64) {}
#[cfg(not(test))]
fn hash(seed: [u64; 2], key: &str) -> u64 {
    td_js::keyed_hash(seed, key)
}
#[cfg(test)]
use counted::{hash, tally};

/// What tests count and force of the id table, a thread's own.
#[cfg(test)]
pub(crate) mod counted {
    use std::cell::Cell;
    std::thread_local! {
        pub static CALLS: Cell<u64> = const { Cell::new(0) };
        /// Slots probed.
        pub static PROBED: Cell<u64> = const { Cell::new(0) };
        /// Every hash starts at one slot.
        pub static COLLIDE: Cell<bool> = const { Cell::new(false) };
    }
    pub fn tally(n: u64) {
        PROBED.set(PROBED.get() + n);
    }
    pub fn hash(seed: [u64; 2], key: &str) -> u64 {
        let hash = td_js::keyed_hash(seed, key);
        if COLLIDE.get() {
            return hash >> 32 << 32;
        }
        hash
    }
}

impl Lookups {
    pub fn new(seed: [u64; 2]) -> Self {
        Self {
            seed,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn keeps(&self) -> bool {
        self.index.is_some() || self.ids.is_some() || self.form.is_some()
    }

    #[cfg(test)]
    pub fn keeps_index(&self) -> bool {
        self.index.is_some()
    }

    #[cfg(test)]
    pub fn id_slots(&self) -> usize {
        self.ids.as_ref().map_or(0, |ids| ids.table.len())
    }

    pub fn clear(&mut self) {
        *self = Self {
            version: self.version,
            ..Self::new(self.seed)
        };
    }

    /// The document's index, made when there is none or an edit ended it.
    pub fn index(
        &mut self,
        tree: &mut MutableDocument,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<&mut LiveIndex, Termination> {
        if !self.index.as_ref().is_some_and(|i| i.current(tree)) {
            self.index = None;
            self.form = None;
            let mut stopped = None;
            let made = LiveIndex::new(tree, &mut || {
                stopped = check(host).err();
                stopped.is_some()
            });
            let (index, steps) = made.map_err(|e| refused(e, stopped))?;
            call.charge(steps as u32);
            self.version += 1;
            self.index = Some(index);
        }
        self.index
            .as_mut()
            .ok_or(Termination::Fault(Fault::Corrupt))
    }

    /// Drops the index where it holds more than a quarter of what is left
    /// of the page's budget, which the task may yet want.
    pub fn settle(&mut self, tree: &MutableDocument) {
        let budget = tree.budget();
        let room = budget.limit().saturating_sub(budget.used());
        if self.index.as_ref().is_some_and(|i| i.bytes() > room / 4) {
            self.index = None;
            if let Some(form) = &mut self.form {
                form.moves = Some(tree.moves());
            }
        }
    }

    /// `id`'s id attribute was set or removed, or it was made with one.
    pub fn identified(&mut self, tree: &MutableDocument, id: NodeId, call: &mut Binding<'_>) {
        self.version += 1;
        if let Some(ids) = &mut self.ids {
            if !ids.enter(tree, self.seed, id, call) {
                self.ids = None;
            }
        }
    }

    /// A form attribute changes ownership without moving a control.
    pub fn forget_form(&mut self) {
        self.form = None;
    }

    /// Only the active document can consult or populate the id index.
    pub fn by_id(
        &mut self,
        tree: &MutableDocument,
        scope: NodeId,
        key: &str,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Option<NodeId>, Termination> {
        if key.is_empty() {
            return Ok(None);
        }
        let doc = tree.document();
        let active = scope == doc.root();
        if active && self.walked >= doc.len() && !self.crowded {
            self.walked = 0;
            self.ids = Ids::new(tree, self.seed, host, call)?;
            self.crowded = self.ids.is_none();
        }
        if let Some(ids) = self.ids.as_ref().filter(|_| active) {
            if let Ok(found) = ids.find(tree, self.seed, key, call) {
                return Ok(found);
            }
        }
        for (id, node) in descendants(doc, scope) {
            call.charge(1);
            self.walked += usize::from(active && self.ids.is_none());
            check(host)?;
            if let Some(e) = node.element() {
                call.charge(e.attributes.len() as u32);
                if e.attribute("id").is_some_and(|id| {
                    call.charge(id.len() as u32);
                    id == key
                }) {
                    return Ok(Some(id));
                }
            }
        }
        Ok(None)
    }

    /// `form`'s controls in tree order, of the document's tree or of the
    /// detached element's it is in, kept until an edit changes an id or
    /// ends the index, or for a form it does not hold moves any node.
    pub fn controls(
        &mut self,
        tree: &mut MutableDocument,
        state: &Controls,
        form: NodeId,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<&[NodeId], Termination> {
        let kept = self.form.as_ref().is_some_and(|f| {
            f.id == form
                && f.version == self.version
                && match f.moves {
                    Some(moves) => moves == tree.moves(),
                    None => self.index.as_ref().is_some_and(|i| i.current(tree)),
                }
        });
        if !kept {
            self.index(tree, host, call)?;
            let controls = self.gather(tree, state, form, host, call)?;
            let held = self.index.as_mut().is_some_and(|i| i.contains(form));
            self.form = Some(Form {
                id: form,
                version: self.version,
                moves: (!held).then(|| tree.moves()),
                controls,
            });
        }
        Ok(self.form.as_ref().map_or(&[], |f| f.controls.as_slice()))
    }

    fn gather(
        &mut self,
        tree: &MutableDocument,
        state: &Controls,
        form: NodeId,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<BudgetVec<NodeId>, Termination> {
        let bad = Termination::Fault(Fault::Corrupt);
        let name = Ids::of(tree, form, call);
        // Controls elsewhere name the form by its id, in the document only.
        let named = match name {
            Some(name) => self.by_id(tree, tree.document().root(), name, host, call)? == Some(form),
            None => false,
        };
        let mut scope = form;
        while let Some(parent) = element_parent(tree, scope) {
            call.charge(1);
            scope = parent;
        }
        if tree.node(scope).and_then(|n| n.parent()) == Some(tree.root()) {
            scope = tree.root();
        }
        let index = self.index.as_mut().ok_or(bad)?;
        let mut stopped = None;
        let queried = index.query(tree, scope, state, &mut || {
            stopped = check(host).err();
            stopped.is_some()
        });
        let (whole, steps) = queried.map_err(|e| refused(e, stopped))?;
        call.charge(steps as u32);
        let mut controls = BudgetVec::new(tree.budget())?;
        for element in whole.candidates() {
            call.charge(1);
            check(host)?;
            let id = element.node_id();
            let e = tree.node(id).and_then(|n| n.element()).ok_or(bad)?;
            if !listed(e) {
                continue;
            }
            call.charge(e.attributes.len() as u32);
            let owned = match e.attribute("form") {
                Some(owner) => {
                    call.charge(owner.len() as u32);
                    named && name == Some(owner) && scope == tree.root()
                }
                None => {
                    let mut at = id;
                    loop {
                        call.charge(1);
                        match element_parent(tree, at) {
                            Some(p)
                                if tree.node(p).and_then(|n| n.element()).is_some_and(is_form) =>
                            {
                                break p == form
                            }
                            Some(p) => at = p,
                            None => break false,
                        }
                    }
                }
            };
            if owned {
                controls.try_push(id)?;
            }
        }
        Ok(controls)
    }
}

fn element_parent(tree: &MutableDocument, id: NodeId) -> Option<NodeId> {
    tree.node(id)?
        .parent()
        .filter(|&p| tree.node(p).is_some_and(|n| n.element().is_some()))
}
fn is_form(e: &Tag) -> bool {
    e.namespace == Namespace::Html && e.name.as_str() == "form"
}
fn listed(e: &Tag) -> bool {
    e.namespace == Namespace::Html
        && matches!(e.name.as_str(), "input" | "button" | "textarea" | "select")
}
pub(super) fn refused(error: td_dom::Error, stopped: Option<Termination>) -> Termination {
    match error {
        td_dom::Error::Memory(e) => e.into(),
        _ => stopped.unwrap_or(Termination::Fault(Fault::Corrupt)),
    }
}

impl Dom {
    // Like tag collections the wrapper keeps these slots until a move.
    // A text node in the list has an observable identity even before
    // its first indexed read, so setText must not reuse it.
    pub(super) fn child_list(
        &mut self,
        parent: NodeId,
        elements: bool,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'_>, BindingError> {
        self.scratch.clear();
        let mut next = self.tree.node(parent).and_then(|n| n.first_child());
        while let Some(id) = next {
            check(host)?;
            call.charge(1);
            let node = self
                .tree
                .node(id)
                .ok_or(Fault::Corrupt)
                .map_err(Termination::from)?;
            next = node.next_sibling();
            if !elements || node.element().is_some() {
                self.expose(id)?;
                pack_slot(&mut self.scratch, id)?;
            }
        }
        Ok(Reply::Text(self.scratch.as_str()))
    }

    /// How many controls a form has, or with an index that one's node.
    pub(super) fn form_control(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        form: NodeId,
        at: Option<f64>,
    ) -> Result<Reply<'static>, BindingError> {
        let controls = self
            .lookups
            .controls(&mut self.tree, &self.controls, form, host, call)?;
        call.charge(1);
        let reply = match at {
            None => Reply::Number(controls.len() as f64),
            // The caller's index is a uint32.
            Some(at) => match controls.get(at as usize).copied() {
                Some(id) => self.expose(id)?,
                None => Reply::Null,
            },
        };
        self.lookups.settle(&self.tree);
        Ok(reply)
    }
}
