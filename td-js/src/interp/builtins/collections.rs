//! Keyed collections (§24). Keys in the table have canonical SameValueZero
//! bits, including atoms for string contents and positive zero for -0.
//! Callers of collection_get, collection_delete and collection_put root
//! the collection and arguments across key normalization, which may GC.
use super::super::natives::{Args, Native as N};
use super::{fault, Class, Engine, Host, Key, ObjRef, Value, I, X};
use crate::heap::{
    collection::{Collection, Kind},
    object::Iteration,
    Edge, PropertyKey,
};

fn canonical(value: Value) -> Value {
    if value.as_number() == Some(0.0) {
        Value::int(0)
    } else {
        value
    }
}

impl Engine {
    pub(super) fn new_collection(&mut self, kind: Kind, proto: ObjRef) -> X<ObjRef> {
        let data = self.heap.pinned(&[Edge::Value(proto.into())], |heap| {
            heap.retry(|heap| Collection::new(heap.budget(), kind))
        })?;
        Ok(self
            .heap
            .alloc_class(Some(proto), Class::Collection(data))?)
    }

    pub(super) fn collection_receiver(&mut self, this: Value, kind: Kind) -> X<ObjRef> {
        if let Some(o) = this.object() {
            if matches!(self.heap.class(o)?, Class::Collection(t) if t.kind == kind) {
                return Ok(o);
            }
        }
        Err(self.type_error("Incompatible collection receiver"))
    }

    fn collection(&self, o: ObjRef) -> X<&Collection> {
        let Class::Collection(table) = self.heap.class(o)? else {
            return Err(fault());
        };
        Ok(table)
    }

    pub(super) fn collection_size(&self, o: ObjRef) -> X<usize> {
        Ok(self.collection(o)?.len())
    }

    pub(super) fn charge_collection(&mut self, h: &mut dyn Host, mut remaining: usize) -> X<()> {
        while remaining > 0 {
            let n = remaining.min(self.countdown.max(1) as usize);
            self.charge(h, n as u32)?;
            remaining -= n;
        }
        Ok(())
    }

    fn collection_key(&mut self, h: &mut dyn Host, key: Value, create: bool) -> X<Option<Value>> {
        let Some(s) = key.string() else {
            return Ok(Some(canonical(key)));
        };
        if self.heap.is_atom(s)? {
            return Ok(Some(key));
        }
        self.charge_collection(h, self.heap.string_len(s)?)?;
        if create {
            Ok(Some(self.heap.intern(s)?.into()))
        } else {
            self.heap.flatten(s)?;
            Ok(self.heap.lookup_atom(self.heap.string(s)?).map(Value::from))
        }
    }

    pub(super) fn collection_get(
        &mut self,
        h: &mut dyn Host,
        o: ObjRef,
        key: Value,
    ) -> X<Option<Value>> {
        let Some(key) = self.collection_key(h, key, false)? else {
            return Ok(None);
        };
        Ok(self.collection(o)?.get(self.heap.hash_key, key))
    }

    pub(super) fn collection_delete(&mut self, h: &mut dyn Host, o: ObjRef, key: Value) -> X<bool> {
        let Some(key) = self.collection_key(h, key, false)? else {
            return Ok(false);
        };
        let hash = self.heap.hash_key;
        let Class::Collection(table) = self.heap.class_mut(o)? else {
            return Err(fault());
        };
        Ok(table.delete(hash, key)?)
    }

    pub(super) fn collection_put(
        &mut self,
        h: &mut dyn Host,
        o: ObjRef,
        key: Value,
        value: Value,
    ) -> X<()> {
        let key = self.collection_key(h, key, true)?.ok_or_else(fault)?;
        let hash = self.heap.hash_key;
        let table = self.collection(o)?;
        let work = table.rebuild_work();
        if work > 0 && table.get(hash, key).is_none() {
            // Charge before moving entries so cancellation leaves the
            // table usable by the next task.
            self.charge_collection(h, work as usize)?;
        }
        let pins = [Edge::Value(o.into()), Edge::Value(key), Edge::Value(value)];
        self.heap.pinned(&pins, |heap| {
            heap.safepoint()?;
            heap.retry(|heap| {
                let Class::Collection(table) = heap.class_mut(o)? else {
                    return Err(crate::heap::Fault::Corrupt.into());
                };
                table.put(hash, key, value)
            })
        })?;
        Ok(())
    }

    pub(super) fn collection_next(
        &mut self,
        h: &mut dyn Host,
        o: ObjRef,
        cursor: &mut u64,
    ) -> X<Option<(Value, Value)>> {
        let mut i = self.collection(o)?.position(*cursor).ok_or_else(fault)?;
        while let Some((serial, key, value)) = self.collection(o)?.at(i) {
            self.charge(h, 1)?;
            if key != Value::HOLE {
                *cursor = serial.checked_add(1).ok_or_else(fault)?;
                return Ok(Some((key, value)));
            }
            i = i.checked_add(1).ok_or_else(fault)?;
        }
        Ok(None)
    }

    pub(crate) fn collection_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.collection_method(h, n, a))
    }

    /// CanBeHeldWeakly (§7.2.4). Well-known symbols have no registry key.
    pub(super) fn can_be_held_weakly(&self, value: Value) -> X<bool> {
        if let Some(s) = value.symbol() {
            let keys = self.intr_obj(I::SymbolKeys)?;
            Ok(self.heap.get_own(keys, PropertyKey::Symbol(s))?.is_none())
        } else {
            Ok(value.object().is_some())
        }
    }

    fn collection_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let key = self.arg(a, 0)?;
        let value = self.arg(a, 1)?;
        let (kind, n) = match n {
            N::MapCtor => return self.collection_ctor(h, a.new_target, key, Kind::Map),
            N::SetCtor => return self.collection_ctor(h, a.new_target, key, Kind::Set),
            N::WeakMapCtor => return self.collection_ctor(h, a.new_target, key, Kind::WeakMap),
            N::WeakSetCtor => return self.collection_ctor(h, a.new_target, key, Kind::WeakSet),
            N::WeakMapDelete => (Kind::WeakMap, N::MapDelete),
            N::WeakMapGet => (Kind::WeakMap, N::MapGet),
            N::WeakMapGetOrInsert => (Kind::WeakMap, N::MapGetOrInsert),
            N::WeakMapGetOrInsertComputed => (Kind::WeakMap, N::MapGetOrInsertComputed),
            N::WeakMapHas => (Kind::WeakMap, N::MapHas),
            N::WeakMapSet => (Kind::WeakMap, N::MapSet),
            N::WeakSetAdd => (Kind::WeakSet, N::SetAdd),
            N::WeakSetDelete => (Kind::WeakSet, N::SetDelete),
            N::WeakSetHas => (Kind::WeakSet, N::SetHas),
            N::MapGroupBy => return self.map_group_by(h, key, value),
            N::MapNext | N::SetNext => return self.collection_step(h, a.this, n == N::MapNext),
            N::SetAdd
            | N::SetClear
            | N::SetDelete
            | N::SetEntries
            | N::SetForEach
            | N::SetHas
            | N::SetSize
            | N::SetValues => (Kind::Set, n),
            _ => (Kind::Map, n),
        };
        let o = self.collection_receiver(a.this, kind)?;
        if kind.weak() && !self.can_be_held_weakly(key)? {
            return match n {
                N::MapGet => Ok(Value::UNDEFINED),
                N::MapHas | N::SetHas | N::MapDelete | N::SetDelete => Ok(Value::bool(false)),
                _ => Err(self.type_error("Invalid weak collection key")),
            };
        }
        let map = kind.map();
        match n {
            N::MapSize | N::SetSize => Ok(Value::number(self.collection_size(o)? as f64)),
            N::MapClear | N::SetClear => {
                let Class::Collection(table) = self.heap.class_mut(o)? else {
                    return Err(fault());
                };
                table.clear();
                Ok(Value::UNDEFINED)
            }
            N::MapGet => Ok(self.collection_get(h, o, key)?.unwrap_or(Value::UNDEFINED)),
            N::MapHas | N::SetHas => Ok(Value::bool(self.collection_get(h, o, key)?.is_some())),
            N::MapDelete | N::SetDelete => Ok(Value::bool(self.collection_delete(h, o, key)?)),
            N::MapSet | N::SetAdd => {
                self.collection_put(h, o, key, value)?;
                Ok(a.this)
            }
            N::MapGetOrInsert | N::MapGetOrInsertComputed => {
                let computed = n == N::MapGetOrInsertComputed;
                if computed && !self.callable(value)? {
                    return Err(self.type_error("Expected a callback"));
                }
                if let Some(old) = self.collection_get(h, o, key)? {
                    return Ok(old);
                }
                let item = if computed {
                    let result = self.call(h, value, Value::UNDEFINED, &[canonical(key)])?;
                    self.tpush(result)?;
                    result
                } else {
                    value
                };
                self.collection_put(h, o, key, item)?;
                Ok(item)
            }
            N::MapForEach | N::SetForEach => {
                if !self.callable(key)? {
                    return Err(self.type_error("Expected a callback"));
                }
                let mut cursor = 0;
                while let Some((k, v)) = self.collection_next(h, o, &mut cursor)? {
                    self.call(h, key, value, &[v, k, a.this])?;
                }
                Ok(Value::UNDEFINED)
            }
            _ => {
                let kind = match n {
                    N::MapKeys => Iteration::Keys,
                    N::MapValues | N::SetValues => Iteration::Values,
                    N::MapEntries | N::SetEntries => Iteration::Entries,
                    _ => return Err(fault()),
                };
                let proto = self.intr_obj(if map {
                    I::MapIteratorProto
                } else {
                    I::SetIteratorProto
                })?;
                let class = Class::CollectionIterator {
                    target: a.this,
                    map,
                    kind,
                    cursor: 0,
                };
                Ok(self.heap.alloc_class(Some(proto), class)?.into())
            }
        }
    }

    fn collection_ctor(
        &mut self,
        h: &mut dyn Host,
        target: Value,
        src: Value,
        kind: Kind,
    ) -> X<Value> {
        if target.is_undefined() {
            return Err(self.type_error("Collection constructor requires new"));
        }
        let map = kind.map();
        let default = match kind {
            Kind::Map => I::MapProto,
            Kind::Set => I::SetProto,
            Kind::WeakMap => I::WeakMapProto,
            Kind::WeakSet => I::WeakSetProto,
        };
        let proto = self.proto_from_ctor(h, target, default)?;
        let out = self.new_collection(kind, proto)?;
        if src.is_null() || src.is_undefined() {
            return Ok(out.into());
        }
        self.tpush(out.into())?;
        let adder = self.get(
            h,
            out.into(),
            self.intr_key(if map { I::Set } else { I::Add })?,
        )?;
        if !self.callable(adder)? {
            return Err(self.type_error("Collection adder is not callable"));
        }
        self.tpush(adder)?;
        let method = self.iterator_method(h, src)?;
        self.tpush(method)?;
        self.consume_iterable(h, src, method, |e, h, item, _| {
            if map {
                if item.object().is_none() {
                    return Err(e.type_error("Map entry is not an object"));
                }
                let key = e.get(h, item, Key::Index(0))?;
                e.tpush(key)?;
                let value = e.get(h, item, Key::Index(1))?;
                e.call(h, adder, out.into(), &[key, value])?;
            } else {
                e.call(h, adder, out.into(), &[item])?;
            }
            Ok(())
        })?;
        Ok(out.into())
    }

    fn map_group_by(&mut self, h: &mut dyn Host, src: Value, f: Value) -> X<Value> {
        if src.is_null() || src.is_undefined() || !self.callable(f)? {
            return Err(self.type_error("Expected an iterable and a callback"));
        }
        let out = self.new_collection(Kind::Map, self.intr_obj(I::MapProto)?)?;
        self.tpush(out.into())?;
        let method = self.iterator_method(h, src)?;
        self.tpush(method)?;
        self.consume_iterable(h, src, method, |e, h, item, i| {
            let key = e.call(h, f, Value::UNDEFINED, &[item, Value::number(i as f64)])?;
            e.tpush(key)?;
            let group = match e.collection_get(h, out, key)? {
                Some(v) => v.object().ok_or_else(fault)?,
                None => {
                    let arr = e.new_array()?;
                    e.tpush(arr.into())?;
                    e.collection_put(h, out, key, arr.into())?;
                    arr
                }
            };
            e.array_append(group, item)
        })?;
        Ok(out.into())
    }

    fn collection_step(&mut self, h: &mut dyn Host, this: Value, is_map: bool) -> X<Value> {
        let Some(o) = this.object() else {
            return Err(self.type_error("Expected a collection iterator"));
        };
        let (src, kind, mut at) = match self.heap.class(o)? {
            Class::CollectionIterator {
                target,
                kind,
                map,
                cursor,
            } if *map == is_map => (*target, *kind, *cursor),
            _ => return Err(self.type_error("Expected a collection iterator")),
        };
        if let Some(target) = src.object() {
            if let Some((key, value)) = self.collection_next(h, target, &mut at)? {
                let Class::CollectionIterator { cursor, .. } = self.heap.class_mut(o)? else {
                    return Err(fault());
                };
                *cursor = at;
                let item = match kind {
                    Iteration::Keys => key,
                    Iteration::Values => value,
                    Iteration::Entries => self.array_of(&[key, value])?.into(),
                    Iteration::String => return Err(fault()),
                };
                return self.iterator_result(h, item, false);
            }
            let Class::CollectionIterator { target, .. } = self.heap.class_mut(o)? else {
                return Err(fault());
            };
            *target = Value::UNDEFINED;
        }
        self.iterator_result(h, Value::UNDEFINED, true)
    }
}
