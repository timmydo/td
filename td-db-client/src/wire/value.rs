//! Values on the wire, by declared type (DESIGN.md §16): a call's
//! arguments by its statement's parameters, a row by its statement's
//! items. Nothing is self-described.
//!
//! One value of a type, not null, is the executor's row encoding
//! (DESIGN.md §13, "Execution"): `bool` one byte, 0 or 1; `u8` to `u64`
//! little endian at their width; `i64` and `time` eight bytes little
//! endian; `bytes(N)` its N bytes; `blob` its 32-byte id; `bytes(..N)`
//! and `text(N)` a `u16` length, at most N, and the bytes, text UTF-8
//! without NUL.
//!
//! A row is a null bitmap of a bit an item (bit `i % 8` of byte
//! `i / 8`, the bits past the last item zero), then each non-null item;
//! a `count` is a bare `u32`. A call's arguments are the same over its
//! parameters, an array never null, and an array is its element count
//! (`u16`, 1 to its bound) then its elements: fixed-width ones packed,
//! variable ones as `count` end offsets (`u32`, relative to the first
//! element's byte, ascending, the last the elements' length) and then
//! their bytes, so that the executor reads element `i` in place in
//! constant time.

use super::{Reader, WireError, Writer};
use crate::schema::{Body, ExprKind, Param, Res, Run, Schema, StepKind, Ty, ITEMS, PARAMS};
use td_db_types::{Type, Value, BLOB_ID};

/// Items in one row, at most (DESIGN.md §18).
pub const VALUES_IN_ROW: usize = ITEMS;

/// An argument as a caller holds it: a scalar, or an array parameter's
/// elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg<'a> {
    Value(Value<'a>),
    Array(&'a [Value<'a>]),
}

/// One call a client sends in a `Txn`.
#[derive(Clone, Copy, Debug)]
pub struct CallIn<'a> {
    pub statement: u16,
    pub args: &'a [Arg<'a>],
}

/// A variable value's bytes.
fn var_bytes<'a>(v: &Value<'a>) -> &'a [u8] {
    match *v {
        Value::Bytes(b) => b,
        Value::Text(t) => t.as_bytes(),
        _ => &[],
    }
}

/// Write `v`, not null and of `ty`.
pub(crate) fn put_value(w: &mut Writer<'_>, ty: Type, v: Value<'_>) -> Result<(), WireError> {
    v.fits(ty, false).map_err(WireError::Value)?;
    let narrow = |_| WireError::Value("integer out of range");
    match (ty, v) {
        (Type::Bool, Value::Bool(b)) => w.u8(u8::from(b)),
        (Type::U8, Value::Uint(n)) => w.u8(u8::try_from(n).map_err(narrow)?),
        (Type::U16, Value::Uint(n)) => w.u16(u16::try_from(n).map_err(narrow)?),
        (Type::U32, Value::Uint(n)) => w.u32(u32::try_from(n).map_err(narrow)?),
        (Type::U64, Value::Uint(n)) => w.u64(n),
        (Type::I64, Value::Int(n)) | (Type::Time, Value::Time(n)) => w.bytes(&n.to_le_bytes()),
        (Type::Bytes(_), Value::Bytes(b)) => w.bytes(b),
        (Type::Blob, Value::Blob(b)) => w.bytes(b),
        (Type::VarBytes(_) | Type::Text(_), v) => {
            let b = var_bytes(&v);
            w.u16(u16::try_from(b.len()).map_err(|_| WireError::TooLong)?)?;
            w.bytes(b)
        }
        _ => Err(WireError::Value("value type")),
    }
}

#[cfg(test)]
std::thread_local! {
    /// Values read, so a test can count what an access costs.
    pub(crate) static READS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// A variable value of `ty` from its bytes, checked.
fn var_value(ty: Type, b: &[u8]) -> Result<Value<'_>, WireError> {
    #[cfg(test)]
    READS.with(|n| n.set(n.get() + 1));
    match ty {
        Type::VarBytes(max) if b.len() <= usize::from(max) => Ok(Value::Bytes(b)),
        Type::Text(max) if b.len() <= usize::from(max) => {
            let t = core::str::from_utf8(b).map_err(|_| WireError::Utf8)?;
            if b.contains(&0) {
                return Err(WireError::Value("NUL in text"));
            }
            Ok(Value::Text(t))
        }
        Type::VarBytes(_) | Type::Text(_) => Err(WireError::TooLong),
        _ => Err(WireError::Schema),
    }
}

/// Read one value of `ty`, not null.
pub(crate) fn read_value<'a>(r: &mut Reader<'a>, ty: Type) -> Result<Value<'a>, WireError> {
    #[cfg(test)]
    READS.with(|n| n.set(n.get() + 1));
    Ok(match ty {
        Type::Bool => match r.u8()? {
            0 => Value::Bool(false),
            1 => Value::Bool(true),
            _ => return Err(WireError::Value("a bool other than 0 or 1")),
        },
        Type::U8 => Value::Uint(u64::from(r.u8()?)),
        Type::U16 => Value::Uint(u64::from(r.u16()?)),
        Type::U32 => Value::Uint(u64::from(r.u32()?)),
        Type::U64 => Value::Uint(r.u64()?),
        Type::I64 => Value::Int(i64::from_le_bytes(r.array()?)),
        Type::Time => Value::Time(i64::from_le_bytes(r.array()?)),
        Type::Bytes(n) => Value::Bytes(r.take(usize::from(n))?),
        Type::Blob => Value::Blob(r.array_ref::<BLOB_ID>()?),
        Type::VarBytes(_) | Type::Text(_) => {
            let n = r.u16()?;
            var_value(ty, r.take(usize::from(n))?)?
        }
    })
}

/// A bitmap of `n` bits from `bits`, refusing any bit past `n`.
fn bitmap<'a>(r: &mut Reader<'a>, n: usize) -> Result<&'a [u8], WireError> {
    let b = r.take(n.div_ceil(8))?;
    if !n.is_multiple_of(8) {
        if let Some(last) = b.last() {
            if last >> (n % 8) != 0 {
                return Err(WireError::Value("a null bit past the last value"));
            }
        }
    }
    Ok(b)
}

fn bit(map: &[u8], i: usize) -> bool {
    map.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0)
}

/// Write a call's `args` by its `params`.
pub(crate) fn put_args(
    w: &mut Writer<'_>,
    params: &[Param],
    args: &[Arg<'_>],
) -> Result<(), WireError> {
    if args.len() != params.len() {
        return Err(WireError::Range("an argument per parameter"));
    }
    let mut map = [0u8; PARAMS.div_ceil(8)];
    for (i, (p, a)) in params.iter().zip(args).enumerate() {
        match (p.ty, a) {
            (Ty::Scalar { ty, nullable }, Arg::Value(v)) => {
                v.fits(ty, nullable).map_err(WireError::Value)?;
                if v.is_null() {
                    *map.get_mut(i / 8).ok_or(WireError::Schema)? |= 1 << (i % 8);
                }
            }
            (Ty::Array { ty, len }, Arg::Array(xs)) => {
                if xs.is_empty() || xs.len() > usize::from(len) {
                    return Err(WireError::Range("array length"));
                }
                for x in xs.iter() {
                    x.fits(ty, false).map_err(WireError::Value)?;
                }
            }
            (Ty::Scalar { .. } | Ty::Array { .. }, _) => {
                return Err(WireError::Value("an argument of another shape"))
            }
            _ => return Err(WireError::Schema),
        }
    }
    w.bytes(
        map.get(..params.len().div_ceil(8))
            .ok_or(WireError::Schema)?,
    )?;
    for (p, a) in params.iter().zip(args) {
        match (p.ty, a) {
            (Ty::Scalar { ty, .. }, Arg::Value(v)) => {
                if !v.is_null() {
                    put_value(w, ty, *v)?;
                }
            }
            (Ty::Array { ty, .. }, Arg::Array(xs)) => {
                w.u16(u16::try_from(xs.len()).map_err(|_| WireError::Range("array length"))?)?;
                if ty.fixed_width().is_some() {
                    for x in xs.iter() {
                        put_value(w, ty, *x)?;
                    }
                } else {
                    let mut end = 0u32;
                    for x in xs.iter() {
                        let n = u32::try_from(var_bytes(x).len()).map_err(|_| WireError::Space)?;
                        end = end.checked_add(n).ok_or(WireError::Space)?;
                        w.u32(end)?;
                    }
                    for x in xs.iter() {
                        w.bytes(var_bytes(x))?;
                    }
                }
            }
            _ => return Err(WireError::Schema),
        }
    }
    Ok(())
}

/// A null scalar's offset.
const NULL: u32 = u32::MAX;

/// A call's arguments as they arrived: a view of their encoding,
/// checked against the statement's parameters when decoded, each value
/// read in place. This is the executor's form of its arguments.
#[derive(Clone, Copy, Debug)]
pub struct Args<'a> {
    params: &'a [Param],
    bytes: &'a [u8],
    /// Each parameter's value's offset in `bytes`, [`NULL`] for null.
    at: [u32; PARAMS],
}

/// One argument, read in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgRef<'a> {
    Value(Value<'a>),
    Array(Array<'a>),
}

/// An array argument's elements, read in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Array<'a> {
    ty: Type,
    n: u16,
    /// A variable type's end offsets, `u32` each.
    ends: &'a [u8],
    data: &'a [u8],
}

impl<'a> Array<'a> {
    pub fn len(&self) -> usize {
        usize::from(self.n)
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn element_type(&self) -> Type {
        self.ty
    }

    fn end(&self, i: usize) -> Option<usize> {
        let at = i.checked_mul(4)?;
        let b = self.ends.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(<[u8; 4]>::try_from(b).ok()?) as usize)
    }

    /// Element `i`'s bytes: a variable one's, or a fixed one's
    /// encoding.
    pub fn raw(&self, i: usize) -> Option<&'a [u8]> {
        if i >= self.len() {
            return None;
        }
        match self.ty.fixed_width() {
            Some(w) => {
                let at = i.checked_mul(w)?;
                self.data.get(at..at.checked_add(w)?)
            }
            None => {
                let start = if i == 0 { 0 } else { self.end(i - 1)? };
                self.data.get(start..self.end(i)?)
            }
        }
    }

    pub fn get(&self, i: usize) -> Option<Value<'a>> {
        let b = self.raw(i)?;
        match self.ty.fixed_width() {
            Some(_) => read_value(&mut Reader::new(b), self.ty).ok(),
            None => var_value(self.ty, b).ok(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Value<'a>> + 'a {
        let s = *self;
        (0..s.len()).map_while(move |i| s.get(i))
    }

    /// The array of `ty` at `r`, at most `max` elements, its extent
    /// read in constant time and its elements not checked: for what
    /// [`Array::read`] checked once, when its arguments were decoded.
    fn view(r: &mut Reader<'a>, ty: Type, max: u16) -> Result<Self, WireError> {
        let n = r.u16()?;
        if n == 0 || n > max {
            return Err(WireError::Range("array length"));
        }
        match ty.fixed_width() {
            Some(w) => {
                let data = r.take(usize::from(n).checked_mul(w).ok_or(WireError::Short)?)?;
                Ok(Self {
                    ty,
                    n,
                    ends: &[],
                    data,
                })
            }
            None => {
                let ends = r.take(usize::from(n) * 4)?;
                let mut a = Self {
                    ty,
                    n,
                    ends,
                    data: &[],
                };
                let last = a.end(usize::from(n) - 1).ok_or(WireError::Short)?;
                a.data = r.take(last)?;
                Ok(a)
            }
        }
    }

    /// Read an array of `ty` with at most `max` elements, checking
    /// every element.
    fn read(r: &mut Reader<'a>, ty: Type, max: u16) -> Result<Self, WireError> {
        let mut ends = *r;
        let a = Self::view(r, ty, max)?;
        if ty.fixed_width().is_some() {
            let mut e = Reader::new(a.data);
            while e.left() > 0 {
                read_value(&mut e, ty)?;
            }
            return Ok(a);
        }
        // Ascending first, so that a descending end is named as one.
        ends.u16()?;
        let mut last = 0u32;
        for _ in 0..a.len() {
            let end = ends.u32()?;
            if end < last {
                return Err(WireError::Value("element ends descending"));
            }
            last = end;
        }
        let mut start = 0usize;
        for i in 0..a.len() {
            let end = a.end(i).ok_or(WireError::Short)?;
            var_value(ty, a.data.get(start..end).ok_or(WireError::Short)?)?;
            start = end;
        }
        Ok(a)
    }
}

impl<'a> Args<'a> {
    /// No arguments, for a statement without parameters.
    pub const EMPTY: Args<'static> = Args {
        params: &[],
        bytes: &[],
        at: [NULL; PARAMS],
    };

    /// Read a call's arguments by `params` from `r`, checking each.
    pub(crate) fn decode(params: &'a [Param], r: &mut Reader<'a>) -> Result<Self, WireError> {
        if params.len() > PARAMS {
            return Err(WireError::Schema);
        }
        let mut sub = *r;
        let start = sub.at();
        let map = bitmap(&mut sub, params.len())?;
        let mut at = [NULL; PARAMS];
        for (i, p) in params.iter().enumerate() {
            let null = bit(map, i);
            let off = u32::try_from(sub.at() - start).map_err(|_| WireError::Long)?;
            match p.ty {
                Ty::Scalar { nullable, .. } if null => {
                    if !nullable {
                        return Err(WireError::Value("null for a non-null parameter"));
                    }
                }
                Ty::Scalar { ty, .. } => {
                    *at.get_mut(i).ok_or(WireError::Schema)? = off;
                    read_value(&mut sub, ty)?;
                }
                Ty::Array { .. } if null => return Err(WireError::Value("a null array")),
                Ty::Array { ty, len } => {
                    *at.get_mut(i).ok_or(WireError::Schema)? = off;
                    Array::read(&mut sub, ty, len)?;
                }
                _ => return Err(WireError::Schema),
            }
        }
        let bytes = r.take(sub.at() - start)?;
        Ok(Self { params, bytes, at })
    }

    /// Arguments that are all of `bytes`, by `params`.
    pub fn parse(params: &'a [Param], bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        let a = Self::decode(params, &mut r)?;
        r.end()?;
        Ok(a)
    }

    pub fn len(&self) -> usize {
        self.params.len()
    }

    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }

    /// Their encoding, as the client sent it.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The parameters they were decoded by.
    pub fn params(&self) -> &'a [Param] {
        self.params
    }

    pub fn get(&self, i: usize) -> Option<ArgRef<'a>> {
        let p = self.params.get(i)?;
        let off = *self.at.get(i)?;
        if off == NULL {
            return match p.ty {
                Ty::Scalar { .. } => Some(ArgRef::Value(Value::Null)),
                _ => None,
            };
        }
        let mut r = Reader::new(self.bytes.get(off as usize..)?);
        match p.ty {
            Ty::Scalar { ty, .. } => read_value(&mut r, ty).ok().map(ArgRef::Value),
            // Checked whole when decoded: a view, in constant time.
            Ty::Array { ty, len } => Array::view(&mut r, ty, len).ok().map(ArgRef::Array),
            _ => None,
        }
    }

    /// Scalar `i`'s bytes when it is bytes, text or a blob, without
    /// reading it as text again.
    pub fn raw(&self, i: usize) -> Option<&'a [u8]> {
        let p = self.params.get(i)?;
        let off = *self.at.get(i)? as usize;
        let Ty::Scalar { ty, .. } = p.ty else {
            return None;
        };
        let b = self.bytes.get(off..)?;
        match ty {
            Type::Bytes(n) => b.get(..usize::from(n)),
            Type::Blob => b.get(..BLOB_ID),
            Type::VarBytes(_) | Type::Text(_) => {
                let n = usize::from(u16::from_le_bytes([*b.first()?, *b.get(1)?]));
                b.get(2..2 + n)
            }
            _ => None,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = ArgRef<'a>> + 'a {
        let s = *self;
        (0..s.len()).map_while(move |i| s.get(i))
    }
}

/// The items of a row: their types and nullability, or a `count`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    count: bool,
    n: u8,
    types: [Type; VALUES_IN_ROW],
    nullable: u64,
}

impl Shape {
    /// A `count`'s row: one `u32`.
    pub const COUNT: Shape = Shape {
        count: true,
        n: 1,
        types: [Type::U32; VALUES_IN_ROW],
        nullable: 0,
    };

    /// The rows query `statement` yields.
    pub fn query(schema: &Schema<'_>, statement: u16) -> Result<Shape, WireError> {
        let st = schema
            .statements()
            .get(usize::from(statement))
            .ok_or(WireError::Statement)?;
        let Body::Query(sel) = st.body else {
            return Err(WireError::Statement);
        };
        Self::select(schema, sel)
    }

    fn select(schema: &Schema<'_>, sel: u32) -> Result<Shape, WireError> {
        let s = schema
            .selects()
            .get(sel as usize)
            .ok_or(WireError::Schema)?;
        if s.count {
            Ok(Self::COUNT)
        } else {
            Self::items(schema, s.items)
        }
    }

    fn items(schema: &Schema<'_>, items: Run) -> Result<Shape, WireError> {
        let n = items.len as usize;
        if n == 0 || n > VALUES_IN_ROW {
            return Err(WireError::Schema);
        }
        let mut shape = Shape {
            count: false,
            n: n as u8,
            types: [Type::Bool; VALUES_IN_ROW],
            nullable: 0,
        };
        for (k, i) in items.ids().enumerate() {
            let item = schema.items().get(i as usize).ok_or(WireError::Schema)?;
            let e = schema
                .exprs()
                .get(item.expr as usize)
                .ok_or(WireError::Schema)?;
            let Ty::Scalar { ty, nullable } = e.ty else {
                return Err(WireError::Schema);
            };
            *shape.types.get_mut(k).ok_or(WireError::Schema)? = ty;
            if nullable {
                shape.nullable |= 1 << k;
            }
        }
        Ok(shape)
    }

    pub fn is_count(&self) -> bool {
        self.count
    }

    pub fn len(&self) -> usize {
        usize::from(self.n)
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Item `i`'s type and whether it admits null.
    pub fn item(&self, i: usize) -> Option<(Type, bool)> {
        if i >= self.len() {
            return None;
        }
        Some((*self.types.get(i)?, self.nullable & (1 << i) != 0))
    }

    /// Read one row, checking every item; its bytes.
    pub(crate) fn read<'a>(&self, r: &mut Reader<'a>) -> Result<&'a [u8], WireError> {
        let start = *r;
        let at = r.at();
        if self.count {
            r.u32()?;
        } else {
            let map = bitmap(r, self.len())?;
            for i in 0..self.len() {
                let (ty, nullable) = self.item(i).ok_or(WireError::Schema)?;
                if bit(map, i) {
                    if !nullable {
                        return Err(WireError::Value("null in a non-null item"));
                    }
                    continue;
                }
                read_value(r, ty)?;
            }
        }
        let mut s = start;
        s.take(r.at() - at)
    }

    /// Check that `bytes` are rows of this shape, whole; how many.
    pub fn check_rows(&self, bytes: &[u8]) -> Result<u32, WireError> {
        let mut r = Reader::new(bytes);
        let mut n = 0u32;
        while r.left() > 0 {
            self.read(&mut r)?;
            n = n.checked_add(1).ok_or(WireError::Range("rows"))?;
        }
        Ok(n)
    }
}

/// A row read in place by its shape.
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    shape: &'a Shape,
    bytes: &'a [u8],
}

impl<'a> Row<'a> {
    /// The row's encoding, as the executor wrote it.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.shape.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shape.is_empty()
    }

    /// Item `i`; a `count`'s only item is a `u32`.
    pub fn get(&self, i: usize) -> Option<Value<'a>> {
        let mut r = Reader::new(self.bytes);
        if self.shape.count {
            return (i == 0)
                .then(|| r.u32().ok().map(|n| Value::Uint(u64::from(n))))
                .flatten();
        }
        let map = bitmap(&mut r, self.shape.len()).ok()?;
        for k in 0..self.shape.len() {
            let (ty, _) = self.shape.item(k)?;
            if bit(map, k) {
                if k == i {
                    return Some(Value::Null);
                }
                continue;
            }
            let v = read_value(&mut r, ty).ok()?;
            if k == i {
                return Some(v);
            }
        }
        None
    }

    pub fn iter(&self) -> impl Iterator<Item = Value<'a>> + 'a {
        let s = *self;
        (0..s.len()).map_while(move |i| s.get(i))
    }
}

/// The rows of a `Rows` frame, checked whole by their shape before the
/// first is read.
#[derive(Clone, Copy, Debug)]
pub struct Rows<'a> {
    shape: &'a Shape,
    r: Reader<'a>,
    n: u32,
}

impl<'a> Rows<'a> {
    pub fn new(shape: &'a Shape, bytes: &'a [u8]) -> Result<Self, WireError> {
        let n = shape.check_rows(bytes)?;
        Ok(Self {
            shape,
            r: Reader::new(bytes),
            n,
        })
    }

    /// The frame's rows.
    pub fn total(&self) -> u32 {
        self.n
    }
}

impl<'a> Iterator for Rows<'a> {
    type Item = Row<'a>;

    fn next(&mut self) -> Option<Row<'a>> {
        if self.r.left() == 0 {
            return None;
        }
        let bytes = self.shape.read(&mut self.r).ok()?;
        Some(Row {
            shape: self.shape,
            bytes,
        })
    }
}

/// What a command's call adds to its transaction's result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Returns {
    Nothing,
    /// `return e, ..;`: one row.
    Row(Shape),
    /// `return name;` of a let: a `u32` count, then its rows.
    Rows(Shape),
}

impl Returns {
    /// What command `statement` returns.
    pub fn of(schema: &Schema<'_>, statement: u16) -> Result<Returns, WireError> {
        let st = schema
            .statements()
            .get(usize::from(statement))
            .ok_or(WireError::Statement)?;
        let Body::Command(run) = st.body else {
            return Err(WireError::Statement);
        };
        // The last top-level step: a block is walked by its steps' ends.
        let mut id = run.start;
        let end = run.start.saturating_add(run.len);
        let mut last = None;
        while id < end {
            let step = schema.steps().get(id as usize).ok_or(WireError::Schema)?;
            last = Some(*step);
            if step.end <= id {
                return Err(WireError::Schema);
            }
            id = step.end;
        }
        let Some(StepKind::Return { items, rows }) = last.map(|s| s.kind) else {
            return Ok(Returns::Nothing);
        };
        if !rows {
            return Ok(Returns::Row(Shape::items(schema, items)?));
        }
        let item = schema
            .items()
            .get(items.start as usize)
            .ok_or(WireError::Schema)?;
        let e = schema
            .exprs()
            .get(item.expr as usize)
            .ok_or(WireError::Schema)?;
        let (ExprKind::Ref { .. }, Res::Rows { step }) = (e.kind, e.res) else {
            return Err(WireError::Schema);
        };
        let shape = match schema.steps().get(step as usize).map(|s| s.kind) {
            Some(StepKind::Let {
                select: Some(sel), ..
            }) => Shape::select(schema, sel)?,
            Some(StepKind::Let { select: None, .. }) => {
                match schema
                    .steps()
                    .get(step as usize + 1)
                    .map(|s| s.kind)
                    .ok_or(WireError::Schema)?
                {
                    StepKind::Insert { returning, .. }
                    | StepKind::Update { returning, .. }
                    | StepKind::Delete { returning, .. } => Shape::items(schema, returning)?,
                    _ => return Err(WireError::Schema),
                }
            }
            _ => return Err(WireError::Schema),
        };
        Ok(Returns::Rows(shape))
    }
}

/// A let's rows, at most (DESIGN.md §18).
const LET_ROWS: u32 = crate::schema::LET_ROWS as u32;

/// Walk a transaction's result, the calls of `statements` in order,
/// each row to `f` with its call's index, after checking the whole of
/// `bytes` against what each command returns.
pub fn results(
    schema: &Schema<'_>,
    statements: &[u16],
    bytes: &[u8],
    f: &mut dyn FnMut(u16, Row<'_>),
) -> Result<(), WireError> {
    walk(schema, statements, bytes, &mut |_, _| {})?;
    walk(schema, statements, bytes, f)
}

fn walk(
    schema: &Schema<'_>,
    statements: &[u16],
    bytes: &[u8],
    f: &mut dyn FnMut(u16, Row<'_>),
) -> Result<(), WireError> {
    let mut r = Reader::new(bytes);
    for (call, &st) in statements.iter().enumerate() {
        let call = u16::try_from(call)
            .ok()
            .filter(|_| call < super::CALLS_MAX)
            .ok_or(WireError::Range("calls"))?;
        let (shape, n) = match Returns::of(schema, st)? {
            Returns::Nothing => continue,
            Returns::Row(shape) => (shape, 1),
            Returns::Rows(shape) => {
                let n = r.u32()?;
                if n > LET_ROWS {
                    return Err(WireError::Range("let rows"));
                }
                (shape, n)
            }
        };
        for _ in 0..n {
            let b = shape.read(&mut r)?;
            f(
                call,
                Row {
                    shape: &shape,
                    bytes: b,
                },
            );
        }
    }
    r.end()
}
