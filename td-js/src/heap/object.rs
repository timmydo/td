//! Objects, shapes, symbols and environments (td-js/DESIGN.md, "Values
//! and the heap"). An object's properties are laid out by a shape, a
//! hidden class shared through a transition tree, until it holds more
//! than `MAX_SHAPE_PROPERTIES`, deletes one or changes one's attributes;
//! then it keeps its own dictionary.

use super::{Edge, Fault, Heap, Termination};
use crate::bytecode::Code;
use crate::value::{EnvRef, ObjRef, ShapeRef, StrRef, SymRef, Value};
use td_alloc::{Budget, BudgetBox, BudgetShared, BudgetVec};

/// Property slots an object holds inline; the rest overflow.
pub const INLINE_SLOTS: usize = 4;
/// The most properties one shape chain lays out (initial).
pub const MAX_SHAPE_PROPERTIES: u32 = 128;
/// The most transitions linked directly from a shape.
pub const MAX_TRANSITIONS: u32 = 64;

const TRANSITION_SLOTS: usize = 4096;
const _: () = assert!(TRANSITION_SLOTS > 1 && TRANSITION_SLOTS.is_power_of_two());

pub(super) enum Transitions {
    Unused,
    Disabled,
    Weak(BudgetVec<ShapeRef>),
}

// Mix the high bits of both products so regular arena strides need
// not collide. Only the full guards can establish a hit.
fn property_hash(shape: ShapeRef, index: u32) -> u32 {
    shape.raw().index().wrapping_mul(0x9e37_79b9) ^ index.wrapping_mul(0x85eb_ca6b)
}

fn transition_index(parent: ShapeRef, key: PropertyKey, attrs: Attrs) -> usize {
    let index = match key {
        PropertyKey::String(r) => r.raw().index(),
        PropertyKey::Symbol(r) => r.raw().index(),
    };
    let hash = property_hash(parent, index) ^ u32::from(attrs.bits()).wrapping_mul(0xc2b2_ae35);
    (hash >> (u32::BITS - TRANSITION_SLOTS.ilog2())) as usize
}

/// A property's attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attrs(u8);

impl Attrs {
    pub const WRITABLE: u8 = 1;
    pub const ENUMERABLE: u8 = 2;
    pub const CONFIGURABLE: u8 = 4;
    /// An accessor property: its slot holds the hidden pair of its getter
    /// and setter, and `WRITABLE` means nothing.
    pub const ACCESSOR: u8 = 8;
    /// Writable, enumerable and configurable, as an assignment makes.
    pub const DEFAULT: Attrs = Attrs(7);
    pub fn new(bits: u8) -> Attrs {
        Attrs(bits & 15)
    }
    pub fn bits(self) -> u8 {
        self.0
    }
    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// A property key: an interned string or a symbol, compared by identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyKey {
    String(StrRef),
    Symbol(SymRef),
}

impl PropertyKey {
    pub fn value(self) -> Value {
        match self {
            PropertyKey::String(r) => r.into(),
            PropertyKey::Symbol(r) => r.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Iteration {
    Keys,
    Values,
    Entries,
    String,
}

/// Only async generators have a queue. A pending queue includes the
/// request currently executing or waiting on a promise.
#[derive(Clone, Copy)]
pub(crate) enum Requests {
    Direct,
    // A suspended async function has just one result, also needed if
    // its owner loses the job that would have resumed it.
    Function(ObjRef),
    Idle,
    Pending { first: ObjRef, last: ObjRef },
}

#[derive(Clone, Copy)]
pub(crate) struct Request {
    pub(crate) mode: i32,
    pub(crate) value: Value,
    pub(crate) promise: ObjRef,
    pub(crate) next: Option<ObjRef>,
}

#[derive(Clone, Copy)]
pub(crate) struct Cell {
    pub target: Value,
    pub held: Value,
    pub token: Value,
}

impl Cell {
    pub(crate) fn trim(cells: &mut BudgetVec<Cell>) {
        if cells.is_empty() && cells.capacity() > 0 {
            if let Ok(empty) = BudgetVec::new(cells.budget()) {
                *cells = empty
            }
        }
    }
}

pub(crate) struct Enumeration {
    pub keys: BudgetVec<Value>,
    pub seen: crate::interp::KeySet,
}

pub enum Class {
    WeakRef(Value),
    Registry {
        callback: Value,
        cells: BudgetVec<Cell>,
        // Cleared cells occupy the prefix. The list is rebuilt each sweep.
        pending: usize,
        next: Option<u32>,
    },
    Ordinary,
    ModuleNamespace,
    ModuleRecord,
    ModuleWait {
        prior: BudgetVec<ObjRef>,
        owner: ObjRef,
        promise: ObjRef,
        remaining: usize,
    },
    /// Private indirection to a module's own lexical or var binding.
    ModuleBinding {
        names: ObjRef,
        key: StrRef,
    },
    /// [[DateValue]] in clipped Unix milliseconds or NaN.
    Date(Option<i64>),
    RegExp(BudgetShared<crate::ast::RegExp>),
    RegExpIterator {
        matcher: Value,
        subject: Value,
        global: bool,
        unicode: bool,
    },
    Proxy {
        target: Option<ObjRef>,
        handler: Option<ObjRef>,
        callable: bool,
        constructible: bool,
    },
    Revoker(Option<ObjRef>),
    ArrayBuffer(super::binary::Buffer),
    DataView(super::binary::View),
    TypedArray(super::binary::Typed),
    Collection(super::collection::Collection),
    CollectionIterator {
        target: Value,
        map: bool,
        kind: Iteration,
        cursor: u64,
    },
    Continuation(crate::interp::Continuation, Requests),
    AsyncRequest(Request),
    /// A function's object: the environment it closes over and its code,
    /// a `Class::Code` object. One without code is no function.
    Closure {
        env: Option<EnvRef>,
        code: Option<ObjRef>,
        home: Option<ObjRef>,
        fields: Option<ObjRef>,
        key: Value,
        private: bool,
    },
    /// A function's compiled code, never a value script holds.
    Code(BudgetShared<Code>),
    /// A built-in function, by its number.
    Native(u32),
    Promise(super::promise::Record),
    /// An Array exotic object (§10.4.2): its dense elements, holes the TDZ
    /// marker, and its `length`, at least as many; indices past the dense
    /// ones live as ordinary properties.
    Array {
        elements: BudgetVec<Value>,
        length: u32,
    },
    /// An accessor property's getter and setter, each a function or
    /// `undefined`; never a value script holds.
    Accessor {
        get: Value,
        set: Value,
    },
    /// A `for`-`in` enumeration (§14.7.5.9). Keys already visited
    /// keep the atoms in the shadow set alive.
    ForIn {
        target: Value,
        enumeration: BudgetBox<Enumeration>,
        next: usize,
        remaining: u32,
    },
    /// The adapter retains the synchronous record, including its cached next.
    AsyncFromSync {
        iterator: ObjRef,
        next: Value,
    },
    /// Iterator.from wraps iterators outside the intrinsic prototype chain
    /// (ECMA-262 2025 §27.1.3.2.1).
    IteratorWrapper(super::iterator::Record),
    /// Completion releases every edge retained by the helper.
    IteratorHelper(Option<super::iterator::Helper>),
    AsyncArray(super::iterator::AsyncArray),
    /// Iterator closure (§23.1.5.1, §22.1.5). A completed iterator
    /// releases its source by resetting it to undefined.
    Iterator {
        target: Value,
        kind: Iteration,
        next: u64,
        executing: bool,
    },
    /// A bound function (§10.4.1): its target, the `this` and the leading
    /// arguments it calls the target with. `alloc_class` pins the target
    /// and `this`; the arguments are the maker's to root until then.
    Bound {
        target: Value,
        this: Value,
        args: BudgetVec<Value>,
    },
    /// A primitive's wrapper object: its [[BooleanData]], [[NumberData]],
    /// [[StringData]] or [[SymbolData]]; a string's wrapper is a String
    /// exotic object (§10.4.3).
    Primitive(Value),
    /// An object with [[ErrorData]], as an error constructor makes.
    Error,
    /// §10.4.4. The indexed properties carry attributes. Mapped values
    /// live in parameter slots until the last link is removed.
    Arguments {
        env: Option<EnvRef>,
        slots: BudgetVec<Option<u32>>,
        links: u32,
    },
}

pub(crate) struct Entry {
    /// `None` once deleted.
    pub(crate) key: Option<PropertyKey>,
    pub(crate) attrs: Attrs,
}

/// An object's own property table, its entries in slot order.
pub(crate) struct Dict {
    pub(crate) entries: BudgetVec<Entry>,
    /// Open-addressed: an entry's index plus one, 0 for empty. A deleted
    /// entry keeps its slot until the table is rebuilt.
    pub(crate) index: BudgetVec<u32>,
    pub(crate) live: u32,
    overflow: Option<BudgetVec<Value>>,
}

pub(crate) enum Props {
    Shaped(ShapeRef, Option<BudgetVec<Value>>),
    Dict(BudgetBox<Dict>),
}

pub struct Object {
    pub(super) waiting: super::ephemeron::Link,
    pub(crate) props: Props,
    pub(crate) proto: Option<ObjRef>,
    pub(crate) private: Option<ObjRef>,
    pub(crate) class: Class,
    /// Slots in use: the shape's property count, or the dictionary's
    /// entries, deleted ones included.
    pub(crate) len: u32,
    pub(crate) inline: [Value; INLINE_SLOTS],
    /// [[Extensible]] (§10.1.3): whether properties may be added.
    pub(crate) extensible: bool,
    /// An array whose `length` is not writable.
    pub(crate) fixed_length: bool,
}

/// Weak guards, never followed. A live receiver supplies the shape
/// and the current instruction supplies the atom, generations included.
#[derive(Clone, Copy)]
struct CachedSlot {
    shape: ShapeRef,
    name: StrRef,
    slot: u32,
    writable: bool,
}

const PROPERTY_SETS: usize = 32;
const _: () = assert!(PROPERTY_SETS > 1 && PROPERTY_SETS.is_power_of_two());

pub(crate) struct PropertyCache {
    sets: [[Option<CachedSlot>; 2]; PROPERTY_SETS],
    #[cfg(test)]
    pub(crate) disabled: bool,
    #[cfg(test)]
    pub(crate) hits: (usize, usize),
}

impl PropertyCache {
    pub(crate) fn new() -> Self {
        Self {
            sets: [[None; 2]; PROPERTY_SETS],
            #[cfg(test)]
            disabled: false,
            #[cfg(test)]
            hits: (0, 0),
        }
    }
}

pub struct Shape {
    pub(crate) parent: Option<ShapeRef>,
    /// `None` only for the root shape.
    pub(crate) key: Option<PropertyKey>,
    pub(crate) attrs: Attrs,
    /// Properties laid out, this one's slot being `count - 1`.
    pub(crate) count: u32,
    /// Transitions, weak: a child lives while an object or a child of its
    /// own holds it, and the collector unlinks it when none does.
    pub(crate) first_child: Option<ShapeRef>,
    pub(crate) next_sibling: Option<ShapeRef>,
    pub(crate) children: u32,
}

impl Shape {
    pub(crate) fn root() -> Shape {
        Shape {
            parent: None,
            key: None,
            attrs: Attrs::DEFAULT,
            count: 0,
            first_child: None,
            next_sibling: None,
            children: 0,
        }
    }
}

pub struct Symbol {
    pub(super) waiting: super::ephemeron::Link,
    pub(crate) description: Option<StrRef>,
}

/// A closure's captured bindings; the compiler decides their layout.
pub struct Env {
    pub(crate) names: Option<ObjRef>,
    pub(crate) variable: bool,
    pub(crate) with_object: Option<ObjRef>,
    pub(crate) method: Option<ObjRef>,
    pub(crate) context: [Option<u32>; 2],
    pub(crate) parent: Option<EnvRef>,
    pub(crate) slots: BudgetVec<Value>,
}

impl Object {
    /// Slots past the inline ones, moved into the dictionary on conversion.
    pub(super) fn overflow(&self) -> Option<&BudgetVec<Value>> {
        match &self.props {
            Props::Shaped(_, over) => over.as_ref(),
            Props::Dict(dict) => dict.overflow.as_ref(),
        }
    }

    fn overflow_mut(&mut self) -> &mut Option<BudgetVec<Value>> {
        match &mut self.props {
            Props::Shaped(_, over) => over,
            Props::Dict(dict) => &mut dict.overflow,
        }
    }

    pub(crate) fn slot(&self, index: u32) -> Option<Value> {
        let index = index as usize;
        match index.checked_sub(INLINE_SLOTS) {
            None => self.inline.get(index).copied(),
            Some(over) => self.overflow()?.get(over).copied(),
        }
    }

    fn slot_mut(&mut self, index: u32) -> Option<&mut Value> {
        let index = index as usize;
        match index.checked_sub(INLINE_SLOTS) {
            None => self.inline.get_mut(index),
            Some(over) => self.overflow_mut().as_mut()?.get_mut(over),
        }
    }

    /// Makes room for one more slot.
    fn reserve_slot(&mut self, budget: &Budget) -> Result<(), Termination> {
        let need = (self.len as usize).saturating_add(1);
        let Some(over) = need.checked_sub(INLINE_SLOTS).filter(|&n| n > 0) else {
            return Ok(());
        };
        match self.overflow_mut() {
            Some(v) => {
                if over > v.capacity() {
                    v.try_reserve(over.saturating_sub(v.len()))?;
                }
            }
            slot @ None => *slot = Some(BudgetVec::with_capacity(budget, 4)?),
        }
        Ok(())
    }

    /// Appends a slot holding `value`, into room `reserve_slot` made.
    fn add_slot(&mut self, value: Value) -> Result<(), Termination> {
        let index = self.len;
        // Counted before anything is written, so a refusal writes nothing.
        let len = index.checked_add(1).ok_or(Fault::CounterOverflow)?;
        if (index as usize) < INLINE_SLOTS {
            *self.inline.get_mut(index as usize).ok_or(Fault::Corrupt)? = value;
        } else {
            let over = self.overflow_mut().as_mut().ok_or(Fault::Corrupt)?;
            over.push_within_capacity(value)
                .map_err(|_| Fault::Corrupt)?;
        }
        self.len = len;
        Ok(())
    }
}

impl Dict {
    pub(crate) fn find(&self, key: PropertyKey, hash: u64) -> Option<u32> {
        let mask = self.index.len().checked_sub(1)?;
        let mut slot = (hash as usize) & mask;
        for _ in 0..self.index.len() {
            let entry = (*self.index.get(slot)?).checked_sub(1)?;
            if self.entries.get(entry as usize)?.key == Some(key) {
                return Some(entry);
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    fn place(&mut self, entry: u32, hash: u64) -> Result<(), Termination> {
        let mask = self.index.len().checked_sub(1).ok_or(Fault::Corrupt)?;
        let mut slot = (hash as usize) & mask;
        for _ in 0..self.index.len() {
            let cell = self.index.get_mut(slot).ok_or(Fault::Corrupt)?;
            if *cell == 0 {
                *cell = entry.checked_add(1).ok_or(Fault::CounterOverflow)?;
                return Ok(());
            }
            slot = (slot + 1) & mask;
        }
        Err(Fault::Corrupt.into())
    }

    /// Re-places every live entry, the table's size kept.
    fn reindex(&mut self, hash: impl Fn(PropertyKey) -> u64) -> Result<(), Termination> {
        for cell in self.index.iter_mut() {
            *cell = 0;
        }
        let len = u32::try_from(self.entries.len()).map_err(|_| Fault::CounterOverflow)?;
        for entry in 0..len {
            if let Some(key) = self.entries.get(entry as usize).and_then(|e| e.key) {
                self.place(entry, hash(key))?;
            }
        }
        Ok(())
    }
}

fn index_size(entries: usize) -> Result<usize, Termination> {
    entries
        .saturating_mul(2)
        .max(8)
        .checked_next_power_of_two()
        .ok_or(Fault::CounterOverflow.into())
}

impl Heap {
    pub(crate) fn key_hash(hash_key: [u64; 2], key: PropertyKey) -> u64 {
        Self::value_hash(hash_key, key.value())
    }

    pub(crate) fn value_hash(hash_key: [u64; 2], key: Value) -> u64 {
        let bits = key.bits();
        crate::scope::siphash_units::<1, 3>(hash_key, (0..4).map(|i| (bits >> (16 * i)) as u16))
    }

    pub(crate) fn obj(&self, r: ObjRef) -> Result<&Object, Termination> {
        self.objects.get(r.0).ok_or(Fault::StaleHandle.into())
    }

    pub(crate) fn obj_mut(&mut self, r: ObjRef) -> Result<&mut Object, Termination> {
        self.objects.get_mut(r.0).ok_or(Fault::StaleHandle.into())
    }

    fn shape(&self, r: ShapeRef) -> Result<&Shape, Termination> {
        self.shapes.get(r.0).ok_or(Fault::Corrupt.into())
    }

    fn check_key(&self, key: PropertyKey) -> Result<(), Termination> {
        match key {
            PropertyKey::String(r) => {
                if !self.str_ref(r)?.atom {
                    return Err(Fault::NotAtom.into());
                }
            }
            PropertyKey::Symbol(r) => {
                self.symbols.get(r.0).ok_or(Fault::StaleHandle)?;
            }
        }
        Ok(())
    }

    fn insert_object(&mut self, object: Object) -> Result<ObjRef, Termination> {
        self.retry(|h| {
            h.reserve_gray()?;
            Ok(h.objects.reserve()?)
        })?;
        let r = self.objects.insert(object).map_err(|_| Fault::Corrupt)?;
        Ok(ObjRef(r))
    }

    fn new_object(&self, proto: Option<ObjRef>, class: Class) -> Object {
        Object {
            waiting: Default::default(),
            private: None,
            props: Props::Shaped(self.root_shape, None),
            proto,
            class,
            len: 0,
            inline: [Value::UNDEFINED; INLINE_SLOTS],
            extensible: true,
            fixed_length: false,
        }
    }

    pub(crate) fn is_extensible(&self, r: ObjRef) -> Result<bool, Termination> {
        Ok(self.obj(r)?.extensible)
    }

    /// [[PreventExtensions]] (§10.1.4).
    pub(crate) fn prevent_extensions(&mut self, r: ObjRef) -> Result<(), Termination> {
        self.obj_mut(r)?.extensible = false;
        Ok(())
    }

    pub(crate) fn has_fixed_length(&self, r: ObjRef) -> Result<bool, Termination> {
        Ok(self.obj(r)?.fixed_length)
    }

    /// Makes an array's `length` non-writable.
    pub(crate) fn fix_length(&mut self, r: ObjRef) -> Result<(), Termination> {
        self.obj_mut(r)?.fixed_length = true;
        Ok(())
    }

    /// A new ordinary object with no properties.
    pub fn alloc_object(&mut self, proto: Option<ObjRef>) -> Result<ObjRef, Termination> {
        let pins = [Edge::Value(proto.map_or(Value::NULL, Value::from))];
        self.pinned(&pins, |h| {
            h.safepoint()?;
            let object = h.new_object(proto, Class::Ordinary);
            h.insert_object(object)
        })
    }

    /// A new function object closing over `env`.
    pub fn alloc_closure(
        &mut self,
        proto: Option<ObjRef>,
        env: EnvRef,
    ) -> Result<ObjRef, Termination> {
        let pins = [
            Edge::Value(proto.map_or(Value::NULL, Value::from)),
            Edge::Env(env),
        ];
        self.pinned(&pins, |h| {
            h.safepoint()?;
            let object = h.new_object(
                proto,
                Class::Closure {
                    env: Some(env),
                    code: None,
                    home: None,
                    fields: None,
                    key: Value::UNDEFINED,
                    private: false,
                },
            );
            h.insert_object(object)
        })
    }

    pub fn closure_env(&self, r: ObjRef) -> Result<Option<EnvRef>, Termination> {
        Ok(match self.obj(r)?.class {
            Class::Closure { env, .. } => env,
            _ => None,
        })
    }

    /// A new object of `class`. Its referents must be reachable already
    /// or among the pins: `proto`, all closure edges and an
    /// accessor's pair are pinned here; what else a class holds (a code's
    /// constants, an enumeration's keys) the caller roots.
    pub(crate) fn alloc_class(
        &mut self,
        proto: Option<ObjRef>,
        class: Class,
    ) -> Result<ObjRef, Termination> {
        let mut pins = [Edge::Value(proto.map_or(Value::NULL, Value::from)); 7];
        let [_, first, second, home_pin, fields_pin, key_pin, next_pin] = &mut pins;
        match &class {
            Class::Closure {
                env,
                code,
                home,
                fields,
                key,
                ..
            } => {
                *home_pin = Edge::Value(home.map_or(Value::NULL, Value::from));
                *fields_pin = Edge::Value(fields.map_or(Value::NULL, Value::from));
                *key_pin = Edge::Value(*key);
                if let Some(e) = env {
                    *first = Edge::Env(*e);
                }
                if let Some(c) = code {
                    *second = Edge::Value((*c).into());
                }
            }
            Class::Arguments { env: Some(e), .. } => *first = Edge::Env(*e),
            Class::AsyncArray(state) => {
                let [source, next, out, mapper, receiver] = state.edges();
                *first = Edge::Value(source);
                *second = Edge::Value(next);
                *home_pin = Edge::Value(out);
                *fields_pin = Edge::Value(mapper);
                *key_pin = Edge::Value(receiver);
            }
            Class::IteratorHelper(Some(helper)) => {
                let [source, next, f, inner, inner_next] = helper.edges();
                *first = Edge::Value(source);
                *second = Edge::Value(next);
                *home_pin = Edge::Value(f);
                *fields_pin = Edge::Value(inner);
                *key_pin = Edge::Value(inner_next);
            }
            Class::IteratorWrapper(super::iterator::Record { iterator, next })
            | Class::AsyncFromSync { iterator, next } => {
                *first = Edge::Value((*iterator).into());
                *second = Edge::Value(*next);
            }
            Class::RegExpIterator {
                matcher: get,
                subject: set,
                ..
            }
            | Class::Accessor { get, set } => {
                *first = Edge::Value(*get);
                *second = Edge::Value(*set);
            }
            Class::TypedArray(a) => *first = Edge::Value(a.view.buffer.into()),
            Class::DataView(view) => *first = Edge::Value(view.buffer.into()),
            Class::CollectionIterator { target, .. }
            | Class::ForIn { target, .. }
            | Class::Iterator { target, .. } => *first = Edge::Value(*target),
            // As for bound arguments, the caller roots the list.
            Class::ModuleWait { owner, promise, .. } => {
                *first = Edge::Value((*owner).into());
                *second = Edge::Value((*promise).into());
            }
            Class::ModuleBinding { names, key } => {
                *first = Edge::Value((*names).into());
                *second = Edge::Value((*key).into());
            }
            Class::Bound { target, this, .. } => {
                *first = Edge::Value(*target);
                *second = Edge::Value(*this);
            }
            Class::Continuation(_, Requests::Function(p)) => *first = Edge::Value((*p).into()),
            Class::AsyncRequest(request) => {
                *first = Edge::Value(request.value);
                *second = Edge::Value(request.promise.into());
                *next_pin = Edge::Value(request.next.map_or(Value::UNDEFINED, Value::from));
            }
            Class::Proxy {
                target, handler, ..
            } => {
                *first = Edge::Value(target.map_or(Value::UNDEFINED, Value::from));
                *second = Edge::Value(handler.map_or(Value::UNDEFINED, Value::from));
            }
            Class::Revoker(Some(o)) => *first = Edge::Value((*o).into()),
            Class::Promise(record) => {
                let [a, b, c, d, e, f] = record.edges();
                *first = Edge::Value(a);
                *second = Edge::Value(b);
                *home_pin = Edge::Value(c);
                *fields_pin = Edge::Value(d);
                *key_pin = Edge::Value(e);
                *next_pin = Edge::Value(f);
            }
            Class::WeakRef(v) | Class::Registry { callback: v, .. } | Class::Primitive(v) => {
                *first = Edge::Value(*v)
            }
            _ => {}
        }
        self.pinned(&pins, |h| {
            h.safepoint()?;
            let object = h.new_object(proto, class);
            h.insert_object(object)
        })
    }

    pub(crate) fn class(&self, r: ObjRef) -> Result<&Class, Termination> {
        Ok(&self.obj(r)?.class)
    }

    pub(crate) fn class_mut(&mut self, r: ObjRef) -> Result<&mut Class, Termination> {
        Ok(&mut self.obj_mut(r)?.class)
    }

    /// Makes room for `additional` more elements in array `r`, collecting
    /// when refused and trying once more.
    pub(crate) fn reserve_elements(
        &mut self,
        r: ObjRef,
        additional: usize,
    ) -> Result<(), Termination> {
        self.pinned(&[Edge::Value(r.into())], |h| {
            h.safepoint()?;
            h.retry(|h| {
                let object = h.objects.get_mut(r.0).ok_or(Fault::StaleHandle)?;
                let Class::Array { elements, .. } = &mut object.class else {
                    return Err(Fault::Corrupt.into());
                };
                if elements.capacity() < elements.len().saturating_add(additional) {
                    elements.try_reserve(additional)?;
                }
                Ok(())
            })
        })
    }

    pub fn proto(&self, r: ObjRef) -> Result<Option<ObjRef>, Termination> {
        Ok(self.obj(r)?.proto)
    }

    pub fn set_proto(&mut self, r: ObjRef, proto: Option<ObjRef>) -> Result<(), Termination> {
        if let Some(p) = proto {
            self.obj(p)?;
        }
        self.obj_mut(r)?.proto = proto;
        Ok(())
    }

    /// Where `key` lives in `object`: its slot and attributes.
    fn lookup(
        &self,
        object: &Object,
        key: PropertyKey,
    ) -> Result<Option<(u32, Attrs)>, Termination> {
        match &object.props {
            Props::Shaped(top, _) => {
                let mut at = *top;
                // A chain is at most MAX_SHAPE_PROPERTIES long, plus its root.
                for _ in 0..=MAX_SHAPE_PROPERTIES {
                    let shape = self.shape(at)?;
                    if shape.key == Some(key) {
                        let slot = shape.count.checked_sub(1).ok_or(Fault::Corrupt)?;
                        return Ok(Some((slot, shape.attrs)));
                    }
                    match shape.parent {
                        Some(parent) => at = parent,
                        None => return Ok(None),
                    }
                }
                Err(Fault::Corrupt.into())
            }
            Props::Dict(dict) => Ok(dict
                .find(key, Self::key_hash(self.hash_key, key))
                .and_then(|e| Some((e, dict.entries.get(e as usize)?.attrs)))),
        }
    }

    /// Direct data properties only. Accessors, inherited names and all
    /// exotic objects follow the full internal methods.
    pub(crate) fn named_data(
        &mut self,
        cache: &mut PropertyCache,
        base: Value,
        key: Value,
        write: Option<Value>,
    ) -> Result<Option<Value>, Termination> {
        #[cfg(test)]
        if cache.disabled {
            return Ok(None);
        }
        let (Some(r), Some(name)) = (base.object(), key.string()) else {
            return Ok(None);
        };
        let object = self.obj(r)?;
        let (Class::Ordinary, Props::Shaped(shape, _)) = (&object.class, &object.props) else {
            return Ok(None);
        };
        let hash = property_hash(*shape, name.raw().index());
        let index = (hash >> (u32::BITS - PROPERTY_SETS.ilog2())) as usize;
        let [first, second] = cache.sets.get_mut(index).ok_or(Fault::Corrupt)?;
        let matches = |site: &CachedSlot| site.shape == *shape && site.name == name;
        let site = match first.filter(matches).or_else(|| second.filter(matches)) {
            Some(site) => {
                #[cfg(test)]
                if write.is_none() {
                    cache.hits.0 += 1;
                } else if site.writable {
                    cache.hits.1 += 1;
                }
                site
            }
            _ => {
                let Some((slot, attrs)) = self.lookup(object, PropertyKey::String(name))? else {
                    return Ok(None);
                };
                if attrs.has(Attrs::ACCESSOR) {
                    return Ok(None);
                }
                let site = CachedSlot {
                    shape: *shape,
                    name,
                    slot,
                    writable: attrs.has(Attrs::WRITABLE),
                };
                if write.is_some() && !site.writable {
                    return Ok(None);
                }
                *second = *first;
                *first = Some(site);
                site
            }
        };
        if let Some(value) = write {
            if !site.writable {
                return Ok(None);
            }
            self.check(value)?;
            *self.obj_mut(r)?.slot_mut(site.slot).ok_or(Fault::Corrupt)? = value;
            Ok(Some(value))
        } else {
            Ok(Some(object.slot(site.slot).ok_or(Fault::Corrupt)?))
        }
    }

    /// `key`'s own value and attributes on `r`, if it has one.
    pub fn get_own(
        &self,
        r: ObjRef,
        key: PropertyKey,
    ) -> Result<Option<(Value, Attrs)>, Termination> {
        self.check_key(key)?;
        let object = self.obj(r)?;
        let Some((slot, attrs)) = self.lookup(object, key)? else {
            return Ok(None);
        };
        let value = object.slot(slot).ok_or(Fault::Corrupt)?;
        Ok(Some((value, attrs)))
    }

    pub fn property_count(&self, r: ObjRef) -> Result<u32, Termination> {
        let object = self.obj(r)?;
        Ok(match &object.props {
            Props::Shaped(..) => object.len,
            Props::Dict(dict) => dict.live,
        })
    }

    /// Whether `r` keeps its own dictionary rather than a shared shape.
    pub fn is_dictionary(&self, r: ObjRef) -> Result<bool, Termination> {
        Ok(matches!(self.obj(r)?.props, Props::Dict(_)))
    }

    /// Appends `r`'s own keys, in the order they were added, to `out`.
    /// `out` is the caller's storage, and this reads the heap without
    /// collecting: a refusal is out of memory here, and a caller whose
    /// storage shares the heap's budget may collect and ask again.
    pub fn own_keys(&self, r: ObjRef, out: &mut BudgetVec<PropertyKey>) -> Result<(), Termination> {
        let base = out.len();
        let done = self.own_keys_into(r, out);
        // Whatever failed, `out` holds what it held before.
        if done.is_err() {
            out.truncate(base);
        }
        done
    }

    fn own_keys_into(
        &self,
        r: ObjRef,
        out: &mut BudgetVec<PropertyKey>,
    ) -> Result<(), Termination> {
        let object = self.obj(r)?;
        let base = out.len();
        match &object.props {
            Props::Shaped(top, _) => {
                out.try_reserve(object.len as usize)?;
                let mut at = Some(*top);
                for _ in 0..=MAX_SHAPE_PROPERTIES {
                    let Some(r) = at else { break };
                    let shape = self.shape(r)?;
                    if let Some(key) = shape.key {
                        out.push_within_capacity(key).map_err(|_| Fault::Corrupt)?;
                    }
                    at = shape.parent;
                }
                // A chain longer than any shape's is corrupt, as `lookup`
                // finds it.
                if at.is_some() {
                    return Err(Fault::Corrupt.into());
                }
                out.get_mut(base..).ok_or(Fault::Corrupt)?.reverse();
            }
            Props::Dict(dict) => {
                out.try_reserve(dict.live as usize)?;
                for key in dict.entries.iter().filter_map(|e| e.key) {
                    out.push_within_capacity(key).map_err(|_| Fault::Corrupt)?;
                }
            }
        }
        Ok(())
    }

    /// Sets an existing own property's value, never allocating: false when
    /// `r` has no such property.
    pub fn set_own(
        &mut self,
        r: ObjRef,
        key: PropertyKey,
        value: Value,
    ) -> Result<bool, Termination> {
        self.check(value)?;
        self.check_key(key)?;
        let object = self.obj(r)?;
        let Some((slot, _)) = self.lookup(object, key)? else {
            return Ok(false);
        };
        *self.obj_mut(r)?.slot_mut(slot).ok_or(Fault::Corrupt)? = value;
        Ok(true)
    }

    /// Defines or redefines `key` on `r` with `value` and `attrs`.
    pub fn define_own(
        &mut self,
        r: ObjRef,
        key: PropertyKey,
        value: Value,
        attrs: Attrs,
    ) -> Result<(), Termination> {
        let pins = [
            Edge::Value(r.into()),
            Edge::Value(key.value()),
            Edge::Value(value),
        ];
        self.pinned(&pins, |h| {
            h.check_key(key)?;
            h.safepoint()?;
            h.define_pinned(r, key, value, attrs)
        })
    }

    fn define_pinned(
        &mut self,
        r: ObjRef,
        key: PropertyKey,
        value: Value,
        attrs: Attrs,
    ) -> Result<(), Termination> {
        if let Some((slot, old)) = self.lookup(self.obj(r)?, key)? {
            if old != attrs {
                self.make_dictionary(r)?;
                let hash = Self::key_hash(self.hash_key, key);
                let Props::Dict(dict) = &mut self.obj_mut(r)?.props else {
                    return Err(Fault::Corrupt.into());
                };
                let entry = dict.find(key, hash).ok_or(Fault::Corrupt)?;
                dict.entries
                    .get_mut(entry as usize)
                    .ok_or(Fault::Corrupt)?
                    .attrs = attrs;
            }
            *self.obj_mut(r)?.slot_mut(slot).ok_or(Fault::Corrupt)? = value;
            return Ok(());
        }
        let object = self.obj(r)?;
        match object.props {
            Props::Shaped(..) if object.len < MAX_SHAPE_PROPERTIES => {
                self.add_shaped(r, key, value, attrs)
            }
            _ => {
                self.make_dictionary(r)?;
                self.add_dictionary(r, key, value, attrs)
            }
        }
    }

    fn add_shaped(
        &mut self,
        r: ObjRef,
        key: PropertyKey,
        value: Value,
        attrs: Attrs,
    ) -> Result<(), Termination> {
        self.retry(|h| {
            let object = h.objects.get_mut(r.0).ok_or(Fault::StaleHandle)?;
            object.reserve_slot(&h.budget)
        })?;
        let Props::Shaped(parent, _) = self.obj(r)?.props else {
            return Err(Fault::Corrupt.into());
        };
        // A transition found is used before anything can collect it (it is
        // weak, and nothing holds it yet); only a new shape needs room,
        // reserved after the search found none. A collection then may free
        // a transition, never make one, so the miss stands; `parent` is
        // held by `r`, which the caller pinned.
        let child = match self.find_transition(parent, key, attrs)? {
            Some(child) => child,
            None => {
                self.retry(|h| {
                    h.reserve_gray()?;
                    Ok(h.shapes.reserve()?)
                })?;
                self.new_shape(parent, key, attrs)?
            }
        };
        let object = self.obj_mut(r)?;
        object.add_slot(value)?;
        let Props::Shaped(shape, _) = &mut object.props else {
            return Err(Fault::Corrupt.into());
        };
        *shape = child;
        Ok(())
    }

    fn find_transition(
        &self,
        parent: ShapeRef,
        key: PropertyKey,
        attrs: Attrs,
    ) -> Result<Option<ShapeRef>, Termination> {
        let shape = self.shape(parent)?;
        if let Transitions::Weak(slots) = &self.overflow_transitions {
            // A swept slot is a miss even after reuse. A parent can
            // have fewer linked children now than when the entry was made.
            let at = transition_index(parent, key, attrs);
            if let Some(&r) = slots.get(at) {
                if let Some(child) = self.shapes.get(r.0) {
                    if child.parent == Some(parent)
                        && child.key == Some(key)
                        && child.attrs == attrs
                    {
                        return Ok(Some(r));
                    }
                }
            }
        }
        let mut at = shape.first_child;
        for _ in 0..shape.children {
            let Some(r) = at else { break };
            let child = self.shape(r)?;
            if child.key == Some(key) && child.attrs == attrs {
                return Ok(Some(r));
            }
            at = child.next_sibling;
        }
        Ok(None)
    }

    /// A new shape from a reserved slot, recorded as `parent`'s
    /// transition while it has room for one.
    fn new_shape(
        &mut self,
        parent: ShapeRef,
        key: PropertyKey,
        attrs: Attrs,
    ) -> Result<ShapeRef, Termination> {
        let p = self.shape(parent)?;
        let linked = p.children < MAX_TRANSITIONS;
        let shape = Shape {
            parent: Some(parent),
            key: Some(key),
            attrs,
            count: p.count.checked_add(1).ok_or(Fault::CounterOverflow)?,
            first_child: None,
            next_sibling: if linked { p.first_child } else { None },
            children: 0,
        };
        let child = ShapeRef(self.shapes.insert(shape).map_err(|_| Fault::Corrupt)?);
        if linked {
            let p = self.shapes.get_mut(parent.0).ok_or(Fault::Corrupt)?;
            p.first_child = Some(child);
            p.children = p.children.saturating_add(1);
        } else {
            if matches!(self.overflow_transitions, Transitions::Unused) {
                // The root has no parent. If the optional table cannot
                // fit, keep making unshared children for this heap.
                self.overflow_transitions =
                    match BudgetVec::filled(&self.budget, TRANSITION_SLOTS, self.root_shape) {
                        Ok(slots) => Transitions::Weak(slots),
                        Err(_) => Transitions::Disabled,
                    };
            }
            if let Transitions::Weak(slots) = &mut self.overflow_transitions {
                let at = transition_index(parent, key, attrs);
                *slots.get_mut(at).ok_or(Fault::Corrupt)? = child;
            }
        }
        Ok(child)
    }

    /// Gives `r` its own dictionary, its properties in their order.
    fn make_dictionary(&mut self, r: ObjRef) -> Result<(), Termination> {
        let object = self.obj(r)?;
        let Props::Shaped(top, _) = object.props else {
            return Ok(());
        };
        let len = object.len as usize;
        let mut dict = self.retry(|h| {
            let dict = Dict {
                entries: BudgetVec::with_capacity(&h.budget, len.saturating_add(1))?,
                index: BudgetVec::filled(&h.budget, index_size(len.saturating_add(1))?, 0)?,
                live: 0,
                overflow: None,
            };
            Ok(BudgetBox::new(&h.budget, dict)?)
        })?;
        for _ in 0..len {
            let blank = Entry {
                key: None,
                attrs: Attrs::DEFAULT,
            };
            dict.entries
                .push_within_capacity(blank)
                .map_err(|_| Fault::Corrupt)?;
        }
        let mut at = Some(top);
        for _ in 0..=MAX_SHAPE_PROPERTIES {
            let Some(s) = at else { break };
            let shape = self.shape(s)?;
            if let Some(key) = shape.key {
                let slot = shape.count.checked_sub(1).ok_or(Fault::Corrupt)?;
                let entry = dict.entries.get_mut(slot as usize).ok_or(Fault::Corrupt)?;
                entry.key = Some(key);
                entry.attrs = shape.attrs;
            }
            at = shape.parent;
        }
        if at.is_some() {
            return Err(Fault::Corrupt.into());
        }
        dict.live = u32::try_from(len).map_err(|_| Fault::CounterOverflow)?;
        let hash_key = self.hash_key;
        dict.reindex(|k| Self::key_hash(hash_key, k))?;
        let object = self.obj_mut(r)?;
        dict.overflow = object.overflow_mut().take();
        object.props = Props::Dict(dict);
        Ok(())
    }

    fn add_dictionary(
        &mut self,
        r: ObjRef,
        key: PropertyKey,
        value: Value,
        attrs: Attrs,
    ) -> Result<(), Termination> {
        let hash_key = self.hash_key;
        self.compact(r)?;
        self.retry(|h| {
            let budget = &h.budget;
            let object = h.objects.get_mut(r.0).ok_or(Fault::StaleHandle)?;
            object.reserve_slot(budget)?;
            let Props::Dict(dict) = &mut object.props else {
                return Err(Fault::Corrupt.into());
            };
            dict.entries.try_reserve(1)?;
            let size = index_size(dict.entries.len().saturating_add(1))?;
            if size > dict.index.len() {
                let index = BudgetVec::filled(budget, size, 0)?;
                dict.index = index;
                dict.reindex(|k| Self::key_hash(hash_key, k))?;
            }
            Ok(())
        })?;
        let object = self.obj_mut(r)?;
        let entry = object.len;
        object.add_slot(value)?;
        let Props::Dict(dict) = &mut object.props else {
            return Err(Fault::Corrupt.into());
        };
        dict.entries
            .push_within_capacity(Entry {
                key: Some(key),
                attrs,
            })
            .map_err(|_| Fault::Corrupt)?;
        dict.place(entry, Self::key_hash(hash_key, key))?;
        dict.live = dict.live.checked_add(1).ok_or(Fault::CounterOverflow)?;
        Ok(())
    }

    /// Squeezes deleted entries out of a dictionary once they are at least
    /// eight and as many as the live ones, in place.
    fn compact(&mut self, r: ObjRef) -> Result<(), Termination> {
        let hash_key = self.hash_key;
        let object = self.obj_mut(r)?;
        let Props::Dict(dict) = &object.props else {
            return Ok(());
        };
        let dead = object.len.saturating_sub(dict.live);
        if dead < 8 || dead < dict.live {
            return Ok(());
        }
        let mut kept = 0u32;
        for from in 0..object.len {
            let Props::Dict(dict) = &mut object.props else {
                return Err(Fault::Corrupt.into());
            };
            let Some(key) = dict.entries.get(from as usize).and_then(|e| e.key) else {
                continue;
            };
            if from != kept {
                let attrs = dict.entries.get(from as usize).ok_or(Fault::Corrupt)?.attrs;
                let to = dict.entries.get_mut(kept as usize).ok_or(Fault::Corrupt)?;
                to.key = Some(key);
                to.attrs = attrs;
                let value = object.slot(from).ok_or(Fault::Corrupt)?;
                *object.slot_mut(kept).ok_or(Fault::Corrupt)? = value;
            }
            kept = kept.saturating_add(1);
        }
        for index in kept..object.len.min(INLINE_SLOTS as u32) {
            *object.slot_mut(index).ok_or(Fault::Corrupt)? = Value::UNDEFINED;
        }
        if let Some(over) = object.overflow_mut().as_mut() {
            over.truncate((kept as usize).saturating_sub(INLINE_SLOTS));
        }
        object.len = kept;
        let Props::Dict(dict) = &mut object.props else {
            return Err(Fault::Corrupt.into());
        };
        dict.entries.truncate(kept as usize);
        dict.reindex(|k| Self::key_hash(hash_key, k))?;
        Ok(())
    }

    /// Deletes `key` from `r`: false when `r` has no such property.
    pub fn delete_own(&mut self, r: ObjRef, key: PropertyKey) -> Result<bool, Termination> {
        let pins = [Edge::Value(r.into()), Edge::Value(key.value())];
        self.pinned(&pins, |h| {
            h.check_key(key)?;
            // A safepoint whether or not there is a property to delete.
            h.safepoint()?;
            if h.lookup(h.obj(r)?, key)?.is_none() {
                return Ok(false);
            }
            h.make_dictionary(r)?;
            let hash = Self::key_hash(h.hash_key, key);
            let object = h.obj_mut(r)?;
            let Props::Dict(dict) = &mut object.props else {
                return Err(Fault::Corrupt.into());
            };
            let entry = dict.find(key, hash).ok_or(Fault::Corrupt)?;
            dict.entries
                .get_mut(entry as usize)
                .ok_or(Fault::Corrupt)?
                .key = None;
            dict.live = dict.live.saturating_sub(1);
            *object.slot_mut(entry).ok_or(Fault::Corrupt)? = Value::UNDEFINED;
            Ok(true)
        })
    }

    // Symbols.

    pub fn alloc_symbol(&mut self, description: Option<StrRef>) -> Result<SymRef, Termination> {
        let pins = [Edge::Value(
            description.map_or(Value::UNDEFINED, Value::from),
        )];
        self.pinned(&pins, |h| {
            h.safepoint()?;
            h.retry(|h| Ok(h.symbols.reserve()?))?;
            let r = h
                .symbols
                .insert(Symbol {
                    description,
                    waiting: Default::default(),
                })
                .map_err(|_| Fault::Corrupt)?;
            Ok(SymRef(r))
        })
    }

    pub fn symbol_description(&self, r: SymRef) -> Result<Option<StrRef>, Termination> {
        Ok(self.symbols.get(r.0).ok_or(Fault::StaleHandle)?.description)
    }

    // Environments.

    /// A new environment of `len` bindings, each `undefined`.
    pub fn alloc_env(&mut self, parent: Option<EnvRef>, len: u32) -> Result<EnvRef, Termination> {
        self.alloc_env_filled(parent, len, Value::UNDEFINED)
    }

    /// A copy of environment `r`, beside it under the same parent: a
    /// loop's next iteration (§14.7.4.4 CreatePerIterationEnvironment).
    pub(crate) fn copy_env(&mut self, r: EnvRef) -> Result<EnvRef, Termination> {
        self.pinned(&[Edge::Env(r)], |h| {
            let (parent, len) = {
                let env = h.env(r)?;
                (env.parent, env.slots.len())
            };
            let copy = h.alloc_env_filled(
                parent,
                u32::try_from(len).map_err(|_| Fault::Bound)?,
                Value::UNDEFINED,
            )?;
            for i in 0..len {
                let value = *h.env(r)?.slots.get(i).ok_or(Fault::Corrupt)?;
                *h.envs
                    .get_mut(copy.0)
                    .ok_or(Fault::Corrupt)?
                    .slots
                    .get_mut(i)
                    .ok_or(Fault::Corrupt)? = value;
            }
            h.env_mut(copy)?.names = h.env(r)?.names;
            Ok(copy)
        })
    }

    /// A new environment of `len` bindings, each `fill`.
    pub(crate) fn alloc_env_filled(
        &mut self,
        parent: Option<EnvRef>,
        len: u32,
        fill: Value,
    ) -> Result<EnvRef, Termination> {
        let mut pins = [Edge::Value(Value::UNDEFINED)];
        if let Some(p) = parent {
            pins = [Edge::Env(p)];
        }
        self.pinned(&pins, |h| {
            h.safepoint()?;
            // One step, so one refusal is met by at most one collection.
            let slots = h.retry(|h| {
                h.reserve_gray()?;
                h.envs.reserve()?;
                Ok(BudgetVec::filled(&h.budget, len as usize, fill)?)
            })?;
            let r = h
                .envs
                .insert(Env {
                    parent,
                    slots,
                    names: None,
                    variable: false,
                    with_object: None,
                    method: None,
                    context: [None; 2],
                })
                .map_err(|_| Fault::Corrupt)?;
            Ok(EnvRef(r))
        })
    }

    pub(crate) fn env_mut(&mut self, r: EnvRef) -> Result<&mut Env, Termination> {
        self.envs.get_mut(r.0).ok_or(Fault::StaleHandle.into())
    }
    pub(crate) fn env(&self, r: EnvRef) -> Result<&Env, Termination> {
        self.envs.get(r.0).ok_or(Fault::StaleHandle.into())
    }

    pub fn env_parent(&self, r: EnvRef) -> Result<Option<EnvRef>, Termination> {
        Ok(self.env(r)?.parent)
    }

    pub fn env_get(&self, r: EnvRef, index: u32) -> Result<Value, Termination> {
        self.env(r)?
            .slots
            .get(index as usize)
            .copied()
            .ok_or(Fault::Bound.into())
    }

    pub fn env_set(&mut self, r: EnvRef, index: u32, value: Value) -> Result<(), Termination> {
        self.check(value)?;
        let env = self.envs.get_mut(r.0).ok_or(Fault::StaleHandle)?;
        *env.slots.get_mut(index as usize).ok_or(Fault::Bound)? = value;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::HeapOptions;

    fn saturated(budget: &Budget) -> Heap {
        let mut heap = Heap::new(budget, HeapOptions::new([1, 2])).unwrap();
        heap.set_gc_threshold(usize::MAX);
        for _ in 0..MAX_TRANSITIONS {
            let o = heap.alloc_object(None).unwrap();
            let _root = heap.root(o.into()).unwrap();
            let key = PropertyKey::Symbol(heap.alloc_symbol(None).unwrap());
            heap.define_own(o, key, Value::NULL, Attrs::DEFAULT)
                .unwrap();
        }
        heap
    }

    #[test]
    fn overflow_guards_each_witness_even_when_slots_collide() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut heap = saturated(&budget);
        let root = heap.root_shape;
        let other = heap.shape(root).unwrap().first_child.unwrap();
        let o = heap.alloc_object(None).unwrap();
        let _root = heap.root(o.into()).unwrap();
        let field = PropertyKey::String(heap.intern_str("point").unwrap());
        let different = PropertyKey::String(heap.intern_str("chart").unwrap());
        heap.define_own(o, field, Value::TRUE, Attrs::DEFAULT)
            .unwrap();
        let found = heap
            .find_transition(root, field, Attrs::DEFAULT)
            .unwrap()
            .unwrap();
        assert!(matches!(heap.overflow_transitions, Transitions::Weak(_)));
        if let Transitions::Weak(slots) = &mut heap.overflow_transitions {
            slots.fill(found);
        }
        for (parent, key, attrs) in [
            (other, field, Attrs::DEFAULT),
            (root, different, Attrs::DEFAULT),
            (root, field, Attrs::new(Attrs::ENUMERABLE)),
        ] {
            assert_eq!(heap.find_transition(parent, key, attrs).unwrap(), None);
        }
    }

    #[test]
    fn overflow_refusal_keeps_the_unshared_path() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut heap = saturated(&budget);
        let first = heap.alloc_object(None).unwrap();
        let _first = heap.root(first.into()).unwrap();
        let second = heap.alloc_object(None).unwrap();
        let _second = heap.root(second.into()).unwrap();
        let field = PropertyKey::String(heap.intern_str("item").unwrap());
        let fill = BudgetVec::<u8>::with_capacity(&budget, budget.limit() - budget.used()).unwrap();
        heap.define_own(first, field, Value::TRUE, Attrs::DEFAULT)
            .unwrap();
        drop(fill);
        heap.define_own(second, field, Value::FALSE, Attrs::DEFAULT)
            .unwrap();
        assert!(matches!(heap.overflow_transitions, Transitions::Disabled));
        assert_eq!(heap.counts().shapes, MAX_TRANSITIONS + 3);
        assert_eq!(
            heap.get_own(first, field).unwrap(),
            Some((Value::TRUE, Attrs::DEFAULT))
        );
        assert_eq!(
            heap.get_own(second, field).unwrap(),
            Some((Value::FALSE, Attrs::DEFAULT))
        );
        heap.verify().unwrap();
    }

    /// A slot past the count's range is refused before anything is
    /// written, so the refusal leaves the object as it was ("Collection":
    /// a refusal leaves every property as it was).
    #[test]
    fn add_slot_refuses_before_writing() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut heap = Heap::new(&budget, HeapOptions::new([1, 2])).unwrap();
        let r = heap.alloc_object(None).unwrap();
        let object = heap.objects.get_mut(r.0).unwrap();
        object.len = u32::MAX;
        *object.overflow_mut() = Some(BudgetVec::with_capacity(&budget, 1).unwrap());
        assert_eq!(
            object.add_slot(Value::TRUE),
            Err(Fault::CounterOverflow.into())
        );
        assert_eq!(object.overflow().map(|o| o.len()), Some(0));
        assert_eq!(object.len, u32::MAX);
    }
}
