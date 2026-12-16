//! Link one admitted graph. All environments and functions exist before
//! evaluation. Import aliases point straight to the exporting record.
use super::*;
use crate::ast::{Atom, ExportBinding};
use crate::bytecode::FIN_NORMAL;
use crate::heap::object::Requests;
use crate::heap::promise::{Reaction, Record};
use crate::heap::Scope;

pub trait ModuleLoader {
    /// Opt into the realm's module cache even when dynamic import is
    /// disabled. All users of this cache must agree on stable ids.
    fn shared(&self) -> bool {
        false
    }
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
    parent: Option<usize>,
    rank: usize,
    low: usize,
    component: Option<usize>,
    asynchronous: bool,
    wait: BudgetVec<ObjRef>,
    prior: BudgetVec<ObjRef>,
    promise: Option<ObjRef>,
    gate: Option<ObjRef>,
    deps: BudgetVec<usize>,
    code: Option<ObjRef>,
    failure: Option<Value>,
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
        if !self.units.is_empty() {
            e.check_host(self.host)?;
        }
        if self.units.len() >= MAX_MODULES {
            return Err(e.throw(ErrorKind::Range, &[Piece::S("Too many modules")]));
        }
        if self.host.allow_dynamic_import() || self.loader.shared() {
            self.spend(e, e.imports.cache.len())?;
            if let Some(index) = e.imports.cache.iter().position(|c| c.id == id) {
                return self.cached(e, id, index);
            }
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
        let code = e.install_in(&program, self.roots, Some(id))?;
        let names = e.heap.alloc_class(None, Class::ModuleRecord)?;
        e.heap.local(self.roots, names.into())?;
        let namespace = e.heap.alloc_class(None, Class::ModuleNamespace)?;
        e.heap.local(self.roots, namespace.into())?;
        let b = e.heap.budget.try_clone().map_err(oom)?;
        let mut u = Unit {
            id,
            code: Some(code),
            failure: None,
            body: program.module_body,
            parent: None,
            rank: 0,
            low: self.units.len(),
            component: None,
            asynchronous: program.top_level_await,
            promise: None,
            gate: None,
            wait: BudgetVec::new(&b).map_err(oom)?,
            prior: BudgetVec::new(&b).map_err(oom)?,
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

    // Recover the original cells, including indirect bindings, without
    // invoking namespace getters or touching the temporal dead zone.
    fn cached(&mut self, e: &mut Engine, id: usize, index: usize) -> X<usize> {
        let hit = e.imports.cache.get(index).ok_or_else(fault)?;
        if hit.aborted {
            return Err(e.type_error("Module evaluation cancelled"));
        }
        let ns = e.heap.rooted(&hit.namespace)?.object().ok_or_else(fault)?;
        let promise = hit
            .completion
            .as_ref()
            .map(|p| e.heap.rooted(p))
            .transpose()?
            .and_then(Value::object);
        let failure = hit.failure.as_ref().map(|p| e.heap.rooted(p)).transpose()?;
        let count = hit.ambiguous.len();
        let b = e.heap.budget.try_clone().map_err(oom)?;
        let mut keys = BudgetVec::new(&b).map_err(oom)?;
        e.heap.own_keys(ns, &mut keys)?;
        let mut exports = BudgetVec::new(&b).map_err(oom)?;
        for n in 0..count {
            self.spend(e, 1)?;
            let root = e
                .imports
                .cache
                .get(index)
                .and_then(|c| c.ambiguous.get(n))
                .ok_or_else(fault)?;
            let name = e.heap.rooted(root)?.string().ok_or_else(fault)?;
            push_link(
                e,
                &mut exports,
                Export {
                    name,
                    from: None,
                    target: Some(Target::Ambiguous),
                    explicit: false,
                },
            )?;
        }
        for &key in keys.iter() {
            let PropertyKey::String(name) = key else {
                continue;
            };
            self.spend(e, 1)?;
            let (v, _) = e.heap.get_own(ns, key)?.ok_or_else(fault)?;
            let target = match e.module_binding(v)? {
                Some((names, k)) => Target::Binding(names, k),
                None => Target::Namespace(v.object().ok_or_else(fault)?),
            };
            e.heap.retry(|_| {
                Ok(exports.try_push(Export {
                    name,
                    from: None,
                    target: Some(target),
                    explicit: true,
                })?)
            })?;
        }
        let at = self.units.len();
        let unit = Unit {
            id,
            code: None,
            failure,
            body: 0,
            parent: None,
            rank: 0,
            low: at,
            component: None,
            asynchronous: promise.is_some(),
            promise,
            gate: None,
            names: ns,
            namespace: ns,
            exports,
            imports: BudgetVec::new(&b).map_err(oom)?,
            stars: BudgetVec::new(&b).map_err(oom)?,
            deps: BudgetVec::new(&b).map_err(oom)?,
            wait: BudgetVec::new(&b).map_err(oom)?,
            prior: BudgetVec::new(&b).map_err(oom)?,
        };
        e.heap.retry(|_| Ok(self.units.try_reserve(1)?))?;
        self.units.push_within_capacity(unit).map_err(|_| fault())?;
        Ok(at)
    }

    // Iterative depth-first traversal, one body per module identity.
    fn visit(&mut self, e: &mut Engine, id: usize) -> X<BudgetVec<usize>> {
        let mut stack = BudgetVec::new(self.units.budget()).map_err(oom)?;
        let mut order = BudgetVec::new(self.units.budget()).map_err(oom)?;
        let mut active = BudgetVec::new(self.units.budget()).map_err(oom)?;
        let root = self.load(e, id)?;
        push_link(e, &mut active, root)?;
        push_link(e, &mut stack, (root, 0usize))?;
        while let Some((at, next)) = stack.pop() {
            if let Some(&id) = self.unit(at)?.deps.get(next) {
                push_link(e, &mut stack, (at, next + 1))?;
                if let Some(child) = self.find(e, id)? {
                    if self.unit(child)?.component.is_none() {
                        let unit = self.units.get_mut(at).ok_or_else(fault)?;
                        unit.low = unit.low.min(child);
                    }
                } else {
                    let parent = self.unit(at)?.id;
                    let child = self.load(e, id)?;
                    self.units.get_mut(child).ok_or_else(fault)?.parent = Some(parent);
                    push_link(e, &mut active, child)?;
                    push_link(e, &mut stack, (child, 0))?;
                }
            } else {
                // Preorder indices double as Tarjan discovery numbers.
                // An edge into a finished cycle waits for its root.
                let low = self.unit(at)?.low;
                if low == at {
                    loop {
                        let node = active.pop().ok_or_else(fault)?;
                        self.units.get_mut(node).ok_or_else(fault)?.component = Some(at);
                        if node == at {
                            break;
                        }
                    }
                } else if let Some(&(parent, _)) = stack.last() {
                    let unit = self.units.get_mut(parent).ok_or_else(fault)?;
                    unit.low = unit.low.min(low);
                }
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
            if self.unit(i)?.code.is_none() {
                continue;
            }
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

    fn wait_on(&mut self, e: &mut Engine, i: usize, p: ObjRef) -> X<()> {
        self.spend(e, self.unit(i)?.wait.len())?;
        let wait = &mut self.units.get_mut(i).ok_or_else(fault)?.wait;
        if !wait.contains(&p) {
            push_link(e, wait, p)?;
        }
        Ok(())
    }

    fn prepare(&mut self, e: &mut Engine, id: usize) -> X<()> {
        let order = self.visit(e, id)?;
        self.resolve(e)?;
        self.bind_all(e)?;
        let retain = self.host.allow_dynamic_import() || self.loader.shared();
        if retain {
            let fresh = self.units.iter().filter(|u| u.code.is_some()).count();
            if e.imports.cache.len().saturating_add(fresh) > MAX_MODULES {
                return Err(e.throw(ErrorKind::Range, &[Piece::S("Too many loaded modules")]));
            }
            e.heap.retry(|_| Ok(e.imports.cache.try_reserve(fresh)?))?;
        }
        // A previous evaluation error is observed at this dependency's
        // place in postorder, only after the whole graph has linked.
        let mut barrier = None;
        let mut stop = order.len();
        for (rank, &i) in order.iter().enumerate() {
            let u = self.units.get_mut(i).ok_or_else(fault)?;
            u.rank = rank;
            if let Some(reason) = u.failure.filter(|_| barrier.is_none()) {
                barrier = Some((rank, u.parent, reason));
                stop = rank;
            }
        }
        // An async parent waits only for dependencies visited before
        // it in postorder. A back edge must not await its own cycle.
        for &i in order.iter() {
            if self.unit(i)?.code.is_none() {
                continue;
            }
            for n in 0..self.unit(i)?.deps.len() {
                let dep = *self.unit(i)?.deps.get(n).ok_or_else(fault)?;
                let child = self.find(e, dep)?.ok_or_else(fault)?;
                let component = self.unit(child)?.component.ok_or_else(fault)?;
                let target = if self.unit(i)?.component == Some(component) {
                    child
                } else {
                    component
                };
                if let Some(promise) = self.unit(target)?.promise {
                    if self.unit(target)?.asynchronous {
                        self.wait_on(e, i, promise)?;
                    } else {
                        // Synchronous ancestors of a ready body run in
                        // postorder in the same job, before its microtasks.
                        for j in 0..self.unit(target)?.wait.len() {
                            let p = *self.unit(target)?.wait.get(j).ok_or_else(fault)?;
                            self.wait_on(e, i, p)?;
                        }
                        let unit = self.units.get_mut(i).ok_or_else(fault)?;
                        push_link(e, &mut unit.prior, promise)?;
                    }
                }
            }
            let u = self.unit(i)?;
            self.spend(e, u.wait.len().saturating_mul(u.prior.len()))?;
            if self.unit(i)?.asynchronous || !self.unit(i)?.wait.is_empty() {
                let promise = e.pending_promise()?;
                e.heap.local(self.roots, promise.into())?;
                self.units.get_mut(i).ok_or_else(fault)?.promise = Some(promise);
            }
        }
        // Stack bodies in reverse evaluation order. Run only their
        // declaration prologues, including hoisted functions, now.
        for (rank, &i) in order.iter().enumerate().rev() {
            let cycle_end = self.unit(self.unit(i)?.component.ok_or_else(fault)?)?.rank;
            let unit = self.units.get_mut(i).ok_or_else(fault)?;
            let (code, names, end) = (unit.code, unit.names, unit.body);
            let Some(code) = code else {
                continue;
            };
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
            e.set_abs(
                off(base, crate::bytecode::REG_CALLEE)?,
                Value::number(rank as f64),
            )?;
            e.set_abs(off(base, REG_THIS)?, Value::UNDEFINED)?;
            e.set_abs(
                off(base, REG_PARAMS)?,
                unit.promise.map_or(Value::UNDEFINED, Value::from),
            )?;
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
            if rank >= stop {
                e.heap.frames.pop();
                e.trunc(base);
            } else if !unit.wait.is_empty() {
                let promise = unit.promise.ok_or_else(fault)?;
                let owner = e.heap.alloc_class(
                    None,
                    Class::Continuation(Continuation::Executing, Requests::Function(promise)),
                )?;
                e.frame_mut()?.continuation = Some(owner);
                e.save_frame(self.host, owner, NO_REG, NO_REG)?;
                let gate = e.heap.alloc_class(
                    None,
                    Class::ModuleWait {
                        prior: core::mem::replace(
                            &mut unit.prior,
                            BudgetVec::new(&e.heap.budget).map_err(oom)?,
                        ),
                        owner,
                        promise,
                        remaining: unit.wait.len(),
                    },
                )?;
                e.heap.local(self.roots, gate.into())?;
                unit.gate = Some(gate);
                let root = e.heap.root(gate.into())?;
                e.heap.retry(|_| Ok(e.module_gates.try_reserve(1)?))?;
                e.module_gates
                    .push_within_capacity((cycle_end, root))
                    .map_err(|_| fault())?;
                e.heap.frames.pop();
                e.trunc(base);
            }
        }
        for &i in order.iter() {
            let unit = self.unit(i)?;
            if let Some(gate) = unit.gate {
                for &promise in unit.wait.iter() {
                    e.attach_reaction(promise, Reaction::Module(gate))?;
                }
            }
        }
        if retain {
            e.imports.start = Some(e.imports.cache.len());
            for unit in self.units.iter().filter(|u| u.code.is_some()) {
                let rank = unit.rank;
                let end = self.unit(unit.component.ok_or_else(fault)?)?.rank;
                let ambiguous = BudgetVec::new(&e.heap.budget).map_err(oom)?;
                let namespace = e.heap.root(unit.namespace.into())?;
                let completion = self
                    .unit(unit.component.ok_or_else(fault)?)?
                    .promise
                    .map(|p| e.heap.root(p.into()))
                    .transpose()?;
                e.imports
                    .cache
                    .push_within_capacity(super::imports::Cached {
                        id: unit.id,
                        rank,
                        end,
                        ambiguous,
                        aborted: false,
                        parent: unit.parent,
                        namespace,
                        completion,
                        failure: None,
                    })
                    .map_err(|_| fault())?;
                // Publish the record before polling. Cancellation can
                // then unroot every name copied so far.
                for x in unit.exports.iter() {
                    e.charge(self.host, 1)?;
                    if x.target == Some(Target::Ambiguous) {
                        let root = e.heap.root(x.name.into())?;
                        let names = &mut e.imports.cache.last_mut().ok_or_else(fault)?.ambiguous;
                        e.heap.retry(|_| Ok(names.try_reserve(1)?))?;
                        names.push_within_capacity(root).map_err(|_| fault())?;
                    }
                }
            }
            e.imports.entry = Some(self.unit(0)?.namespace);
        }
        e.imports.barrier = barrier;
        if let Some(promise) = self.unit(0)?.promise {
            e.module_result = Some(e.heap.root(promise.into())?);
        }
        Ok(())
    }
}

impl Engine {
    pub(super) fn release_gates(&mut self, stop: usize) -> Result<(), Termination> {
        // A failing cycle can include parked bodies at earlier ranks.
        // Retain all roots through the checkpoint for cancellation.
        if stop != usize::MAX {
            for i in 0..self.module_gates.len() {
                let (end, root) = self.module_gates.get(i).ok_or(Fault::Corrupt)?;
                if *end >= stop {
                    let gate = self.heap.rooted(root)?.object().ok_or(Fault::Corrupt)?;
                    self.abort_module(gate)
                        .map_err(|_| Termination::Fault(Fault::Corrupt))?;
                }
            }
        }
        if stop == 0 || stop == usize::MAX {
            while let Some((_, root)) = self.module_gates.pop() {
                self.heap.unroot(root)?;
            }
        }
        Ok(())
    }

    pub(super) fn module_ready(
        &mut self,
        h: &mut dyn Host,
        gate: ObjRef,
        v: Value,
        rejected: bool,
    ) -> X<()> {
        let Class::ModuleWait {
            owner,
            promise,
            remaining,
            prior,
        } = self.heap.class_mut(gate)?
        else {
            return Err(fault());
        };
        if *remaining == 0 {
            return Ok(());
        }
        let (owner, promise) = (*owner, *promise);
        if rejected {
            *remaining = 0;
            self.complete_frame(owner)?;
            return self.reject_promise(h, promise, v);
        }
        // A cancelled scan still owns a suspended continuation.
        let ready = *remaining == 1;
        // A synchronous dependency may have thrown while another
        // branch is still pending. Propagate that first rejection now.
        let count = prior.len();
        for i in 0..count {
            self.charge(h, 1)?;
            let Class::ModuleWait { prior, .. } = self.heap.class(gate)? else {
                return Err(fault());
            };
            let p = *prior.get(i).ok_or_else(fault)?;
            match self.heap.class(p)? {
                Class::Promise(Record::Settled {
                    value,
                    rejected: true,
                }) => {
                    let reason = *value;
                    let Class::ModuleWait { remaining, .. } = self.heap.class_mut(gate)? else {
                        return Err(fault());
                    };
                    *remaining = 0;
                    self.complete_frame(owner)?;
                    return self.reject_promise(h, promise, reason);
                }
                Class::Promise(Record::Settled { .. }) => {}
                Class::Promise(Record::Pending { .. }) if !ready => {}
                _ => return Err(fault()),
            }
        }
        let Class::ModuleWait { remaining, .. } = self.heap.class_mut(gate)? else {
            return Err(fault());
        };
        *remaining -= 1;
        if ready {
            self.restore_frame(h, owner, 0, NO_REG, Value::UNDEFINED, FIN_NORMAL)?;
        }
        Ok(())
    }

    pub(super) fn abort_module(&mut self, gate: ObjRef) -> X<()> {
        let Class::ModuleWait {
            owner, remaining, ..
        } = self.heap.class_mut(gate)?
        else {
            return Err(fault());
        };
        if *remaining != 0 {
            *remaining = 0;
            let owner = *owner;
            self.abort_continuation(owner)?;
        }
        Ok(())
    }

    pub(super) fn module_outcome(&mut self, outcome: Outcome) -> Result<Outcome, Termination> {
        let Some(root) = self.module_result.take() else {
            return Ok(outcome);
        };
        let promise = self.heap.rooted(&root)?;
        self.heap.unroot(root)?;
        if outcome != Outcome::Normal {
            return Ok(outcome);
        }
        let (value, rejected) = match self.heap.class(promise.object().ok_or(Fault::Corrupt)?)? {
            Class::Promise(Record::Settled { value, rejected }) => (*value, *rejected),
            Class::Promise(Record::Pending { .. }) => (promise, false),
            _ => return Err(Fault::Corrupt.into()),
        };
        self.heap.set_rooted(&self.result, value)?;
        Ok(if rejected {
            Outcome::Threw
        } else {
            Outcome::Normal
        })
    }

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
    /// After the job checkpoint, a settled graph yields undefined or
    /// throws its reason. If still waiting, the result is its promise.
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
        if let Err(e) = self.check_host(host) {
            return Ok((self.finish(Err(e))?, true));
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
            Err(err) => {
                let outcome = self.finish(Err(err))?;
                if self.imports.target.is_some() {
                    return Ok((self.import_jobs(host, outcome)?, true));
                }
                Ok((outcome, true))
            }
            Ok(()) if self.heap.frames.is_empty() => {
                let completed = self.after_modules(Value::UNDEFINED);
                let outcome = self.finish(completed)?;
                Ok((self.import_jobs(host, outcome)?, false))
            }
            Ok(()) => {
                self.running = true;
                Ok((self.run_slice(host)?, false))
            }
        }
    }
}
