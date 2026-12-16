//! ArrayBuffer and DataView (§25). A view names its backing object,
//! never a byte slice across coercion, allocation or a call into script.
use super::super::natives::{Args, Native as N};
use super::super::numconv::to_uint32;
use super::{fault, Abrupt, Class, Engine, ErrorKind, Host, ObjRef, Piece, Value, I, X};
use crate::heap::{
    binary::{Buffer, Element, View, MAX_BUFFER},
    Termination,
};
use td_alloc::BudgetVec;

impl Engine {
    pub(crate) fn binary_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.binary_method(h, n, a))
    }

    pub(super) fn buffer_range(&mut self) -> Abrupt {
        self.throw(
            ErrorKind::Range,
            &[Piece::S("Invalid buffer length or offset")],
        )
    }

    pub(super) fn buffer_index(&mut self, h: &mut dyn Host, arg: Value) -> X<usize> {
        let x = self.integer_of(h, arg)?;
        if !(0.0..=9_007_199_254_740_991.0).contains(&x) {
            return Err(self.buffer_range());
        }
        Ok(x as usize)
    }

    fn require_buffer(&mut self, value: Value) -> X<ObjRef> {
        if let Some(o) = value.object() {
            if matches!(self.heap.class(o)?, Class::ArrayBuffer(_)) {
                return Ok(o);
            }
        }
        Err(self.type_error("Expected an ArrayBuffer"))
    }

    pub(super) fn attached_length(&mut self, o: ObjRef) -> X<usize> {
        if let Some(bytes) = &self.heap.buffer(o)?.bytes {
            return Ok(bytes.len());
        }
        Err(self.type_error("Detached ArrayBuffer"))
    }

    #[cfg(test)]
    pub(crate) fn test_detach(&mut self, value: Value) -> X<Value> {
        let o = self.require_buffer(value)?;
        if self.heap.buffer(o)?.immutable {
            return Err(self.type_error("Immutable ArrayBuffer"));
        }
        self.heap.buffer_mut(o)?.bytes = None;
        Ok(Value::UNDEFINED)
    }

    fn binary_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        use N::*;
        let x = self.arg(a, 0)?;
        let y = self.arg(a, 1)?;
        if matches!(n, ArrayBufferCtor | DataViewCtor) && a.new_target.is_undefined() {
            return Err(self.type_error("Constructor requires new"));
        }
        match n {
            ArrayBufferCtor => {
                let size = self.buffer_index(h, x)?;
                let mut max = None;
                if y.object().is_some() {
                    let limit = self.get(h, y, self.intr_key(I::MaxByteLength)?)?;
                    if !limit.is_undefined() {
                        self.tpush(limit)?;
                        max = Some(self.buffer_index(h, limit)?);
                    }
                }
                if max.is_some_and(|limit| size > limit) {
                    return Err(self.buffer_range());
                }
                let proto = self.proto_from_ctor(h, a.new_target, I::ArrayBufferProto)?;
                self.tpush(proto.into())?;
                Ok(self.new_buffer(h, proto, size, max, false)?.into())
            }
            BufferIsView => {
                let Some(o) = x.object() else {
                    return Ok(Value::FALSE);
                };
                Ok(Value::bool(matches!(
                    self.heap.class(o)?,
                    Class::DataView(_) | Class::TypedArray(_)
                )))
            }
            BufferByteLength
            | BufferMaxByteLength
            | BufferResizable
            | BufferDetached
            | BufferImmutable
            | BufferResize
            | BufferSlice
            | BufferSliceImmutable
            | BufferTransfer
            | BufferTransferFixed
            | BufferTransferImmutable => {
                let o = self.require_buffer(a.this)?;
                let b = self.heap.buffer(o)?;
                match n {
                    BufferByteLength => Ok(Value::number(b.len() as f64)),
                    BufferDetached => Ok(Value::bool(b.bytes.is_none())),
                    BufferImmutable => Ok(Value::bool(b.immutable)),
                    BufferResizable => Ok(Value::bool(b.max.is_some())),
                    BufferMaxByteLength => Ok(Value::number(if b.bytes.is_none() {
                        0.0
                    } else {
                        b.max.unwrap_or(b.len()) as f64
                    })),
                    BufferResize => {
                        let Some(max) = b.max else {
                            return Err(self.type_error("Fixed ArrayBuffer"));
                        };
                        let size = self.buffer_index(h, x)?;
                        self.attached_length(o)?;
                        if size > max {
                            return Err(self.buffer_range());
                        }
                        self.resize_buffer(h, o, size)?;
                        Ok(Value::UNDEFINED)
                    }
                    BufferSlice | BufferSliceImmutable => {
                        self.slice_buffer(h, o, x, y, n == BufferSliceImmutable)
                    }
                    _ => self.transfer_buffer(h, o, x, n),
                }
            }
            DataViewCtor => {
                let o = self.require_buffer(x)?;
                let offset = self.buffer_index(h, y)?;
                let initial = self.attached_length(o)?;
                if offset > initial {
                    return Err(self.buffer_range());
                }
                let size = self.arg(a, 2)?;
                let bytes = if size.is_undefined() {
                    self.heap
                        .buffer(o)?
                        .max
                        .is_none()
                        .then_some(initial - offset)
                } else {
                    let size = self.buffer_index(h, size)?;
                    if size > initial - offset {
                        return Err(self.buffer_range());
                    }
                    Some(size)
                };
                let view = View {
                    buffer: o,
                    offset,
                    bytes,
                };
                let proto = self.proto_from_ctor(h, a.new_target, I::DataViewProto)?;
                self.attached_length(o)?;
                if view.length(self.heap.buffer(o)?).is_none() {
                    return Err(self.buffer_range());
                }
                Ok(self
                    .heap
                    .alloc_class(Some(proto), Class::DataView(view))?
                    .into())
            }
            _ => self.view_method(h, n, a),
        }
    }

    // Caller roots proto. The enclosing rooted scope owns the result's slot.
    pub(super) fn new_buffer(
        &mut self,
        h: &mut dyn Host,
        proto: ObjRef,
        size: usize,
        max: Option<usize>,
        immutable: bool,
    ) -> X<ObjRef> {
        if max.unwrap_or(size) > MAX_BUFFER || size > max.unwrap_or(MAX_BUFFER) {
            return Err(self.buffer_range());
        }
        let bytes = self.heap.retry(|heap| Ok(BudgetVec::new(heap.budget())?))?;
        let class = Class::ArrayBuffer(Buffer {
            bytes: Some(bytes),
            max,
            immutable,
        });
        let o = self.heap.alloc_class(Some(proto), class)?;
        self.tpush(o.into())?;
        self.resize_buffer(h, o, size)?;
        Ok(o)
    }

    // Caller must root o across the safepoint and reservation retry.
    fn resize_buffer(&mut self, h: &mut dyn Host, o: ObjRef, size: usize) -> X<()> {
        let old = self.attached_length(o)?;
        if old >= size {
            self.heap
                .buffer_mut(o)?
                .bytes
                .as_mut()
                .ok_or_else(fault)?
                .truncate(size);
            return Ok(());
        }
        self.heap.safepoint()?;
        self.heap.retry(|heap| {
            let b = heap
                .buffer_mut(o)?
                .bytes
                .as_mut()
                .ok_or(crate::heap::Fault::Corrupt)?;
            b.try_reserve_exact(size - old)?;
            Ok(())
        })?;
        const ZERO: &[u8] = &[0; 4096];
        let mut left = size - old;
        while left != 0 {
            let step = left.min(ZERO.len()).min(self.countdown.max(1) as usize);
            if let Err(stop) = self.charge(h, step as u32) {
                self.heap
                    .buffer_mut(o)?
                    .bytes
                    .as_mut()
                    .ok_or_else(fault)?
                    .truncate(old);
                return Err(stop);
            }
            let bytes = self.heap.buffer_mut(o)?.bytes.as_mut().ok_or_else(fault)?;
            bytes
                .try_extend_from_slice(ZERO.get(..step).ok_or_else(fault)?)
                .map_err(Termination::from)?;
            left -= step;
        }
        Ok(())
    }

    fn transfer_buffer(&mut self, h: &mut dyn Host, o: ObjRef, arg: Value, n: N) -> X<Value> {
        let size = if arg.is_undefined() {
            self.heap.buffer(o)?.len()
        } else {
            self.buffer_index(h, arg)?
        };
        let old = self.attached_length(o)?;
        let b = self.heap.buffer(o)?;
        if b.immutable {
            return Err(self.type_error("Immutable ArrayBuffer"));
        }
        let max = if n == N::BufferTransfer { b.max } else { None };
        if size > max.unwrap_or(MAX_BUFFER) {
            return Err(self.buffer_range());
        }
        let exact = old == size && b.bytes.as_ref().is_some_and(|v| v.capacity() == size);
        let proto = self.intr_obj(I::ArrayBufferProto)?;
        let out = self.new_buffer(
            h,
            proto,
            if exact { 0 } else { size },
            max,
            n == N::BufferTransferImmutable,
        )?;
        // Commit only after the destination has its exact storage.
        if exact {
            let bytes = self.heap.buffer_mut(o)?.bytes.take();
            self.heap.buffer_mut(out)?.bytes = bytes;
        } else {
            self.copy_bytes(h, o, 0, out, 0, old.min(size))?;
            self.heap.buffer_mut(o)?.bytes = None;
        }
        Ok(out.into())
    }

    fn slice_buffer(
        &mut self,
        h: &mut dyn Host,
        o: ObjRef,
        start: Value,
        end: Value,
        immutable: bool,
    ) -> X<Value> {
        let len = self.attached_length(o)? as u64;
        let from = super::array::relative(self.integer_of(h, start)?, len) as usize;
        let to = if end.is_undefined() {
            len as usize
        } else {
            super::array::relative(self.integer_of(h, end)?, len) as usize
        };
        let size = to.saturating_sub(from);
        let out = if immutable {
            if self.attached_length(o)? < to {
                return Err(self.buffer_range());
            }
            self.new_buffer(h, self.intr_obj(I::ArrayBufferProto)?, size, None, true)?
        } else {
            let ctor = self.species_constructor(h, o.into(), I::ArrayBufferCtor)?;
            let v = self.invoke(
                h,
                ctor,
                Value::UNDEFINED,
                &[Value::number(size as f64)],
                true,
            )?;
            self.tpush(v)?;
            let out = self.require_buffer(v)?;
            if out == o || self.heap.buffer(out)?.immutable || self.attached_length(out)? < size {
                return Err(self.type_error("Invalid ArrayBuffer species result"));
            }
            out
        };
        let count = size.min(self.attached_length(o)?.saturating_sub(from));
        self.copy_bytes(h, o, from, out, 0, count)?;
        Ok(out.into())
    }

    // Copy in bounded chunks. Backwards movement preserves overlapping
    // ranges when the source and destination share a buffer.
    pub(super) fn copy_bytes(
        &mut self,
        h: &mut dyn Host,
        src: ObjRef,
        from: usize,
        dst: ObjRef,
        to: usize,
        count: usize,
    ) -> X<()> {
        let mut tmp = [0u8; 256];
        let mut left = count;
        while left != 0 {
            let step = left.min(tmp.len()).min(self.countdown.max(1) as usize);
            self.charge(h, step as u32)?;
            let offset = if src == dst && to > from {
                left - step
            } else {
                count - left
            };
            let a = from.checked_add(offset).ok_or_else(fault)?;
            let b = to.checked_add(offset).ok_or_else(fault)?;
            let chunk = tmp.get_mut(..step).ok_or_else(fault)?;
            chunk.copy_from_slice(
                self.heap
                    .buffer(src)?
                    .bytes
                    .as_ref()
                    .and_then(|v| v.get(a..a.checked_add(step)?))
                    .ok_or_else(fault)?,
            );
            self.heap
                .buffer_mut(dst)?
                .bytes
                .as_mut()
                .and_then(|v| v.get_mut(b..b.checked_add(step)?))
                .ok_or_else(fault)?
                .copy_from_slice(chunk);
            left -= step;
        }
        Ok(())
    }

    fn view_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let Some(o) = a.this.object() else {
            return Err(self.type_error("Expected a DataView"));
        };
        let Class::DataView(v) = self.heap.class(o)? else {
            return Err(self.type_error("Expected a DataView"));
        };
        let v = *v;
        if n == N::ViewBuffer {
            return Ok(v.buffer.into());
        }
        if matches!(n, N::ViewByteOffset | N::ViewByteLength) {
            let Some(size) = v.length(self.heap.buffer(v.buffer)?) else {
                return Ok(Value::int(0));
            };
            return Ok(Value::number(if n == N::ViewByteOffset {
                v.offset
            } else {
                size
            } as f64));
        }
        let (kind, write) = match n {
            N::ViewGetInt8 => (Element::Int8, false),
            N::ViewSetInt8 => (Element::Int8, true),
            N::ViewGetUint8 => (Element::Uint8, false),
            N::ViewSetUint8 => (Element::Uint8, true),
            N::ViewGetInt16 => (Element::Int16, false),
            N::ViewSetInt16 => (Element::Int16, true),
            N::ViewGetUint16 => (Element::Uint16, false),
            N::ViewSetUint16 => (Element::Uint16, true),
            N::ViewGetInt32 => (Element::Int32, false),
            N::ViewSetInt32 => (Element::Int32, true),
            N::ViewGetUint32 => (Element::Uint32, false),
            N::ViewSetUint32 => (Element::Uint32, true),
            N::ViewGetFloat16 => (Element::Float16, false),
            N::ViewSetFloat16 => (Element::Float16, true),
            N::ViewGetFloat32 => (Element::Float32, false),
            N::ViewSetFloat32 => (Element::Float32, true),
            N::ViewGetBigInt64 => (Element::BigInt64, false),
            N::ViewSetBigInt64 => (Element::BigInt64, true),
            N::ViewGetBigUint64 => (Element::BigUint64, false),
            N::ViewSetBigUint64 => (Element::BigUint64, true),
            N::ViewGetFloat64 => (Element::Float64, false),
            N::ViewSetFloat64 => (Element::Float64, true),
            _ => return Err(fault()),
        };
        if write && self.heap.buffer(v.buffer)?.immutable {
            return Err(self.type_error("Immutable ArrayBuffer"));
        }
        let at = self.buffer_index(h, self.arg(a, 0)?)?;
        let value = if write {
            Some(self.element_value(h, kind, self.arg(a, 1)?)?)
        } else {
            None
        };
        let little = self.truthy(self.arg(a, if write { 2 } else { 1 })?)?;
        if at.saturating_add(kind.width()) > self.view_length(v)? {
            return Err(self.buffer_range());
        }
        let pos = v.offset.checked_add(at).ok_or_else(fault)?;
        if let Some(x) = value {
            self.write_element(v.buffer, pos, kind, little, x)?;
            Ok(Value::UNDEFINED)
        } else {
            self.read_element(v.buffer, pos, kind, little)
        }
    }

    pub(crate) fn view_length(&mut self, v: View) -> X<usize> {
        v.length(self.heap.buffer(v.buffer)?)
            .ok_or_else(|| self.type_error("View is out of bounds"))
    }

    pub(crate) fn element_value(&mut self, h: &mut dyn Host, kind: Element, v: Value) -> X<Value> {
        if kind.is_big() {
            self.big_of(h, v, false)
        } else {
            Ok(Value::number(self.number_of(h, v)?))
        }
    }

    pub(crate) fn read_element(
        &mut self,
        b: ObjRef,
        pos: usize,
        kind: Element,
        little: bool,
    ) -> X<Value> {
        let width = kind.width();
        let src = self
            .heap
            .buffer(b)?
            .bytes
            .as_ref()
            .and_then(|v| v.get(pos..pos.checked_add(width)?))
            .ok_or_else(fault)?;
        let mut bytes = [0u8; 8];
        let out = bytes.get_mut(..width).ok_or_else(fault)?;
        out.copy_from_slice(src);
        if !little {
            out.reverse()
        }
        let bits = u64::from_le_bytes(bytes);
        Ok(Value::number(match kind {
            Element::Uint8 | Element::Uint8Clamped | Element::Uint16 | Element::Uint32 => {
                bits as f64
            }
            Element::Int8 => f64::from(bits as i8),
            Element::Int16 => f64::from(bits as i16),
            Element::Int32 => f64::from(bits as i32),
            Element::Float16 => half_number(bits as u16),
            Element::Float32 => f64::from(f32::from_bits(bits as u32)),
            Element::Float64 => f64::from_bits(bits),
            Element::BigInt64 | Element::BigUint64 => {
                return self.big_from_bits(bits, kind == Element::BigInt64)
            }
        }))
    }

    pub(crate) fn write_element(
        &mut self,
        b: ObjRef,
        pos: usize,
        kind: Element,
        little: bool,
        v: Value,
    ) -> X<()> {
        let width = kind.width();
        let bits = if kind.is_big() {
            self.big_bits(v)?
        } else {
            let x = v.as_number().ok_or_else(fault)?;
            match kind {
                Element::Uint8Clamped => {
                    let x = x.clamp(0.0, 255.0);
                    let n = x as u8;
                    let frac = x - f64::from(n);
                    u64::from(n) + u64::from(frac > 0.5 || (frac == 0.5 && n & 1 != 0))
                }
                Element::Float16 => u64::from(half_bits(x)),
                Element::Float32 => u64::from((x as f32).to_bits()),
                Element::Float64 => x.to_bits(),
                _ => u64::from(to_uint32(x)),
            }
        };
        let mut bytes = bits.to_le_bytes();
        let src = bytes.get_mut(..width).ok_or_else(fault)?;
        if !little {
            src.reverse()
        }
        let dst = self
            .heap
            .buffer_mut(b)?
            .bytes
            .as_mut()
            .and_then(|v| v.get_mut(pos..pos.checked_add(width)?))
            .ok_or_else(fault)?;
        dst.copy_from_slice(src);
        Ok(())
    }
}

// Round binary64 directly to binary16. Going through binary32 can
// round twice at a half-precision midpoint.
pub(super) fn half_bits(x: f64) -> u16 {
    if x.is_nan() {
        return 0x7e00;
    }
    let sign = if x.is_sign_negative() { 0x8000 } else { 0 };
    let x = x.abs();
    if x >= 65520.0 {
        return sign | 0x7c00;
    }
    if x < 1.0 / 16384.0 {
        let scaled = x * 16777216.0;
        let n = scaled as u16;
        let frac = scaled - f64::from(n);
        return sign | (n + u16::from(frac > 0.5 || (frac == 0.5 && n & 1 != 0)));
    }
    // Retain ten fraction bits and round the discarded 42 ties to even.
    let b = x.to_bits();
    let rounded = (b + ((1 << 41) - 1) + ((b >> 42) & 1)) >> 42;
    sign | (rounded - (1008 << 10)) as u16
}

pub(super) fn half_number(bits: u16) -> f64 {
    let sign = u64::from(bits >> 15) << 63;
    let exponent = u64::from((bits >> 10) & 31);
    let mantissa = u64::from(bits & 1023);
    if exponent == 0 {
        let n = mantissa as f64 / 16777216.0;
        return if sign != 0 { -n } else { n };
    }
    let exponent = if exponent == 31 {
        2047
    } else {
        exponent + 1008
    };
    f64::from_bits(sign | (exponent << 52) | (mantissa << 42))
}

#[test]
fn half_roundtrip_and_even_midpoints() {
    for bits in 0..=u16::MAX {
        let x = half_number(bits);
        if !x.is_nan() {
            assert_eq!(half_bits(x), bits);
        }
        if bits < 0x7bff {
            let mid = (x + half_number(bits + 1)) / 2.0;
            assert_eq!(half_bits(mid), bits + (bits & 1));
            assert_eq!(half_bits(-mid), 0x8000 | (bits + (bits & 1)));
        }
    }
}
