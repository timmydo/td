//! Numeric slots resolve through a checked table. Only the tree creates
//! node identities, and a published identity survives detachment.
pub(super) mod canvas;
pub(super) mod controls;
mod copying;
mod lookup;
#[cfg(test)]
pub(crate) use lookup::counted;
mod markup;
mod nodes;
mod style;
mod sweep;
pub(crate) mod window;
use controls::{Controls, Field};
use td_alloc::{BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_css::selectors::{Element, MatchBudget, SelectorList};
use td_html::document::{
    mutable::{Fuel, MutableDocument, MutationError},
    Document, Namespace, NodeId,
};
use td_html::html5::{ParseLimits, MAX_WORK};
use td_js::{Binding, BindingError, Fault, Host, Reply, StrView, Termination};

/// What the first `base` with an `href` gives the page, judged when it
/// came to be the first (HTML, "frozen base URL").
struct Base {
    id: NodeId,
    /// None for a page without an address.
    url: Option<BudgetShared<td_url::Url>>,
    /// The page's address then, as it was written, if that is the base.
    own: Option<BudgetString>,
}

pub(super) struct Dom {
    pub tree: MutableDocument,
    pub epoch: u64,
    // Most recent epoch that can change a projected node without a record.
    pub layout_reset: u64,
    shadows: BudgetVec<(NodeId, NodeId)>,
    /// Slots ever named by an observer, modulo 1024. A possible hit
    /// still needs the live registration on the wrapper.
    observed: [u64; 16],
    pub shadow_dirty: bool,
    geometry: crate::Geometry,
    collect_at: usize,
    collect_bytes: usize,
    collect_shadows: usize,
    pub(crate) sweeping: bool,
    pub(crate) swept: bool,
    sweep: Option<sweep::Sweep>,
    ids: BudgetVec<Option<NodeId>>,
    lookups: lookup::Lookups,
    class_edits: u64,
    name_edits: u64,
    scratch: BudgetString,
    attribute_name: BudgetString,
    pub controls: Controls,
    pub canvases: Option<canvas::Bitmaps>,
    pub image_interest: bool,
    pub errors: u32,
    timer_origin: Option<u64>,
    pub next_timer: Option<u64>,
    pub observations: Option<bool>,
    pub ui: crate::UiInterest,
    pub window: crate::WindowRequests,
    pub activating: bool,
    pub completing: bool,
    pub direct: Option<NodeId>,
    pub passkey: Option<crate::PasskeyRequest>,
    pub submission: Option<crate::FormRequest>,
    pub timer_level: u32,
    pub pending_scripts: BudgetVec<NodeId>,
    pub added_scripts: Option<crate::session::modules::AddedScripts>,
    pub current_script: Option<NodeId>,
    strings: bool,
    pub dynamic_import: bool,
    pub document_cookie: bool,
    pub history: Option<super::history::History>,
    pub address: Option<BudgetString>,
    pub rules: Option<td_alloc::BudgetShared<crate::script::Resources>>,
    base: Option<Base>,
    /// Each `base` with an `href`, all of them the parser's: a script can
    /// move and remove one, but write no `href`.
    bases: BudgetVec<NodeId>,
    /// `tree.moves()` when `base` was last looked at.
    settled: Option<u64>,
    pub sockets: Option<super::socket::Queue>,
    pub workers: Option<super::workers::Pool>,
    pub fetch: Option<super::fetch::Queue>,
}

pub(super) struct Environment<'a> {
    pub dom: &'a mut Dom,
    pub host: &'a mut dyn crate::PageHost,
}

pub(super) fn refusal(e: MutationError) -> Termination {
    match e {
        MutationError::Bytes | MutationError::Allocation => Termination::OutOfMemory,
        MutationError::Work => Termination::Deadline,
        _ => Termination::Fault(Fault::Bound),
    }
}

// The isolated engine deliberately erases native error messages. Only
// successful node edits can return a number, boolean or undefined, so
// use a text result to carry a DOM exception name across that boundary.
fn edit_reply(
    result: Result<Reply<'static>, BindingError>,
) -> Result<Reply<'static>, BindingError> {
    match result {
        Err(BindingError::Type(
            name @ ("InvalidCharacterError"
            | "NamespaceError"
            | "NoModificationAllowedError"
            | "NotFoundError"
            | "HierarchyRequestError"
            | "NotSupportedError"),
        )) => Ok(Reply::Text(name)),
        other => other,
    }
}

fn edit(e: MutationError) -> BindingError {
    match e {
        MutationError::HierarchyRequest | MutationError::Depth => {
            BindingError::Type("HierarchyRequestError")
        }
        MutationError::NotFound => BindingError::Type("NotFoundError"),
        MutationError::Input
        | MutationError::NameBytes
        | MutationError::AttributeBytes
        | MutationError::AttributesPerTag
        | MutationError::Nodes
        | MutationError::Attributes => BindingError::Range("Document limit exceeded"),
        _ => refusal(e).into(),
    }
}

// Refuse a conversion over the field limit before reserving its bytes.
pub(super) fn bounded_string(
    host: &mut dyn Host,
    out: &mut BudgetString,
    input: StrView<'_>,
    limit: usize,
) -> Result<bool, BindingError> {
    Ok(convert_string(host, out, input, limit, false)?.is_none())
}

pub(super) fn bounded_address(
    host: &mut dyn crate::PageHost,
    out: &mut BudgetString,
    input: StrView<'_>,
    limit: usize,
) -> Result<bool, BindingError> {
    if let Some(length) = convert_string(host, out, input, limit, true)? {
        host.long_address(length);
        return Ok(false);
    }
    Ok(true)
}

fn convert_string(
    host: &mut dyn Host,
    out: &mut BudgetString,
    input: StrView<'_>,
    limit: usize,
    measure: bool,
) -> Result<Option<crate::address::Length>, BindingError> {
    use crate::address::Length;
    if input.len() > limit {
        return Ok(Some(Length::Utf16(input.len())));
    }
    let mut bytes = 0usize;
    for (i, ch) in char::decode_utf16(input.units()).enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        bytes = bytes.saturating_add(ch.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8());
        if !measure && bytes > limit {
            return Ok(Some(Length::Bytes(bytes)));
        }
    }
    if bytes > limit {
        let extra = limit.saturating_sub(crate::address::MAX_URL);
        return Ok(Some(Length::Bytes(bytes - extra)));
    }
    if bytes > out.capacity() {
        *out = td_alloc::BudgetString::with_capacity(out.budget(), bytes)
            .map_err(Termination::from)?;
    }
    string(host, out, input)?;
    Ok(None)
}

fn string(host: &mut dyn Host, out: &mut BudgetString, v: StrView<'_>) -> Result<(), BindingError> {
    out.clear();
    for (i, c) in char::decode_utf16(v.units()).enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        out.try_push(c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .map_err(Termination::from)?;
    }
    Ok(())
}

pub(super) fn check(host: &mut dyn Host) -> Result<(), Termination> {
    if host.cancelled() {
        return Err(Termination::Cancelled);
    }
    if host.deadline().is_some_and(|d| host.now() >= d) {
        return Err(Termination::Deadline);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Query {
    First,
    All,
    Matches,
    Closest,
}

fn observation(id: NodeId) -> (usize, u64) {
    ((id.index() / 64) % 16, 1u64 << (id.index() % 64))
}

// A parsed slot fits in two nine-bit UTF-16 units.
fn pack_slot(out: &mut BudgetString, id: NodeId) -> Result<(), Termination> {
    let slot = id.index();
    if slot >= (1 << 18) {
        return Err(Fault::Corrupt.into());
    }
    for part in [slot >> 9, slot & 511] {
        out.try_push(char::from_u32(part as u32).ok_or(Fault::Corrupt)?)?;
    }
    Ok(())
}

fn css_error(error: td_css::Error) -> BindingError {
    match error {
        td_css::Error::Memory(e) => Termination::from(e).into(),
        td_css::Error::Limit(_) => BindingError::Range("Selector limit exceeded"),
        _ => Termination::Fault(Fault::Corrupt).into(),
    }
}

impl Dom {
    pub fn new(
        doc: Document,
        limits: ParseLimits,
        seed: [u64; 2],
        strings: bool,
    ) -> Result<Self, Termination> {
        let mut ids = BudgetVec::filled(doc.budget(), doc.len(), None)?;
        let mut controls = Controls::new(doc.budget())?;
        let mut bases = BudgetVec::new(doc.budget())?;
        for (id, node) in doc.nodes() {
            if let Some(e) = node.element() {
                controls.register(id, e, false)?;
                if base_href(e).is_some() {
                    bases.try_push(id)?;
                }
            }
            if id == doc.root() || node.element().is_some() {
                *ids.get_mut(id.index()).ok_or(Fault::Corrupt)? = Some(id);
            }
        }
        let scratch = BudgetString::new(doc.budget())?;
        let attribute_name = BudgetString::new(doc.budget())?;
        let pending_scripts = BudgetVec::new(doc.budget())?;
        let tree = MutableDocument::for_script(doc, limits).map_err(refusal)?;
        Ok(Self {
            epoch: 0,
            layout_reset: 0,
            class_edits: 0,
            name_edits: 0,
            shadows: BudgetVec::new(tree.budget())?,
            observed: [0; 16],
            shadow_dirty: false,
            geometry: crate::Geometry::default(),
            collect_at: sweep::threshold(&tree),
            collect_shadows: 48,
            collect_bytes: sweep::byte_threshold(&tree, &controls, 0),
            sweeping: false,
            swept: false,
            sweep: None,
            tree,
            controls,
            canvases: None,
            ids,
            lookups: lookup::Lookups::new(seed),
            scratch,
            attribute_name,
            image_interest: false,
            errors: 0,
            timer_origin: None,
            next_timer: None,
            observations: None,
            ui: crate::UiInterest::default(),
            window: crate::WindowRequests::default(),
            activating: false,
            completing: false,
            direct: None,
            passkey: None,
            submission: None,
            timer_level: 0,
            pending_scripts,
            added_scripts: None,
            current_script: None,
            strings,
            dynamic_import: false,
            fetch: None,
            sockets: None,
            workers: None,
            document_cookie: false,
            history: None,
            address: None,
            rules: None,
            base: None,
            bases,
            settled: None,
        })
    }

    fn label_properties(
        &self,
        host: &mut dyn crate::PageHost,
        id: NodeId,
        call: &mut Binding<'_>,
    ) -> Result<Option<td_svg::CustomProperties>, Termination> {
        let Some(label) = self
            .tree
            .node(id)
            .and_then(|n| n.element())
            .filter(|e| e.namespace == Namespace::Svg && e.name.as_str() == "text")
        else {
            return Ok(None);
        };
        if !host.has_computed_style() {
            return Ok(None);
        }
        let (needed, spent) = td_svg::label_uses_variables(label);
        call.charge(spent as u32);
        if !needed {
            return Ok(None);
        }
        // Only the outermost drawing has a box in the page cascade.
        let mut at = id;
        let mut root = None;
        while let Some(node) = self.tree.node(at) {
            call.charge(1);
            check(host)?;
            let Some(e) = node.element().filter(|e| e.namespace == Namespace::Svg) else {
                break;
            };
            if e.name.as_str() == "svg" {
                root = Some(at);
            }
            let Some(parent) = node.parent() else { break };
            at = parent;
        }
        let Some(root) = root else { return Ok(None) };
        if !self.attached_element(host, call, root)? {
            return Ok(None);
        }
        let Some(style) = host.computed_style(crate::LayoutSource(self), root, call)? else {
            return Ok(None);
        };
        Ok(Some(style.style.custom_properties()?))
    }

    // Detached allocation leaves no mutation record. Invalidate a private
    // snapshot even if its slot is reused before publication.
    fn free_node(&mut self, id: NodeId) -> Result<(), MutationError> {
        if let Some(added) = &mut self.added_scripts {
            added.forget(id);
        }
        let linked = self.tree.node(id).is_some_and(|n| n.parent().is_some());
        self.tree.free(id)?;
        self.epoch = self.epoch.saturating_add(1);
        if linked {
            self.layout_reset = self.epoch;
        }
        Ok(())
    }

    // Snapshot the actual root at execution, before the script can
    // move itself. A detached classic still sees its element.
    pub fn start_classic(&mut self, host: &mut dyn Host, id: NodeId) -> Result<(), Termination> {
        if !self.shadows.is_empty() {
            let mut root = id;
            while let Some(parent) = self.tree.node(root).ok_or(Fault::Corrupt)?.parent() {
                check(host)?;
                root = parent;
            }
            if self.shadows.iter().any(|&(_, fragment)| fragment == root) {
                self.current_script = None;
                return Ok(());
            }
        }
        self.current_script = Some(id);
        Ok(())
    }

    pub fn added_count(&self) -> usize {
        self.added_scripts.as_ref().map_or(0, |a| a.len())
    }

    pub fn clear_records(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.layout_reset = self.epoch;
        self.tree.clear_records();
    }

    fn resolve(&self, value: f64) -> Result<NodeId, BindingError> {
        let index = value as usize;
        if index as f64 == value {
            if let Some(&Some(id)) = self.ids.get(index) {
                if self.tree.node(id).is_some() {
                    return Ok(id);
                }
            }
        }
        Err(BindingError::Type("Invalid DOM receiver"))
    }

    pub fn project(
        &self,
        memory: &td_alloc::Budget,
        previous: Option<&Document>,
        shared: bool,
    ) -> Result<Document, MutationError> {
        let snapshot = if !self.shadows.is_empty() {
            let base = self.base.as_ref().map(|base| base.id);
            self.tree
                .snapshot_with_fragments(memory, &self.shadows, base, &mut Fuel::new(MAX_WORK))
        } else if shared {
            self.tree.snapshot_over(memory, previous)
        } else {
            self.tree.snapshot(memory)
        };
        Ok(snapshot?)
    }

    /// The page's address, as its history has it now.
    fn address(&self) -> Option<&str> {
        let entry = self.history.as_ref().and_then(|h| h.state());
        entry.map(|s| s.url).or(self.address.as_deref())
    }

    /// The first `base` with an `href`, the only one that counts. `look`
    /// is told of each step.
    fn first_base(
        &self,
        mut look: impl FnMut(u32) -> Result<(), Termination>,
    ) -> Result<Option<NodeId>, Termination> {
        let document = self.tree.document();
        let root = self.tree.root();
        let mut only = None;
        for &base in self.bases.iter() {
            look(1)?;
            let mut at = document.node(base).and_then(|node| node.parent());
            while let Some(node) = at.filter(|id| *id != root).and_then(|id| document.node(id)) {
                look(1)?;
                // As `walk` enters no foreign subtree.
                let foreign = |e: &td_html::document::Element| e.namespace != Namespace::Html;
                at = node
                    .parent()
                    .filter(|_| !node.element().is_some_and(foreign));
            }
            if at != Some(root) {
                continue;
            }
            if only.is_none() {
                only = Some(base);
                continue;
            }
            // Two are in the document: the tree says which is the first.
            for (id, node) in walk(document, root, html) {
                look(1)?;
                if let Some(e) = node.element().filter(|e| is_base(e)) {
                    look(e.attributes.len() as u32)?;
                    if e.attribute("href").is_some() {
                        return Ok(Some(id));
                    }
                }
            }
            break;
        }
        Ok(only)
    }

    /// Judge the page's base if another element has come to count. Called
    /// before each binding and after each slice, so always before the
    /// page gets another address.
    pub fn settle_base(
        &mut self,
        host: &mut dyn Host,
        mut charge: impl FnMut(u32),
    ) -> Result<(), Termination> {
        let moves = Some(self.tree.moves());
        if self.settled == moves {
            return Ok(());
        }
        let mut looked = 0u32;
        let first = self.first_base(|n| {
            charge(n);
            looked = looked.saturating_add(n);
            if looked >= 1024 {
                looked %= 1024;
                check(host)?;
            }
            Ok(())
        })?;
        if first != self.base.as_ref().map(|base| base.id) {
            let base = first
                .map(|id| self.judge_base(id, &mut charge))
                .transpose()?;
            if self.settled.is_some() {
                self.tree.mark_base_edited();
            }
            self.base = base;
        }
        self.settled = moves;
        Ok(())
    }

    /// What `id` gives the page: its own address where the `href` is
    /// refused or no address. What is handed on is the address judged, so
    /// that nothing reads the text a second time.
    fn judge_base(&self, id: NodeId, charge: &mut impl FnMut(u32)) -> Result<Base, Termination> {
        let b = self.tree.budget();
        let mut base = Base {
            id,
            url: None,
            own: None,
        };
        let href = self.tree.node(id).and_then(|n| {
            let e = n.element()?;
            charge(e.attributes.len() as u32);
            base_href(e)
        });
        let (Some(href), Some(own)) = (href, self.address()) else {
            return Ok(base);
        };
        let Some(page) = crate::address::canonical(b, super::history::without_hash(own))? else {
            return Ok(base);
        };
        let judged = match self.rules.as_deref() {
            Some(rules) => rules.base(&page, href)?,
            None => crate::address::optional(crate::address::base(b, &page, href))?,
        };
        if judged.is_none() {
            base.own = Some(BudgetString::copy(b, own)?);
        }
        let url = judged.unwrap_or(page);
        let bytes = url.retained_bytes();
        base.url = Some(BudgetShared::with_retained_bytes(b, url, bytes)?);
        Ok(base)
    }

    /// The subtree of `id` was taken out and put in: a base in it, which
    /// may still be the first, came to be so again.
    fn moved_base(&mut self, id: NodeId) {
        let Some(base) = self.base.as_ref() else {
            return;
        };
        let parent = |id: &NodeId| self.tree.node(*id)?.parent();
        if core::iter::successors(Some(base.id), parent).any(|at| at == id) {
            self.tree.mark_base_edited();
            self.base = None;
            self.settled = None;
        }
    }

    /// The page's base, none without a `base` element.
    pub fn base(&self) -> Result<Option<BudgetShared<td_url::Url>>, BudgetError> {
        let url = self.base.as_ref().and_then(|base| base.url.as_ref());
        url.map(BudgetShared::try_clone).transpose()
    }

    pub(super) fn hosted(&self, fragment: NodeId, charge: &mut impl FnMut(u32)) -> bool {
        charge(self.shadows.len() as u32);
        self.shadows.iter().any(|&(_, root)| root == fragment)
    }

    pub fn composed_parent(&self, id: NodeId) -> Option<NodeId> {
        self.tree.node(id)?.parent().or_else(|| {
            self.shadows
                .iter()
                .find_map(|&(host, fragment)| (fragment == id).then_some(host))
        })
    }

    pub fn event_target(&self, mut id: NodeId) -> NodeId {
        let root = self.tree.root();
        let mut element = None;
        while let Some(node) = self.tree.node(id) {
            if id == root {
                return element.unwrap_or(root);
            }
            if element.is_none() && node.element().is_some() {
                element = Some(id)
            }
            let Some(parent) = self.composed_parent(id) else {
                break;
            };
            id = parent;
        }
        root
    }

    /// Lets go of what lookups keep between a task's calls.
    pub fn end_lookups(&mut self) {
        self.lookups.clear();
    }

    #[cfg(test)]
    pub fn keeps_lookups(&self) -> bool {
        self.lookups.keeps()
    }

    #[cfg(test)]
    pub fn keeps_index(&self) -> bool {
        self.lookups.keeps_index()
    }

    #[cfg(test)]
    pub fn id_slots(&self) -> usize {
        self.lookups.id_slots()
    }

    pub fn trim(&mut self) {
        for buffer in [&mut self.scratch, &mut self.attribute_name] {
            if buffer.capacity() > 4096 {
                if let Ok(empty) = BudgetString::new(buffer.budget()) {
                    *buffer = empty;
                }
            }
        }
    }
    fn section(
        &mut self,
        scope: NodeId,
        head: bool,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let doc = self.tree.document();
        let mut found = None;
        for (id, n) in doc.children(scope) {
            call.charge(1);
            check(host)?;
            let Some(e) = n.element() else { continue };
            if e.namespace == Namespace::Html && e.name.as_str() == "html" {
                for (child, n) in doc.children(id) {
                    call.charge(1);
                    check(host)?;
                    if n.element().is_some_and(|e| {
                        e.namespace == Namespace::Html
                            && if head {
                                e.name.as_str() == "head"
                            } else {
                                matches!(e.name.as_str(), "body" | "frameset")
                            }
                    }) {
                        found = Some(child);
                        break;
                    }
                }
            }
            break;
        }
        match found {
            Some(id) => self.expose(id),
            None => Ok(Reply::Null),
        }
    }
    fn title(
        &mut self,
        scope: NodeId,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        target: bool,
    ) -> Result<Reply<'_>, BindingError> {
        let doc = self.tree.document();
        let mut root = None;
        for (id, n) in doc.children(scope) {
            call.charge(1);
            check(host)?;
            if let Some(e) = n.element() {
                root = Some((id, e.namespace, e.name.as_str() == "svg"));
                break;
            }
        }
        let mut title = None;
        if let Some((svg, Namespace::Svg, true)) = root {
            for (id, n) in doc.children(svg) {
                call.charge(1);
                check(host)?;
                if n.element()
                    .is_some_and(|e| e.namespace == Namespace::Svg && e.name.as_str() == "title")
                {
                    title = Some(id);
                    break;
                }
            }
            if target && title.is_none() {
                // Only an SVG root inserts its title before the first child.
                return Ok(Reply::Bool(false));
            }
        } else {
            if target && !matches!(root, Some((_, Namespace::Html, _))) {
                return Ok(Reply::Undefined);
            }
            for (id, n) in descendants(doc, scope) {
                call.charge(1);
                check(host)?;
                if n.element()
                    .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == "title")
                {
                    title = Some(id);
                    break;
                }
            }
        }
        if target {
            return match title {
                Some(id) => self.expose(id),
                None => Ok(Reply::Null),
            };
        }
        let Some(title) = title else {
            return Ok(Reply::Text(""));
        };
        self.scratch.clear();
        let mut space = false;
        for (_, child) in doc.children(title) {
            call.charge(1);
            check(host)?;
            let Some(text) = child.text() else { continue };
            call.charge(text.len() as u32);
            for (index, c) in text.chars().enumerate() {
                if index % 1024 == 0 {
                    check(host)?
                }
                if c.is_ascii_whitespace() {
                    space = !self.scratch.is_empty();
                } else {
                    if space {
                        self.scratch.try_push(' ').map_err(Termination::from)?;
                        space = false;
                    }
                    self.scratch.try_push(c).map_err(Termination::from)?;
                }
            }
        }
        Ok(Reply::Text(self.scratch.as_str()))
    }

    fn find(
        &mut self,
        scope: NodeId,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let found = self
            .lookups
            .by_id(&self.tree, scope, self.scratch.as_str(), host, call)?;
        match found {
            Some(id) => self.expose(id),
            None => Ok(Reply::Null),
        }
    }

    fn select(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        query: Query,
        id: NodeId,
    ) -> Result<Reply<'_>, BindingError> {
        let input = call.text(2)?;
        if input.len() > td_css::MAX_INPUT_BYTES {
            return Err(BindingError::Range("Selector limit exceeded"));
        }
        string(host, &mut self.scratch, input)?;
        call.charge(self.scratch.len() as u32);
        let parsed = SelectorList::parse_with_budget(self.scratch.as_str(), self.tree.budget());
        self.scratch.clear();
        self.trim();
        check(host)?;
        let selector = match parsed {
            Err(td_css::Error::InvalidSelector) => return Ok(Reply::Undefined),
            result => result.map_err(css_error)?,
        };
        // A script may catch what a match throws, and go on.
        let found = self.matched(host, call, query, id, &selector);
        self.lookups.settle(&self.tree);
        match (query, found?) {
            (Query::Matches, found) => Ok(Reply::Bool(found.is_some())),
            (Query::All, _) => Ok(Reply::Text(self.scratch.as_str())),
            (_, None) => Ok(Reply::Null),
            (_, Some(id)) => Ok(Reply::Number(id.index() as f64)),
        }
    }

    /// The query's element, or for `All` none and their slots in `scratch`.
    fn matched(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        query: Query,
        id: NodeId,
        selector: &SelectorList,
    ) -> Result<Option<NodeId>, BindingError> {
        let index = self.lookups.index(&mut self.tree, host, call)?;
        let mut stopped = None;
        let queried = index.query(&self.tree, id, &self.controls, &mut || {
            stopped = check(host).err();
            stopped.is_some()
        });
        let (tree, steps) = queried.map_err(|e| lookup::refused(e, stopped))?;
        call.charge(steps as u32);
        check(host)?;
        // A budget an element: how many a document has is its node
        // limit's to bound, and the deadline, read between them, the time.
        let mut matches = |element| {
            let mut work = MatchBudget::default();
            let result = selector.test(&element, &mut work);
            call.charge(work.used() as u32);
            check(host)?;
            result.map_err(css_error)
        };
        let mut found = None;
        match query {
            Query::Matches => {
                if let Some(element) = tree.element(id) {
                    found = matches(element)?.then_some(id);
                }
            }
            Query::Closest => {
                let mut current = tree.element(id);
                while let Some(element) = current {
                    if matches(element)? {
                        found = Some(element.node_id());
                        break;
                    }
                    current = element.parent();
                }
            }
            Query::First | Query::All => {
                for element in tree.candidates() {
                    if matches(element)? {
                        if matches!(query, Query::First) {
                            found = Some(element.node_id());
                            break;
                        }
                        pack_slot(&mut self.scratch, element.node_id())?;
                    }
                }
            }
        }
        Ok(found)
    }

    fn set_text(&mut self, id: NodeId, fuel: &mut Fuel) -> Result<(), MutationError> {
        let old = self
            .tree
            .node(id)
            .and_then(|n| n.first_child())
            .filter(|&c| {
                self.tree
                    .node(c)
                    .is_some_and(|n| n.next_sibling().is_none() && n.text().is_some())
                    && self.ids.get(c.index()).is_none_or(Option::is_none)
            });
        if let Some(child) = old.filter(|_| !self.scratch.is_empty()) {
            return self.tree.set_data(child, self.scratch.as_str(), fuel);
        }
        let text = if self.scratch.is_empty() {
            None
        } else {
            Some(self.tree.create_text(self.scratch.as_str(), fuel)?)
        };
        if let Err(error) = self.tree.replace_children(id, text, fuel) {
            if let Some(c) = text {
                self.free_node(c)?;
            }
            return Err(error);
        }
        // Only an unexposed sole text child can be reused or reclaimed.
        if let Some(c) = old {
            self.free_node(c)?;
        }
        Ok(())
    }
}

pub(super) fn descendants(
    doc: &Document,
    root: NodeId,
) -> impl Iterator<Item = (NodeId, &td_html::document::Node)> {
    walk(doc, root, |_| true)
}

// td-page ignores even HTML descendants of a foreign subtree when it
// picks the page base. DOM operations still see those nodes.
fn html(e: &td_html::document::Element) -> bool {
    e.namespace == Namespace::Html
}

pub(super) fn walk(
    doc: &Document,
    root: NodeId,
    descend: fn(&td_html::document::Element) -> bool,
) -> impl Iterator<Item = (NodeId, &td_html::document::Node)> {
    let mut next = doc.node(root).and_then(|n| n.first_child());
    core::iter::from_fn(move || {
        let id = next?;
        let node = doc.node(id)?;
        next = node
            .first_child()
            .filter(|_| node.element().is_none_or(descend))
            .or_else(|| {
                let mut at = id;
                while at != root {
                    let n = doc.node(at)?;
                    if let Some(s) = n.next_sibling() {
                        return Some(s);
                    }
                    at = n.parent()?;
                }
                None
            });
        Some((id, node))
    })
}

fn is_base(e: &td_html::document::Element) -> bool {
    e.namespace == Namespace::Html && e.name.as_str() == "base"
}

/// The `href` that makes an element a page's base, if it is the first.
fn base_href(e: &td_html::document::Element) -> Option<&str> {
    if is_base(e) {
        e.attribute("href")
    } else {
        None
    }
}

pub(super) fn page_base<'d>(
    doc: &'d Document,
    host: &mut dyn Host,
) -> Result<Option<(NodeId, &'d str)>, Termination> {
    for (id, node) in walk(doc, doc.root(), html) {
        check(host)?;
        if let Some(href) = node.element().and_then(base_href) {
            return Ok(Some((id, href)));
        }
    }
    Ok(None)
}

impl Host for Environment<'_> {
    fn wall_time_ms(&mut self) -> i64 {
        self.host.wall_time_ms()
    }
    fn utc_offset_seconds(&self, seconds: i64) -> i32 {
        self.host.utc_offset_seconds(seconds)
    }
    fn time_zone_offsets(&self) -> &[i32] {
        self.host.time_zone_offsets()
    }
    fn now(&mut self) -> u64 {
        self.host.now()
    }
    fn deadline(&self) -> Option<u64> {
        self.host.deadline()
    }
    fn cancelled(&self) -> bool {
        self.host.cancelled()
    }
    fn random_u64(&mut self) -> u64 {
        self.host.random_u64()
    }
    fn print(&mut self, s: StrView<'_>) {
        self.host.print(s)
    }
    fn allow_dynamic_import(&self) -> bool {
        self.dom.dynamic_import
    }
    fn allow_compile_strings(&self) -> bool {
        self.dom.strings && self.host.allow_compile_strings()
    }

    fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        let dom = &mut self.dom;
        dom.trim();
        dom.settle_base(self.host, |n| call.charge(n))?;
        let jobs = call.in_jobs();
        let op = call.text(0)?;
        let is = |name: &[u8]| op.same(StrView::Latin1(name));
        #[cfg(test)]
        if !is(b"sweep") {
            counted::CALLS.set(counted::CALLS.get() + 1);
        }
        if dom.swept || dom.sweeping != is(b"sweep") {
            return Err(Termination::Fault(Fault::Corrupt).into());
        }
        if is(b"hasWorkers") {
            return Ok(Reply::Bool(dom.workers.is_some()));
        }
        if is(b"worker") {
            return dom
                .workers
                .as_mut()
                .ok_or(Termination::Fault(Fault::Corrupt))?
                .binding(self.host, call);
        }
        if is(b"userAgent") {
            return Ok(Reply::Text(self.host.user_agent()));
        }
        if is(b"randomBytes") {
            return super::random_bytes(self.host, call);
        }
        if is(b"dataKind") {
            return Ok(call.data_kind(1)?.map_or(Reply::Null, Reply::Text));
        }
        if is(b"canvasEnabled") {
            return Ok(Reply::Bool(dom.canvases.is_some()));
        }
        if is(b"canvas") {
            return dom.canvas_call(self.host, call);
        }
        if is(b"hasGeometry") {
            return Ok(Reply::Bool(self.host.has_geometry()));
        }
        if is(b"window") {
            return dom.window_call(self.host, call);
        }
        if is(b"hasViewport") {
            return Ok(Reply::Bool(self.host.viewport().is_some()));
        }
        if is(b"viewport") || is(b"matchMedia") {
            use td_css::conditions::{media_matches_with_budget, MAX_MEDIA_BYTES};
            let view = self
                .host
                .viewport()
                .ok_or(BindingError::Type("Viewport unavailable"))?;
            if is(b"viewport") {
                return Ok(Reply::Number(match call.number(1)? {
                    0.0 => view.width,
                    1.0 => view.height,
                    2.0 => view.resolution_dppx,
                    _ => return Err(Termination::Fault(Fault::Corrupt).into()),
                }));
            }
            if !bounded_string(self.host, &mut dom.scratch, call.text(1)?, MAX_MEDIA_BYTES)? {
                return Err(BindingError::Range("Media query too long"));
            }
            call.charge(64 + dom.scratch.len() as u32 * 16);
            let matches = media_matches_with_budget(&dom.scratch, &view, dom.tree.budget());
            dom.scratch.clear();
            dom.trim();
            check(self.host)?;
            return Ok(Reply::Bool(match matches {
                Ok(result) => result,
                Err(td_css::Error::Memory(e)) => return Err(Termination::from(e).into()),
                Err(_) => false,
            }));
        }
        if is(b"passkey") {
            if !dom.activating || dom.passkey.is_some() {
                return Ok(Reply::Bool(false));
            }
            let Some(address) = dom.address.as_deref() else {
                return Ok(Reply::Bool(false));
            };
            call.charge((address.len() + 512) as u32);
            let Some(url) = crate::address::canonical(dom.tree.budget(), address)? else {
                return Ok(Reply::Bool(false));
            };
            let host = url.destination.host.as_str();
            if !url.https
                || !host.contains('.')
                || host.starts_with('[')
                || host.ends_with('.')
                || host.ends_with(".invalid")
                || host.parse::<core::net::IpAddr>().is_ok()
                || !call.text(1)?.same(StrView::Latin1(host.as_bytes()))
            {
                return Ok(Reply::Bool(false));
            }
            let field = |i| -> Result<Option<[u8; 32]>, BindingError> {
                Ok(call.buffer_source(i)?.and_then(|v| v.try_into().ok()))
            };
            let Some(challenge) = field(2)? else {
                return Ok(Reply::Bool(false));
            };
            let handle = if call.number(3)? == 1.0 {
                let Some(handle) = field(4)? else {
                    return Ok(Reply::Bool(false));
                };
                Some(handle)
            } else {
                None
            };
            dom.passkey = Some(crate::PasskeyRequest { challenge, handle });
            return Ok(Reply::Bool(true));
        }
        if is(b"directSubmit") {
            if dom.completing && dom.direct.is_none() {
                dom.direct = Some(dom.resolve(call.number(1)?)?);
                return Ok(Reply::Bool(true));
            }
            return Ok(Reply::Bool(false));
        }
        if is(b"publicField") {
            let node = dom.resolve(call.number(1)?)?;
            return Ok(Reply::Bool(dom.controls.read(node).is_some()));
        }
        if is(b"editedText") {
            let node = dom.resolve(call.number(1)?)?;
            return Ok(Reply::Bool(dom.controls.edited_text(node)));
        }
        if is(b"requestSubmit") || is(b"reportInvalid") {
            let report_only = is(b"reportInvalid");
            let form = dom.resolve(call.number(1)?)?;
            let which = call.number(2)?;
            let button = if which == -1.0 {
                None
            } else {
                Some(dom.resolve(which)?)
            };
            dom.submission = Some(crate::FormRequest {
                form,
                button,
                invalid: if report_only {
                    Some(dom.resolve(call.number(3)?)?)
                } else {
                    None
                },
            });
            return Ok(Reply::Undefined);
        }
        if is(b"observeGeometry") {
            dom.observations = (call.number(1)? > 0.0).then_some(true);
            return Ok(Reply::Undefined);
        }
        if is(b"svgBox") {
            if !self.host.has_geometry() {
                return Err(BindingError::Type("Geometry unavailable"));
            }
            let id = dom.resolve(call.number(1)?)?;
            let text = call.number(2)? != 0.0;
            if text
                && !dom
                    .tree
                    .node(id)
                    .and_then(|n| n.element())
                    .is_some_and(|e| e.name.as_str() == "text")
            {
                return Err(BindingError::Type("Expected SVG text"));
            }
            check(self.host)?;
            let properties = dom.label_properties(self.host, id, call)?;
            let (result, work) = td_svg::object_bounds(
                dom.tree.document(),
                id,
                dom.tree.budget(),
                properties.as_ref(),
            );
            call.charge(work as u32);
            check(self.host)?;
            let rect = match result {
                Ok(Some(rect)) => rect,
                Ok(None) => return Err(BindingError::Type("Expected SVG graphics")),
                Err(td_svg::Error::Memory) => return Err(Termination::OutOfMemory.into()),
                Err(_) => return Err(BindingError::Range("SVG measurement limit")),
            };
            if text {
                return Ok(Reply::Number(f64::from(rect.width)));
            }
            dom.geometry = crate::Geometry {
                x: f64::from(rect.x),
                y: f64::from(rect.y),
                width: f64::from(rect.width),
                height: f64::from(rect.height),
                ..crate::Geometry::default()
            };
            return Ok(Reply::Number(dom.geometry.x));
        }
        if is(b"geometry") {
            if !self.host.has_geometry() {
                return Err(BindingError::Type("Geometry unavailable"));
            }
            let id = dom.resolve(call.number(1)?)?;
            check(self.host)?;
            dom.geometry = self.host.geometry(crate::LayoutSource(dom), id, call)?;
            check(self.host)?;
            return Ok(Reply::Number(dom.geometry.x));
        }
        if is(b"geometryField") {
            let g = dom.geometry;
            return Ok(Reply::Number(match call.number(1)? {
                1.0 => g.y,
                2.0 => g.width,
                3.0 => g.height,
                4.0 => g.client_width,
                5.0 => g.client_height,
                6.0 => g.content_x,
                7.0 => g.content_y,
                8.0 => g.content_width,
                9.0 => g.content_height,
                10.0 => g.viewport_width,
                11.0 => g.viewport_height,
                12.0 => return Ok(Reply::Bool(g.visible.is_some())),
                13.0 => g.visible.map_or(0.0, |[x, _, _, _]| x),
                14.0 => g.visible.map_or(0.0, |[_, y, _, _]| y),
                15.0 => g.visible.map_or(0.0, |[_, _, r, _]| r),
                16.0 => g.visible.map_or(0.0, |[_, _, _, b]| b),
                17.0 => g.client_width.max(g.scroll_width),
                18.0 => g.client_height.max(g.scroll_height),
                19.0 => g.scroll_left,
                20.0 => g.scroll_top,
                _ => return Err(Termination::Fault(Fault::Corrupt).into()),
            }));
        }
        if is(b"sweep") {
            return dom.sweep_call(self.host, call);
        }
        if is(b"hasHistory") {
            return Ok(Reply::Bool(dom.history.is_some()));
        }
        if is(b"history") {
            let base = dom.base.as_ref().and_then(|base| base.url.as_deref());
            let history = dom.history.as_mut();
            return history
                .ok_or(BindingError::Type("History unavailable"))?
                .call(self.host, base, call);
        }
        if is(b"documentURL") {
            return Ok(dom.address().map_or(Reply::Null, Reply::Text));
        }
        if is(b"currentScript") {
            return match dom.current_script.filter(|_| !jobs) {
                Some(node) => dom.expose(node),
                None => Ok(Reply::Null),
            };
        }
        if is(b"addedScript") {
            use crate::script::{self, LeftOut, Step};
            let id = dom.resolve(call.number(1)?)?;
            let script = dom.tree.node(id).and_then(|n| n.element()).and_then(|e| {
                // Charge the classifier's lookups and the values it
                // may trim even when there is no usable source.
                call.charge((e.attributes.len() as u32).saturating_mul(9));
                for a in &e.attributes {
                    if matches!(a.name.as_str(), "type" | "for" | "event" | "src") {
                        call.charge(a.value.len() as u32);
                    }
                }
                script::classify(e)
            });
            let Some((script, source)) = script.and_then(|s| Some((s, s.src?))) else {
                return Ok(Reply::Bool(false));
            };
            // Recheck the child's signal against the actual tree and the
            // browser's own record of fresh createElement identities.
            if dom.added_scripts.is_some() {
                let mut at = id;
                while at != dom.tree.root() {
                    call.charge(65);
                    check(self.host)?;
                    let Some(parent) = dom.composed_parent(at) else {
                        return Ok(Reply::Bool(false));
                    };
                    at = parent;
                }
                if !dom.added_scripts.as_mut().is_some_and(|a| a.forget(id)) {
                    return Ok(Reply::Bool(false));
                }
            }
            call.charge(source.len().min(crate::address::MAX_URL) as u32);
            self.host.scripts(Step::Added);
            if let Some(page) = dom
                .address()
                .map(super::history::without_hash)
                .map(|url| crate::address::canonical(dom.tree.budget(), url))
                .transpose()?
                .flatten()
            {
                let base = dom
                    .base
                    .as_ref()
                    .and_then(|b| b.url.as_deref())
                    .unwrap_or(&page);
                let upgrade = dom.rules.as_deref().is_some_and(|rules| rules.upgrades());
                if let Some(resolved) = script::resolve(dom.tree.budget(), base, source, upgrade)
                    .map_err(Termination::from)?
                {
                    let url = &resolved.0;
                    if let Some(added) = &mut dom.added_scripts {
                        // Freeze both the judged live base and the attributes.
                        let integrity = dom
                            .tree
                            .node(id)
                            .and_then(|n| n.element())
                            .and_then(|e| e.attribute("integrity"));
                        call.charge(integrity.map_or(0, |s| s.len() as u32));
                        let mut input = BudgetString::copy(dom.tree.budget(), url.origin())
                            .map_err(Termination::from)?;
                        input
                            .try_push_str(url.path_and_query())
                            .map_err(Termination::from)?;
                        // The async resolver refuses even an empty fragment.
                        // Keep that fact, never the fragment's contents.
                        if source.contains('#') {
                            input.try_push('#').map_err(Termination::from)?;
                        }
                        added.enqueue(id, script.kind, script.mode, input, integrity)?;
                        if added.started {
                            self.host
                                .scripts(Step::Waiting(dom.pending_scripts.len() + added.len()));
                        }
                        return Ok(Reply::Bool(true));
                    }
                    if let Some(why) = LeftOut::away(url, &page) {
                        self.host.left_out(why, Some(url));
                    }
                }
            }
            return Ok(Reply::Number(1.0));
        }
        if is(b"baseURI") {
            return match &dom.base {
                Some(Base { own: Some(own), .. }) => Ok(Reply::Text(own.as_str())),
                Some(Base { url: Some(url), .. }) => super::url::base(url, call, &mut dom.scratch),
                _ => Ok(dom.address().map_or(Reply::Null, Reply::Text)),
            };
        }
        if is(b"blob") {
            return super::blob::call(self.host, call, &mut dom.scratch);
        }
        if is(b"url") {
            return super::url::call(self.host, call, &mut dom.scratch);
        }
        if is(b"socket") {
            return dom
                .sockets
                .as_mut()
                .ok_or(BindingError::Type("Socket unavailable"))?
                .call(self.host, call);
        }
        if is(b"fetch") {
            let queue = dom
                .fetch
                .as_mut()
                .ok_or(BindingError::Type("Fetch unavailable"))?;
            return queue.call(self.host, call);
        }
        if is(b"cookieEnabled") {
            return Ok(Reply::Bool(dom.document_cookie));
        }
        if is(b"storage") || (dom.document_cookie && is(b"cookie")) {
            return self.host.binding(call);
        }
        if is(b"hasComputedStyle") {
            return Ok(Reply::Bool(self.host.has_computed_style()));
        }
        if is(b"computed") {
            let id = dom.resolve(call.number(1)?)?;
            return dom.computed(self.host, call, id);
        }
        if is(b"styleKey") {
            return dom.style_key(call);
        }
        if is(b"style") {
            let id = dom.resolve(call.number(1)?)?;
            return dom.style(self.host, call, id);
        }
        let parsing = is(b"parseHTML");
        if is(b"html") || is(b"setHTML") || parsing {
            let read = is(b"html");
            let id = dom.resolve(call.number(1)?)?;
            return if read {
                dom.html(self.host, call, id)
            } else {
                edit_reply(dom.set_html(self.host, call, id, !parsing))
            };
        }
        if is(b"recordCount") {
            return Ok(Reply::Number(dom.tree.record_count() as f64));
        }
        if is(b"recordEnd") {
            let start = call.number(1)? as usize;
            let end = dom.tree.record_count();
            // A single attribute edit can share its name and receiver
            // across observers and custom element reactions.
            if start.checked_add(1) == Some(end) {
                if let Some(record) = dom.tree.record(start) {
                    if let Some(name) = record.attribute_name {
                        if dom.resolve(call.number(2)?).ok() == Some(record.target) {
                            return Ok(Reply::Text(name));
                        }
                    }
                }
            }
            return Ok(Reply::Number(end as f64));
        }
        if is(b"record") {
            return dom.record_field(call);
        }
        if is(b"timerLevel") {
            return Ok(Reply::Number(f64::from(dom.timer_level)));
        }
        if is(b"timerEnter") {
            dom.timer_level = call.number(1)? as u32;
            return Ok(Reply::Undefined);
        }
        if is(b"timerNow") {
            let now = self.host.now();
            let origin = *dom.timer_origin.get_or_insert(now);
            return Ok(Reply::Number(now.saturating_sub(origin) as f64));
        }
        if is(b"timerNext") {
            let due = call.number(1)?;
            let origin = dom.timer_origin.ok_or(Termination::Fault(Fault::Corrupt))?;
            dom.next_timer = (due >= 0.0).then(|| origin.saturating_add(due as u64));
            return Ok(Reply::Undefined);
        }
        if is(b"uiInterest") {
            dom.ui = crate::UiInterest::from_mask(call.number(1)?)?;
            return Ok(Reply::Undefined);
        }
        if is(b"error") {
            dom.errors = dom.errors.saturating_add(1);
            return Ok(Reply::Undefined);
        }
        if is(b"imageInterest") {
            dom.image_interest = call.number(1)? == 1.;
            return Ok(Reply::Undefined);
        }
        if is(b"body") || is(b"head") {
            let head = is(b"head");
            let scope = dom.resolve(call.number(1)?)?;
            return dom.section(scope, head, self.host, call);
        }
        if is(b"title") || is(b"titleTarget") {
            let target = is(b"titleTarget");
            let scope = dom.resolve(call.number(1)?)?;
            return dom.title(scope, self.host, call, target);
        }
        if is(b"id") {
            let scope = dom.resolve(call.number(1)?)?;
            string(self.host, &mut dom.scratch, call.text(2)?)?;
            let found = dom.find(scope, self.host, call);
            dom.trim();
            return found;
        }
        if is(b"copyNode") {
            let source = dom.resolve(call.number(1)?)?;
            let deep = call.number(2)? != 0.0;
            return dom.copy_node(self.host, call, source, deep);
        }
        if is(b"moves") {
            return Ok(Reply::Number(dom.tree.moves() as f64));
        }
        if is(b"classEdits") {
            return Ok(Reply::Number(dom.class_edits as f64));
        }
        if is(b"nameEdits") {
            return Ok(Reply::Number(dom.name_edits as f64));
        }
        if is(b"treeEpoch") {
            return Ok(Reply::Number(dom.epoch as f64));
        }
        if is(b"edits") {
            return Ok(Reply::Number(
                dom.tree.record_count() as f64 + dom.tree.dropped_records() as f64,
            ));
        }
        if is(b"quirks") {
            return Ok(Reply::Bool(
                dom.tree.document().quirks_mode() == td_html::document::QuirksMode::Quirks,
            ));
        }
        if is(b"children") || is(b"childNodes") {
            let elements = is(b"children");
            let parent = dom.resolve(call.number(1)?)?;
            return dom.child_list(parent, elements, self.host, call);
        }
        if is(b"observed") {
            let id = dom.resolve(call.number(1)?)?;
            let (word, bit) = observation(id);
            *dom.observed
                .get_mut(word)
                .ok_or(Termination::Fault(Fault::Corrupt))? |= bit;
            return Ok(Reply::Undefined);
        }
        if is(b"treeRoot") || is(b"contains") || is(b"ancestors") {
            let collect = is(b"ancestors");
            let contains = is(b"contains");
            let mut id = dom.resolve(call.number(1)?)?;
            let sought = if contains {
                Some(dom.resolve(call.number(2)?)?)
            } else {
                None
            };
            dom.scratch.clear();
            loop {
                call.charge(1);
                check(self.host)?;
                if collect {
                    let (word, bit) = observation(id);
                    if dom.observed.get(word).is_none_or(|seen| seen & bit != 0) {
                        pack_slot(&mut dom.scratch, id)?;
                    }
                } else if sought == Some(id) {
                    return Ok(Reply::Bool(true));
                }
                let Some(parent) = dom.tree.node(id).and_then(|node| node.parent()) else {
                    break;
                };
                id = parent;
            }
            if collect {
                return Ok(Reply::Text(dom.scratch.as_str()));
            }
            if contains {
                return Ok(Reply::Bool(false));
            }
            return dom.expose(id);
        }
        if is(b"candidates") {
            let root = dom.resolve(call.number(1)?)?;
            let doc = dom.tree.document();
            dom.scratch.clear();
            let first = doc.node(root).map(|node| (root, node));
            for (id, node) in first.into_iter().chain(descendants(doc, root)) {
                check(self.host)?;
                call.charge(1);
                let Some(e) = node.element().filter(|e| html(e)) else {
                    continue;
                };
                call.charge(e.name.len() as u32);
                // Valid custom names contain a dash. Visit ordinary shadow
                // hosts too so the caller can enter their roots in order.
                if e.name.as_str() == "script" || e.name.as_str().contains('-') || {
                    call.charge(dom.shadows.len() as u32);
                    dom.shadows.iter().any(|&(host, _)| host == id)
                } {
                    pack_slot(&mut dom.scratch, id)?;
                }
            }
            return Ok(Reply::Text(dom.scratch.as_str()));
        }
        if is(b"tags") {
            let root = dom.resolve(call.number(1)?)?;
            let input = call.text(2)?;
            dom.scratch.clear();
            if bounded_string(
                self.host,
                &mut dom.attribute_name,
                input,
                dom.tree.limits().name_bytes,
            )? {
                let name = dom.attribute_name.as_str();
                for (id, node) in descendants(dom.tree.document(), root) {
                    check(self.host)?;
                    call.charge(1);
                    let Some(e) = node.element() else { continue };
                    call.charge(name.len().min(e.name.len()) as u32);
                    if name == "*"
                        || if e.namespace == Namespace::Html {
                            e.name.eq_ignore_ascii_case(name)
                        } else {
                            e.name.as_str() == name
                        }
                    {
                        pack_slot(&mut dom.scratch, id)?;
                    }
                }
            }
            return Ok(Reply::Text(dom.scratch.as_str()));
        }
        let one = is(b"formControl");
        if one || is(b"formControls") {
            let form = dom.resolve(call.number(1)?)?;
            let at = if one { Some(call.number(2)?) } else { None };
            return dom.form_control(self.host, call, form, at);
        }
        let query = if is(b"first") {
            Some(Query::First)
        } else if is(b"all") {
            Some(Query::All)
        } else if is(b"matches") {
            Some(Query::Matches)
        } else if is(b"closest") {
            Some(Query::Closest)
        } else {
            None
        };
        if let Some(query) = query {
            let id = dom.resolve(call.number(1)?)?;
            return dom.select(self.host, call, query, id);
        }
        let field = if is(b"isInput") {
            Some(Field::IsInput)
        } else if is(b"value") {
            Some(Field::Value)
        } else if is(b"setValue") {
            Some(Field::SetValue)
        } else if is(b"checked") {
            Some(Field::Checked)
        } else if is(b"setChecked") {
            Some(Field::SetChecked)
        } else {
            None
        };
        if let Some(field) = field {
            let id = dom.resolve(call.number(1)?)?;
            return dom.field(self.host, call, id, field);
        }
        let action = nodes::Action::parse(op)?;
        dom.node_call(self.host, call, action)
    }
}
