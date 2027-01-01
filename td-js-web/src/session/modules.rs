//! Close the graph before running any script. Request URLs identify
//! external modules, while response URLs resolve their dependencies.
use super::import_map::{self, ImportMap};
use super::{
    Budget, BudgetString, BudgetVec, Document, Fault, Prepared, Session, Source, Task, Termination,
    SLICE,
};
mod elements;
use crate::script::{
    Digests, Kind, LeftOut, Loss, ModuleSource, ScriptAccess, ScriptNeeds, ScriptRules, Step,
};
pub(crate) use elements::AddedScripts;
use elements::{ElementTask, Pending};
use td_alloc::BudgetShared;
use td_js::{Ast, ModuleLoader, ParseErrorKind, ParseOptions, Scratch};

// The high bit of a wire referrer distinguishes classic scripts.
const CLASSIC_BASE: usize = 1 << 31;
pub(crate) const MAX_PER_UNIT: usize = 256;
pub(crate) use crate::address::MAX_URL;
const MAX_BYTES: usize = 4 << 20;

pub(crate) struct Graph {
    document: BudgetString,
    pub(super) import_map: Option<ImportMap>,
    key: [u64; 2],
    units: BudgetVec<Unit>,
    buckets: BudgetVec<Option<usize>>,
    external_count: usize,
    pub(super) external: bool,
    pub(super) dependencies: bool,
    pub(super) upgrades: bool,
    pub(super) script_rules: Option<BudgetShared<ScriptRules>>,
    shared: bool,
    enabled: bool,
    attempts: Option<usize>,
    base: Option<BudgetShared<td_url::Url>>,
    classics: BudgetVec<BudgetString>,
    pending: BudgetVec<Pending>,
}

struct Unit {
    needs: ScriptNeeds,
    next: Option<usize>,
    request: Option<BudgetString>,
    response: Option<BudgetString>,
    body: BudgetString,
    digests: Digests,
    edges: BudgetVec<Edge>,
    failed: Option<Failure>,
}

fn decoded(body: &str) -> &[u8] {
    body.strip_prefix('\u{feff}').unwrap_or(body).as_bytes()
}

impl Unit {
    fn text(&self) -> &[u8] {
        if self.request.is_some() {
            decoded(&self.body)
        } else {
            self.body.as_bytes()
        }
    }
}

/// Why a unit, or what an element names, cannot run.
enum Failure {
    /// The refused origin, if that is why.
    Own(Loss, Option<BudgetString>),
    /// A unit it needs, which failed before it.
    Through(usize),
}

impl Failure {
    fn own(why: Loss) -> Self {
        Self::Own(why, None)
    }

    fn of(why: Loss, origin: BudgetString) -> Self {
        let named = why == Loss::Left(LeftOut::Site) && !origin.is_empty();
        Self::Own(why, named.then_some(origin))
    }
}

struct Edge {
    name: BudgetVec<u16>,
    target: usize,
}

impl Prepared {
    /// Prevent startup if a host could not retain the blocking queue.
    pub fn out_of_memory(&mut self) {
        self.gathered = Some(Err(Termination::OutOfMemory));
    }

    /// Gather static imports for the entire queue once. A refused resource
    /// fails its importers. Termination prevents running a partial queue.
    pub fn gather_modules(&mut self, source: &mut dyn ModuleSource) -> Result<(), Termination> {
        if let Some(outcome) = self.gathered {
            return outcome;
        }
        let Some(graph) = self.graph.as_mut().filter(|g| g.external) else {
            return Ok(());
        };
        let result = graph.gather(&self.doc, &mut self.sources, source);
        self.gathered = Some(result);
        result
    }
}

fn check(source: &dyn ModuleSource) -> Result<(), Termination> {
    if source.cancelled() {
        return Err(Termination::Cancelled);
    }
    Ok(())
}

impl Graph {
    pub(super) fn new(
        b: &Budget,
        url: &str,
        key: [u64; 2],
        external: bool,
    ) -> Result<Self, Termination> {
        Ok(Self {
            document: BudgetString::copy(b, url)?,
            import_map: None,
            key,
            units: BudgetVec::new(b)?,
            buckets: BudgetVec::new(b)?,
            external_count: 0,
            external,
            dependencies: true,
            upgrades: false,
            script_rules: None,
            shared: false,
            enabled: false,
            attempts: None,
            base: None,
            classics: BudgetVec::new(b)?,
            pending: BudgetVec::new(b)?,
        })
    }

    pub(super) fn inline(&mut self, body: BudgetString) -> Result<usize, Termination> {
        let id = self.units.len();
        if id >= CLASSIC_BASE {
            return Err(Termination::OutOfMemory);
        }
        self.units.try_push(Unit {
            next: None,
            needs: ScriptNeeds::default(),
            request: None,
            response: None,
            edges: BudgetVec::new(body.budget())?,
            body,
            digests: Digests::default(),
            failed: None,
        })?;
        Ok(id)
    }

    fn unit(&self, id: usize) -> Result<&Unit, Termination> {
        self.units.get(id).ok_or(Fault::Corrupt.into())
    }

    /// Tells `source` of an element that does not run.
    fn tell(&self, source: &mut dyn ModuleSource, failure: &Failure) {
        let mut failure = failure;
        loop {
            match failure {
                Failure::Own(why, origin) => return source.lost(*why, origin.as_deref()),
                Failure::Through(id) => match self.units.get(*id).and_then(|u| u.failed.as_ref()) {
                    Some(first) => failure = first,
                    None => return source.lost(Loss::Failed, None),
                },
            }
        }
    }

    fn gather(
        &mut self,
        doc: &Document,
        entries: &mut [Source],
        source: &mut dyn ModuleSource,
    ) -> Result<(), Termination> {
        let result = self.gather_entries(doc, entries, source);
        for slot in entries {
            if let Source::Module(node, id) = *slot {
                if let Some(failure) = &self.unit(id)?.failed {
                    self.tell(source, failure);
                    *slot = Source::RemoteModule(node, None);
                }
            }
        }
        result
    }

    fn gather_entries(
        &mut self,
        doc: &Document,
        entries: &mut [Source],
        source: &mut dyn ModuleSource,
    ) -> Result<(), Termination> {
        check(source)?;
        for slot in entries {
            if let Source::RemoteModule(node, access) = *slot {
                let (_, reference, integrity) =
                    Prepared::reference(doc, node).ok_or(Fault::Corrupt)?;
                match self.load(source, None, reference, true, integrity, access)? {
                    Ok(id) => *slot = Source::Module(node, id),
                    Err(failure) => self.tell(source, &failure),
                }
            }
        }
        self.discover(source, 0)
    }

    fn discover(&mut self, source: &mut dyn ModuleSource, start: usize) -> Result<(), Termination> {
        let budget = self.document.budget().try_clone()?;
        let b = &budget;
        let mut ast = Ast::new(b)?;
        let mut scratch = Scratch::new(b)?;
        let options = ParseOptions::new(self.key);
        let mut reference = BudgetString::new(b)?;
        let mut next = start;
        while next < self.units.len() {
            check(source)?;
            let id = next;
            next += 1;
            let unit = self.unit(id)?;
            if unit.failed.is_some() {
                continue;
            }
            if let Err(e) = td_js::parse_module(unit.text(), &options, &mut ast, &mut scratch) {
                match e.kind {
                    ParseErrorKind::OutOfMemory => return Err(Termination::OutOfMemory),
                    ParseErrorKind::Internal => return Err(Fault::Corrupt.into()),
                    // The engine will report the syntax error during linking.
                    _ => continue,
                }
            }
            let mut names = BudgetVec::new(b)?;
            let mut seen = BudgetVec::filled(b, ast.atom_count(), false)?;
            let mut failed = None;
            for &atom in ast.module().ok_or(Fault::Corrupt)?.requests() {
                let slot = seen.get_mut(atom.0 as usize).ok_or(Fault::Corrupt)?;
                if *slot {
                    continue;
                }
                *slot = true;
                let name = ast.atom(atom);
                if names.len() >= MAX_PER_UNIT
                    || !self.specifier(Some(id), name.iter().copied(), &mut reference)?
                {
                    failed = Some(Failure::own(Loss::Failed));
                    break;
                }
                names.try_push(atom)?;
            }
            if failed.is_none() {
                let mut through = None;
                for &atom in names.iter() {
                    let name = ast.atom(atom);
                    self.specifier(Some(id), name.iter().copied(), &mut reference)?;
                    let target = match self.load(source, Some(id), &reference, false, None, None)? {
                        Ok(target) => target,
                        Err(failure) => {
                            failed = Some(failure);
                            break;
                        }
                    };
                    if through.is_none() && self.unit(target)?.failed.is_some() {
                        let cause = match self.unit(target)?.failed {
                            Some(Failure::Through(root)) => root,
                            _ => target,
                        };
                        through = Some(Failure::Through(cause));
                    }
                    let mut key = td_alloc::BudgetVec::with_capacity(b, name.len())?;
                    key.try_extend_from_slice(name)?;
                    let unit = self.units.get_mut(id).ok_or(Fault::Corrupt)?;
                    unit.edges.try_push(Edge { name: key, target })?;
                }
                failed = through.or(failed);
            }
            let unit = self.units.get_mut(id).ok_or(Fault::Corrupt)?;
            unit.failed = failed;
            unit.edges
                .sort_unstable_by(|a, b| a.name.as_slice().cmp(&b.name));
        }

        // Follow reverse edges once, including through cycles. Store the
        // original failure to avoid retracing long chains for each entry.
        let mut failed = BudgetVec::new(b)?;
        let mut parents = BudgetVec::new(b)?;
        for (id, unit) in self.units.iter().enumerate().skip(start) {
            check(source)?;
            if unit.failed.is_some() {
                failed.try_push(id)?;
            } else {
                for edge in unit.edges.iter() {
                    parents.try_push((edge.target, id))?;
                }
            }
        }
        parents.sort_unstable();
        let mut at = 0;
        while let Some(&target) = failed.get(at) {
            check(source)?;
            at += 1;
            let cause = match self.unit(target)?.failed {
                Some(Failure::Through(root)) => root,
                _ => target,
            };
            let first = parents.partition_point(|&(child, _)| child < target);
            for &(child, id) in parents.get(first..).ok_or(Fault::Corrupt)? {
                if child != target {
                    break;
                }
                check(source)?;
                let unit = self.units.get_mut(id).ok_or(Fault::Corrupt)?;
                if unit.failed.is_none() {
                    unit.failed = Some(Failure::Through(cause));
                    failed.try_push(id)?;
                }
            }
        }
        let failed = self.units.iter_mut().skip(start);
        for unit in failed.filter(|u| u.failed.is_some()) {
            unit.response = None;
            unit.body = BudgetString::new(b)?;
            unit.edges = BudgetVec::new(b)?;
        }
        Ok(())
    }

    fn load(
        &mut self,
        source: &mut dyn ModuleSource,
        parent: Option<usize>,
        reference: &str,
        entry: bool,
        integrity: Option<&str>,
        access: Option<ScriptAccess>,
    ) -> Result<Result<usize, Failure>, Termination> {
        check(source)?;
        if integrity.is_some_and(|value| !source.readable(value)) {
            return Ok(Err(Failure::own(Loss::Left(LeftOut::Form))));
        }
        if !entry && !self.dependencies {
            return Ok(Err(Failure::own(Loss::Left(LeftOut::Policy))));
        }
        if reference.len() > MAX_URL {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        let access = if entry {
            access
        } else {
            self.script_rules
                .as_ref()
                .map(|_| ScriptAccess::dependency())
        };
        if let Some(access) = access {
            if let Err(why) = source.begin_script(access) {
                return Ok(Err(Failure::own(why)));
            }
        }
        let b = self.document.budget();
        let mut request = BudgetString::new(b)?;
        let referrer = self.referrer(parent)?;
        if let Err(why) = source.resolve(referrer, reference, entry, &mut request) {
            if why == Loss::Memory {
                return Err(Termination::OutOfMemory);
            }
            return Ok(Err(Failure::of(why, request)));
        }
        if request.is_empty() || request.len() > MAX_URL {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        let hash = td_js::keyed_hash(self.key, &request) as usize;
        let mut found = self
            .buckets
            .get(hash & self.buckets.len().wrapping_sub(1))
            .copied()
            .flatten();
        while let Some(id) = found {
            check(source)?;
            let unit = self.units.get_mut(id).ok_or(Fault::Corrupt)?;
            if unit.request.as_deref() == Some(request.as_str()) {
                if let Some(access) = access {
                    if let Err(why) = access.check(unit.needs) {
                        return Ok(Err(Failure::own(Loss::Left(why))));
                    }
                }
                if unit.failed.is_none()
                    && integrity.is_some_and(|value| {
                        !source.verifies(value, unit.body.as_bytes(), &mut unit.digests)
                    })
                {
                    return Ok(Err(Failure::own(Loss::Failed)));
                }
                return Ok(Ok(id));
            }
            found = unit.next;
        }
        let id = self.units.len();
        if id >= CLASSIC_BASE {
            return Err(Termination::OutOfMemory);
        }
        check(source)?;
        if let Some(attempts) = &mut self.attempts {
            if *attempts == 0 {
                return Ok(Err(Failure::own(Loss::Many)));
            }
            *attempts -= 1;
        }
        let mut response = BudgetString::new(b)?;
        let mut body = BudgetString::new(b)?;
        let mut came = source.fetch(&request, &mut response, &mut body);
        if came.is_ok()
            && (response.is_empty() || response.len() > MAX_URL || body.len() > MAX_BYTES)
        {
            came = Err(Loss::Failed);
        }
        check(source)?;
        let (response, failed) = match came {
            Ok(()) => (Some(response), None),
            Err(Loss::Memory) => return Err(Termination::OutOfMemory),
            // A redirect refused for this element says nothing about
            // another element's nonce or CORS mode. Leave the URL free.
            Err(why @ Loss::Left(LeftOut::Policy | LeftOut::Site)) if access.is_some() => {
                return Ok(Err(Failure::of(why, response)));
            }
            Err(why) => (None, Some(Failure::of(why, response))),
        };
        let needs = if failed.is_none() && access.is_some() {
            let Some(needs) = source.needs() else {
                return Ok(Err(Failure::own(Loss::Left(LeftOut::Policy))));
            };
            needs
        } else {
            ScriptNeeds::default()
        };
        if failed.is_some() {
            body = BudgetString::new(b)?;
        }
        // A mismatch belongs to the element. Do not publish the bytes
        // or discover their imports, or poison a later, independent load.
        let mut digests = Digests::default();
        if failed.is_none()
            && integrity.is_some_and(|value| !source.verifies(value, body.as_bytes(), &mut digests))
        {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        self.shared |= failed.is_none();
        if self.external_count == self.buckets.len() {
            let count = self.buckets.len().saturating_mul(2).max(16);
            let mut buckets = BudgetVec::filled(b, count, None)?;
            for (i, unit) in self.units.iter_mut().enumerate() {
                if let Some(url) = &unit.request {
                    let index = td_js::keyed_hash(self.key, url) as usize & (count - 1);
                    let slot = buckets.get_mut(index).ok_or(Fault::Corrupt)?;
                    unit.next = *slot;
                    *slot = Some(i);
                }
            }
            self.buckets = buckets;
        }
        let index = hash & self.buckets.len().wrapping_sub(1);
        let bucket = self.buckets.get_mut(index).ok_or(Fault::Corrupt)?;
        self.units.try_push(Unit {
            next: *bucket,
            needs,
            request: Some(request),
            response,
            body,
            digests,
            failed,
            edges: BudgetVec::new(b)?,
        })?;
        *bucket = Some(id);
        self.external_count += 1;
        Ok(Ok(id))
    }
    fn referrer(&self, parent: Option<usize>) -> Result<Option<&str>, Termination> {
        Ok(match parent {
            Some(id) if id >= CLASSIC_BASE => Some(
                self.classics
                    .get(id - CLASSIC_BASE)
                    .ok_or(Fault::Corrupt)?
                    .as_str(),
            ),
            Some(id) => self.unit(id)?.response.as_deref(),
            None => None,
        })
    }

    fn specifier(
        &self,
        parent: Option<usize>,
        name: impl IntoIterator<Item = u16>,
        out: &mut BudgetString,
    ) -> Result<bool, Termination> {
        out.clear();
        for c in char::decode_utf16(name) {
            let Ok(c) = c else { return Ok(false) };
            if out.len() + c.len_utf8() > MAX_URL {
                return Ok(false);
            }
            out.try_push(c)?;
        }
        match &self.import_map {
            Some(map) => map.apply(self.referrer(parent)?, out),
            None => Ok(import_map::url_like(out)),
        }
    }
}

impl ModuleLoader for Graph {
    fn shared(&self) -> bool {
        self.shared
    }

    fn source(&self, id: usize) -> Option<&[u8]> {
        let unit = self.units.get(id)?;
        unit.failed.is_none().then_some(unit.text())
    }

    fn url(&self, id: usize) -> Option<&str> {
        Some(
            self.units
                .get(id)?
                .response
                .as_deref()
                .unwrap_or(&self.document),
        )
    }

    fn resolve(&self, id: usize, specifier: &[u16]) -> Option<usize> {
        let edges = &self.units.get(id)?.edges;
        let i = edges
            .binary_search_by(|e| e.name.as_slice().cmp(specifier))
            .ok()?;
        Some(edges.get(i)?.target)
    }
}

impl Prepared {
    /// Opt into servicing import() on an externally admitted queue. Call
    /// after static gathering. None leaves the script budget as the limit.
    pub fn enable_dynamic_import(&mut self, remaining: impl Into<Option<usize>>) {
        if let Some(graph) = self.graph.as_mut().filter(|g| g.external) {
            graph.enabled = true;
            if let Some(n) = remaining.into() {
                graph.attempts = Some(graph.attempts.unwrap_or(n).min(n));
            }
        }
    }
}

impl Graph {
    pub(crate) fn len(&self) -> usize {
        self.units.len()
    }

    pub(super) fn allow_worker(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(left) = self.attempts.as_mut() {
            if *left == 0 {
                return false;
            }
            *left -= 1;
        }
        true
    }

    pub(super) fn retained(&self, id: usize) -> bool {
        self.active() && self.units.get(id).is_some_and(|u| u.request.is_some())
    }

    pub(super) fn dynamic(&self) -> bool {
        self.dependencies && self.enabled
    }

    pub(super) fn active(&self) -> bool {
        self.dynamic() || self.enabled && self.waiting()
    }

    pub(super) fn release_inline(&mut self) -> Result<(), Termination> {
        let b = self.document.budget();
        for unit in self.units.iter_mut().filter(|u| u.request.is_none()) {
            unit.body = BudgetString::new(b)?;
            unit.edges = BudgetVec::new(b)?;
        }
        Ok(())
    }

    pub(super) fn set_base(&mut self, base: Option<BudgetShared<td_url::Url>>) {
        if self.active() {
            self.base = base;
        }
    }

    // Keep classic referrers outside the module identity space.
    pub(super) fn classic(&mut self, url: &str) -> Option<usize> {
        let i = self.classics.len();
        if url.is_empty() || url.len() > MAX_URL {
            return None;
        }
        self.classics
            .try_push(BudgetString::copy(self.document.budget(), url).ok()?)
            .ok()?;
        Some(CLASSIC_BASE + i)
    }
}

/// An async script or a dynamic import. Only one worker can extend a session's
/// module map. Return it to the same session even after a refusal.
pub struct ImportRequest {
    ticket: BudgetShared<()>,
    graph: Graph,
    parent: Option<usize>,
    reference: Option<BudgetString>,
    integrity: Option<BudgetString>,
    start: usize,
    target: Option<usize>,
    element: Option<ElementTask>,
    classic: Option<(BudgetString, BudgetString)>,
}

impl ImportRequest {
    /// Before gathering, a rejected reference needs no host resource.
    pub fn is_rejected(&self) -> bool {
        self.reference.is_none() && self.target.is_none() && self.classic.is_none()
    }

    /// Original document policy for async scripts and imports.
    pub fn script_rules(&self) -> Option<&BudgetShared<ScriptRules>> {
        self.graph.script_rules.as_ref()
    }

    /// Whether an `http` source is asked for over `https`.
    pub fn upgrades(&self) -> bool {
        self.graph.upgrades
    }

    pub fn budget(&self) -> &Budget {
        self.graph.document.budget()
    }

    /// Whether this is a script element whose source, or a module it
    /// needs, did not come. Told once gathered.
    pub fn unsupplied(&self) -> bool {
        self.element.is_some() && self.target.is_none() && self.classic.is_none()
    }

    /// The base of the original document, judged; none where its address
    /// is that.
    pub fn base(&self) -> Option<&BudgetShared<td_url::Url>> {
        self.graph.base.as_ref()
    }

    /// Resolve and gather static dependencies on a host worker. Skipping
    /// this method rejects the import. No JavaScript runs here.
    pub fn gather(&mut self, source: &mut dyn ModuleSource) -> Result<(), Termination> {
        let Some(reference) = self.reference.take() else {
            return Ok(());
        };
        let result = self.gather_reference(source, reference);
        if result.is_err() {
            self.reject();
        }
        result
    }

    fn gather_reference(
        &mut self,
        source: &mut dyn ModuleSource,
        reference: BudgetString,
    ) -> Result<(), Termination> {
        check(source)?;
        if self.element.is_some_and(|e| e.kind == Kind::Classic) {
            return self.load_classic(source, &reference);
        }
        match self.gather_module(source, reference)? {
            Ok(id) => self.target = Some(id),
            Err(failure) if self.element.is_some() => self.graph.tell(source, &failure),
            Err(_) => {}
        }
        Ok(())
    }

    fn gather_module(
        &mut self,
        source: &mut dyn ModuleSource,
        reference: BudgetString,
    ) -> Result<Result<usize, Failure>, Termination> {
        let graph = &mut self.graph;
        let id = if self.element.is_some_and(|e| e.inline) {
            graph.inline(reference)?
        } else {
            match graph.load(
                source,
                self.parent,
                &reference,
                self.element.is_some(),
                self.integrity.as_deref(),
                self.element.and_then(|e| e.access),
            )? {
                Ok(id) => id,
                Err(failure) => return Ok(Err(failure)),
            }
        };
        if self.start < graph.units.len() {
            graph.discover(source, self.start)?;
        }
        check(source)?;
        let failed = graph.unit(id)?.failed.is_some();
        Ok(if failed {
            Err(Failure::Through(id))
        } else {
            Ok(id)
        })
    }

    /// Discard additions, releasing their budget on cancellation.
    pub fn reject(&mut self) {
        self.reference = None;
        self.target = None;
        self.classic = None;
        // The most recent insertion is at its bucket's head, including
        // after a resize. Roll back only this handoff's additions.
        while self.graph.units.len() > self.start {
            let Some(unit) = self.graph.units.pop() else {
                break;
            };
            if let Some(url) = unit.request {
                let index = td_js::keyed_hash(self.graph.key, &url) as usize
                    & self.graph.buckets.len().wrapping_sub(1);
                if let Some(bucket) = self.graph.buckets.get_mut(index) {
                    *bucket = unit.next;
                }
                self.graph.external_count = self.graph.external_count.saturating_sub(1);
            }
        }
    }
}

impl Session {
    pub fn take_import(&mut self) -> Result<Option<ImportRequest>, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        self.next_import().map_err(|t| self.stop(t))
    }

    fn next_import(&mut self) -> Result<Option<ImportRequest>, Termination> {
        let Some(graph) = &mut self.graph else {
            return Ok(None);
        };
        let b = graph.document.budget();
        let pending = if let Some(p) = graph.pending.remove(0) {
            Some(p)
        } else if let Some(p) = self
            .page
            .dom
            .added_scripts
            .as_mut()
            .and_then(AddedScripts::take)
        {
            self.page.dom.pending_scripts.try_push(p.element.node)?;
            Some(p)
        } else {
            None
        };
        let (parent, reference, element, integrity) = if let Some(pending) = pending {
            (
                None,
                Some(pending.input),
                Some(pending.element),
                pending.integrity,
            )
        } else {
            let Some((parent, name)) = self.page.engine.pending_import()? else {
                return Ok(None);
            };
            let mut reference = BudgetString::new(b)?;
            let valid = graph.specifier(parent, name.units(), &mut reference)?;
            (parent, valid.then_some(reference), None, None)
        };
        let ticket = BudgetShared::new(b, ())?;
        self.importing = Some(ticket.try_clone()?);
        let graph = self.graph.take().ok_or(Fault::Corrupt)?;
        Ok(Some(ImportRequest {
            ticket,
            start: graph.units.len(),
            graph,
            parent,
            reference,
            integrity,
            element,
            classic: None,
            target: None,
        }))
    }

    /// Deliver on the realm thread. A reply for any other request cannot
    /// settle this session's promise or replace its module map.
    pub fn deliver_import(
        &mut self,
        host: &mut dyn crate::PageHost,
        mut request: ImportRequest,
    ) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        if !self
            .importing
            .as_ref()
            .is_some_and(|key| BudgetShared::ptr_eq(key, &request.ticket))
        {
            return Ok(false);
        }
        self.importing = None;
        if let Some(element) = request.element {
            self.run_element(host, &mut request, element)
                .map_err(|t| self.stop(t))?;
        } else {
            let out = self.page.step(
                host,
                Task::Graph(&request.graph, request.target, true),
                SLICE,
            )?;
            self.finish(host, out)?;
        }
        self.page.dom.dynamic_import = request.graph.dynamic();
        self.graph = Some(request.graph);
        Ok(true)
    }
}

impl Graph {
    pub(crate) fn transfer(&self, id: usize, out: &mut BudgetVec<u8>) -> Result<(), Termination> {
        use crate::isolate::{put, string, units, word};
        let unit = self.unit(id)?;
        word(out, id)?;
        string(out, self.url(id).ok_or(Fault::Corrupt)?.as_bytes())?;
        put(out, &[unit.failed.is_none() as u8])?;
        word(out, unit.text().len())?;
        word(out, unit.edges.len())?;
        for edge in unit.edges.iter() {
            units(out, td_js::StrView::Utf16(&edge.name))?;
            word(out, edge.target)?;
        }
        Ok(())
    }
}
