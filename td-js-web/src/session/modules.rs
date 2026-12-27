//! Close the graph before running any script. Request URLs identify
//! external modules, while response URLs resolve their dependencies.
use super::{
    classify, Budget, BudgetString, BudgetVec, Document, Fault, Prepared, Session, Source, Task,
    Termination, SLICE,
};
mod elements;
use crate::script::{Kind, LeftOut, Loss, ModuleSource, Step};
use elements::{ElementTask, Pending};
use td_alloc::BudgetShared;
use td_js::{Ast, ModuleLoader, ParseErrorKind, ParseOptions, Scratch};

pub(crate) const MAX_UNITS: usize = 1024;
const MAX_EXTERNAL: usize = 128;
const MAX_REQUESTS: usize = 4096;
pub(crate) const MAX_PER_UNIT: usize = 256;
pub(crate) const MAX_URL: usize = 2048;
const MAX_BYTES: usize = 4 << 20;

pub(crate) struct Graph {
    document: BudgetString,
    key: [u64; 2],
    units: BudgetVec<Unit>,
    pub(super) external: bool,
    pub(super) dependencies: bool,
    pub(super) upgrades: bool,
    bytes_left: usize,
    shared: bool,
    requests_left: usize,
    attempts: Option<usize>,
    base: Option<BudgetShared<td_url::Url>>,
    classics: BudgetVec<BudgetString>,
    pending: BudgetVec<Pending>,
    gathered: Option<Result<(), Termination>>,
}

struct Unit {
    request: Option<BudgetString>,
    response: Option<BudgetString>,
    body: BudgetString,
    edges: BudgetVec<Edge>,
    failed: Option<Failure>,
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
    /// Gather static imports for the entire queue once. A refused resource
    /// fails its importers. Termination prevents running a partial queue.
    pub fn gather_modules(&mut self, source: &mut dyn ModuleSource) -> Result<(), Termination> {
        let Some(graph) = self.graph.as_mut().filter(|g| g.external) else {
            return Ok(());
        };
        if let Some(outcome) = graph.gathered {
            return outcome;
        }
        let result = graph.gather(&self.doc, &mut self.sources, source);
        graph.gathered = Some(result);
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
            key,
            units: BudgetVec::new(b)?,
            external,
            dependencies: true,
            upgrades: false,
            bytes_left: MAX_BYTES,
            shared: false,
            requests_left: MAX_REQUESTS,
            attempts: None,
            base: None,
            classics: BudgetVec::new(b)?,
            pending: BudgetVec::new(b)?,
            gathered: None,
        })
    }

    pub(super) fn check(&self) -> Result<(), Termination> {
        self.gathered.unwrap_or(Ok(()))
    }

    pub(super) fn inline(&mut self, body: BudgetString) -> Result<usize, Termination> {
        let id = self.units.len();
        if id >= MAX_UNITS {
            return Err(Termination::OutOfMemory);
        }
        self.units.try_push(Unit {
            request: None,
            response: None,
            edges: BudgetVec::new(body.budget())?,
            body,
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
                    *slot = Source::RemoteModule(node);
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
            if let Source::RemoteModule(node) = *slot {
                let reference = doc
                    .node(node)
                    .and_then(|n| n.element())
                    .and_then(classify)
                    .and_then(|s| s.src)
                    .ok_or(Fault::Corrupt)?;
                if self.requests_left == 0 {
                    source.lost(Loss::Many, None);
                    continue;
                }
                self.requests_left -= 1;
                match self.load(source, None, reference, true)? {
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
            if let Err(e) =
                td_js::parse_module(unit.body.as_bytes(), &options, &mut ast, &mut scratch)
            {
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
                    || names.len() >= self.requests_left
                    || !specifier(name.iter().copied(), &mut reference)?
                    || reference.len() > MAX_URL
                {
                    failed = Some(Failure::own(Loss::Failed));
                    break;
                }
                names.try_push(atom)?;
            }
            if failed.is_none() {
                self.requests_left -= names.len();
                let mut through = None;
                for &atom in names.iter() {
                    let name = ast.atom(atom);
                    specifier(name.iter().copied(), &mut reference)?;
                    let target = match self.load(source, Some(id), &reference, false)? {
                        Ok(target) => target,
                        Err(failure) => {
                            failed = Some(failure);
                            break;
                        }
                    };
                    if through.is_none() && self.unit(target)?.failed.is_some() {
                        through = Some(Failure::Through(target));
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

        // Propagate load failures even through cycles. At most MAX_UNITS
        // passes over MAX_REQUESTS edges, without recursing on page input.
        loop {
            check(source)?;
            let mut changed = false;
            for id in (start..self.units.len()).rev() {
                let unit = self.unit(id)?;
                if unit.failed.is_some() {
                    continue;
                }
                let lost = |e: &&Edge| self.units.get(e.target).is_none_or(|u| u.failed.is_some());
                // Units come in the order they are asked for, edges by name.
                if let Some(target) = unit.edges.iter().filter(lost).map(|e| e.target).min() {
                    let unit = self.units.get_mut(id).ok_or(Fault::Corrupt)?;
                    unit.failed = Some(Failure::Through(target));
                    changed = true;
                }
            }
            if !changed {
                break;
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
    ) -> Result<Result<usize, Failure>, Termination> {
        check(source)?;
        if !entry && !self.dependencies {
            return Ok(Err(Failure::own(Loss::Left(LeftOut::Policy))));
        }
        if reference.len() > MAX_URL {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        let b = self.document.budget();
        let mut request = BudgetString::new(b)?;
        let referrer = match parent {
            Some(id) if id >= MAX_UNITS => Some(
                self.classics
                    .get(id - MAX_UNITS)
                    .ok_or(Fault::Corrupt)?
                    .as_str(),
            ),
            Some(id) => self.unit(id)?.response.as_deref(),
            None => None,
        };
        if let Err(why) = source.resolve(referrer, reference, entry, &mut request) {
            return Ok(Err(Failure::of(why, request)));
        }
        if request.is_empty() || request.len() > MAX_URL {
            return Ok(Err(Failure::own(Loss::Failed)));
        }
        if let Some(i) = self
            .units
            .iter()
            .position(|u| u.request.as_deref() == Some(request.as_str()))
        {
            return Ok(Ok(i));
        }
        let id = self.units.len();
        if id == MAX_UNITS
            || self.units.iter().filter(|u| u.request.is_some()).count() == MAX_EXTERNAL
        {
            return Ok(Err(Failure::own(Loss::Many)));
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
            && (response.is_empty() || response.len() > MAX_URL || body.len() > self.bytes_left)
        {
            came = Err(Loss::Failed);
        }
        check(source)?;
        let (response, failed) = match came {
            Ok(()) => (Some(response), None),
            Err(why) => (None, Some(Failure::of(why, response))),
        };
        if failed.is_some() {
            body = BudgetString::new(b)?;
        } else {
            self.bytes_left -= body.len();
        }
        self.shared |= failed.is_none();
        self.units.try_push(Unit {
            request: Some(request),
            response,
            body,
            failed,
            edges: BudgetVec::new(b)?,
        })?;
        Ok(Ok(id))
    }
}

fn specifier(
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
    Ok(out.starts_with('/')
        || out.starts_with("./")
        || out.starts_with("../")
        || out.split_once(':').is_some_and(|(scheme, _)| {
            let mut bytes = scheme.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        }))
}

impl ModuleLoader for Graph {
    fn shared(&self) -> bool {
        self.shared
    }

    fn source(&self, id: usize) -> Option<&[u8]> {
        let unit = self.units.get(id)?;
        unit.failed.is_none().then_some(unit.body.as_bytes())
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
    /// after static gathering with the remaining page-wide fetch allowance.
    pub fn enable_dynamic_import(&mut self, remaining: usize) {
        if let Some(graph) = self.graph.as_mut().filter(|g| g.external) {
            graph.attempts = Some(graph.attempts.unwrap_or(MAX_EXTERNAL).min(remaining));
        }
    }
}

impl Graph {
    pub(super) fn allow_worker(&mut self) -> bool {
        if let Some(left) = self.attempts.as_mut().filter(|n| **n > 0) {
            *left -= 1;
            return true;
        }
        false
    }

    pub(super) fn retained(&self, id: usize) -> bool {
        self.active() && self.units.get(id).is_some_and(|u| u.request.is_some())
    }

    pub(super) fn dynamic(&self) -> bool {
        self.dependencies && self.attempts.is_some() && self.requests_left > 0
    }

    pub(super) fn active(&self) -> bool {
        self.dynamic() || self.attempts.is_some() && self.waiting()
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
        if i >= MAX_EXTERNAL || url.is_empty() || url.len() > MAX_URL {
            return None;
        }
        self.classics
            .try_push(BudgetString::copy(self.document.budget(), url).ok()?)
            .ok()?;
        Some(MAX_UNITS + i)
    }
}

/// An async script or a dynamic import. Only one worker can extend a session's
/// module map. Return it to the same session even after a refusal.
pub struct ImportRequest {
    ticket: BudgetShared<()>,
    graph: Graph,
    parent: Option<usize>,
    reference: Option<BudgetString>,
    start: usize,
    bytes: usize,
    target: Option<usize>,
    element: Option<ElementTask>,
    classic: Option<(BudgetString, BudgetString)>,
}

impl ImportRequest {
    /// Before gathering, a rejected reference needs no host resource.
    pub fn is_rejected(&self) -> bool {
        self.reference.is_none() && self.target.is_none() && self.classic.is_none()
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
            if graph.units.len() >= MAX_UNITS {
                return Ok(Err(Failure::own(Loss::Many)));
            }
            graph.inline(reference)?
        } else {
            match graph.load(source, self.parent, &reference, self.element.is_some())? {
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

    /// Cancel even an already gathered answer. Discard additions but
    /// keep attempts and request work charged to the page.
    pub fn reject(&mut self) {
        self.reference = None;
        self.target = None;
        self.classic = None;
        self.graph.units.truncate(self.start);
        self.graph.bytes_left = self.bytes;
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
        let (parent, reference, element) = if let Some(pending) = graph.pending.remove(0) {
            (
                None,
                (pending.element.inline || graph.requests_left > 0).then_some(pending.input),
                Some(pending.element),
            )
        } else {
            let Some((parent, name)) = self.page.engine.pending_import()? else {
                return Ok(None);
            };
            let mut reference = BudgetString::new(b)?;
            let valid = graph.requests_left > 0 && specifier(name.units(), &mut reference)?;
            (parent, valid.then_some(reference), None)
        };
        let ticket = BudgetShared::new(b, ())?;
        self.importing = Some(ticket.try_clone()?);
        let mut graph = self.graph.take().ok_or(Fault::Corrupt)?;
        if !element.is_some_and(|e| e.inline) {
            graph.requests_left = graph.requests_left.saturating_sub(1);
        }
        Ok(Some(ImportRequest {
            ticket,
            start: graph.units.len(),
            bytes: graph.bytes_left,
            graph,
            parent,
            reference,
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
    pub(crate) fn transfer(&self, out: &mut BudgetVec<u8>) -> Result<(), Termination> {
        use crate::isolate::{put, string, units, word};
        put(out, &[self.shared as u8])?;
        word(out, self.units.len())?;
        for (i, unit) in self.units.iter().enumerate() {
            string(out, self.url(i).ok_or(Fault::Corrupt)?.as_bytes())?;
            put(out, &[unit.failed.is_none() as u8])?;
            if unit.failed.is_none() {
                string(out, unit.body.as_bytes())?;
            }
            word(out, unit.edges.len())?;
            for edge in unit.edges.iter() {
                units(out, td_js::StrView::Utf16(&edge.name))?;
                word(out, edge.target)?;
            }
        }
        Ok(())
    }
}
