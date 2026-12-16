//! Link one admitted graph. All environments and functions exist before
//! evaluation. Import aliases point straight to the exporting record.
use super::*;
use crate::ast::{Atom, ExportBinding};
use crate::heap::Scope;

pub trait ModuleLoader {
    /// Stable ids identify one source throughout a graph, including cycles.
    fn source(&self, id: usize) -> Option<&[u8]>;
    fn url(&self, id: usize) -> Option<&str>;
    fn resolve(&self, referrer: usize, specifier: &[u16]) -> Option<usize>;
}

const MAX_MODULES: usize = 1024;
const MAX_LINK_WORK: u32 = 4_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Binding(ObjRef, StrRef),
    Namespace(ObjRef),
    Ambiguous,
}
#[derive(Clone, Copy)]
struct Import {
    local: StrRef,
    id: usize,
    name: Option<StrRef>,
}
#[derive(Clone, Copy)]
struct Export {
    name: StrRef,
    from: Option<(usize, Option<StrRef>)>,
    target: Option<Target>,
    explicit: bool,
}
struct Unit {
    id: usize,
    deps: BudgetVec<usize>,
    code: ObjRef,
    body: u32,
    names: ObjRef,
    namespace: ObjRef,
    imports: BudgetVec<Import>,
    exports: BudgetVec<Export>,
    stars: BudgetVec<usize>,
}

struct Link<'a> {
    units: BudgetVec<Unit>,
    loader: &'a dyn ModuleLoader,
    host: &'a mut dyn Host,
    roots: &'a Scope,
    left: u32,
}
fn push_link<T>(e: &mut Engine, out: &mut BudgetVec<T>, value: T) -> X<()> {
    e.heap.retry(|_| Ok(out.try_reserve(1)?))?;
    out.push_within_capacity(value).map_err(|_| fault())
}

impl Link<'_> {
    fn unit(&self, at: usize) -> X<&Unit> {
        self.units.get(at).ok_or_else(fault)
    }
    fn spend(&mut self, e: &mut Engine, n: usize) -> X<()> {
        let n = u32::try_from(n).unwrap_or(u32::MAX).saturating_add(1);
        self.left = self
            .left
            .checked_sub(n)
            .ok_or_else(|| e.throw(ErrorKind::Range, &[Piece::S("Module graph too large")]))?;
        e.charge(self.host, n)
    }
    fn find(&mut self, e: &mut Engine, id: usize) -> X<Option<usize>> {
        self.spend(e, self.units.len())?;
        Ok(self.units.iter().position(|u| u.id == id))
    }
    fn atom(&mut self, e: &mut Engine, a: Atom) -> X<StrRef> {
        self.spend(e, e.ast.atom(a).len())?;
        let k = e.intern_ast(AstText::Atom(a.0))?;
        e.heap.local(self.roots, k.into())?;
        Ok(k)
    }
    fn load(&mut self, e: &mut Engine, id: usize) -> X<usize> {
        e.check_host(self.host)?;
        if self.units.len() >= MAX_MODULES {
            return Err(e.throw(ErrorKind::Range, &[Piece::S("Too many modules")]));
        }
        let source = self
            .loader
            .source(id)
            .ok_or_else(|| e.module_error("Module source unavailable"))?;
        let prepare = |e: &mut Engine| {
            e.compile_text(
                source,
                true,
                &[],
                crate::parser::EvalContext {
                    module: true,
                    ..Default::default()
                },
                false,
            )
        };
        let program = match match prepare(e) {
            Err(Termination::OutOfMemory) => {
                e.heap.collect()?;
                prepare(e)
            }
            r => r,
        }? {
            Prepared::Program(p) => p,
            Prepared::EarlyError(message) => return Err(e.module_error(message)),
        };
        let code = e.install_in(&program, self.roots)?;
        let names = e.heap.alloc_class(None, Class::ModuleRecord)?;
        e.heap.local(self.roots, names.into())?;
        let namespace = e.heap.alloc_class(None, Class::ModuleNamespace)?;
        e.heap.local(self.roots, namespace.into())?;
        let b = e.heap.budget.try_clone().map_err(oom)?;
        let mut u = Unit {
            id,
            code,
            body: program.module_body,
            names,
            namespace,
            deps: BudgetVec::new(&b).map_err(oom)?,
            imports: BudgetVec::new(&b).map_err(oom)?,
            exports: BudgetVec::new(&b).map_err(oom)?,
            stars: BudgetVec::new(&b).map_err(oom)?,
        };
        let mut resolved = e
            .heap
            .retry(|_| Ok(BudgetVec::filled(&b, e.ast.atom_count(), None)?))?;
        for i in 0..e.ast.module().ok_or_else(fault)?.requests().len() {
            self.spend(e, 1)?;
            let spec = *e
                .ast
                .module()
                .and_then(|m| m.requests().get(i))
                .ok_or_else(fault)?;
            let slot = resolved.get_mut(spec.0 as usize).ok_or_else(fault)?;
            if slot.is_none() {
                self.spend(e, e.ast.atom(spec).len())?;
                let text = e.ast.atom(spec);
                let Some(dep) = self.loader.resolve(id, text) else {
                    return Err(e.module_error("Cannot resolve module"));
                };
                *slot = Some(dep);
                push_link(e, &mut u.deps, dep)?;
            }
        }
        let dep = |a: Atom| {
            resolved
                .get(a.0 as usize)
                .copied()
                .flatten()
                .ok_or_else(fault)
        };
        if let Some(a) = e.ast.module().ok_or_else(fault)?.meta {
            let key = self.atom(e, a)?;
            let meta = e.heap.alloc_object(None)?;
            e.heap
                .define_own(names, PropertyKey::String(key), meta.into(), Attrs::new(0))?;
            if let Some(url) = self.loader.url(id) {
                let key = e.heap.intern_str("url")?;
                e.heap.local(self.roots, key.into())?;
                if url.len() > crate::MAX_STRING {
                    return Err(e.module_error("Module URL too long"));
                }
                let value = e.heap.alloc_str(url)?;
                e.heap
                    .define_own(meta, PropertyKey::String(key), value.into(), Attrs::DEFAULT)?;
            }
        }
        for i in 0..e.ast.module().ok_or_else(fault)?.imports().len() {
            self.spend(e, 1)?;
            let entry = *e
                .ast
                .module()
                .and_then(|m| m.imports().get(i))
                .ok_or_else(fault)?;
            let import = Import {
                local: self.atom(e, entry.local)?,
                id: dep(entry.request)?,
                name: entry.name.map(|a| self.atom(e, a)).transpose()?,
            };
            push_link(e, &mut u.imports, import)?;
        }
        for i in 0..e.ast.module().ok_or_else(fault)?.exports().len() {
            self.spend(e, 1)?;
            let entry = *e
                .ast
                .module()
                .and_then(|m| m.exports().get(i))
                .ok_or_else(fault)?;
            let (from, target) = match entry.binding {
                ExportBinding::Star(a) => {
                    push_link(e, &mut u.stars, dep(a)?)?;
                    continue;
                }
                ExportBinding::Namespace(a) => (Some((dep(a)?, None)), None),
                ExportBinding::Indirect { request, name } => {
                    (Some((dep(request)?, Some(self.atom(e, name)?))), None)
                }
                ExportBinding::Local(a) => {
                    let local = self.atom(e, a)?;
                    self.spend(e, u.imports.len())?;
                    match u.imports.iter().find(|imp| imp.local == local) {
                        Some(imp) => (Some((imp.id, imp.name)), None),
                        None => (None, Some(Target::Binding(names, local))),
                    }
                }
            };
            let name = self.atom(e, entry.name.ok_or_else(fault)?)?;
            push_link(
                e,
                &mut u.exports,
                Export {
                    name,
                    from,
                    target,
                    explicit: true,
                },
            )?;
        }
        let at = self.units.len();
        push_link(e, &mut self.units, u)?;
        Ok(at)
    }

    // Iterative depth-first traversal, one body per module identity.
    fn visit(&mut self, e: &mut Engine, id: usize) -> X<BudgetVec<usize>> {
        let mut stack = BudgetVec::new(self.units.budget()).map_err(oom)?;
        let mut order = BudgetVec::new(self.units.budget()).map_err(oom)?;
        let root = self.load(e, id)?;
        push_link(e, &mut stack, (root, 0usize))?;
        while let Some((at, next)) = stack.pop() {
            if let Some(&id) = self.unit(at)?.deps.get(next) {
                push_link(e, &mut stack, (at, next + 1))?;
                if self.find(e, id)?.is_none() {
                    let child = self.load(e, id)?;
                    push_link(e, &mut stack, (child, 0))?;
                }
            } else {
                push_link(e, &mut order, at)?;
            }
        }
        Ok(order)
    }

    fn lookup(&mut self, e: &mut Engine, id: usize, name: Option<StrRef>) -> X<Option<Target>> {
        let at = self.find(e, id)?.ok_or_else(fault)?;
        let Some(name) = name else {
            return Ok(Some(Target::Namespace(self.unit(at)?.namespace)));
        };
        self.spend(e, self.unit(at)?.exports.len())?;
        Ok(self
            .unit(at)?
            .exports
            .iter()
            .find(|x| x.name == name)
            .and_then(|x| x.target))
    }

    // A local wins over all stars. A star can acquire one target and
    // then become ambiguous, so even cyclic stars reach a fixed point.
    fn resolve(&mut self, e: &mut Engine) -> X<()> {
        let default = e.heap.intern_str("default")?;
        e.heap.local(self.roots, default.into())?;
        loop {
            let mut changed = false;
            for i in 0..self.units.len() {
                for j in 0..self.unit(i)?.exports.len() {
                    self.spend(e, 1)?;
                    let x = *self.unit(i)?.exports.get(j).ok_or_else(fault)?;
                    if let Some((id, name)) = x.from {
                        let target = self.lookup(e, id, name)?;
                        if x.target != target {
                            self.units
                                .get_mut(i)
                                .and_then(|u| u.exports.get_mut(j))
                                .ok_or_else(fault)?
                                .target = target;
                            changed = true;
                        }
                    }
                }
                for j in 0..self.unit(i)?.stars.len() {
                    let id = *self.unit(i)?.stars.get(j).ok_or_else(fault)?;
                    let src = self.find(e, id)?.ok_or_else(fault)?;
                    for k in 0..self.unit(src)?.exports.len() {
                        let x = *self.unit(src)?.exports.get(k).ok_or_else(fault)?;
                        self.spend(e, 1)?;
                        if x.name == default || x.target.is_none() {
                            continue;
                        }
                        self.spend(e, self.unit(i)?.exports.len())?;
                        let list = &mut self.units.get_mut(i).ok_or_else(fault)?.exports;
                        if let Some(old) = list.iter_mut().find(|t| t.name == x.name) {
                            if !old.explicit
                                && old.target != x.target
                                && old.target != Some(Target::Ambiguous)
                            {
                                old.target = Some(Target::Ambiguous);
                                changed = true;
                            }
                        } else {
                            push_link(
                                e,
                                list,
                                Export {
                                    name: x.name,
                                    from: None,
                                    target: x.target,
                                    explicit: false,
                                },
                            )?;
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                return Ok(());
            }
        }
    }

    fn bind(
        &self,
        e: &mut Engine,
        dest: ObjRef,
        name: StrRef,
        target: Option<Target>,
        public: bool,
    ) -> X<()> {
        let attrs = if public { Attrs::ENUMERABLE } else { 0 };
        let value = match target {
            Some(Target::Binding(names, key)) => e
                .heap
                .alloc_class(None, Class::ModuleBinding { names, key })?
                .into(),
            Some(Target::Namespace(ns)) => ns.into(),
            _ => return Err(e.module_error("Missing or ambiguous export")),
        };
        e.heap
            .define_own(dest, PropertyKey::String(name), value, Attrs::new(attrs))?;
        Ok(())
    }

    fn before(&mut self, e: &mut Engine, i: usize, a: usize, b: usize) -> X<bool> {
        let list = &self.unit(i)?.exports;
        let x = list.get(a).ok_or_else(fault)?.name;
        let y = list.get(b).ok_or_else(fault)?.name;
        self.spend(e, e.heap.string_len(x)?.min(e.heap.string_len(y)?))?;
        Ok(e.heap
            .string(x)?
            .units()
            .cmp(e.heap.string(y)?.units())
            .is_lt())
    }

    fn exchange(&mut self, i: usize, a: usize, b: usize) -> X<()> {
        let list = &mut self.units.get_mut(i).ok_or_else(fault)?.exports;
        let x = *list.get(a).ok_or_else(fault)?;
        let y = *list.get(b).ok_or_else(fault)?;
        *list.get_mut(a).ok_or_else(fault)? = y;
        *list.get_mut(b).ok_or_else(fault)? = x;
        Ok(())
    }

    fn sift(&mut self, e: &mut Engine, i: usize, mut at: usize, end: usize) -> X<()> {
        while at < end / 2 {
            let mut child = 2 * at + 1;
            if child + 1 < end && self.before(e, i, child, child + 1)? {
                child += 1;
            }
            if !self.before(e, i, at, child)? {
                break;
            }
            self.exchange(i, at, child)?;
            at = child;
        }
        Ok(())
    }

    fn bind_all(&mut self, e: &mut Engine) -> X<()> {
        let tag = PropertyKey::Symbol(e.intr(I::SymToStringTag)?.symbol().ok_or_else(fault)?);
        let label = e.heap.alloc_str("Module")?;
        e.heap.local(self.roots, label.into())?;
        for i in 0..self.units.len() {
            for j in 0..self.unit(i)?.imports.len() {
                let imp = *self.unit(i)?.imports.get(j).ok_or_else(fault)?;
                let target = self.lookup(e, imp.id, imp.name)?;
                self.bind(e, self.unit(i)?.names, imp.local, target, false)?;
            }
            // In-place heapsort keeps UTF-16 comparisons fallible
            // and bounded even for reverse-ordered exports.
            let n = self.unit(i)?.exports.len();
            for k in (0..n / 2).rev() {
                self.sift(e, i, k, n)?;
            }
            for end in (1..n).rev() {
                self.exchange(i, 0, end)?;
                self.sift(e, i, 0, end)?;
            }
            let unit = self.units.get(i).ok_or_else(fault)?;
            let ns = unit.namespace;
            for x in unit.exports.iter() {
                if x.explicit || x.target != Some(Target::Ambiguous) {
                    e.charge(self.host, 1)?;
                    self.bind(e, ns, x.name, x.target, true)?;
                }
            }
            e.heap.define_own(ns, tag, label.into(), Attrs::new(0))?;
            e.heap.prevent_extensions(ns)?;
        }
        Ok(())
    }

    fn prepare(&mut self, e: &mut Engine, id: usize) -> X<()> {
        let order = self.visit(e, id)?;
        self.resolve(e)?;
        self.bind_all(e)?;
        // Stack bodies in reverse evaluation order. Run only their
        // declaration prologues, including hoisted functions, now.
        for &i in order.iter().rev() {
            let unit = self.unit(i)?;
            let (code, names, end) = (unit.code, unit.names, unit.body);
            e.push_script(code)?;
            let env = e.heap.alloc_env(None, 0)?;
            let record = e.heap.env_mut(env)?;
            record.variable = true;
            record.names = Some(names);
            let f = e.frame_mut()?;
            f.env = Some(env);
            f.eval = Some(env);
            let base = f.base;
            let code = f.code.try_clone().map_err(oom)?;
            e.set_abs(off(base, REG_THIS)?, Value::UNDEFINED)?;
            while e.frame()?.pc < end {
                let pc = e.frame()?.pc;
                if !matches!(e.instruction(self.host, &code, base, pc, 0)?, Flow::Next)
                    || e.frame()?.pc <= pc
                {
                    return Err(fault());
                }
            }
            if e.frame()?.pc != end {
                return Err(fault());
            }
        }
        Ok(())
    }
}

impl Engine {
    fn module_error(&mut self, s: &'static str) -> Abrupt {
        self.throw(ErrorKind::Syntax, &[Piece::S(s)])
    }

    pub(super) fn module_binding(&self, value: Value) -> X<Option<(ObjRef, StrRef)>> {
        if let Some(o) = value.object() {
            if let Class::ModuleBinding { names, key } = self.heap.class(o)? {
                return Ok(Some((*names, *key)));
            }
        }
        Ok(None)
    }

    pub(super) fn module_get(&mut self, names: ObjRef, key: StrRef) -> X<Value> {
        let (value, _) = self
            .heap
            .get_own(names, PropertyKey::String(key))?
            .ok_or_else(fault)?;
        if value == Value::HOLE {
            return Err(self.throw(
                ErrorKind::Reference,
                &[Piece::S("Uninitialized module binding")],
            ));
        }
        Ok(value)
    }

    /// Link and execute one graph, starting at the loader's entry id.
    /// The loader is borrowed only during linking. Resume as for a script.
    pub fn run_module(
        &mut self,
        host: &mut dyn Host,
        loader: &dyn ModuleLoader,
        entry: usize,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        Ok(self.run_graph(host, loader, entry, fuel)?.0)
    }

    /// Also identify errors raised before the first module body.
    pub(crate) fn run_graph(
        &mut self,
        host: &mut dyn Host,
        loader: &dyn ModuleLoader,
        entry: usize,
        fuel: u64,
    ) -> Result<(Outcome, bool), Termination> {
        if let Some(t) = self.dead {
            return Err(t);
        }
        if self.running {
            return Err(Fault::Corrupt.into());
        }
        self.begin_slice(fuel);
        let scope = match self.heap.open_scope() {
            Ok(scope) => scope,
            Err(t) => return Ok((self.finish(Err(Abrupt::Term(t)))?, true)),
        };
        let result = BudgetVec::new(&self.heap.budget)
            .map_err(|_| Abrupt::Term(Termination::OutOfMemory))
            .and_then(|units| {
                Link {
                    units,
                    host,
                    loader,
                    roots: &scope,
                    left: MAX_LINK_WORK,
                }
                .prepare(self, entry)
            });
        if let Err(t) = self.heap.close_scope(&scope) {
            return Ok((self.finish(Err(Abrupt::Term(t)))?, true));
        }
        match result {
            Err(err) => Ok((self.finish(Err(err))?, true)),
            Ok(()) => {
                self.running = true;
                Ok((self.run_slice(host)?, false))
            }
        }
    }
}
