//! Integer-indexed exotic operations (§10.4.5).
use super::numconv::{number_to_text, string_to_number, NUMBER_TEXT};
use super::props::Desc;
use super::{fault, Class, Engine, Host, Key, Native as N, ObjRef, PropertyKey, Value, I, X};
use crate::heap::binary::{Element as E, Typed};

pub(super) const TYPES: &[(E, N, I, I, &str)] = &[
    (
        E::Int8,
        N::Int8ArrayCtor,
        I::Int8ArrayCtor,
        I::Int8ArrayProto,
        "Int8Array",
    ),
    (
        E::Uint8,
        N::Uint8ArrayCtor,
        I::Uint8ArrayCtor,
        I::Uint8ArrayProto,
        "Uint8Array",
    ),
    (
        E::Int16,
        N::Int16ArrayCtor,
        I::Int16ArrayCtor,
        I::Int16ArrayProto,
        "Int16Array",
    ),
    (
        E::Uint16,
        N::Uint16ArrayCtor,
        I::Uint16ArrayCtor,
        I::Uint16ArrayProto,
        "Uint16Array",
    ),
    (
        E::Int32,
        N::Int32ArrayCtor,
        I::Int32ArrayCtor,
        I::Int32ArrayProto,
        "Int32Array",
    ),
    (
        E::Uint32,
        N::Uint32ArrayCtor,
        I::Uint32ArrayCtor,
        I::Uint32ArrayProto,
        "Uint32Array",
    ),
    (
        E::Float16,
        N::Float16ArrayCtor,
        I::Float16ArrayCtor,
        I::Float16ArrayProto,
        "Float16Array",
    ),
    (
        E::Float32,
        N::Float32ArrayCtor,
        I::Float32ArrayCtor,
        I::Float32ArrayProto,
        "Float32Array",
    ),
    (
        E::BigInt64,
        N::BigInt64ArrayCtor,
        I::BigInt64ArrayCtor,
        I::BigInt64ArrayProto,
        "BigInt64Array",
    ),
    (
        E::BigUint64,
        N::BigUint64ArrayCtor,
        I::BigUint64ArrayCtor,
        I::BigUint64ArrayProto,
        "BigUint64Array",
    ),
    (
        E::Float64,
        N::Float64ArrayCtor,
        I::Float64ArrayCtor,
        I::Float64ArrayProto,
        "Float64Array",
    ),
    (
        E::Uint8Clamped,
        N::Uint8ClampedArrayCtor,
        I::Uint8ClampedArrayCtor,
        I::Uint8ClampedArrayProto,
        "Uint8ClampedArray",
    ),
];

pub(super) fn type_info(element: E) -> X<(I, I, &'static str)> {
    TYPES
        .iter()
        .find(|t| t.0 == element)
        .map(|t| (t.2, t.3, t.4))
        .ok_or_else(fault)
}

impl Engine {
    pub(super) fn typed(&self, value: Value) -> X<Option<Typed>> {
        if let Some(o) = value.object() {
            if let Class::TypedArray(t) = self.heap.class(o)? {
                return Ok(Some(*t));
            }
        }
        Ok(None)
    }

    // A canonical numeric string always stops the prototype walk.
    // Canonical names outside the array-index range can never be valid.
    pub(super) fn typed_index(&self, o: ObjRef, key: Key) -> X<Option<(Typed, usize)>> {
        let Class::TypedArray(t) = self.heap.class(o)? else {
            return Ok(None);
        };
        let index = match key {
            Key::Index(i) => i as usize,
            Key::Prop(PropertyKey::Symbol(_)) => return Ok(None),
            Key::Prop(PropertyKey::String(s)) | Key::Missing(s) => {
                let text = self.heap.string(s)?;
                if text.len() > NUMBER_TEXT {
                    return Ok(None);
                }
                if !text.units().eq([45, 48]) {
                    let number = string_to_number(text);
                    let mut buf = [0u8; NUMBER_TEXT];
                    let n = number_to_text(number, &mut buf);
                    if !text.units().eq(buf
                        .get(..n)
                        .ok_or_else(fault)?
                        .iter()
                        .copied()
                        .map(u16::from))
                    {
                        return Ok(None);
                    }
                    if number >= 0.0 && number < u32::MAX as f64 && number == number as u32 as f64 {
                        return Ok(Some((*t, number as usize)));
                    }
                }
                usize::MAX
            }
        };
        Ok(Some((*t, index)))
    }

    pub(super) fn typed_get(&mut self, t: Typed, index: usize) -> X<Option<Value>> {
        if index >= t.length(&self.heap)?.unwrap_or(0) {
            return Ok(None);
        }
        Ok(Some(self.read_element(
            t.view.buffer,
            t.position(index)?,
            t.element,
            true,
        )?))
    }

    pub(super) fn typed_set(
        &mut self,
        h: &mut dyn Host,
        t: Typed,
        index: usize,
        v: Value,
    ) -> X<()> {
        // Conversion can detach or resize the buffer even for an invalid index.
        let x = self.element_value(h, t.element, v)?;
        if index < t.length(&self.heap)?.unwrap_or(0) {
            self.write_element(t.view.buffer, t.position(index)?, t.element, true, x)?;
        }
        Ok(())
    }

    pub(super) fn typed_define(
        &mut self,
        h: &mut dyn Host,
        t: Typed,
        index: usize,
        d: Desc,
    ) -> X<bool> {
        if index >= t.length(&self.heap)?.unwrap_or(0) {
            return Ok(false);
        }
        let mutable = !self.heap.buffer(t.view.buffer)?.immutable;
        if d.is_accessor()
            || d.enumerable == Some(false)
            || d.writable == Some(!mutable)
            || d.configurable == Some(!mutable)
        {
            return Ok(false);
        }
        if let Some(v) = d.value {
            if !mutable {
                // Canonical numeric values have bitwise SameValue.
                return Ok(self.typed_get(t, index)? == Some(v));
            }
            self.typed_set(h, t, index, v)?;
        }
        Ok(true)
    }
}
