//! Set composition and relationships (ECMA-262 2025 §24.2.4).
use super::super::natives::{Args, Native as N};
use super::{fault, Engine, ErrorKind, Host, ObjRef, Piece, Value, I, X};

use crate::heap::collection::Kind;

struct SetRecord {
    object: Value,
    size: f64,
    has: Value,
    keys: Value,
}

impl Engine {
    /// GetSetRecord observes all three properties, in order, even for a
    /// size shortcut. Keep both methods rooted for the entire operation.
    fn set_record(&mut self, h: &mut dyn Host, object: Value) -> X<SetRecord> {
        if object.object().is_none() {
            return Err(self.type_error("Expected a set-like object"));
        }
        let size = self.rooted(|e| {
            let v = e.get(h, object, e.intr_key(I::Size)?)?;
            e.tpush(v)?;
            e.number_of(h, v)
        })?;
        if size.is_nan() {
            return Err(self.type_error("Set-like size is NaN"));
        }
        let size = td_math::f64::trunc(size);
        if size < 0.0 {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Negative set-like size")]));
        }
        let has = self
            .get_method(h, object, self.intr_key(I::Has)?)?
            .ok_or_else(|| self.type_error("Expected a has method"))?;
        self.tpush(has)?;
        let keys = self
            .get_method(h, object, self.intr_key(I::Keys)?)?
            .ok_or_else(|| self.type_error("Expected a keys method"))?;
        self.tpush(keys)?;
        Ok(SetRecord {
            object,
            size,
            has,
            keys,
        })
    }

    pub(crate) fn set_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| {
            let set = e.collection_receiver(a.this, Kind::Set)?;
            let other = e.set_record(h, e.arg(a, 0)?)?;
            let size = e.collection_size(set)? as f64;
            let result = match n {
                N::SetIsSubsetOf if size > other.size => return Ok(Value::FALSE),
                N::SetIsSupersetOf if size < other.size => return Ok(Value::FALSE),
                N::SetIsSubsetOf | N::SetIsSupersetOf | N::SetIsDisjointFrom => None,
                N::SetDifference | N::SetIntersection | N::SetSymmetricDifference | N::SetUnion => {
                    let out = e.new_collection(Kind::Set, e.intr_obj(I::SetProto)?)?;
                    e.tpush(out.into())?;
                    // Difference snapshots before obtaining the iterator.
                    if n == N::SetDifference {
                        e.copy_set(h, set, out)?;
                    }
                    Some(out)
                }
                _ => return Err(fault()),
            };
            let use_has = match n {
                N::SetIsSubsetOf => true,
                N::SetDifference | N::SetIntersection | N::SetIsDisjointFrom => size <= other.size,
                _ => false,
            };
            if use_has {
                e.set_by_has(h, n, set, &other, result)
            } else {
                e.set_by_keys(h, n, set, &other, result)
            }
        })
    }

    fn copy_set(&mut self, h: &mut dyn Host, set: ObjRef, result: ObjRef) -> X<()> {
        let mut cursor = 0;
        while let Some((key, _)) = self.collection_next(h, set, &mut cursor)? {
            self.collection_put(h, result, key, key)?;
        }
        Ok(())
    }

    fn set_by_has(
        &mut self,
        h: &mut dyn Host,
        n: N,
        set: ObjRef,
        other: &SetRecord,
        result: Option<ObjRef>,
    ) -> X<Value> {
        // Difference visits the copy. All other receiver walks stay live.
        let source = if n == N::SetDifference {
            result.ok_or_else(fault)?
        } else {
            set
        };
        let mut cursor = 0;
        let slot = self.tpush(Value::UNDEFINED)?;
        while let Some((key, _)) = self.collection_next(h, source, &mut cursor)? {
            // The callback can delete the current key.
            self.set_abs(slot, key)?;
            let found = self.call(h, other.has, other.object, &[key])?;
            let present = self.truthy(found)?;
            match n {
                N::SetIsSubsetOf if !present => return Ok(Value::FALSE),
                N::SetIsDisjointFrom if present => return Ok(Value::FALSE),
                N::SetDifference if present => {
                    self.collection_delete(h, source, key)?;
                }
                N::SetIntersection if present => {
                    self.collection_put(h, result.ok_or_else(fault)?, key, key)?
                }
                _ => {}
            }
            self.set_abs(slot, Value::UNDEFINED)?;
        }
        Ok(result.map_or(Value::TRUE, Value::from))
    }

    fn set_by_keys(
        &mut self,
        h: &mut dyn Host,
        n: N,
        set: ObjRef,
        other: &SetRecord,
        result: Option<ObjRef>,
    ) -> X<Value> {
        let (it, next) = self.iterator_record(h, other.object, other.keys)?;
        if matches!(n, N::SetUnion | N::SetSymmetricDifference) {
            self.copy_set(h, set, result.ok_or_else(fault)?)?;
        }
        let slot = self.tpush(Value::UNDEFINED)?;
        while let Some(key) = self.iterator_step(h, it, next, true)? {
            self.set_abs(slot, key)?;
            match (n, result) {
                (N::SetIsSupersetOf | N::SetIsDisjointFrom, None) => {
                    let present = self.collection_get(h, set, key)?.is_some();
                    if present != (n == N::SetIsSupersetOf) {
                        self.iterator_close(h, it, false)?;
                        return Ok(Value::FALSE);
                    }
                }
                (N::SetDifference, Some(out)) => {
                    self.collection_delete(h, out, key)?;
                }
                (N::SetUnion, Some(out)) => self.collection_put(h, out, key, key)?,
                (N::SetIntersection, Some(out)) => {
                    if self.collection_get(h, set, key)?.is_some() {
                        self.collection_put(h, out, key, key)?;
                    }
                }
                // Repeated keys still consult the live receiver.
                (N::SetSymmetricDifference, Some(out)) => {
                    if self.collection_get(h, set, key)?.is_some() {
                        self.collection_delete(h, out, key)?;
                    } else {
                        self.collection_put(h, out, key, key)?;
                    }
                }
                _ => return Err(fault()),
            }
            self.set_abs(slot, Value::UNDEFINED)?;
        }
        Ok(result.map_or(Value::TRUE, Value::from))
    }
}
