//! The heap verifier: every reference a live referent or a root holds
//! names a live referent of its kind at its generation, and the arenas,
//! the atom table and the shape tree keep their invariants. The tests and
//! the stress mode run it after each collection; it allocates nothing and
//! never recurses.

use super::arena::{Arena, State, NONE};
use super::object::{Class, Props, INLINE_SLOTS, MAX_SHAPE_PROPERTIES, MAX_TRANSITIONS};
use super::promise::{Capture, Reaction, Record};
use super::string::{Units, MAX_ROPE_DEPTH, MAX_STRING};
use super::{Edge, Heap};
use crate::value::{ObjRef, Ref, StrRef, Value};

/// What the verifier found broken, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corrupt {
    pub what: &'static str,
    pub index: u32,
}

fn fail<T>(what: &'static str, index: u32) -> Result<T, Corrupt> {
    Err(Corrupt { what, index })
}

fn check_arena<T>(arena: &Arena<T>, what: &'static str, marking: bool) -> Result<(), Corrupt> {
    let (mut live, mut free, mut retired) = (0u32, 0u32, 0u32);
    for (i, slot) in arena.slots.iter().enumerate() {
        let index = u32::try_from(i).unwrap_or(NONE);
        if (slot.revisit && !slot.mark)
            || (slot.mark && (!marking || !matches!(slot.state, State::Live(_))))
        {
            return fail(what, index);
        }
        match slot.state {
            State::Live(_) => live = live.saturating_add(1),
            State::Free(_) => free = free.saturating_add(1),
            State::Retired if slot.gen == u16::MAX => retired = retired.saturating_add(1),
            State::Retired => return fail("retired before its generation was spent", index),
        }
    }
    if live != arena.live || free != arena.free_len || retired != arena.retired {
        return fail(what, live);
    }
    // The free list holds every free slot once: as many steps as free
    // slots, each to a free one, ending at NONE.
    let mut at = arena.free;
    for _ in 0..free {
        match arena.slots.get(at as usize).map(|s| &s.state) {
            Some(State::Free(next)) => at = *next,
            _ => return fail("free list", at),
        }
    }
    if at != NONE {
        return fail("free list longer than the free slots", at);
    }
    Ok(())
}

impl Heap {
    fn live_value(&self, value: Value, what: &'static str, index: u32) -> Result<(), Corrupt> {
        if self.check(value).is_err() {
            return fail(what, index);
        }
        Ok(())
    }

    fn live_edge(&self, edge: Edge, what: &'static str, index: u32) -> Result<(), Corrupt> {
        if self.check_edge(edge).is_err() {
            return fail(what, index);
        }
        Ok(())
    }

    fn live_atom(&self, r: StrRef, what: &'static str, index: u32) -> Result<(), Corrupt> {
        match self.strings.get(r.0) {
            Some(s) if s.atom => Ok(()),
            _ => fail(what, index),
        }
    }

    pub fn verify(&self) -> Result<(), Corrupt> {
        if !self.ready.empty() {
            return fail("pending ephemerons", 0);
        }
        check_arena(&self.objects, "object arena", self.marking)?;
        check_arena(&self.strings, "string arena", self.marking)?;
        check_arena(&self.symbols, "symbol arena", self.marking)?;
        check_arena(&self.shapes, "shape arena", self.marking)?;
        check_arena(&self.envs, "environment arena", self.marking)?;
        check_arena(&self.roots, "root table", false)?;
        self.verify_roots()?;
        self.verify_objects()?;
        self.verify_cleanup()?;
        self.verify_shapes()?;
        self.verify_strings()?;
        for index in 0..self.symbols.len() {
            if let Some(s) = self.symbols.live_at(index) {
                if !s.waiting.empty() {
                    return fail("pending symbol ephemeron", index);
                }
                if let Some(d) = s.description {
                    self.live_value(d.into(), "symbol description", index)?;
                }
            }
        }
        for index in 0..self.envs.len() {
            let Some(env) = self.envs.live_at(index) else {
                continue;
            };
            for obj in [env.names, env.method, env.with_object]
                .into_iter()
                .flatten()
            {
                self.live_value(obj.into(), "environment names", index)?;
            }
            if let Some(p) = env.parent {
                self.live_edge(Edge::Env(p), "environment parent", index)?;
            }
            for &value in env.slots.iter() {
                self.live_value(value, "environment slot", index)?;
            }
        }
        Ok(())
    }

    fn verify_roots(&self) -> Result<(), Corrupt> {
        // Inside an operation its pins are roots; past them, nothing.
        for (i, &edge) in self.pins.iter().enumerate() {
            let index = u32::try_from(i).unwrap_or(NONE);
            if i < self.pinned {
                self.live_edge(edge, "pin", index)?;
            } else if edge != Edge::Value(Value::UNDEFINED) {
                return fail("pin left after its operation", index);
            }
        }
        if self.marking == self.mark_stack.is_empty() || self.overflowed {
            return fail("invalid collection phase", 0);
        }
        if self.mark_offset != 0
            && !matches!(self.mark_stack.last(), Some(Edge::Value(_) | Edge::Env(_)))
        {
            return fail("invalid partial mark", 0);
        }
        for &edge in self.mark_stack.iter() {
            self.live_edge(edge, "mark stack", 0)?;
            let marked = match edge {
                Edge::Env(r) => self.envs.is_marked(r.0.index),
                Edge::Shape(r) => self.shapes.is_marked(r.0.index),
                Edge::Value(v) => v
                    .object()
                    .is_some_and(|o| self.objects.is_marked(o.0.index)),
            };
            if !marked {
                return fail("stack entry unmarked", 0);
            }
        }
        // Room for every referent marking pushes, so it never grows.
        if self.mark_stack.capacity() < self.gray_room() {
            return fail("mark stack smaller than the live traced slots", 0);
        }
        self.live_edge(Edge::Shape(self.root_shape), "root shape", 0)?;
        for index in 0..self.roots.len() {
            if let Some(&value) = self.roots.live_at(index) {
                self.live_value(value, "root", index)?;
            }
        }
        let mut base = 0u32;
        for &(start, _) in self.scopes.iter() {
            if start < base || start as usize > self.locals.len() {
                return fail("scope bases out of order", start);
            }
            base = start;
        }
        // Each local carries the serial of the innermost scope opened at
        // or before it; none lies outside every scope.
        let mut next = 0usize;
        let mut serial = None;
        for (i, &(value, s)) in self.locals.iter().enumerate() {
            let index = u32::try_from(i).unwrap_or(NONE);
            self.live_value(value, "local", index)?;
            while let Some(&(start, open)) = self.scopes.get(next) {
                if start as usize > i {
                    break;
                }
                serial = Some(open);
                next = next.saturating_add(1);
            }
            if serial != Some(s) {
                return fail("local outside its scope", index);
            }
        }
        for (i, &value) in self.registers.iter().enumerate() {
            self.live_value(value, "register", u32::try_from(i).unwrap_or(NONE))?;
        }
        for (i, frame) in self.frames.iter().enumerate() {
            let index = u32::try_from(i).unwrap_or(NONE);
            if !self.is_code(frame.code_obj) {
                return fail("frame code", index);
            }
            if let Some(owner) = frame.continuation {
                self.live_value(owner.into(), "continuation", index)?;
            }
            if let Some(e) = frame.eval {
                self.live_edge(Edge::Env(e), "eval environment", index)?;
            }
            if let Some(e) = frame.env {
                self.live_edge(Edge::Env(e), "frame environment", index)?;
            }
        }
        self.live_value(self.thrown, "thrown value", 0)?;
        Ok(())
    }

    // Pruning links nonempty queues in descending slot order. Unregister
    // can empty one before the host asks for the next callback.
    fn verify_cleanup(&self) -> Result<(), Corrupt> {
        let mut head = self.cleanup;
        for index in (0..self.objects.len()).rev() {
            let Some(Class::Registry { pending, next, .. }) =
                self.objects.live_at(index).map(|o| &o.class)
            else {
                continue;
            };
            if head == Some(index) {
                if next.is_some_and(|i| i >= index) {
                    return fail("cleanup order", index);
                }
                head = *next;
            } else if *pending != 0 || next.is_some() {
                return fail("unlinked registry", index);
            }
        }
        if let Some(index) = head {
            return fail("cleanup link", index);
        }
        Ok(())
    }

    fn verify_objects(&self) -> Result<(), Corrupt> {
        for index in 0..self.objects.len() {
            let Some(object) = self.objects.live_at(index) else {
                continue;
            };
            if !object.waiting.empty() {
                return fail("pending object ephemeron", index);
            }
            let over = object.overflow.as_ref().map_or(0, |v| v.len());
            if over != (object.len as usize).saturating_sub(INLINE_SLOTS) {
                return fail("overflow length", index);
            }
            for slot in 0..object.len {
                match object.slot(slot) {
                    Some(value) => self.live_value(value, "object slot", index)?,
                    None => return fail("object slot missing", index),
                }
            }
            if let Some(p) = object.proto {
                self.live_value(p.into(), "prototype", index)?;
            }
            if let Some(p) = object.private {
                self.live_value(p.into(), "private properties", index)?;
            }
            self.verify_class(&object.class, index)?;
            match &object.props {
                Props::Shaped(s) => {
                    self.live_edge(Edge::Shape(*s), "object shape", index)?;
                    let count = self.shapes.get(s.0).map_or(u32::MAX, |s| s.count);
                    if count != object.len {
                        return fail("object length is not its shape's count", index);
                    }
                }
                Props::Dict(dict) => {
                    if dict.entries.len() != object.len as usize {
                        return fail("dictionary entries", index);
                    }
                    // Every cell empty or naming an entry, live ones once
                    // each (a deleted entry keeps its cell until the next
                    // rebuild), and one cell empty so a probe for a
                    // missing key ends; checked before any probe reads
                    // the cells.
                    let (mut named, mut empty) = (0u32, false);
                    for &cell in dict.index.iter() {
                        let Some(e) = cell.checked_sub(1) else {
                            empty = true;
                            continue;
                        };
                        match dict.entries.get(e as usize) {
                            Some(entry) if entry.key.is_some() => {
                                named = named.saturating_add(1);
                            }
                            Some(_) => {}
                            None => return fail("dictionary index past its entries", index),
                        }
                    }
                    if named != dict.live || !empty {
                        return fail("dictionary index cells", index);
                    }
                    let mut live = 0u32;
                    for (e, entry) in dict.entries.iter().enumerate() {
                        let Some(key) = entry.key else { continue };
                        live = live.saturating_add(1);
                        self.live_value(key.value(), "dictionary key", index)?;
                        if let super::PropertyKey::String(r) = key {
                            self.live_atom(r, "dictionary key not an atom", index)?;
                        }
                        let hash = Heap::key_hash(self.hash_key, key);
                        if dict.find(key, hash) != u32::try_from(e).ok() {
                            return fail("dictionary index", index);
                        }
                    }
                    if live != dict.live
                        || dict.index.len() < dict.entries.len()
                        || !dict.index.len().is_power_of_two()
                    {
                        return fail("dictionary counts", index);
                    }
                }
            }
        }
        Ok(())
    }

    fn is_code(&self, r: crate::value::ObjRef) -> bool {
        matches!(
            self.objects.get(r.0).map(|o| &o.class),
            Some(Class::Code(_))
        )
    }

    fn verify_promise(&self, record: Record, index: u32) -> Result<(), Corrupt> {
        let class = |o: ObjRef| self.objects.get(o.0).map(|o| &o.class);
        let job = |o| matches!(class(o), Some(Class::Promise(Record::Job { .. })));
        let promise = |o| {
            matches!(
                class(o),
                Some(Class::Promise(
                    Record::Pending { .. } | Record::Settled { .. }
                ))
            )
        };
        let valid = match record {
            Record::Pending { first, last } => match (first, last) {
                (None, None) => true,
                (Some(head), Some(tail)) => {
                    job(head)
                        && matches!(
                            class(tail),
                            Some(Class::Promise(Record::Job { next: None, .. }))
                        )
                }
                _ => false,
            },
            Record::Job {
                promise: p,
                reaction,
                next,
            } => {
                let valid_owner = match reaction {
                    Reaction::RejectAfterClose { target, .. } => promise(target),
                    Reaction::ArrayFromAsync { target, state, .. } => {
                        promise(target) && matches!(class(state), Some(Class::AsyncArray(_)))
                    }
                    Reaction::AsyncFromSync {
                        target,
                        done,
                        close,
                    } => promise(target) && !(done && close.is_some()),
                    Reaction::Imported { target, namespace } => {
                        promise(target) && matches!(class(namespace), Some(Class::ModuleNamespace))
                    }
                    Reaction::Module(o) => matches!(class(o), Some(Class::ModuleWait { .. })),
                    Reaction::Await(o) => matches!(class(o), Some(Class::Continuation(..))),
                    Reaction::AsyncReturn(o) => matches!(
                        class(o),
                        Some(Class::Continuation(
                            _,
                            super::object::Requests::Pending { .. } | super::object::Requests::Idle
                        ))
                    ),
                    _ => true,
                };
                valid_owner && promise(p) && next.is_none_or(job)
            }
            Record::Group { values, .. } => matches!(class(values), Some(Class::Array { .. })),
            Record::Function(_, capture) => match capture {
                Capture::Resolve { target, .. } => target.is_none_or(promise),
                Capture::Reject(f) => matches!(
                    class(f),
                    Some(Class::Promise(Record::Function(_, Capture::Resolve { .. })))
                ),
                Capture::Element { group, .. } => {
                    matches!(class(group), Some(Class::Promise(Record::Group { .. })))
                }
                _ => true,
            },
            Record::Settled { .. } => true,
        };
        if !valid {
            return fail("promise record link", index);
        }
        Ok(())
    }

    fn verify_class(&self, class: &Class, index: u32) -> Result<(), Corrupt> {
        match class {
            Class::ArrayBuffer(b) => {
                let max = b.max.unwrap_or(super::binary::MAX_BUFFER);
                if max > super::binary::MAX_BUFFER
                    || b.len() > max
                    || (b.immutable && (b.max.is_some() || b.bytes.is_none()))
                {
                    return fail("array buffer", index);
                }
            }
            Class::TypedArray(a) => {
                let width = a.element.width();
                if !a.view.valid(self)
                    || !a.view.offset.is_multiple_of(width)
                    || a.view.bytes.is_some_and(|n| !n.is_multiple_of(width))
                {
                    return fail("typed array", index);
                }
            }
            Class::DataView(v) => {
                if !v.valid(self) {
                    return fail("data view", index);
                }
            }
            Class::ModuleWait {
                owner,
                promise,
                prior,
                ..
            } => {
                if !matches!(self.class(*owner),Ok(Class::Continuation(_, super::object::Requests::Function(p))) if p == promise)
                {
                    return fail("waiting module", index);
                }
                for &p in prior.iter().chain(core::iter::once(promise)) {
                    if !matches!(
                        self.class(p),
                        Ok(Class::Promise(
                            Record::Pending { .. } | Record::Settled { .. }
                        ))
                    ) {
                        return fail("module promise", index);
                    }
                }
            }
            Class::ModuleBinding { names, key } => {
                self.live_value((*names).into(), "module record", index)?;
                self.live_atom(*key, "module binding", index)?;
                if !matches!(self.class(*names), Ok(Class::ModuleRecord)) {
                    return fail("module record kind", index);
                }
            }
            Class::ModuleRecord
            | Class::ModuleNamespace
            | Class::Ordinary
            | Class::Native(_)
            | Class::RegExp(_)
            | Class::Date(_)
            | Class::Error => {}
            Class::RegExpIterator {
                matcher, subject, ..
            } => {
                self.live_value(*matcher, "RegExp iterator matcher", index)?;
                self.live_value(*subject, "RegExp iterator subject", index)?;
                if !(matcher.object().is_some() && subject.string().is_some()
                    || matcher.is_undefined() && subject.is_undefined())
                {
                    return fail("RegExp iterator slots", index);
                }
            }
            Class::Proxy {
                target, handler, ..
            } => {
                if target.is_some() != handler.is_some() {
                    return fail("partially revoked proxy", index);
                }
                for o in [target, handler].into_iter().flatten() {
                    self.live_value((*o).into(), "proxy reference", index)?;
                }
            }
            Class::Revoker(o) => {
                if let Some(o) = o {
                    if !matches!(
                        self.objects.get(o.0).map(|o| &o.class),
                        Some(Class::Proxy {
                            target: Some(_),
                            ..
                        })
                    ) {
                        return fail("revoker proxy", index);
                    }
                }
            }
            Class::Promise(r) => {
                for v in r.edges() {
                    self.live_value(v, "promise record", index)?;
                }
                self.verify_promise(*r, index)?;
            }
            Class::AsyncRequest(r) => {
                self.live_value(r.value, "generator input", index)?;
                if !matches!(
                    self.objects.get(r.promise.0).map(|o| &o.class),
                    Some(Class::Promise(
                        Record::Pending { .. } | Record::Settled { .. }
                    ))
                ) {
                    return fail("generator request promise", index);
                }
                if let Some(n) = r.next {
                    if !matches!(
                        self.objects.get(n.0).map(|o| &o.class),
                        Some(Class::AsyncRequest(_))
                    ) {
                        return fail("generator request link", index);
                    }
                }
            }
            Class::Continuation(state, requests) => {
                if let super::object::Requests::Function(p) = *requests {
                    if !matches!(
                        self.objects.get(p.0).map(|o| &o.class),
                        Some(Class::Promise(
                            Record::Pending { .. } | Record::Settled { .. }
                        ))
                    ) {
                        return fail("async result promise", index);
                    }
                }
                if let super::object::Requests::Pending { first, last } = *requests {
                    if !matches!(
                        self.objects.get(first.0).map(|o| &o.class),
                        Some(Class::AsyncRequest(_))
                    ) || !matches!(
                        self.objects.get(last.0).map(|o| &o.class),
                        Some(Class::AsyncRequest(r)) if r.next.is_none()
                    ) {
                        return fail("generator request queue", index);
                    }
                }
                let crate::interp::Continuation::Suspended(f) = state else {
                    return Ok(());
                };
                if !self.is_code(f.code_obj) {
                    return fail("suspended code", index);
                }
                for e in [f.env, f.eval].into_iter().flatten() {
                    self.live_edge(Edge::Env(e), "suspended environment", index)?;
                }
                for &v in f.registers.iter() {
                    self.live_value(v, "suspended register", index)?;
                }
            }
            Class::Arguments { env, slots, links } => {
                if slots.iter().flatten().count() != *links as usize
                    || env.is_some() != (*links != 0)
                {
                    return fail("arguments parameter map", index);
                }
                if let Some(e) = env {
                    self.live_edge(Edge::Env(*e), "arguments environment", index)?;
                    for &slot in slots.iter().flatten() {
                        if self.env_get(*e, slot).is_err() {
                            return fail("arguments parameter slot", index);
                        }
                    }
                }
            }
            Class::Primitive(v) => {
                if v.object().is_some() {
                    return fail("wrapper of an object", index);
                }
                self.live_value(*v, "wrapped primitive", index)?;
            }
            Class::Bound { target, this, args } => {
                if target.object().is_none() {
                    return fail("bound target", index);
                }
                self.live_value(*target, "bound target", index)?;
                self.live_value(*this, "bound this", index)?;
                for &value in args.iter() {
                    self.live_value(value, "bound argument", index)?;
                }
            }
            Class::Closure {
                env,
                code,
                home,
                fields,
                key,
                ..
            } => {
                self.live_value(*key, "element key", index)?;
                for obj in [*home, *fields].into_iter().flatten() {
                    self.live_value(obj.into(), "class metadata", index)?;
                }
                if let Some(e) = env {
                    self.live_edge(Edge::Env(*e), "closure environment", index)?;
                }
                if let Some(c) = code {
                    if !self.is_code(*c) {
                        return fail("closure code", index);
                    }
                }
            }
            Class::Code(code) => {
                self.live_value(code.name, "code name", index)?;
                for &value in code.consts.iter() {
                    self.live_value(value, "code constant", index)?;
                }
                for &child in code.children.iter() {
                    if !self.is_code(child) {
                        return fail("inner code", index);
                    }
                }
            }
            Class::Array { elements, length } => {
                if elements.len() > *length as usize {
                    return fail("array elements past its length", index);
                }
                for &value in elements.iter() {
                    self.live_value(value, "array element", index)?;
                }
            }
            Class::Accessor { get, set } => {
                self.live_value(*get, "getter", index)?;
                self.live_value(*set, "setter", index)?;
            }
            Class::AsyncArray(state) => {
                if state.index > state.length.unwrap_or((1 << 53) - 1)
                    || state.output.object().is_none()
                {
                    return fail("invalid async array state", index);
                }
                for v in state.edges() {
                    self.live_value(v, "async array", index)?;
                }
            }
            Class::IteratorHelper(helper) => {
                if let Some(helper) = helper {
                    if helper.inner.is_some()
                        && (!matches!(
                            helper.transform,
                            super::iterator::Transform::FlatMap(_)
                                | super::iterator::Transform::Concat
                        ) || helper.state == super::iterator::State::Start)
                    {
                        return fail("unexpected inner iterator", index);
                    }
                    for value in helper.edges() {
                        self.live_value(value, "iterator helper", index)?;
                    }
                }
            }
            Class::IteratorWrapper(super::iterator::Record { iterator, next })
            | Class::AsyncFromSync { iterator, next } => {
                self.live_value((*iterator).into(), "synchronous iterator", index)?;
                self.live_value(*next, "synchronous next", index)?;
            }
            Class::Iterator {
                target, kind, next, ..
            } => {
                self.live_value(*target, "iterator source", index)?;
                if *next > (1 << 53) - 1
                    || (!target.is_undefined()
                        && match kind {
                            super::object::Iteration::String => target
                                .string()
                                .and_then(|s| self.str_ref(s).ok()?.view())
                                .is_none_or(|s| *next > s.len() as u64),
                            _ => target.object().is_none(),
                        })
                {
                    return fail("invalid iterator", index);
                }
            }
            Class::WeakRef(v) => {
                self.live_value(*v, "weak reference", index)?;
                if !v.is_undefined() && v.object().is_none() && v.symbol().is_none() {
                    return fail("weak target type", index);
                }
            }
            Class::Registry {
                callback,
                cells,
                pending,
                ..
            } => {
                self.live_value(*callback, "registry callback", index)?;
                if callback.object().is_none() || *pending > cells.len() {
                    return fail("invalid registry", index);
                }
                for (i, c) in cells.iter().enumerate() {
                    self.live_value(c.target, "registry target", index)?;
                    self.live_value(c.token, "unregister token", index)?;
                    self.live_value(c.held, "held value", index)?;
                    for key in [c.target, c.token] {
                        if !key.is_undefined() && key.symbol().is_none() && key.object().is_none() {
                            return fail("registry key type", index);
                        }
                    }
                    if c.target.is_undefined() != (i < *pending) {
                        return fail("cleared registry cell", index);
                    }
                }
            }
            Class::Collection(t) => {
                if !t.valid(self.hash_key) {
                    return fail("collection index", index);
                }
                for s in t.entries() {
                    self.live_value(s.key, "collection key", index)?;
                    self.live_value(s.value, "collection value", index)?;
                    if s.key.string().is_some_and(|k| self.is_atom(k) != Ok(true)) {
                        return fail("non-atom collection key", index);
                    }
                }
            }
            Class::CollectionIterator {
                target, map, kind, ..
            } => {
                if *kind == super::object::Iteration::String {
                    return fail("collection iterator kind", index);
                }
                if !target.is_undefined()
                    && !matches!(target.object().and_then(|o| self.objects.get(o.0)).map(|obj| &obj.class), Some(Class::Collection(t)) if !t.kind.weak() && t.kind.map() == *map)
                {
                    return fail("collection iterator source", index);
                }
            }
            Class::ForIn {
                target,
                enumeration,
                next,
                ..
            } => {
                let keys = &enumeration.keys;
                self.live_value(*target, "enumerated object", index)?;
                if *next > keys.len() {
                    return fail("enumeration past its keys", index);
                }
                for &value in keys.iter() {
                    self.live_value(value, "enumerated key", index)?;
                }
            }
        }
        Ok(())
    }

    fn verify_shapes(&self) -> Result<(), Corrupt> {
        for index in 0..self.shapes.len() {
            let Some(shape) = self.shapes.live_at(index) else {
                continue;
            };
            let gen = self.shapes.slots.get(index as usize).map_or(0, |s| s.gen);
            let me = Ref { index, gen };
            match (shape.parent, shape.key) {
                (None, None) => {
                    if self.root_shape.0 != me || shape.count != 0 {
                        return fail("a second root shape", index);
                    }
                }
                (Some(p), Some(key)) => {
                    self.live_edge(Edge::Shape(p), "shape parent", index)?;
                    self.live_value(key.value(), "shape key", index)?;
                    if let super::PropertyKey::String(r) = key {
                        self.live_atom(r, "shape key not an atom", index)?;
                    }
                    let parent_count = self.shapes.get(p.0).map_or(u32::MAX, |p| p.count);
                    if parent_count.checked_add(1) != Some(shape.count)
                        || shape.count > MAX_SHAPE_PROPERTIES
                    {
                        return fail("shape count", index);
                    }
                }
                _ => return fail("shape key without parent", index),
            }
            // A count past what a shape records is refused before the walk,
            // which would otherwise take that many steps round a cycle.
            if shape.children > MAX_TRANSITIONS {
                return fail("more transitions than a shape records", index);
            }
            let mut at = shape.first_child;
            for _ in 0..shape.children {
                let Some(child) = at else {
                    return fail("fewer transitions than counted", index);
                };
                let Some(c) = self.shapes.get(child.0) else {
                    return fail("transition to a freed shape", index);
                };
                if c.parent.map(|p| p.0) != Some(me) {
                    return fail("transition to another's child", index);
                }
                at = c.next_sibling;
            }
            if at.is_some() {
                return fail("more transitions than counted", index);
            }
        }
        Ok(())
    }

    fn verify_strings(&self) -> Result<(), Corrupt> {
        let mut atoms = 0u32;
        for index in 0..self.strings.len() {
            let Some(s) = self.strings.live_at(index) else {
                continue;
            };
            if s.len() > MAX_STRING {
                return fail("string past MAX_STRING", index);
            }
            let Some(view) = s.view() else {
                let Units::Rope(rope) = &s.units else {
                    return fail("string without units", index);
                };
                let (Some(l), Some(r)) = (
                    self.strings.get(rope.left.0),
                    self.strings.get(rope.right.0),
                ) else {
                    return fail("rope piece freed", index);
                };
                if l.len().checked_add(r.len()) != Some(rope.len as usize)
                    || l.depth().max(r.depth()) >= rope.depth
                    || usize::from(rope.depth) > MAX_ROPE_DEPTH
                    || rope.latin1 != (l.latin1() && r.latin1())
                    || s.atom
                {
                    return fail("rope", index);
                }
                continue;
            };
            if let Units::Utf16(units) = &s.units {
                if units.iter().all(|&u| u <= 0xFF) {
                    return fail("UTF-16 string that fits Latin-1", index);
                }
            }
            if s.atom {
                atoms = atoms.saturating_add(1);
                if s.hash != self.atom_hash(view.units()) {
                    return fail("atom hash", index);
                }
                // The one atom for its contents: a probe finds this one.
                let gen = self.strings.slots.get(index as usize).map_or(0, |s| s.gen);
                if self.find_atom(s.hash, view) != Some(StrRef(Ref { index, gen })) {
                    return fail("atom not unique", index);
                }
            }
        }
        if atoms != self.atom_count {
            return fail("atom count", atoms);
        }
        if !self.atoms.is_empty() && !self.atoms.len().is_power_of_two() {
            return fail("atom table size", 0);
        }
        if (self.atom_count as usize).saturating_mul(2) > self.atoms.len() {
            return fail("atom table more than half full", 0);
        }
        let mut entries = 0u32;
        let mask = self.atoms.len().saturating_sub(1);
        for (slot, entry) in self.atoms.iter().enumerate() {
            let Some(atom) = entry else { continue };
            entries = entries.saturating_add(1);
            let index = atom.0.index;
            let Some(s) = self.strings.get(atom.0).filter(|s| s.atom) else {
                return fail("atom table entry", index);
            };
            // Every slot from the atom's home to where it sits is taken,
            // so a probe for it finds it.
            let mut at = (s.hash as usize) & mask;
            for _ in 0..self.atoms.len() {
                if at == slot {
                    break;
                }
                if self.atoms.get(at).is_none_or(|e| e.is_none()) {
                    return fail("atom probe sequence", index);
                }
                at = (at + 1) & mask;
            }
        }
        if entries != atoms {
            return fail("atom table count", entries);
        }
        Ok(())
    }
}
