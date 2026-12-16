//! Close the graph before running any script. Request URLs identify
//! external modules, while response URLs resolve their dependencies.
use super::{
    classify, Budget, BudgetString, BudgetVec, Document, Fault, Prepared, Source, Termination,
};
use crate::script::ModuleSource;
use td_js::{Ast, ModuleLoader, ParseErrorKind, ParseOptions, Scratch};

const MAX_UNITS: usize = 1024;
const MAX_EXTERNAL: usize = 128;
const MAX_REQUESTS: usize = 4096;
const MAX_PER_UNIT: usize = 256;
const MAX_URL: usize = 2048;
const MAX_BYTES: usize = 4 << 20;

pub(super) struct Graph {
    document: BudgetString,
    key: [u64; 2],
    units: BudgetVec<Unit>,
    external: bool,
    bytes_left: usize,
    shared: bool,
    gathered: Option<Result<(), Termination>>,
}

struct Unit {
    request: Option<BudgetString>,
    response: Option<BudgetString>,
    body: BudgetString,
    edges: BudgetVec<Edge>,
    failed: bool,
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
            bytes_left: MAX_BYTES,
            shared: false,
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
            failed: false,
        })?;
        Ok(id)
    }

    fn unit(&self, id: usize) -> Result<&Unit, Termination> {
        self.units.get(id).ok_or(Fault::Corrupt.into())
    }

    fn gather(
        &mut self,
        doc: &Document,
        entries: &mut [Source],
        source: &mut dyn ModuleSource,
    ) -> Result<(), Termination> {
        check(source)?;
        let first_external = self.units.len();
        let mut left = MAX_REQUESTS;
        for slot in entries.iter_mut() {
            if let Source::RemoteModule(node) = *slot {
                let reference = doc
                    .node(node)
                    .and_then(|n| n.element())
                    .and_then(classify)
                    .and_then(|s| s.src)
                    .ok_or(Fault::Corrupt)?;
                if left == 0 {
                    break;
                }
                left -= 1;
                if let Some(id) = self.load(source, first_external, None, reference)? {
                    *slot = Source::Module(node, id);
                }
            }
        }
        let b = doc.budget();
        let mut ast = Ast::new(b)?;
        let mut scratch = Scratch::new(b)?;
        let options = ParseOptions::new(self.key);
        let mut reference = BudgetString::new(b)?;
        let mut next = 0;
        while next < self.units.len() {
            check(source)?;
            let id = next;
            next += 1;
            let unit = self.unit(id)?;
            if unit.failed {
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
            let mut failed = false;
            for &atom in ast.module().ok_or(Fault::Corrupt)?.requests() {
                let slot = seen.get_mut(atom.0 as usize).ok_or(Fault::Corrupt)?;
                if *slot {
                    continue;
                }
                *slot = true;
                let name = ast.atom(atom);
                if names.len() >= MAX_PER_UNIT
                    || names.len() >= left
                    || !specifier(name, &mut reference)?
                    || reference.len() > MAX_URL
                {
                    failed = true;
                    break;
                }
                names.try_push(atom)?;
            }
            if !failed {
                left -= names.len();
                for &atom in names.iter() {
                    let name = ast.atom(atom);
                    specifier(name, &mut reference)?;
                    let Some(target) = self.load(source, first_external, Some(id), &reference)?
                    else {
                        failed = true;
                        break;
                    };
                    let mut key = td_alloc::BudgetVec::with_capacity(b, name.len())?;
                    key.try_extend_from_slice(name)?;
                    let unit = self.units.get_mut(id).ok_or(Fault::Corrupt)?;
                    unit.edges.try_push(Edge { name: key, target })?;
                }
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
            for id in (0..self.units.len()).rev() {
                let unit = self.unit(id)?;
                if !unit.failed
                    && unit
                        .edges
                        .iter()
                        .any(|e| self.units.get(e.target).is_none_or(|u| u.failed))
                {
                    self.units.get_mut(id).ok_or(Fault::Corrupt)?.failed = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for unit in self.units.iter_mut().filter(|u| u.failed) {
            unit.body = BudgetString::new(b)?;
            unit.edges = BudgetVec::new(b)?;
        }
        for slot in entries {
            if let Source::Module(node, id) = *slot {
                if self.unit(id)?.failed {
                    *slot = Source::RemoteModule(node);
                }
            }
        }
        Ok(())
    }

    fn load(
        &mut self,
        source: &mut dyn ModuleSource,
        first_external: usize,
        parent: Option<usize>,
        reference: &str,
    ) -> Result<Option<usize>, Termination> {
        check(source)?;
        if reference.len() > MAX_URL {
            return Ok(None);
        }
        let b = self.document.budget();
        let mut request = BudgetString::new(b)?;
        let referrer = parent
            .map(|id| self.unit(id))
            .transpose()?
            .and_then(|u| u.response.as_deref());
        if !source.resolve(referrer, reference, parent.is_none(), &mut request)
            || request.is_empty()
            || request.len() > MAX_URL
        {
            return Ok(None);
        }
        let remote = self.units.get(first_external..).ok_or(Fault::Corrupt)?;
        if let Some(i) = remote
            .iter()
            .position(|u| u.request.as_deref() == Some(request.as_str()))
        {
            return Ok(Some(first_external + i));
        }
        let id = self.units.len();
        if id == MAX_UNITS || remote.len() == MAX_EXTERNAL {
            return Ok(None);
        }
        check(source)?;
        let mut response = BudgetString::new(b)?;
        let mut body = BudgetString::new(b)?;
        let failed = !source.fetch(&request, &mut response, &mut body)
            || response.is_empty()
            || response.len() > MAX_URL
            || body.len() > self.bytes_left;
        check(source)?;
        if failed {
            body = BudgetString::new(b)?;
        } else {
            self.bytes_left -= body.len();
        }
        self.shared |= !failed;
        self.units.try_push(Unit {
            request: Some(request),
            response: (!failed).then_some(response),
            body,
            failed,
            edges: BudgetVec::new(b)?,
        })?;
        Ok(Some(id))
    }
}

fn specifier(name: &[u16], out: &mut BudgetString) -> Result<bool, Termination> {
    if name.len() > MAX_URL {
        return Ok(false);
    }
    out.clear();
    for c in char::decode_utf16(name.iter().copied()) {
        let Ok(c) = c else { return Ok(false) };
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
        (!unit.failed).then_some(unit.body.as_bytes())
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
